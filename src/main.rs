//! fff-bg: fff as a daemon. Keeps one FilePicker alive and answers JSON-line
//! requests over a Unix socket. Logs go to stderr.
//!
//! Usage: fff-bg --socket <path> [base_path]
//!
//! The socket file is created fresh on every start: a stale socket from a
//! previous run is unlinked first; a non-socket file at the path is an error.
//! Connections are handled concurrently; a connection may carry any number
//! of requests. Each response is a single line.
//!
//! Protocol (newline-delimited JSON):
//!   Request:  {"method": "search", "params": {"query": "foo", "page_size": 20}}
//!   Request:  {"method": "grep", "params": {"query": "TODO"}}
//!   Response: {"result": {...}}  or  {"error": "..."}
//!
//! One response per request, no correlation ids: connection-per-request pairs
//! them naturally, and a connection may carry many requests in order.
//!
//! Methods: search | grep | health | shutdown
//!
//! Every method requires a `params` object (which may be empty). Within it,
//! all fields are optional with the defaults below; an empty search query
//! matches every file. Unknown request fields are ignored.
//!
//! Frecency and query-history tracking are on by default. The LMDB databases
//! live in $XDG_DATA_HOME/fff-bg/ (~/.local/share/fff-bg/); override the
//! locations with FFF_BG_FRECENCY_DB / FFF_BG_QUERY_DB.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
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

#[derive(Debug, Deserialize)]
struct EmptyParams {}

#[derive(Debug, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "lowercase")]
enum Method {
    Search(SearchParams),
    Grep(GrepParams),
    Health(EmptyParams),
    Shutdown(EmptyParams),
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
/// match-nothing here, so `{"method": "grep", "params": {}}` returns no items.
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

/// `{"result": ...}` on success, `{"error": "..."}` on failure.
fn envelope(result: Result<Value>) -> String {
    match result {
        Ok(result) => json!({ "result": result }).to_string(),
        Err(error) => json!({ "error": format!("{error:#}") }).to_string(),
    }
}

/// Handles one request line. Returns the response line, or `None` when the
/// client asked to shut the daemon down (no response is sent).
fn handle_request(worker: &Worker, line: &str) -> Option<String> {
    let method: Method = match serde_json::from_str(line) {
        Ok(m) => m,
        Err(e) => return Some(envelope(Err(anyhow!("Invalid request: {e}")))),
    };

    let result = match method {
        Method::Search(p) => worker.search(p).map(|r| json!(r)),
        Method::Grep(p) => worker.grep(p).map(|r| json!(r)),
        Method::Health(_) => Ok(json!(worker.health())),
        Method::Shutdown(_) => return None,
    };
    Some(envelope(result))
}

#[derive(Debug)]
struct Config {
    socket_path: PathBuf,
    base_path: PathBuf,
}

/// Prevent two fff-bg processes from replacing each other's socket. The lock
/// file is intentionally left behind; the kernel releases its lock on exit.
fn lock_socket(socket_path: &std::path::Path) -> Result<File> {
    let mut lock_name = socket_path.as_os_str().to_owned();
    lock_name.push(".lock");
    let lock_path = PathBuf::from(lock_name);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("Failed to open socket lock {}", lock_path.display()))?;
    lock.try_lock()
        .with_context(|| format!("Another fff-bg is using {}", socket_path.display()))?;
    Ok(lock)
}

fn parse_args(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Config> {
    let mut socket_path: Option<PathBuf> = None;
    let mut base_path: Option<PathBuf> = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--socket") => {
                let value = args.next().context("--socket requires a path argument")?;
                socket_path = Some(PathBuf::from(value));
            }
            Some(s) if s.starts_with("--socket=") => {
                socket_path = Some(PathBuf::from(&s["--socket=".len()..]));
            }
            Some(s) if s.starts_with('-') => {
                anyhow::bail!("unknown flag: {s}");
            }
            _ => {
                if base_path.is_some() {
                    anyhow::bail!("unexpected extra argument: {}", arg.to_string_lossy());
                }
                base_path = Some(PathBuf::from(arg));
            }
        }
    }
    let socket_path =
        socket_path.context("missing required --socket <path> (run with --help for usage)")?;
    let base_path = match base_path {
        Some(p) => p,
        None => std::env::current_dir().context("Failed to determine current directory")?,
    };
    Ok(Config {
        socket_path,
        base_path,
    })
}

const MAX_CONNECTIONS: usize = 8;
/// Maximum NDJSON frame size, including its terminating newline.
const MAX_REQUEST_LINE_BYTES: usize = 1024 * 1024;

/// Serves one connection until EOF, an I/O error, or a shutdown request.
/// Returns `false` when the daemon should exit.
fn handle_connection(worker: &Worker, stream: UnixStream) -> Result<bool> {
    let mut reader = BufReader::new(stream.try_clone().context("Failed to clone socket")?);
    let mut writer = BufWriter::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        let mut limited = std::io::Read::take(&mut reader, (MAX_REQUEST_LINE_BYTES + 1) as u64);
        let n = limited.read_line(&mut line)?;
        if n == 0 {
            return Ok(true);
        }
        if n > MAX_REQUEST_LINE_BYTES {
            return Err(anyhow!(
                "Request line exceeds the {MAX_REQUEST_LINE_BYTES}-byte limit"
            ));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match handle_request(worker, trimmed) {
            Some(resp) => {
                writeln!(writer, "{resp}")?;
                writer.flush()?;
            }
            None => {
                writer.flush()?;
                return Ok(false);
            }
        }
    }
}

fn main() -> Result<()> {
    let config = parse_args(std::env::args_os().skip(1))?;
    let _socket_lock = lock_socket(&config.socket_path)?;

    // Replace a stale socket, but preserve a listener that is still accepting.
    match std::fs::symlink_metadata(&config.socket_path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                anyhow::bail!(
                    "socket path {} exists and is not a socket",
                    config.socket_path.display()
                );
            }
            match UnixStream::connect(&config.socket_path) {
                Ok(_) => anyhow::bail!(
                    "socket path {} is already accepting connections",
                    config.socket_path.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(&config.socket_path).with_context(|| {
                        format!(
                            "Failed to remove stale socket {}",
                            config.socket_path.display()
                        )
                    })?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("Failed to check socket {}", config.socket_path.display())
                    })
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e)
                .with_context(|| format!("Failed to stat {}", config.socket_path.display()))
        }
    }

    let worker = Arc::new(Worker::new(config.base_path)?);
    let listener = UnixListener::bind(&config.socket_path)
        .with_context(|| format!("Failed to bind {}", config.socket_path.display()))?;
    std::fs::set_permissions(&config.socket_path, std::fs::Permissions::from_mode(0o600))
        .context("Failed to set socket permissions")?;
    listener
        .set_nonblocking(true)
        .context("Failed to make socket listener nonblocking")?;

    let shutting_down = Arc::new(AtomicBool::new(false));
    let active_connections = Arc::new(AtomicUsize::new(0));
    loop {
        if shutting_down.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                if active_connections.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
                    active_connections.fetch_sub(1, Ordering::Relaxed);
                    drop(stream);
                    continue;
                }
                let worker = Arc::clone(&worker);
                let shutting_down = Arc::clone(&shutting_down);
                let active_connections = Arc::clone(&active_connections);
                std::thread::spawn(move || {
                    let res = handle_connection(&worker, stream);
                    active_connections.fetch_sub(1, Ordering::Relaxed);
                    match res {
                        Ok(false) => shutting_down.store(true, Ordering::Release),
                        Ok(true) => {}
                        Err(e) => eprintln!("connection error: {e:#}"),
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::yield_now();
            }
            Err(e) => {
                eprintln!("accept failed: {e}");
                break;
            }
        }
    }

    let _ = std::fs::remove_file(&config.socket_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<std::ffi::OsString> {
        items.iter().map(std::ffi::OsString::from).collect()
    }

    #[test]
    fn args_socket_required() {
        let err = parse_args(args(&[])).unwrap_err();
        assert!(err.to_string().contains("--socket"));
    }

    #[test]
    fn args_socket_and_positional_base_path() {
        let cfg = parse_args(args(&["--socket", "/tmp/x.sock", "/tmp/project"])).unwrap();
        assert_eq!(cfg.socket_path, PathBuf::from("/tmp/x.sock"));
        assert_eq!(cfg.base_path, PathBuf::from("/tmp/project"));
    }

    #[test]
    fn args_socket_equals_form() {
        let cfg = parse_args(args(&["--socket=/tmp/y.sock"])).unwrap();
        assert_eq!(cfg.socket_path, PathBuf::from("/tmp/y.sock"));
    }

    #[test]
    fn args_default_base_path_is_cwd() {
        let cfg = parse_args(args(&["--socket", "/tmp/z.sock"])).unwrap();
        assert_eq!(cfg.base_path, std::env::current_dir().unwrap());
    }

    #[test]
    fn args_reject_unknown_flag_and_extra_positional() {
        assert!(parse_args(args(&["--bogus"])).is_err());
        assert!(parse_args(args(&["--socket", "/tmp/a.sock", "/a", "/b"])).is_err());
    }
}
