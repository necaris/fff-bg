//! fff-bg: fff as a daemon. Keeps one FilePicker alive and answers JSON-line
//! requests over stdin/stdout. Logs go to stderr; stdout is protocol-only.
//!
//! Protocol (newline-delimited JSON):
//!   Request:  {"id": 1, "method": "search", "params": {"query": "foo", "page_size": 20}}
//!   Request:  {"id": 2, "method": "grep", "params": {"query": "TODO"}}
//!   Response: {"id": 1, "result": {...}}  or  {"id": 1, "error": "..."}
//!
//! Methods: search | grep | health | shutdown
//!
//! Params are optional throughout: omitted fields take the daemon defaults, and
//! an empty search query matches every file.
//!
//! Usage: fff-bg [base_path]
//! Frecency and query-history tracking are on by default. The LMDB databases
//! live in $XDG_DATA_HOME/fff-bg/ (~/.local/share/fff-bg/); override the
//! locations with FFF_BG_FRECENCY_DB / FFF_BG_QUERY_DB.

use std::io::{BufRead, BufWriter, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use fff::frecency::FrecencyTracker;
use fff::query_tracker::QueryTracker;
use fff::shared::SharedQueryTracker;
use fff::{
    ContentCacheBudget, FFFMode, FilePicker, FilePickerOptions, FuzzySearchOptions, GrepMode,
    GrepSearchOptions, PaginationArgs, QueryParser, SharedFilePicker, SharedFrecency,
};
use parking_lot::RwLockReadGuard;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The envelope is parsed first and can hold any JSON `id` (JSON-RPC allows
/// string/number/null); it is echoed verbatim in the response. The payload is
/// parsed as a separate step so a payload error can still echo `id`.
/// Syntactically invalid lines get `id: null`, per JSON-RPC parse-error convention.
#[derive(Debug, Deserialize)]
struct Request {
    #[serde(default)]
    id: Option<Value>,
    #[serde(flatten)]
    payload: serde_json::Map<String, Value>,
}

#[derive(Debug, Deserialize)]
struct EmptyParams {}

#[derive(Debug, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "lowercase")]
enum Method {
    Search(SearchParams),
    Grep(GrepParams),
    Health(#[serde(default)] EmptyParams),
    Shutdown(#[serde(default)] EmptyParams),
}

/// Defaults sit at container level so that every field is optional: a request
/// that omits `params`, or omits fields within it, gets the values below. An
/// empty query is deliberate — it matches every file, ranked by frecency.
#[derive(Debug, Deserialize)]
#[serde(default)]
struct SearchParams {
    query: String,
    current_file: Option<String>,
    page_size: usize,
    page_index: usize,
    combo_boost_multiplier: i32,
    min_combo_count: u32,
}

impl Default for SearchParams {
    fn default() -> Self {
        Self {
            query: String::new(),
            current_file: None,
            page_size: 50,
            page_index: 0,
            combo_boost_multiplier: 100,
            min_combo_count: 3,
        }
    }
}

/// Wire form of [`GrepMode`], which derives `Default` but not `Deserialize`.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum GrepModeParam {
    Plain,
    Regex,
    Fuzzy,
}

impl From<GrepModeParam> for GrepMode {
    fn from(mode: GrepModeParam) -> Self {
        match mode {
            GrepModeParam::Plain => GrepMode::PlainText,
            GrepModeParam::Regex => GrepMode::Regex,
            GrepModeParam::Fuzzy => GrepMode::Fuzzy,
        }
    }
}

/// Container-level defaults, as for [`SearchParams`]. An empty query is
/// match-nothing here, so `{"method": "grep"}` returns no items.
#[derive(Debug, Deserialize)]
#[serde(default)]
struct GrepParams {
    query: String,
    mode: GrepModeParam,
    max_file_size: u64,
    max_matches_per_file: u32,
    smart_case: bool,
    file_offset: u32,
    page_limit: u32,
    time_budget_ms: u64,
    enforce_time_budget: bool,
    before_context: u32,
    after_context: u32,
    classify_definitions: bool,
}

impl Default for GrepParams {
    fn default() -> Self {
        Self {
            query: String::new(),
            mode: GrepModeParam::Plain,
            max_file_size: 10 * 1024 * 1024,
            max_matches_per_file: 200,
            smart_case: false,
            file_offset: 0,
            page_limit: 50,
            time_budget_ms: 0,
            enforce_time_budget: false,
            before_context: 0,
            after_context: 0,
            classify_definitions: false,
        }
    }
}

#[derive(Debug, Serialize)]
struct FileMatch {
    relative_path: String,
    file_name: String,
    size: u64,
    modified: u64,
    git_status: String,
    is_binary: bool,
    total_frecency_score: i32,
    access_frecency_score: i16,
    modification_frecency_score: i16,
}

#[derive(Debug, Serialize)]
struct SearchResponse {
    items: Vec<FileMatch>,
    total_matched: usize,
    total_files: usize,
}

#[derive(Debug, Serialize)]
struct GrepMatch {
    relative_path: String,
    file_name: String,
    git_status: String,
    size: u64,
    modified: u64,
    is_binary: bool,
    total_frecency_score: i32,
    line_number: usize,
    col: usize,
    line_content: String,
    match_ranges: Vec<[u32; 2]>,
    context_before: Vec<String>,
    context_after: Vec<String>,
    is_definition: bool,
}

#[derive(Debug, Serialize)]
struct GrepResponse {
    items: Vec<GrepMatch>,
    total_matched: usize,
    total_files_searched: usize,
    total_files: usize,
    filtered_file_count: usize,
    next_file_offset: u32,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    version: String,
    base_path: String,
    indexed_files: usize,
    is_scanning: bool,
    frecency_db: String,
    query_db: String,
}

fn default_db_path(file_name: &str) -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("fff-bg").join(file_name)
}

fn db_path(env_var: &str, file_name: &str) -> PathBuf {
    std::env::var_os(env_var)
        .map(PathBuf::from)
        .unwrap_or_else(|| default_db_path(file_name))
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn git_status_name(status: Option<impl std::fmt::Debug>) -> String {
    status
        .map(|s| format!("{s:?}"))
        .unwrap_or_else(|| "unknown".to_string())
}

struct Worker {
    shared_picker: SharedFilePicker,
    base_path: PathBuf,
    frecency_db: PathBuf,
    query_db: PathBuf,
    query_tracker: SharedQueryTracker,
}

impl Worker {
    fn new(base_path: PathBuf) -> Result<Self> {
        let shared_picker = SharedFilePicker::default();
        let shared_frecency = SharedFrecency::default();
        let query_tracker = SharedQueryTracker::default();

        let frecency_db = db_path("FFF_BG_FRECENCY_DB", "frecency.lmdb");
        let query_db = db_path("FFF_BG_QUERY_DB", "queries.lmdb");
        shared_frecency.init(
            FrecencyTracker::open(&frecency_db).context("Failed to open frecency database")?,
        )?;
        query_tracker.init(
            QueryTracker::open(&query_db).context("Failed to open query tracker database")?,
        )?;

        let opts = FilePickerOptions {
            base_path: base_path.to_string_lossy().to_string(),
            enable_mmap_cache: true,
            enable_content_indexing: true,
            watch: true,
            mode: FFFMode::Ai,
            cache_budget: Some(ContentCacheBudget::default()),
            follow_symlinks: true,
            enable_fs_root_scanning: env_flag("FFF_ENABLE_FS_ROOT_SCANNING"),
            enable_home_dir_scanning: env_flag("FFF_ENABLE_HOME_DIR_SCANNING"),
            git_recency: Default::default(),
        };

        FilePicker::new_with_shared_state(shared_picker.clone(), shared_frecency, opts)
            .context("Failed to create FilePicker")?;

        Ok(Self {
            shared_picker,
            base_path,
            frecency_db,
            query_db,
            query_tracker,
        })
    }

    fn get_picker(&self) -> Result<RwLockReadGuard<'_, Option<FilePicker>>> {
        self.shared_picker
            .read()
            .context("Failed to acquire picker lock")
    }

    fn search(&self, params: SearchParams) -> Result<SearchResponse> {
        let picker_guard = self.get_picker()?;
        let picker = picker_guard.as_ref().context("Picker not initialized")?;

        let parsed = QueryParser::default().parse(&params.query);
        let qt_guard = self
            .query_tracker
            .read()
            .context("Failed to acquire query tracker")?;

        let results = picker.fuzzy_search(
            &parsed,
            qt_guard.as_ref(),
            FuzzySearchOptions {
                current_file: params.current_file.as_deref(),
                project_path: Some(picker.base_path.as_path()),
                combo_boost_score_multiplier: params.combo_boost_multiplier,
                min_combo_count: params.min_combo_count,
                pagination: PaginationArgs {
                    offset: params.page_index,
                    limit: params.page_size,
                },
                ..Default::default()
            },
        );

        let items = results
            .items
            .iter()
            .filter(|item| !item.is_deleted())
            .map(|item| FileMatch {
                relative_path: item.relative_path(picker),
                file_name: item.file_name(picker),
                size: item.size,
                modified: item.modified,
                git_status: git_status_name(item.git_status),
                is_binary: item.is_binary(),
                total_frecency_score: item.total_frecency_score(),
                access_frecency_score: item.access_frecency_score,
                modification_frecency_score: item.modification_frecency_score,
            })
            .collect();

        Ok(SearchResponse {
            items,
            total_matched: results.total_matched,
            total_files: results.total_files,
        })
    }

    fn grep(&self, params: GrepParams) -> Result<GrepResponse> {
        let picker_guard = self.get_picker()?;
        let picker = picker_guard.as_ref().context("Picker not initialized")?;

        let mode = params.mode.into();

        let parsed = QueryParser::default().parse(&params.query);
        let results = picker.grep(
            &parsed,
            &GrepSearchOptions {
                mode,
                max_file_size: params.max_file_size,
                max_matches_per_file: params.max_matches_per_file as usize,
                smart_case: params.smart_case,
                file_offset: params.file_offset as usize,
                page_limit: params.page_limit as usize,
                time_budget_ms: params.time_budget_ms,
                enforce_time_budget: params.enforce_time_budget,
                before_context: params.before_context as usize,
                after_context: params.after_context as usize,
                classify_definitions: params.classify_definitions,
                ..Default::default()
            },
        );

        let items = results
            .matches
            .iter()
            .map(|m| {
                let file = &results.files[m.file_index];
                GrepMatch {
                    relative_path: file.relative_path(picker),
                    file_name: file.file_name(picker),
                    git_status: git_status_name(file.git_status),
                    size: file.size,
                    modified: file.modified,
                    is_binary: file.is_binary(),
                    total_frecency_score: file.total_frecency_score(),
                    line_number: m.line_number as usize,
                    col: m.col,
                    line_content: m.line_content.clone(),
                    match_ranges: m.match_byte_offsets.iter().map(|r| [r.0, r.1]).collect(),
                    context_before: m.context_before.clone(),
                    context_after: m.context_after.clone(),
                    is_definition: m.is_definition,
                }
            })
            .collect();

        Ok(GrepResponse {
            items,
            total_matched: results.matches.len(),
            total_files_searched: results.total_files_searched,
            total_files: results.total_files,
            filtered_file_count: results.filtered_file_count,
            next_file_offset: results.next_file_offset as u32,
        })
    }

    fn health(&self) -> HealthResponse {
        let (indexed_files, is_scanning) = match self
            .get_picker()
            .ok()
            .and_then(|g| g.as_ref().map(|p| p.get_scan_progress()))
        {
            Some(progress) => (progress.scanned_files_count, progress.is_scanning),
            None => (0, false),
        };

        HealthResponse {
            version: env!("CARGO_PKG_VERSION").to_string(),
            base_path: self.base_path.display().to_string(),
            indexed_files,
            is_scanning,
            frecency_db: self.frecency_db.display().to_string(),
            query_db: self.query_db.display().to_string(),
        }
    }
}

/// Handles one request line. Returns `None` on shutdown.
fn handle_line(worker: &Worker, line: &str) -> Option<Value> {
    let mut req: Request = match serde_json::from_str(line) {
        Ok(r) => r,
        // The only failure that can't carry an id: the line isn't an object envelope.
        Err(e) => return Some(json!({"id": Value::Null, "error": format!("Invalid JSON: {e}")})),
    };
    req.payload.entry("params").or_insert_with(|| json!({}));

    let method: Method = match serde_json::from_value(Value::Object(req.payload)) {
        Ok(m) => m,
        // Payload failed to parse, but req.id is retained — echo it in the error.
        Err(e) => return Some(json!({"id": req.id, "error": e.to_string()})),
    };

    let result = match method {
        Method::Search(p) => worker.search(p).map(|r| json!(r)),
        Method::Grep(p) => worker.grep(p).map(|r| json!(r)),
        Method::Health(_) => Ok(json!(worker.health())),
        Method::Shutdown(_) => return None,
    };
    Some(match result {
        Ok(result) => json!({"id": req.id, "result": result}),
        Err(e) => json!({"id": req.id, "error": format!("{e:#}")}),
    })
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let base_path = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .map(Ok)
        .unwrap_or_else(std::env::current_dir)
        .context("Failed to determine current directory")?;

    let worker = Worker::new(base_path)?;

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let line = line.context("Failed to read stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        match handle_line(&worker, &line) {
            Some(resp) => {
                writeln!(out, "{resp}")?;
                out.flush()?;
            }
            None => break,
        }
    }

    Ok(())
}
