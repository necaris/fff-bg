//! Black-box integration tests for the fff-bg daemon.
//! Spawns the real binary and speaks the JSON-lines protocol over stdio.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn db_sibling(dir: &std::path::Path) -> PathBuf {
    dir.with_file_name(format!("{}-db", dir.file_name().unwrap().to_str().unwrap()))
}

fn cleanup(dir: &std::path::Path) {
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(db_sibling(dir));
}

fn test_tree(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fff-bg-test-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("alpha.rs"), "fn alpha_fn() {}\n").unwrap();
    std::fs::write(dir.join("beta.txt"), "plain text file\n").unwrap();
    std::fs::write(dir.join("zzz_marker.rs"), "fn zzz_marker_function() {}\n").unwrap();
    dir
}

struct Daemon {
    child: Option<Child>,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
}

impl Daemon {
    fn spawn(base_path: &PathBuf) -> Self {
        let db_dir = db_sibling(base_path);
        let mut child = Command::new(env!("CARGO_BIN_EXE_fff-bg"))
            .arg(base_path)
            .env("FFF_BG_FRECENCY_DB", db_dir.join("frecency.lmdb"))
            .env("FFF_BG_QUERY_DB", db_dir.join("queries.lmdb"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn fff-bg");

        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            child: Some(child),
            stdin,
            lines: rx,
        }
    }

    fn request(&mut self, method: &str, id: u64, params: Option<Value>) -> Value {
        let req = match params {
            Some(params) => json!({"id": id, "method": method, "params": params}),
            None => json!({"id": id, "method": method}),
        };
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(15))
            .expect("daemon did not respond in time");
        serde_json::from_str(&line).expect("daemon returned invalid JSON")
    }

    fn request_without_id(&mut self, method: &str) -> Value {
        self.request_raw(&json!({"method": method}).to_string())
    }

    fn request_raw(&mut self, line: &str) -> Value {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(15))
            .expect("daemon did not respond in time");
        serde_json::from_str(&line).expect("daemon returned invalid JSON")
    }

    fn wait_for_scan(&mut self, min_files: usize) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let resp = self.request("health", 0, Some(json!({})));
            let indexed = resp["result"]["indexed_files"].as_u64().unwrap_or(0);
            if indexed >= min_files as u64 || Instant::now() > deadline {
                return resp;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, r#"{{"id":0,"method":"shutdown"}}"#);
        let _ = self.stdin.flush();
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

#[test]
fn health_reports_minimal_shape() {
    let dir = test_tree("health");
    let mut daemon = Daemon::spawn(&dir);

    let resp = daemon.request("health", 1, Some(json!({})));
    assert_eq!(resp["id"], 1);
    let result = &resp["result"];
    assert_eq!(result["base_path"], dir.to_str().unwrap());
    assert!(result["version"].as_str().is_some_and(|v| !v.is_empty()));
    assert!(result["indexed_files"].is_u64());
    assert!(result["is_scanning"].is_boolean());
    // Frecency and query tracking are on by default; health reports the locations.
    let frecency_db = result["frecency_db"]
        .as_str()
        .expect("frecency_db should be a string");
    let query_db = result["query_db"]
        .as_str()
        .expect("query_db should be a string");
    assert!(
        std::path::Path::new(frecency_db).exists(),
        "LMDB dir should be created: {frecency_db}"
    );
    assert!(
        std::path::Path::new(query_db).exists(),
        "LMDB dir should be created: {query_db}"
    );

    cleanup(&dir);
}

#[test]
fn health_works_without_params() {
    let dir = test_tree("health-noparams");
    let mut daemon = Daemon::spawn(&dir);

    let resp = daemon.request_without_id("health");
    assert!(resp["id"].is_null());
    assert_eq!(
        resp["result"]["version"].as_str().map(str::is_empty),
        Some(false)
    );

    cleanup(&dir);
}

#[test]
fn search_finds_file_after_scan() {
    let dir = test_tree("search");
    let mut daemon = Daemon::spawn(&dir);
    daemon.wait_for_scan(3);

    let resp = daemon.request(
        "search",
        2,
        Some(json!({"query": "zzz_marker", "combo_boost_multiplier": 200, "min_combo_count": 1})),
    );
    assert_eq!(resp["id"], 2);
    let result = &resp["result"];
    let items = result["items"]
        .as_array()
        .expect("items should be an array");
    assert!(
        items.iter().any(|i| i["relative_path"] == "zzz_marker.rs"),
        "expected zzz_marker.rs in results: {items:?}"
    );
    assert!(result["total_files"].as_u64().unwrap() >= 3);
    // Simplified protocol: no per-result scores, no hardcoded total_dirs.
    assert!(result.get("scores").is_none());
    assert!(result.get("total_dirs").is_none());

    cleanup(&dir);
}

#[test]
fn grep_finds_content_with_ranges() {
    let dir = test_tree("grep");
    let mut daemon = Daemon::spawn(&dir);
    daemon.wait_for_scan(3);

    let resp = daemon.request(
        "grep",
        3,
        Some(json!({"query": "zzz_marker_function", "mode": "plain", "page_limit": 5})),
    );
    assert_eq!(resp["id"], 3);
    let items = resp["result"]["items"]
        .as_array()
        .expect("items should be an array");
    assert!(!items.is_empty(), "expected at least one grep match");
    let first = &items[0];
    assert!(first["line_content"]
        .as_str()
        .unwrap()
        .contains("zzz_marker_function"));
    assert_eq!(first["line_number"], 1);
    assert!(!first["match_ranges"].as_array().unwrap().is_empty());
    assert_eq!(first["relative_path"], "zzz_marker.rs");

    cleanup(&dir);
}

#[test]
fn unknown_method_returns_error_with_id() {
    let dir = test_tree("unknown");
    let mut daemon = Daemon::spawn(&dir);

    let resp = daemon.request("bogus", 5, Some(json!({})));
    assert_eq!(resp["id"], 5);
    let error = resp["error"].as_str().expect("error should be a string");
    assert!(
        error.contains("bogus"),
        "error should name the method: {error}"
    );
    assert!(resp.get("result").is_none());

    cleanup(&dir);
}

#[test]
fn invalid_params_return_error_with_id() {
    let dir = test_tree("badparams");
    let mut daemon = Daemon::spawn(&dir);

    // Wrong type for a known field.
    let resp = daemon.request("search", 6, Some(json!({"query": 123})));
    assert_eq!(resp["id"], 6);
    assert!(resp["error"].is_string());

    // Unknown grep mode: the wire enum rejects it rather than silently falling back.
    let resp = daemon.request("grep", 7, Some(json!({"query": "x", "mode": "bogus"})));
    assert_eq!(resp["id"], 7);
    let error = resp["error"].as_str().expect("error should be a string");
    assert!(
        error.contains("plain"),
        "error should list the valid modes: {error}"
    );

    cleanup(&dir);
}

#[test]
fn omitted_params_fall_back_to_defaults() {
    let dir = test_tree("defaults");
    let mut daemon = Daemon::spawn(&dir);
    daemon.wait_for_scan(3);

    // No params at all: empty query matches everything (ranked by frecency).
    let resp = daemon.request("search", 8, None);
    assert_eq!(resp["id"], 8);
    let items = resp["result"]["items"]
        .as_array()
        .expect("items should be an array");
    assert!(
        items.iter().any(|i| i["relative_path"] == "alpha.rs"),
        "empty query should match every file: {items:?}"
    );

    // Grep with no params: empty pattern matches nothing, but it is not an error.
    let resp = daemon.request("grep", 9, None);
    assert_eq!(resp["id"], 9);
    assert!(resp.get("error").is_none());
    assert!(resp["result"]["items"]
        .as_array()
        .is_some_and(|i| i.is_empty()));

    cleanup(&dir);
}

#[test]
fn malformed_json_returns_error_with_null_id() {
    let dir = test_tree("badjson");
    let mut daemon = Daemon::spawn(&dir);

    let resp = daemon.request_raw("this is not json");
    // JSON-RPC parse-error convention: id is null when it can't be determined.
    assert!(resp["id"].is_null());
    assert!(resp["error"].as_str().unwrap().contains("Invalid JSON"));

    cleanup(&dir);
}

#[test]
fn id_is_echoed_verbatim() {
    let dir = test_tree("verbatim");
    let mut daemon = Daemon::spawn(&dir);

    // String ids (JSON-RPC allows them).
    let resp = daemon.request_raw(r#"{"id": "req-abc-123", "method": "health", "params": {}}"#);
    assert_eq!(resp["id"], "req-abc-123");

    // Non-integer numbers parse and echo verbatim — the envelope can't fail on id type.
    let resp = daemon.request_raw(r#"{"id": 4.5, "method": "bogus", "params": {}}"#);
    assert_eq!(resp["id"], 4.5);
    assert!(resp["error"].is_string());

    // Arbitrary JSON as the id, verbatim in the response.
    let resp =
        daemon.request_raw(r#"{"id": {"nested": true, "n": 3}, "method": "health", "params": {}}"#);
    assert_eq!(resp["id"], json!({"nested": true, "n": 3}));

    // Absent id echoes as null.
    let resp = daemon.request_without_id("health");
    assert!(resp["id"].is_null());

    cleanup(&dir);
}

#[test]
fn shutdown_exits_cleanly() {
    let dir = test_tree("shutdown");
    let mut daemon = Daemon::spawn(&dir);

    writeln!(daemon.stdin, r#"{{"id":8,"method":"shutdown"}}"#).unwrap();
    daemon.stdin.flush().unwrap();

    let (tx, rx) = mpsc::channel();
    let mut child = daemon.child.take().unwrap();
    std::thread::spawn(move || {
        let status = child.wait().unwrap();
        let _ = tx.send(status);
    });

    let status = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("daemon did not exit after shutdown");
    assert!(status.success());

    cleanup(&dir);
}
