use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

/// Serializes integration tests that interact with the user-scoped background
/// daemon and guarantees the daemon is stopped cleanly on Drop so no orphan
/// process remains in CI runners.
static DAEMON_TEST_LOCK: Mutex<()> = Mutex::new(());

struct DaemonTestGuard {
    _lock: MutexGuard<'static, ()>,
}

impl DaemonTestGuard {
    fn acquire() -> Self {
        let lock = DAEMON_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self { _lock: lock }
    }
}

impl Drop for DaemonTestGuard {
    fn drop(&mut self) {
        let _ = Command::new(fastlsp_bin())
            .args(["daemon", "--stop"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        // Wait briefly for the daemon process to finish cleanup so neither subsequent
        // tests nor CI runner teardown encounter a still-exiting daemon process.
        for _ in 0..20 {
            let Ok(out) = Command::new(fastlsp_bin())
                .args(["daemon", "--status", "--json"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            else {
                break;
            };
            let still_running = serde_json::from_slice::<Value>(&out.stdout)
                .ok()
                .and_then(|v| v.get("running").and_then(Value::as_bool))
                .unwrap_or(false);
            if !still_running {
                // Allow a brief grace period for child LSP teardown and OS process exit.
                std::thread::sleep(Duration::from_millis(150));
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn fastlsp_bin() -> &'static str {
    env!("CARGO_BIN_EXE_fastlsp")
}

fn send_json_line(stdin: &mut impl Write, payload: &Value) {
    let line = serde_json::to_string(payload).expect("serialize request");
    stdin.write_all(line.as_bytes()).expect("write request");
    stdin.write_all(b"\n").expect("write newline");
    stdin.flush().expect("flush stdin");
}

fn read_json_line(reader: &mut BufReader<impl Read>) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).expect("read stdout line");
    assert!(n > 0, "unexpected EOF reading MCP response");
    serde_json::from_str(line.trim()).expect("valid JSON-RPC response")
}

#[test]
fn mcp_initialize_latency_discovery_and_schema_budget() {
    let mut child = Command::new(fastlsp_bin())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fastlsp mcp");

    let mut stdin = child.stdin.take().expect("capture stdin");
    let stdout = child.stdout.take().expect("capture stdout");
    let mut reader = BufReader::new(stdout);

    // 1. Measure MCP `initialize` round-trip latency (must be <100 ms in CI).
    let init_start = Instant::now();
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "integration-test", "version": "0.1.0" }
            }
        }),
    );
    let init_resp = read_json_line(&mut reader);
    let init_ms = init_start.elapsed().as_secs_f64() * 1000.0;
    println!("MCP initialize latency: {init_ms:.2} ms");
    assert!(
        init_ms < 100.0,
        "MCP initialize exceeded 100ms CI budget: {init_ms:.2} ms"
    );
    assert_eq!(init_resp["id"], 1);
    assert!(init_resp.get("error").is_none());
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "fastlsp");

    // 2. Notification must produce zero response.
    send_json_line(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    );

    // 3. Discovery lists must return valid empty arrays (zero -32601 errors).
    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/list" }),
    );
    let res_list = read_json_line(&mut reader);
    assert_eq!(res_list["id"], 2);
    assert!(res_list.get("error").is_none());
    assert_eq!(res_list["result"]["resources"], json!([]));

    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/templates/list" }),
    );
    let tmpl_list = read_json_line(&mut reader);
    assert_eq!(tmpl_list["id"], 3);
    assert!(tmpl_list.get("error").is_none());
    assert_eq!(tmpl_list["result"]["resourceTemplates"], json!([]));

    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 4, "method": "prompts/list" }),
    );
    let prompts_list = read_json_line(&mut reader);
    assert_eq!(prompts_list["id"], 4);
    assert!(prompts_list.get("error").is_none());
    assert_eq!(prompts_list["result"]["prompts"], json!([]));

    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "ping" }),
    );
    let ping_resp = read_json_line(&mut reader);
    assert_eq!(ping_resp["id"], 5);
    assert!(ping_resp.get("error").is_none());
    assert_eq!(ping_resp["result"], json!({}));

    // 4. `tools/list` must expose exactly 4 lean tools within strict char/token budget.
    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/list" }),
    );
    let tools_resp = read_json_line(&mut reader);
    assert_eq!(tools_resp["id"], 6);
    assert!(tools_resp.get("error").is_none());

    let tools = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(tools.len(), 4);
    let names: Vec<&str> = tools
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(names, vec!["check", "impact", "context", "outline"]);

    let schema_serialized = serde_json::to_string(&tools_resp["result"]).expect("serialize tools");
    let char_count = schema_serialized.chars().count();
    let token_est = char_count.div_ceil(4);
    println!("MCP tools/list schema footprint: {char_count} chars (~{token_est} tokens)");
    assert!(
        char_count < 1_800,
        "tools/list schema exceeded 1,800 chars: {char_count}"
    );
    assert!(
        token_est < 450,
        "tools/list schema exceeded 450 tokens: {token_est}"
    );

    drop(stdin);
    let status = child.wait().expect("wait for fastlsp mcp");
    assert!(status.success(), "fastlsp mcp exited with {status}");
}

#[test]
fn mcp_stderr_unconsumed_pipe_never_deadlocks() {
    let mut child = Command::new(fastlsp_bin())
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Intentionally pipe stderr and NEVER read from it while the child runs.
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fastlsp mcp");

    // Keep handle alive without reading so the OS pipe buffer stays unconsumed.
    let mut _unconsumed_stderr = child.stderr.take().expect("capture stderr");
    let mut stdin = child.stdin.take().expect("capture stdin");
    let stdout = child.stdout.take().expect("capture stdout");
    let mut reader = BufReader::new(stdout);

    let start = Instant::now();
    send_json_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_json_line(&mut reader);

    // Send a burst of requests across all discovery methods to confirm zero stderr traffic.
    let methods = [
        "tools/list",
        "resources/list",
        "resources/templates/list",
        "prompts/list",
        "ping",
    ];
    let mut id = 2u64;
    for _ in 0..10 {
        for method in methods {
            send_json_line(
                &mut stdin,
                &json!({ "jsonrpc": "2.0", "id": id, "method": method }),
            );
            let resp = read_json_line(&mut reader);
            assert_eq!(resp["id"], id);
            assert!(resp.get("error").is_none());
            id += 1;
        }
    }

    drop(stdin);
    let status = child.wait().expect("wait for fastlsp mcp");
    assert!(status.success(), "fastlsp mcp did not exit cleanly");
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "stderr-unconsumed test took unexpectedly long"
    );

    // Verify 0 bytes were ever written to stderr.
    let mut stderr_bytes = Vec::new();
    _unconsumed_stderr
        .read_to_end(&mut stderr_bytes)
        .expect("read stderr after exit");
    assert!(
        stderr_bytes.is_empty(),
        "fastlsp mcp wrote {} unexpected bytes to stderr: {}",
        stderr_bytes.len(),
        String::from_utf8_lossy(&stderr_bytes)
    );
}

#[test]
fn hook_clean_file_emits_zero_bytes_and_exits_zero() {
    let _daemon_guard = DaemonTestGuard::acquire();
    let tmp = TempDir::new().expect("create temp dir");
    let clean_rs = tmp.path().join("clean.rs");
    fs::write(&clean_rs, "pub fn answer() -> u32 {\n    42\n}\n").expect("write clean file");

    let output = Command::new(fastlsp_bin())
        .args(["hook", "--file"])
        .arg(&clean_rs)
        .output()
        .expect("run fastlsp hook");

    assert!(
        output.status.success(),
        "fastlsp hook failed with {:?}",
        output.status
    );
    assert!(
        output.stdout.is_empty(),
        "expected 0 stdout bytes, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "expected 0 stderr bytes, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn install_lossless_toml_json_backup_rules_and_uninstall_round_trip() {
    let tmp = TempDir::new().expect("create temp home");
    let home = tmp.path();

    // Seed pre-existing client configs with comments and unrelated keys.
    let codex_dir = home.join(".codex");
    fs::create_dir_all(&codex_dir).expect("mkdir .codex");
    let codex_cfg = codex_dir.join("config.toml");
    let original_toml = "\
# Top-level user comment must survive untouched
model = \"default\" # inline user comment

[profiles.dev]
# Profile comment
approval = \"auto\"
";
    fs::write(&codex_cfg, original_toml).expect("write codex config");

    let claude_cfg = home.join(".claude.json");
    let original_claude = r#"{
  "theme": "dark",
  "mcpServers": {
    "existing": {
      "command": "existing-server",
      "args": ["--stdio"]
    }
  }
}
"#;
    fs::write(&claude_cfg, original_claude).expect("write claude config");

    let ag_dir = home.join(".gemini").join("config");
    fs::create_dir_all(&ag_dir).expect("mkdir .gemini/config");
    let ag_cfg = ag_dir.join("mcp_config.json");
    let original_ag = r#"{
  "customSetting": true,
  "mcpServers": {
    "keepMe": {
      "command": "keep-mcp",
      "args": []
    }
  }
}
"#;
    fs::write(&ag_cfg, original_ag).expect("write antigravity config");

    // Pre-existing user rules file to verify non-destructive injection & removal.
    let codex_rules = codex_dir.join("AGENTS.md");
    let original_rules = "# Personal Instructions\n\nKeep commits concise.\n";
    fs::write(&codex_rules, original_rules).expect("write user rules");

    // 1. `--dry-run` must not modify any files or create backups.
    let dry = Command::new(fastlsp_bin())
        .args([
            "install",
            "--client",
            "all",
            "--dry-run",
            "--with-rules",
            "--home",
        ])
        .arg(home)
        .output()
        .expect("run fastlsp install --dry-run");
    assert!(dry.status.success(), "dry-run failed: {:?}", dry);
    assert_eq!(fs::read_to_string(&codex_cfg).unwrap(), original_toml);
    assert!(!home.join(".codex/config.toml.fastlsp.bak").exists());
    assert!(!home.join(".claude.json.fastlsp.bak").exists());

    // 2. Real install with `--with-rules`.
    let inst = Command::new(fastlsp_bin())
        .args(["install", "--client", "all", "--with-rules", "--home"])
        .arg(home)
        .output()
        .expect("run fastlsp install");
    assert!(
        inst.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&inst.stderr)
    );

    // Verify backups exist with exact original content.
    assert_eq!(
        fs::read_to_string(home.join(".codex/config.toml.fastlsp.bak")).unwrap(),
        original_toml
    );
    assert_eq!(
        fs::read_to_string(home.join(".claude.json.fastlsp.bak")).unwrap(),
        original_claude
    );
    assert_eq!(
        fs::read_to_string(home.join(".gemini/config/mcp_config.json.fastlsp.bak")).unwrap(),
        original_ag
    );

    // Verify lossless TOML edit preserved all user comments.
    let updated_toml = fs::read_to_string(&codex_cfg).unwrap();
    assert!(updated_toml.contains("# Top-level user comment must survive untouched"));
    assert!(updated_toml.contains("# inline user comment"));
    assert!(updated_toml.contains("# Profile comment"));
    assert!(updated_toml.contains("[mcp_servers.fastlsp]"));
    assert!(updated_toml.contains("command = \"fastlsp\""));

    // Verify surgical JSON merges preserved existing keys & other servers.
    let claude_val: Value =
        serde_json::from_str(&fs::read_to_string(&claude_cfg).unwrap()).unwrap();
    assert_eq!(claude_val["theme"], "dark");
    assert_eq!(
        claude_val["mcpServers"]["existing"]["command"],
        "existing-server"
    );
    assert_eq!(claude_val["mcpServers"]["fastlsp"]["command"], "fastlsp");
    assert_eq!(claude_val["mcpServers"]["fastlsp"]["args"], json!(["mcp"]));

    let ag_val: Value = serde_json::from_str(&fs::read_to_string(&ag_cfg).unwrap()).unwrap();
    assert_eq!(ag_val["customSetting"], true);
    assert_eq!(ag_val["mcpServers"]["keepMe"]["command"], "keep-mcp");
    assert_eq!(ag_val["mcpServers"]["fastlsp"]["command"], "fastlsp");

    // Verify reversible rules block injected into all 3 client rules files.
    let updated_rules = fs::read_to_string(&codex_rules).unwrap();
    assert!(updated_rules.contains("Keep commits concise."));
    assert!(updated_rules.contains("<!-- fastlsp:start -->"));
    assert!(updated_rules.contains("<!-- fastlsp:end -->"));
    assert!(home.join(".claude/CLAUDE.md").is_file());
    assert!(home.join(".gemini/GEMINI.md").is_file());

    // 3. Uninstall cleanly removes fastlsp entries and managed rules while keeping user data.
    let uninst = Command::new(fastlsp_bin())
        .args([
            "install",
            "--client",
            "all",
            "--uninstall",
            "--with-rules",
            "--home",
        ])
        .arg(home)
        .output()
        .expect("run fastlsp install --uninstall");
    assert!(
        uninst.status.success(),
        "uninstall failed: {}",
        String::from_utf8_lossy(&uninst.stderr)
    );

    let after_toml = fs::read_to_string(&codex_cfg).unwrap();
    assert!(after_toml.contains("# Top-level user comment must survive untouched"));
    assert!(after_toml.contains("# inline user comment"));
    assert!(after_toml.contains("# Profile comment"));
    assert!(!after_toml.contains("fastlsp"));

    let after_claude: Value =
        serde_json::from_str(&fs::read_to_string(&claude_cfg).unwrap()).unwrap();
    assert_eq!(after_claude["theme"], "dark");
    assert_eq!(
        after_claude["mcpServers"]["existing"]["command"],
        "existing-server"
    );
    assert!(after_claude["mcpServers"].get("fastlsp").is_none());

    let after_ag: Value = serde_json::from_str(&fs::read_to_string(&ag_cfg).unwrap()).unwrap();
    assert_eq!(after_ag["customSetting"], true);
    assert_eq!(after_ag["mcpServers"]["keepMe"]["command"], "keep-mcp");
    assert!(after_ag["mcpServers"].get("fastlsp").is_none());

    let after_rules = fs::read_to_string(&codex_rules).unwrap();
    assert_eq!(after_rules, original_rules);

    // 4. `--print-config json` and `--print-config toml` render valid snippets.
    let json_snip = Command::new(fastlsp_bin())
        .args(["install", "--print-config", "json"])
        .output()
        .expect("print-config json");
    assert!(json_snip.status.success());
    let parsed_snip: Value = serde_json::from_slice(&json_snip.stdout).expect("valid JSON snippet");
    assert_eq!(parsed_snip["mcpServers"]["fastlsp"]["command"], "fastlsp");

    let toml_snip = Command::new(fastlsp_bin())
        .args(["install", "--print-config", "toml"])
        .output()
        .expect("print-config toml");
    assert!(toml_snip.status.success());
    let toml_str = String::from_utf8(toml_snip.stdout).unwrap();
    assert!(toml_str.contains("[mcp_servers.fastlsp]"));
}

#[test]
fn live_rust_analyzer_end_to_end_when_available() {
    let _daemon_guard = DaemonTestGuard::acquire();
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let servers = fastlsp::daemon::registry::detect_installed_servers(Some(manifest_dir));
    let ra_path = servers
        .iter()
        .find(|s| s.preset_id == "rust-analyzer" && s.installed)
        .and_then(|s| s.resolved_path.as_ref());

    let Some(ra_exe) = ra_path else {
        eprintln!("skipping live rust-analyzer e2e test: rust-analyzer not installed");
        return;
    };
    if !fastlsp::daemon::registry::is_runnable_rust_analyzer(ra_exe) {
        eprintln!(
            "skipping live rust-analyzer e2e test: '{}' failed --version check",
            ra_exe.display()
        );
        return;
    }

    // 1. `fastlsp doctor --json`
    let doctor = Command::new(fastlsp_bin())
        .args(["doctor", "--json"])
        .current_dir(manifest_dir)
        .output()
        .expect("run fastlsp doctor");
    assert!(
        doctor.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let doctor_json: Value = serde_json::from_slice(&doctor.stdout).expect("valid doctor JSON");
    let ra_installed = doctor_json["servers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["preset_id"] == "rust-analyzer" && s["installed"] == true);
    assert!(ra_installed, "expected rust-analyzer to be detected");

    // 2. `fastlsp outline src/lib.rs`
    let outline = Command::new(fastlsp_bin())
        .args(["outline", "src/lib.rs"])
        .current_dir(manifest_dir)
        .output()
        .expect("run fastlsp outline");
    assert!(
        outline.status.success(),
        "outline failed: {}",
        String::from_utf8_lossy(&outline.stderr)
    );
    let outline_text = String::from_utf8_lossy(&outline.stdout);
    assert!(
        outline_text.contains("PROTOCOL_VERSION") || outline_text.contains("BINARY_VERSION"),
        "expected outline of src/lib.rs to include crate constants, got:\n{outline_text}"
    );

    // 3. `fastlsp check src/lib.rs`
    let check = Command::new(fastlsp_bin())
        .args(["check", "src/lib.rs"])
        .current_dir(manifest_dir)
        .output()
        .expect("run fastlsp check");
    assert!(
        check.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    // 4. `fastlsp hook --file src/lib.rs` on a clean tracked file must emit 0 bytes.
    let hook = Command::new(fastlsp_bin())
        .args(["hook", "--file", "src/lib.rs"])
        .current_dir(manifest_dir)
        .output()
        .expect("run fastlsp hook");
    assert!(hook.status.success());
    assert!(
        hook.stdout.is_empty(),
        "expected 0 stdout bytes from clean hook, got: {}",
        String::from_utf8_lossy(&hook.stdout)
    );
    assert!(hook.stderr.is_empty());
}
