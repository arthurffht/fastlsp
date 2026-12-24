use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;

fn fastlsp_bin() -> &'static str {
    env!("CARGO_BIN_EXE_fastlsp")
}

struct ChildKillGuard(Child);

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn send_json_line(stdin: &mut impl Write, payload: &Value) {
    let line = serde_json::to_string(payload).expect("serialize JSON-RPC payload");
    stdin
        .write_all(line.as_bytes())
        .expect("write JSON-RPC line");
    stdin.write_all(b"\n").expect("write newline");
    stdin.flush().expect("flush stdin");
}

fn read_json_line(reader: &mut BufReader<impl Read>) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).expect("read JSON-RPC response");
    assert!(n > 0, "unexpected EOF waiting for JSON-RPC response");
    serde_json::from_str(line.trim()).expect("valid JSON-RPC response JSON")
}

fn http_get(port: u16, path: &str) -> (String, String) {
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).expect("connect to local fastlsp ui server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set socket read timeout");
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .expect("write HTTP request");
    stream.flush().expect("flush HTTP request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read HTTP response");
    let text = String::from_utf8(raw).expect("valid UTF-8 HTTP response");
    let (head, body) = text
        .split_once("\r\n\r\n")
        .expect("HTTP response should contain header/body separator");
    (head.to_string(), body.to_string())
}

#[test]
fn e2e_version_doctor_and_stats_json() {
    let tmp = TempDir::new().expect("create temp dir");
    let stats_path = tmp.path().join("stats.json");

    // 1. `fastlsp --version`
    let ver = Command::new(fastlsp_bin())
        .arg("--version")
        .output()
        .expect("run fastlsp --version");
    assert!(
        ver.status.success(),
        "fastlsp --version failed: {}",
        String::from_utf8_lossy(&ver.stderr)
    );
    let ver_stdout = String::from_utf8_lossy(&ver.stdout);
    assert!(
        ver_stdout.contains("fastlsp") && ver_stdout.contains(env!("CARGO_PKG_VERSION")),
        "unexpected --version output: {ver_stdout}"
    );

    // 2. `fastlsp doctor` and `fastlsp doctor --json`
    let doc = Command::new(fastlsp_bin())
        .env("FASTLSP_NO_UPDATE_CHECK", "1")
        .arg("doctor")
        .output()
        .expect("run fastlsp doctor");
    assert!(
        doc.status.success(),
        "fastlsp doctor failed: {}",
        String::from_utf8_lossy(&doc.stderr)
    );
    let doc_stdout = String::from_utf8_lossy(&doc.stdout);
    assert!(
        doc_stdout.contains("fastlsp doctor v") && doc_stdout.contains("Language Servers:"),
        "unexpected doctor output: {doc_stdout}"
    );

    let doc_json_out = Command::new(fastlsp_bin())
        .args(["doctor", "--json"])
        .output()
        .expect("run fastlsp doctor --json");
    assert!(doc_json_out.status.success());
    let doc_json: Value =
        serde_json::from_slice(&doc_json_out.stdout).expect("valid doctor --json output");
    assert_eq!(doc_json["binary_version"], env!("CARGO_PKG_VERSION"));
    assert!(doc_json["servers"].is_array());

    // 3. `fastlsp stats --json`
    let stats = Command::new(fastlsp_bin())
        .env("FASTLSP_STATS_PATH", &stats_path)
        .args(["stats", "--json"])
        .output()
        .expect("run fastlsp stats --json");
    assert!(
        stats.status.success(),
        "fastlsp stats --json failed: {}",
        String::from_utf8_lossy(&stats.stderr)
    );
    let stats_json: Value =
        serde_json::from_slice(&stats.stdout).expect("valid stats --json output");
    assert_eq!(stats_json["version"], 2);
    assert_eq!(stats_json["total_calls"], 0);
    assert!(stats_json["by_client"].is_object());
    assert!(stats_json["by_workspace"].is_object());
    assert!(stats_json["workspace_baselines"].is_object());
}

#[test]
fn e2e_mcp_stdio_round_trip_with_custom_client() {
    let tmp = TempDir::new().expect("create temp dir");
    let stats_path = tmp.path().join("stats.json");

    let mut child = Command::new(fastlsp_bin())
        .env("FASTLSP_STATS_PATH", &stats_path)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fastlsp mcp");

    let mut stdin = child.stdin.take().expect("capture stdin");
    let stdout = child.stdout.take().expect("capture stdout");
    let mut stderr = child.stderr.take().expect("capture stderr");
    let mut reader = BufReader::new(stdout);

    // 1. JSON-RPC `initialize` with an arbitrary third-party MCP client name.
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {
                    "name": "custom-mcp-agent",
                    "version": "1.0"
                }
            }
        }),
    );
    let init_resp = read_json_line(&mut reader);
    assert_eq!(init_resp["jsonrpc"], "2.0");
    assert_eq!(init_resp["id"], 1);
    assert!(init_resp.get("error").is_none());
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "fastlsp");
    assert_eq!(
        init_resp["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );

    // 2. Notification produces no response.
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );

    // 3. `tools/list` returns all four fastlsp tools.
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }),
    );
    let tools_resp = read_json_line(&mut reader);
    assert_eq!(tools_resp["jsonrpc"], "2.0");
    assert_eq!(tools_resp["id"], 2);
    assert!(tools_resp.get("error").is_none());
    let tool_names: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(tool_names, vec!["check", "impact", "context", "outline"]);

    // 4. Clean EOF shutdown with zero stderr output.
    drop(stdin);
    let status = child.wait().expect("wait for fastlsp mcp");
    assert!(status.success(), "fastlsp mcp exited with {status}");

    let mut stderr_bytes = Vec::new();
    stderr
        .read_to_end(&mut stderr_bytes)
        .expect("read fastlsp mcp stderr");
    assert!(
        stderr_bytes.is_empty(),
        "fastlsp mcp wrote unexpected stderr: {}",
        String::from_utf8_lossy(&stderr_bytes)
    );
}

#[test]
fn e2e_ui_ephemeral_port_api_stats_health_and_clean_exit() {
    let tmp = TempDir::new().expect("create temp dir");
    let stats_path = tmp.path().join("stats.json");

    let mut child = Command::new(fastlsp_bin())
        .env("FASTLSP_STATS_PATH", &stats_path)
        .env("FASTLSP_NO_UPDATE_CHECK", "1")
        .args(["ui", "--port", "0", "--no-open"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fastlsp ui");

    let stdout = child.stdout.take().expect("capture ui stdout");
    let mut guard = ChildKillGuard(child);
    let mut reader = BufReader::new(stdout);

    let mut banner = String::new();
    let n = reader
        .read_line(&mut banner)
        .expect("read ui startup banner");
    assert!(n > 0, "fastlsp ui exited before printing listening URL");
    let url = banner
        .trim()
        .strip_prefix("fastlsp ui listening on ")
        .unwrap_or_else(|| panic!("unexpected ui banner: {banner:?}"));
    let port: u16 = url
        .strip_prefix("http://127.0.0.1:")
        .unwrap_or_else(|| panic!("ui must bind strictly to 127.0.0.1, got: {url}"))
        .parse()
        .expect("valid ephemeral TCP port");
    assert!(port > 0);

    // 1. `/api/stats` returns HTTP 200 with valid JSON ledger snapshot.
    let (stats_head, stats_body) = http_get(port, "/api/stats");
    assert!(
        stats_head.starts_with("HTTP/1.1 200 OK\r\n"),
        "expected HTTP 200 for /api/stats, got: {stats_head}"
    );
    assert!(stats_head.contains("application/json"));
    let stats_json: Value = serde_json::from_str(&stats_body).expect("valid /api/stats JSON");
    assert_eq!(stats_json["version"], 2);
    assert_eq!(stats_json["total_calls"], 0);

    // 2. `/api/status` returns HTTP 200 with matching binary version.
    let (status_head, status_body) = http_get(port, "/api/status");
    assert!(
        status_head.starts_with("HTTP/1.1 200 OK\r\n"),
        "expected HTTP 200 for /api/status, got: {status_head}"
    );
    let status_json: Value = serde_json::from_str(&status_body).expect("valid /api/status JSON");
    assert_eq!(status_json["binary_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(status_json["update_available"], false);
    assert!(status_json["latest_version"].is_null());

    // 3. Terminate cleanly.
    guard.0.kill().expect("terminate fastlsp ui child");
    let _ = guard.0.wait().expect("reap fastlsp ui child");
}

#[test]
fn e2e_stop_matches_daemon_stop() {
    // Give the child its own IPC endpoint (keyed by user name on Windows and by
    // runtime directory on Unix) so a developer's running daemon is untouched.
    let tmp = TempDir::new().expect("create temp dir");
    let user = format!("fastlsp-e2e-{}", std::process::id());
    let run = |args: &[&str]| {
        let out = Command::new(fastlsp_bin())
            .env("USERNAME", &user)
            .env("USER", &user)
            .env("XDG_RUNTIME_DIR", tmp.path())
            .env("HOME", tmp.path())
            .args(args)
            .output()
            .expect("run fastlsp");
        assert!(out.status.success(), "{args:?} failed: {out:?}");
        String::from_utf8(out.stdout).expect("UTF-8 output")
    };

    assert_eq!(run(&["stop"]).trim(), "fastlsp daemon is not running.");
    assert_eq!(run(&["stop"]), run(&["daemon", "--stop"]));
    assert_eq!(
        run(&["stop", "--json"]),
        run(&["daemon", "--stop", "--json"])
    );
}
