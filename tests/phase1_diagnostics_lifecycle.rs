//! End-to-end diagnostics and session lifecycle tests against a scripted language server.
//!
//! The daemon starts language servers as child processes, so this binary plays both roles:
//! each test workspace exposes it as `node_modules/.bin/vtsls`, and when started with
//! `--stdio` it speaks LSP instead of running tests. That needs no external runtime and
//! behaves the same on every platform, but requires a custom `main` (`harness = false`).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastlsp::daemon::logger::FileLogger;
use fastlsp::daemon::server::{DaemonConfig, DaemonState};
use fastlsp::ipc::{IpcRequest, IpcResponse};
use fastlsp::lsp::diagnostics::DiagnosticsSummary;
use fastlsp::lsp::settle::DiagnosticsWait;
use fastlsp::tools::check::{format_check_text, INDEXING_MESSAGE};
use serde_json::{json, Value};
use tempfile::TempDir;

const TESTS: &[(&str, fn())] = &[
    (
        "indexing_server_is_never_reported_as_clean",
        indexing_server_is_never_reported_as_clean,
    ),
    (
        "empty_pull_keeps_pushed_diagnostics_and_scopes_apply",
        empty_pull_keeps_pushed_diagnostics_and_scopes_apply,
    ),
    (
        "check_awaits_delayed_push_for_the_edited_version",
        check_awaits_delayed_push_for_the_edited_version,
    ),
    (
        "dead_server_is_replaced_without_serving_its_cache",
        dead_server_is_replaced_without_serving_its_cache,
    ),
    (
        "server_dying_mid_request_is_retried_promptly",
        server_dying_mid_request_is_retried_promptly,
    ),
    (
        "rejected_pull_is_not_repeated",
        rejected_pull_is_not_repeated,
    ),
    (
        "deleted_document_is_closed_and_cleared",
        deleted_document_is_closed_and_cleared,
    ),
    (
        "evicted_servers_are_shut_down",
        evicted_servers_are_shut_down,
    ),
    (
        "cli_reports_indexing_and_prunes_dead_server",
        cli_reports_indexing_and_prunes_dead_server,
    ),
    #[cfg(unix)]
    (
        "unix_daemon_is_detached_exclusive_and_stops_on_sigterm",
        unix_daemon_is_detached_exclusive_and_stops_on_sigterm,
    ),
    #[cfg(target_os = "linux")]
    (
        "linux_servers_do_not_outlive_a_killed_daemon",
        linux_servers_do_not_outlive_a_killed_daemon,
    ),
];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--stdio") {
        fake_server::run();
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--list") {
        for (name, _) in TESTS {
            println!("{name}: test");
        }
        return ExitCode::SUCCESS;
    }

    // Honor `cargo test <filter>`. Other harness flags have no meaning here, but the
    // separate values some of them take must not be mistaken for a filter.
    const FLAGS_WITH_VALUE: &[&str] = &[
        "--test-threads",
        "--skip",
        "--format",
        "--color",
        "--logfile",
    ];
    let mut previous = "";
    let mut filter = None;
    for arg in &args {
        if !arg.starts_with('-') && !FLAGS_WITH_VALUE.contains(&previous) {
            filter = Some(arg);
        }
        previous = arg;
    }
    let running: Vec<_> = TESTS
        .iter()
        .filter(|(name, _)| filter.is_none_or(|f| name.contains(f.as_str())))
        .map(|&(name, test)| {
            let thread = std::thread::Builder::new()
                .name(name.to_string())
                .spawn(test)
                .expect("spawn test thread");
            (name, thread)
        })
        .collect();

    println!("\nrunning {} tests", running.len());
    let mut failed = 0;
    for (name, thread) in running {
        let passed = thread.join().is_ok();
        println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
        failed += usize::from(!passed);
    }
    if failed > 0 {
        println!("\ntest result: FAILED. {failed} failed\n");
        return ExitCode::FAILURE;
    }
    println!("\ntest result: ok. 0 failed\n");
    ExitCode::SUCCESS
}

// --- Tests -------------------------------------------------------------------

fn indexing_server_is_never_reported_as_clean() {
    let workspace = Workspace::new("indexing");
    let daemon = Daemon::with_wait(DiagnosticsWait {
        cold_start: Duration::from_millis(600),
        ..DiagnosticsWait::default()
    });

    let file = workspace.write("main.ts", "export const a = 1;\n");
    let started = Instant::now();
    let summary = daemon.check(&file);
    assert!(summary.diagnostics.is_empty());
    assert!(summary.indexing);
    assert_eq!(format_check_text(&summary, None), INDEXING_MESSAGE);
    assert!(started.elapsed() >= Duration::from_millis(600));

    assert!(daemon.check_workspace(&file).indexing);

    // The same empty answer means "clean" once the server has finished indexing.
    workspace.signal("finish-indexing");
    let summary = daemon.check(&file);
    assert!(!summary.indexing);
    assert_eq!(format_check_text(&summary, None), "No diagnostics.");
}

fn empty_pull_keeps_pushed_diagnostics_and_scopes_apply() {
    let workspace = Workspace::new("hybrid");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");

    let summary = daemon.check(&file);
    assert_eq!(messages(&summary), ["borrow of moved value"]);
    assert_eq!(summary.diagnostics[0].code.as_deref(), Some("E0382"));
    assert_eq!(workspace.count("textDocument/diagnostic"), 1);

    // Further empty pulls do not erase it either.
    assert_eq!(messages(&daemon.check(&file)), ["borrow of moved value"]);
    assert_eq!(workspace.count("textDocument/diagnostic"), 2);

    // Workspace scope adds the sibling file but not the one outside the root.
    assert_eq!(
        messages(&daemon.check_workspace(&file)),
        ["borrow of moved value", "sibling error"]
    );
}

fn check_awaits_delayed_push_for_the_edited_version() {
    let workspace = Workspace::new("delayed");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");
    assert_eq!(messages(&daemon.check(&file)), ["version 1"]);

    workspace.write("main.ts", "export const edited = 2;\n");
    let started = Instant::now();
    assert_eq!(messages(&daemon.check(&file)), ["version 2"]);
    let waited = started.elapsed();
    assert!(
        waited >= fake_server::PUSH_DELAY && waited < DiagnosticsWait::default().push,
        "must return as soon as the push arrives, waited {waited:?}"
    );

    // The edit was read from disk, so the server is also told that it was saved.
    assert_eq!(workspace.count("textDocument/didSave"), 1);
    // Without another edit there is nothing to send again.
    assert_eq!(messages(&daemon.check(&file)), ["version 2"]);
    assert_eq!(workspace.count("textDocument/didChange"), 1);
}

fn dead_server_is_replaced_without_serving_its_cache() {
    let workspace = Workspace::new("echo");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");
    assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 1"]);

    let first = daemon.server_pids();
    assert_eq!(first.len(), 1);
    kill_process(first[0]);
    assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 2"]);

    let second = daemon.server_pids();
    assert_eq!(second.len(), 1);
    assert_ne!(first, second);

    // Status does not list a dead server as an active workspace.
    kill_process(second[0]);
    assert!(daemon.server_pids().is_empty());
    assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 3"]);
}

fn server_dying_mid_request_is_retried_promptly() {
    let workspace = Workspace::new("crash-once");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");

    daemon.check(&file);

    let started = Instant::now();
    let response = daemon.request("lsp/outline", json!({ "file": file }));
    assert!(response.error.is_none(), "{response:?}");
    assert_eq!(workspace.count("initialize"), 2);
    // An unanswered request would otherwise block for its 20 second timeout.
    assert!(started.elapsed() < Duration::from_secs(10));
}

fn rejected_pull_is_not_repeated() {
    let workspace = Workspace::new("rejects-pull");
    let daemon = Daemon::new();
    let file = workspace.write("main.ts", "export const a = 1;\n");
    for _ in 0..3 {
        assert_eq!(messages(&daemon.check(&file)), ["main.ts from server 1"]);
    }
    assert_eq!(workspace.count("textDocument/diagnostic"), 1);
}

fn deleted_document_is_closed_and_cleared() {
    let workspace = Workspace::new("echo");
    let daemon = Daemon::new();
    let main = workspace.write("main.ts", "export const a = 1;\n");
    let extra = workspace.write("extra.ts", "export const b = 1;\n");
    daemon.check(&main);
    daemon.check(&extra);
    assert_eq!(
        messages(&daemon.check_workspace(&main)),
        ["extra.ts from server 1", "main.ts from server 1"]
    );

    fs::remove_file(&extra).expect("delete tracked file");
    // Asking for the deleted file itself is an error, never a cached result.
    let response = daemon.request("lsp/check", json!({ "file": extra }));
    assert!(response.error.is_some(), "{response:?}");
    assert_eq!(
        messages(&daemon.check_workspace(&main)),
        ["main.ts from server 1"]
    );
    assert_eq!(workspace.count("textDocument/didClose"), 1);

    // A recreated file is opened from scratch.
    workspace.write("extra.ts", "export const b = 2;\n");
    assert_eq!(messages(&daemon.check(&extra)), ["extra.ts from server 1"]);
    assert_eq!(workspace.count("textDocument/didOpen"), 3);
}

fn evicted_servers_are_shut_down() {
    let first = Workspace::new("echo");
    let second = Workspace::new("echo");
    let head = first.root().join(".git").join("HEAD");
    fs::create_dir_all(head.parent().expect("git dir")).expect("create git dir");
    fs::write(&head, "ref: refs/heads/main\n").expect("write HEAD");
    let first_file = first.write("main.ts", "export const a = 1;\n");
    let second_file = second.write("main.ts", "export const a = 1;\n");

    let daemon = Daemon::with_config(DaemonConfig {
        max_workspaces: 1,
        ..DaemonConfig::default()
    });
    daemon.check(&first_file);

    // Once for the branch switch, then once more for exceeding the capacity.
    fs::write(&head, "ref: refs/heads/feature\n").expect("switch branch");
    daemon.check(&first_file);
    wait_until("server of the old branch to exit", || {
        first.count("exit") == 1
    });
    daemon.check(&second_file);
    wait_until("least recently used server to exit", || {
        first.count("exit") == 2
    });
    assert_eq!(second.count("exit"), 0);
}

fn cli_reports_indexing_and_prunes_dead_server() {
    let workspace = Workspace::new("indexing");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);

    let check = cli.spawn(&["check", "main.ts"]);
    let hook = cli.spawn(&["hook", "--file", "main.ts"]);
    let check = check.wait_with_output().expect("wait for check");
    assert!(check.status.success(), "{check:?}");
    assert_eq!(
        String::from_utf8_lossy(&check.stdout).trim(),
        INDEXING_MESSAGE
    );
    // The hook reports errors only; it must not turn a pending result into output.
    let hook = hook.wait_with_output().expect("wait for hook");
    assert!(hook.status.success(), "{hook:?}");
    assert!(hook.stdout.is_empty() && hook.stderr.is_empty(), "{hook:?}");

    let active = cli.active_workspaces();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["readiness"], "indexing");
    let pid = active[0]["pid"].as_u64().expect("server pid");
    kill_process(u32::try_from(pid).expect("valid pid"));
    assert!(cli.active_workspaces().is_empty());
}

#[cfg(unix)]
fn unix_daemon_is_detached_exclusive_and_stops_on_sigterm() {
    let workspace = Workspace::new("echo");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "main.ts"]);
    assert!(check.status.success(), "{check:?}");
    let pid = cli.daemon_pid().expect("daemon running");
    let socket = cli.home.path().join("fastlsp").join("fastlsp.sock");
    assert!(socket.exists());

    // SAFETY: `getsid` only reads the session of an existing process.
    #[cfg(target_os = "linux")]
    assert_eq!(unsafe { libc::getsid(pid) }, pid, "must lead its session");

    let second = cli.run(&["daemon", "--foreground"]);
    assert!(!second.status.success());
    let stderr = String::from_utf8_lossy(&second.stderr).into_owned();
    assert!(stderr.contains("already serving"), "{stderr}");
    assert_eq!(
        cli.daemon_pid(),
        Some(pid),
        "first daemon must keep serving"
    );

    // SAFETY: signals the daemon started by this test.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    wait_until("socket cleanup and server shutdown", || {
        !socket.exists() && workspace.count("exit") == 1
    });
}

#[cfg(target_os = "linux")]
fn linux_servers_do_not_outlive_a_killed_daemon() {
    // This server ignores the end of its input, so only a signal can stop it.
    let workspace = Workspace::new("ignores-eof");
    workspace.write("main.ts", "export const a = 1;\n");
    let cli = Cli::new(&workspace);
    let check = cli.run(&["check", "main.ts"]);
    assert!(check.status.success(), "{check:?}");
    let server = cli.active_workspaces()[0]["pid"].as_u64().expect("pid");

    // SAFETY: signals the daemon started by this test.
    let daemon = cli.daemon_pid().expect("daemon running");
    assert_eq!(unsafe { libc::kill(daemon, libc::SIGKILL) }, 0);
    wait_until("language server to be terminated", || {
        // The state follows the parenthesized command name. A zombie has terminated and
        // only waits for whatever process adopted it.
        fs::read_to_string(format!("/proc/{server}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit(") ").next().map(|s| s.starts_with('Z')))
            .unwrap_or(true)
    });
}

// --- Fixtures ----------------------------------------------------------------

/// Temporary TypeScript project whose language server is this test binary.
struct Workspace {
    _dir: TempDir,
    root: PathBuf,
}

impl Workspace {
    fn new(behavior: &str) -> Self {
        let dir = TempDir::new().expect("create workspace");
        let root = fs::canonicalize(dir.path()).expect("canonicalize workspace");
        let workspace = Self { _dir: dir, root };
        workspace.write("tsconfig.json", "{}\n");
        // Select the fake explicitly in case the user prefers another server.
        workspace.write("fastlsp.toml", "[servers.typescript]\npreset = \"vtsls\"\n");

        let bin = workspace.root().join("node_modules").join(".bin");
        fs::create_dir_all(&bin).expect("create bin dir");
        fs::create_dir_all(fake_server::state_dir(workspace.root())).expect("create state dir");
        let this = std::env::current_exe().expect("test binary path");
        #[cfg(windows)]
        {
            // The same kind of launcher npm installs.
            let launcher = format!("@\"{}\" %*\r\n", this.display());
            fs::write(bin.join("vtsls.cmd"), launcher).expect("install fake server");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(this, bin.join("vtsls")).expect("install fake server");
        workspace.set_state("behavior", behavior);
        workspace
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn write(&self, name: &str, content: &str) -> PathBuf {
        let path = self.root().join(name);
        fs::write(&path, content).expect("write workspace file");
        path
    }

    fn set_state(&self, name: &str, content: &str) {
        fs::write(fake_server::state_dir(self.root()).join(name), content).expect("write state");
    }

    fn signal(&self, name: &str) {
        self.set_state(name, "");
    }

    /// Counts how often any server instance received `method`.
    fn count(&self, method: &str) -> usize {
        fs::read_to_string(fake_server::state_dir(self.root()).join("received"))
            .unwrap_or_default()
            .lines()
            .filter(|line| *line == method)
            .count()
    }
}

/// In-process daemon, which allows shorter limits than the installed binary.
struct Daemon {
    runtime: tokio::runtime::Runtime,
    state: Arc<DaemonState>,
}

impl Daemon {
    fn new() -> Self {
        Self::with_config(DaemonConfig::default())
    }

    fn with_wait(diagnostics_wait: DiagnosticsWait) -> Self {
        Self::with_config(DaemonConfig {
            diagnostics_wait,
            ..DaemonConfig::default()
        })
    }

    fn with_config(config: DaemonConfig) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");
        let (state, _shutdown) = DaemonState::new(config, FileLogger::noop());
        Self { runtime, state }
    }

    fn request(&self, method: &str, params: Value) -> IpcResponse {
        self.runtime.block_on(self.state.handle_rpc(IpcRequest {
            id: 1,
            method: method.to_string(),
            params,
        }))
    }

    fn expect_ok(&self, method: &str, params: Value) -> Value {
        let response = self.request(method, params);
        assert!(response.error.is_none(), "{method} failed: {response:?}");
        response.result.expect("result")
    }

    fn check(&self, file: &Path) -> DiagnosticsSummary {
        let result = self.expect_ok("lsp/check", json!({ "file": file }));
        serde_json::from_value(result).expect("diagnostics summary")
    }

    fn check_workspace(&self, file: &Path) -> DiagnosticsSummary {
        let params = json!({ "file": file, "workspace_wide": true });
        let result = self.expect_ok("lsp/check", params);
        serde_json::from_value(result).expect("diagnostics summary")
    }

    fn server_pids(&self) -> Vec<u32> {
        let status = self.expect_ok("daemon/status", json!({}));
        status["active_workspaces"]
            .as_array()
            .expect("active workspaces")
            .iter()
            .map(|ws| ws["pid"].as_u64().expect("pid") as u32)
            .collect()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.runtime.block_on(self.state.shutdown_all_sessions());
    }
}

/// Runs the real binary against a background daemon private to this test.
struct Cli {
    home: TempDir,
    root: PathBuf,
}

impl Cli {
    fn new(workspace: &Workspace) -> Self {
        Self {
            home: TempDir::new().expect("create home"),
            root: workspace.root().to_path_buf(),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let home = self.home.path();
        // The IPC endpoint is derived from the user name on Windows and from the runtime
        // directory on Unix.
        let user = format!("fastlsp-{}", home.display());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fastlsp"));
        cmd.args(args)
            .current_dir(&self.root)
            .env("USERNAME", &user)
            .env("USER", &user)
            .env("FASTLSP_STATS_PATH", home.join("stats.json"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for dir in ["HOME", "XDG_RUNTIME_DIR", "LOCALAPPDATA", "APPDATA"] {
            cmd.env(dir, home);
        }
        for dir in ["XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
            cmd.env_remove(dir);
        }
        cmd
    }

    fn spawn(&self, args: &[&str]) -> std::process::Child {
        self.command(args).spawn().expect("spawn fastlsp")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run fastlsp")
    }

    fn status(&self) -> Value {
        let out = self.run(&["daemon", "--status", "--json"]);
        serde_json::from_slice(&out.stdout).expect("status JSON")
    }

    fn active_workspaces(&self) -> Vec<Value> {
        self.status()["status"]["active_workspaces"]
            .as_array()
            .expect("daemon running")
            .clone()
    }

    #[cfg(unix)]
    fn daemon_pid(&self) -> Option<libc::pid_t> {
        let pid = self.status()["status"]["pid"].as_u64()?;
        libc::pid_t::try_from(pid).ok()
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = self.command(&["stop"]).output();
    }
}

fn messages(summary: &DiagnosticsSummary) -> Vec<&str> {
    summary
        .diagnostics
        .iter()
        .map(|d| d.message.as_str())
        .collect()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn kill_process(pid: u32) {
    #[cfg(windows)]
    fastlsp::ipc::windows::terminate_process_tree(pid);
    #[cfg(unix)]
    {
        let pid = libc::pid_t::try_from(pid).expect("valid pid");
        // SAFETY: signals a language server started by this test.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    }
    // Termination is asynchronous; let the operating system finish it.
    std::thread::sleep(Duration::from_millis(300));
}

// --- Fake language server ----------------------------------------------------

mod fake_server {
    use super::*;

    pub const PUSH_DELAY: Duration = Duration::from_millis(350);

    /// Script and log of the server. The daemon does not watch `node_modules`.
    pub fn state_dir(root: &Path) -> PathBuf {
        root.join("node_modules").join(".fake-server")
    }

    pub fn run() {
        let state = state_dir(&std::env::current_dir().expect("server working directory"));
        let behavior = fs::read_to_string(state.join("behavior")).expect("server behavior");
        let mut received = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(state.join("received"))
            .expect("open message log");
        let mut server = FakeServer {
            behavior,
            state,
            instance: 0,
        };

        let mut stdin = BufReader::new(std::io::stdin());
        while let Some(message) = read_message(&mut stdin) {
            // Only requests and notifications carry a method.
            let Some(method) = message["method"].as_str() else {
                continue;
            };
            received
                .write_all(format!("{method}\n").as_bytes())
                .expect("log message");
            if method == "exit" {
                return;
            }
            server.handle(method, &message);
        }
        if server.behavior == "ignores-eof" {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    struct FakeServer {
        behavior: String,
        state: PathBuf,
        /// One-based count of servers started in this workspace so far.
        instance: usize,
    }

    impl FakeServer {
        fn handle(&mut self, method: &str, message: &Value) {
            let id = &message["id"];
            let document = &message["params"]["textDocument"];
            let uri = document["uri"].as_str().unwrap_or_default();
            let version = document["version"].as_i64();

            match method {
                "initialize" => {
                    self.instance = fs::read_to_string(self.state.join("received"))
                        .expect("read message log")
                        .lines()
                        .filter(|line| *line == "initialize")
                        .count();
                    let pull = matches!(
                        self.behavior.as_str(),
                        "indexing" | "hybrid" | "rejects-pull"
                    );
                    respond(
                        id,
                        json!({ "capabilities": {
                            "textDocumentSync": 1,
                            "diagnosticProvider": pull.then(|| json!({
                                "interFileDependencies": true,
                                "workspaceDiagnostics": false
                            }))
                        }}),
                    );
                }
                "initialized" if self.behavior == "indexing" => progress("begin"),
                "textDocument/didOpen" | "textDocument/didChange" => {
                    self.report(uri, version);
                }
                "textDocument/diagnostic" if self.behavior == "rejects-pull" => send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "unhandled method" }
                })),
                "textDocument/diagnostic" => {
                    if self.state.join("finish-indexing").exists() {
                        progress("end");
                    }
                    respond(id, json!({ "kind": "full", "items": [] }));
                }
                "textDocument/documentSymbol" if self.behavior == "crash-once" => {
                    if self.instance == 1 {
                        std::process::exit(1);
                    }
                    respond(id, json!([]));
                }
                _ if !id.is_null() => respond(id, Value::Null),
                _ => {}
            }
        }

        fn report(&self, uri: &str, version: Option<i64>) {
            let (folder, name) = uri.rsplit_once('/').expect("document URI");
            match self.behavior.as_str() {
                "indexing" => {}
                "hybrid" => {
                    publish(uri, None, "borrow of moved value");
                    publish(&format!("{folder}/sibling.ts"), None, "sibling error");
                    publish("file:///outside/lib.d.ts", None, "outside error");
                }
                "delayed" if version > Some(1) => {
                    // A late report on the previous version must not be mistaken for news.
                    publish(uri, Some(1), "version 1");
                    let uri = uri.to_string();
                    std::thread::spawn(move || {
                        std::thread::sleep(PUSH_DELAY);
                        let text = format!("version {}", version.unwrap_or_default());
                        publish(&uri, version, &text);
                    });
                }
                "delayed" => publish(uri, version, "version 1"),
                _ => publish(
                    uri,
                    version,
                    &format!("{name} from server {}", self.instance),
                ),
            }
        }
    }

    fn progress(kind: &str) {
        notify(
            "$/progress",
            json!({ "token": "index", "value": { "kind": kind, "title": "Indexing" } }),
        );
    }

    fn publish(uri: &str, version: Option<i64>, message: &str) {
        let mut params = json!({
            "uri": uri,
            "diagnostics": [{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 6 }
                },
                "severity": 1,
                "code": "E0382",
                "source": "fake",
                "message": message
            }]
        });
        if let Some(version) = version {
            params["version"] = json!(version);
        }
        notify("textDocument/publishDiagnostics", params);
    }

    fn notify(method: &str, params: Value) {
        send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn respond(id: &Value, result: Value) {
        send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn send(message: &Value) {
        let body = message.to_string();
        let mut stdout = std::io::stdout().lock();
        // The daemon may already be gone, in which case the server is about to stop too.
        let _ = write!(stdout, "Content-Length: {}\r\n\r\n{body}", body.len());
        let _ = stdout.flush();
    }

    fn read_message(input: &mut impl BufRead) -> Option<Value> {
        let mut length = 0;
        loop {
            let mut line = String::new();
            if input.read_line(&mut line).ok()? == 0 {
                return None;
            }
            match line.trim_end().split_once(": ") {
                Some(("Content-Length", value)) => length = value.parse().ok()?,
                Some(_) => {}
                None => break,
            }
        }
        let mut body = vec![0; length];
        input.read_exact(&mut body).ok()?;
        serde_json::from_slice(&body).ok()
    }
}
