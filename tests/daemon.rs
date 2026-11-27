//! Black-box integration tests for the fff-bg daemon.
//! Spawns the real binary with `--socket` and speaks the JSON-lines protocol
//! over a Unix socket, exactly like the maki plugin does (one connection per
//! request; this harness reuses one connection when convenient).

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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

/// Socket/state dir for one test daemon instance.
fn socket_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("fff-bg-sock-{}-{tag}", std::process::id()))
}

struct Daemon {
    child: Option<Child>,
    socket: PathBuf,
    state_dir: PathBuf,
}

impl Daemon {
    fn spawn(base_path: &Path) -> Self {
        Self::spawn_with(base_path, |_| {})
    }

    /// Spawn with the socket path pre-occupied by a stale socket file the
    /// daemon must replace before binding.
    fn spawn_with_stale_socket(base_path: &Path) -> Self {
        Self::spawn_with(base_path, |socket| {
            let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
            drop(listener);
            assert!(socket.exists());
        })
    }

    fn spawn_with(base_path: &Path, prepare_socket: impl FnOnce(&Path)) -> Self {
        let db_dir = db_sibling(base_path);
        let state_dir = socket_dir(base_path.file_name().unwrap().to_str().unwrap());
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();
        let socket = state_dir.join("fff.sock");
        prepare_socket(&socket);

        let child = Command::new(env!("CARGO_BIN_EXE_fff-bg"))
            .arg("--socket")
            .arg(&socket)
            .arg(base_path)
            .env("FFF_BG_FRECENCY_DB", db_dir.join("frecency.lmdb"))
            .env("FFF_BG_QUERY_DB", db_dir.join("queries.lmdb"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn fff-bg");

        let mut daemon = Self {
            child: Some(child),
            socket,
            state_dir,
        };
        daemon.wait_for_socket();
        daemon
    }

    fn wait_for_socket(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if UnixStream::connect(&self.socket).is_ok() {
                return;
            }
            if let Some(child) = self.child.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    panic!("daemon exited before serving (status: {status})");
                }
            }
            if Instant::now() > deadline {
                panic!("daemon did not bind {} in time", self.socket.display());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn rpc_on(&self, stream: &UnixStream, line: &str) -> Value {
        let mut writer = stream;
        writeln!(writer, "{line}").expect("write request");
        let mut reader = BufReader::new(stream);
        let mut buf = String::new();
        reader.read_line(&mut buf).expect("read response");
        serde_json::from_str(&buf).expect("daemon returned invalid JSON")
    }

    fn request_raw(&self, line: &str) -> Value {
        let stream = self.connect();
        self.rpc_on(&stream, line)
    }

    fn connect(&self) -> UnixStream {
        let stream = UnixStream::connect(&self.socket).expect("connect to daemon");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        stream
    }

    fn request(&self, method: &str, params: Option<Value>) -> Value {
        let req = match params {
            Some(params) => json!({"method": method, "params": params}),
            None => json!({"method": method, "params": {}}),
        };
        self.request_raw(&req.to_string())
    }

    fn wait_for_scan(&self, min_files: usize) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let resp = self.request("health", Some(json!({})));
            let indexed = resp["result"]["indexed_files"].as_u64().unwrap_or(0);
            if indexed >= min_files as u64 || Instant::now() > deadline {
                return resp;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn shutdown(&mut self) {
        // Fire the shutdown request in a fresh connection; the daemon exits
        // without sending a response.
        if let Ok(stream) = UnixStream::connect(&self.socket) {
            let mut writer = &stream;
            let _ = writeln!(writer, r#"{{"method":"shutdown","params":{{}}}}"#);
            let _ = writer.flush();
        }
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.shutdown();
        let _ = std::fs::remove_dir_all(&self.state_dir);
    }
}

#[test]
fn health_reports_minimal_shape() {
    let dir = test_tree("health");
    let daemon = Daemon::spawn(&dir);

    let resp = daemon.request("health", Some(json!({})));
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

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn missing_params_is_an_error() {
    let dir = test_tree("health-noparams");
    let daemon = Daemon::spawn(&dir);

    let resp = daemon.request_raw(r#"{"method": "health"}"#);
    let error = resp["error"].as_str().expect("expected an error envelope");
    assert!(
        error.contains("params"),
        "error should mention the missing params: {error}"
    );
    assert!(resp.get("result").is_none());

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn health_ok() {
    let dir = test_tree("health-ok");
    let daemon = Daemon::spawn(&dir);

    let resp = daemon.request("health", None);
    assert_eq!(
        resp["result"]["version"].as_str().map(str::is_empty),
        Some(false)
    );

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn search_finds_file_after_scan() {
    let dir = test_tree("search");
    let daemon = Daemon::spawn(&dir);
    daemon.wait_for_scan(3);

    let resp = daemon.request(
        "search",
        Some(json!({"query": "zzz_marker", "combo_boost_multiplier": 200, "min_combo_count": 1})),
    );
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

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn grep_finds_content_with_ranges() {
    let dir = test_tree("grep");
    let daemon = Daemon::spawn(&dir);
    daemon.wait_for_scan(3);

    let resp = daemon.request(
        "grep",
        Some(json!({"query": "zzz_marker_function", "mode": "plain", "page_limit": 5})),
    );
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

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn grep_fuzzy_mode_matches_typo() {
    let dir = test_tree("fuzzy");
    let daemon = Daemon::spawn(&dir);
    daemon.wait_for_scan(3);

    // "zzz_marker_fuction" (typo, missing n) must not match in plain mode,
    // but fuzzy mode should.
    let plain = daemon.request(
        "grep",
        Some(json!({"query": "zzz_marker_fuction", "mode": "plain", "page_limit": 5})),
    );
    assert_eq!(
        plain["result"]["items"].as_array().map(|a| a.len()),
        Some(0)
    );

    let fuzzy = daemon.request(
        "grep",
        Some(json!({"query": "zzz_marker_fuction", "mode": "fuzzy", "page_limit": 5})),
    );
    let items = fuzzy["result"]["items"].as_array().expect("items array");
    assert!(
        !items.is_empty(),
        "fuzzy mode should match through the typo: {fuzzy}"
    );

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn unknown_method_returns_error() {
    let dir = test_tree("unknown");
    let daemon = Daemon::spawn(&dir);

    let resp = daemon.request("bogus", Some(json!({})));
    let error = resp["error"].as_str().expect("error should be a string");
    assert!(
        error.contains("bogus"),
        "error should name the method: {error}"
    );
    assert!(resp.get("result").is_none());

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn invalid_params_return_error() {
    let dir = test_tree("badparams");
    let daemon = Daemon::spawn(&dir);

    // Wrong type for a known field.
    let resp = daemon.request("search", Some(json!({"query": 123})));
    assert!(resp["error"].is_string());

    // Params must be an object.
    let resp = daemon.request_raw(r#"{"method": "search", "params": 5}"#);
    assert!(resp["error"].is_string());

    // Unknown grep mode: the wire enum rejects it rather than silently falling back.
    let resp = daemon.request("grep", Some(json!({"query": "x", "mode": "bogus"})));
    let error = resp["error"].as_str().expect("error should be a string");
    assert!(
        error.contains("plain"),
        "error should list the valid modes: {error}"
    );

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn empty_params_fall_back_to_defaults() {
    let dir = test_tree("defaults");
    let daemon = Daemon::spawn(&dir);
    daemon.wait_for_scan(3);

    // Empty params object: empty query matches everything (ranked by frecency).
    let resp = daemon.request("search", None);
    let items = resp["result"]["items"]
        .as_array()
        .expect("items should be an array");
    assert!(
        items.iter().any(|i| i["relative_path"] == "alpha.rs"),
        "empty query should match every file: {items:?}"
    );

    // Grep with empty params: empty pattern matches nothing, but it is not an error.
    let resp = daemon.request("grep", None);
    assert!(resp.get("error").is_none());
    assert!(resp["result"]["items"]
        .as_array()
        .is_some_and(|i| i.is_empty()));

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn malformed_json_returns_error() {
    let dir = test_tree("badjson");
    let daemon = Daemon::spawn(&dir);

    let resp = daemon.request_raw("this is not json");
    assert!(resp["error"].as_str().unwrap().contains("Invalid request"));
    assert!(resp.get("result").is_none());

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn stray_fields_in_request_are_ignored() {
    let dir = test_tree("verbatim");
    let daemon = Daemon::spawn(&dir);

    // A stale client that still sends a correlation id must be served fine.
    let resp = daemon.request_raw(r#"{"id": "req-abc-123", "method": "health", "params": {}}"#);
    assert_eq!(resp["result"]["base_path"], dir.to_str().unwrap());
    assert!(resp.get("id").is_none());

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn multiple_requests_on_one_connection() {
    let dir = test_tree("pipelined");
    let daemon = Daemon::spawn(&dir);

    let stream = daemon.connect();
    let first = daemon.rpc_on(&stream, r#"{"method": "health", "params": {}}"#);
    let second = daemon.rpc_on(&stream, r#"{"method": "health", "params": {}}"#);
    assert!(first["result"]["version"].is_string());
    assert!(second["result"]["version"].is_string());

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn shutdown_exits_cleanly_and_removes_socket() {
    let dir = test_tree("shutdown");
    let mut daemon = Daemon::spawn(&dir);
    let socket = daemon.socket.clone();

    daemon.shutdown();
    assert!(daemon.child.is_none(), "daemon should have exited");
    assert!(
        !socket.exists(),
        "daemon should remove its socket on clean shutdown"
    );

    cleanup(&dir);
}

#[test]
fn stale_socket_file_is_replaced() {
    let dir = test_tree("stales");
    let daemon = Daemon::spawn_with_stale_socket(&dir);

    let resp = daemon.request("health", Some(json!({})));
    assert!(resp["result"]["version"].is_string());

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn active_socket_is_not_replaced_by_second_daemon() {
    let dir = test_tree("active-socket");
    let daemon = Daemon::spawn(&dir);

    let output = Command::new(env!("CARGO_BIN_EXE_fff-bg"))
        .arg("--socket")
        .arg(&daemon.socket)
        .arg(&dir)
        .env("FFF_BG_FRECENCY_DB", db_sibling(&dir).join("frecency.lmdb"))
        .env("FFF_BG_QUERY_DB", db_sibling(&dir).join("queries.lmdb"))
        .output()
        .expect("failed to run second fff-bg");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Another fff-bg is using")
            || stderr.contains("already accepting connections"),
        "stderr should explain the active socket: {stderr}"
    );
    let resp = daemon.request("health", Some(json!({})));
    assert!(resp["result"]["version"].is_string());

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn idle_connection_does_not_block_other_requests() {
    let dir = test_tree("idle-connection");
    let daemon = Daemon::spawn(&dir);
    let idle = daemon.connect();
    let mut writer = &idle;
    write!(writer, "{{\"method\":").unwrap();
    writer.flush().unwrap();

    let resp = daemon.request("health", Some(json!({})));
    assert!(resp["result"]["version"].is_string());

    drop(idle);
    drop(daemon);
    cleanup(&dir);
}

#[test]
fn oversized_request_line_is_closed() {
    let dir = test_tree("oversized-request");
    let daemon = Daemon::spawn(&dir);
    let mut stream = daemon.connect();
    let oversized = vec![b'x'; 1024 * 1024 + 1];
    stream.write_all(&oversized).unwrap();

    let mut response = [0];
    assert_eq!(stream.read(&mut response).unwrap(), 0);

    drop(daemon);
    cleanup(&dir);
}

#[test]
fn non_socket_file_at_socket_path_is_rejected() {
    let dir = test_tree("notasocket");
    let state_dir = socket_dir("notasocket");
    let _ = std::fs::remove_dir_all(&state_dir);
    std::fs::create_dir_all(&state_dir).unwrap();
    let socket = state_dir.join("fff.sock");
    std::fs::write(&socket, b"i am a regular file").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_fff-bg"))
        .arg("--socket")
        .arg(&socket)
        .arg(&dir)
        .env("FFF_BG_FRECENCY_DB", db_sibling(&dir).join("frecency.lmdb"))
        .env("FFF_BG_QUERY_DB", db_sibling(&dir).join("queries.lmdb"))
        .output()
        .expect("failed to run fff-bg");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not a socket"),
        "stderr should explain the failure: {stderr}"
    );
    // The regular file must not be clobbered.
    assert_eq!(std::fs::read(&socket).unwrap(), b"i am a regular file");

    let _ = std::fs::remove_dir_all(&state_dir);
    cleanup(&dir);
}

#[test]
fn missing_socket_arg_exits_with_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_fff-bg"))
        .output()
        .expect("failed to run fff-bg");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--socket"),
        "stderr should mention --socket: {stderr}"
    );
}
