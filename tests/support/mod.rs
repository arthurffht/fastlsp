//! Shared parts of the end-to-end suites that run against a scripted language server.
//!
//! The daemon starts language servers as child processes, so a test binary plays both roles:
//! each test workspace exposes it as `node_modules/.bin/vtsls`, and when started with
//! `--stdio` it speaks LSP instead of running tests. That needs no external runtime and
//! behaves the same on every platform, but requires a custom `main` (`harness = false`).

// Every suite uses a different subset.
#![allow(dead_code)]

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
use serde_json::{json, Value};
use tempfile::TempDir;

/// Runs `tests` like the default harness would, or the language server if started as one.
pub fn run(tests: &[(&'static str, fn())]) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--stdio") {
        fake_server::run();
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--list") {
        for (name, _) in tests {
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
    let running: Vec<_> = tests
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

// --- Fixtures ----------------------------------------------------------------

/// Temporary TypeScript project whose language server is this test binary.
pub struct Workspace {
    _dir: TempDir,
    root: PathBuf,
}

impl Workspace {
    pub fn new(behavior: &str) -> Self {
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

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn write(&self, name: &str, content: &str) -> PathBuf {
        let path = self.root().join(name);
        fs::write(&path, content).expect("write workspace file");
        path
    }

    pub fn set_state(&self, name: &str, content: &str) {
        fs::write(fake_server::state_dir(self.root()).join(name), content).expect("write state");
    }

    pub fn signal(&self, name: &str) {
        self.set_state(name, "");
    }

    pub fn state(&self, name: &str) -> String {
        fs::read_to_string(fake_server::state_dir(self.root()).join(name)).unwrap_or_default()
    }

    pub fn clear_signal(&self, name: &str) {
        fs::remove_file(fake_server::state_dir(self.root()).join(name)).expect("clear signal");
    }

    /// Counts how often any server instance received `method`.
    pub fn count(&self, method: &str) -> usize {
        self.state("received")
            .lines()
            .filter(|line| *line == method)
            .count()
    }

    /// Asserts how often `method` was received, after waiting for the server to get there.
    ///
    /// Needed for notifications that no later response depends on: the daemon does not wait
    /// until the server has read them.
    #[track_caller]
    pub fn expect_notified(&self, method: &str, times: usize) {
        wait_until(method, || self.count(method) >= times);
        assert_eq!(self.count(method), times, "{method}");
    }
}

/// In-process daemon, which allows shorter limits than the installed binary.
pub struct Daemon {
    pub runtime: tokio::runtime::Runtime,
    pub state: Arc<DaemonState>,
}

impl Daemon {
    pub fn new() -> Self {
        Self::with_config(DaemonConfig::default())
    }

    pub fn with_wait(diagnostics_wait: DiagnosticsWait) -> Self {
        Self::with_config(DaemonConfig {
            diagnostics_wait,
            ..DaemonConfig::default()
        })
    }

    pub fn with_config(config: DaemonConfig) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");
        let (state, _shutdown) = DaemonState::new(config, FileLogger::noop());
        Self { runtime, state }
    }

    pub fn request(&self, method: &str, params: Value) -> IpcResponse {
        let response = self.start(method, params);
        self.runtime.block_on(response).expect("request task")
    }

    /// Sends a request in the background. Aborting the returned task cancels it.
    pub fn start(&self, method: &str, params: Value) -> tokio::task::JoinHandle<IpcResponse> {
        let state = Arc::clone(&self.state);
        let request = IpcRequest {
            id: 1,
            method: method.to_string(),
            params,
        };
        self.runtime
            .spawn(async move { state.handle_rpc(request).await })
    }

    pub fn start_check(&self, file: &Path) -> tokio::task::JoinHandle<IpcResponse> {
        self.start("lsp/check", json!({ "file": file }))
    }

    pub fn expect_ok(&self, method: &str, params: Value) -> Value {
        let response = self.request(method, params);
        assert!(response.error.is_none(), "{method} failed: {response:?}");
        response.result.expect("result")
    }

    pub fn check(&self, file: &Path) -> DiagnosticsSummary {
        let result = self.expect_ok("lsp/check", json!({ "file": file }));
        serde_json::from_value(result).expect("diagnostics summary")
    }

    pub fn check_workspace(&self, file: &Path) -> DiagnosticsSummary {
        let params = json!({ "file": file, "workspace_wide": true });
        let result = self.expect_ok("lsp/check", params);
        serde_json::from_value(result).expect("diagnostics summary")
    }

    pub fn server_pids(&self) -> Vec<u32> {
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
pub struct Cli {
    pub home: TempDir,
    root: PathBuf,
}

impl Cli {
    pub fn new(workspace: &Workspace) -> Self {
        Self {
            home: TempDir::new().expect("create home"),
            root: workspace.root().to_path_buf(),
        }
    }

    pub fn command(&self, args: &[&str]) -> Command {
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

    pub fn spawn(&self, args: &[&str]) -> std::process::Child {
        self.command(args).spawn().expect("spawn fastlsp")
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run fastlsp")
    }

    pub fn status(&self) -> Value {
        let out = self.run(&["daemon", "--status", "--json"]);
        serde_json::from_slice(&out.stdout).expect("status JSON")
    }

    pub fn active_workspaces(&self) -> Vec<Value> {
        self.status()["status"]["active_workspaces"]
            .as_array()
            .expect("daemon running")
            .clone()
    }

    #[cfg(unix)]
    pub fn daemon_pid(&self) -> Option<libc::pid_t> {
        let pid = self.status()["status"]["pid"].as_u64()?;
        libc::pid_t::try_from(pid).ok()
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        let _ = self.command(&["stop"]).output();
    }
}

pub fn messages(summary: &DiagnosticsSummary) -> Vec<&str> {
    summary
        .diagnostics
        .iter()
        .map(|d| d.message.as_str())
        .collect()
}

/// Polls until `done`. The limit only catches hangs: a busy machine can take many seconds to
/// launch a test binary that was just built.
pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

pub fn kill_process(pid: u32) {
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

pub mod fake_server {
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
            pulls: 0,
        };

        let mut stdin = BufReader::new(std::io::stdin());
        while let Some(message) = read_message(&mut stdin) {
            // Only requests and notifications carry a method.
            let Some(method) = message["method"].as_str() else {
                server.append("responses", &message["result"].to_string());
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
        pulls: usize,
    }

    impl FakeServer {
        fn append(&self, log: &str, line: &str) {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.state.join(log))
                .expect("open log");
            file.write_all(format!("{line}\n").as_bytes())
                .expect("write log");
        }

        /// Blocks until the test creates the state file `name`.
        fn await_signal(&self, name: &str) {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !self.state.join(name).exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn handle(&mut self, method: &str, message: &Value) {
            let id = &message["id"];
            let document = &message["params"]["textDocument"];
            let uri = document["uri"].as_str().unwrap_or_default();
            let version = document["version"].as_i64();

            if let Some((_, name)) = uri.rsplit_once('/') {
                let language = document["languageId"].as_str().unwrap_or_default();
                let entry = format!("{method} {name} {language}");
                self.append("documents", entry.trim_end());
            }

            match method {
                "initialize" if self.state.join("fail-start").exists() => {
                    self.await_signal("exit-now");
                    std::process::exit(1);
                }
                "initialize" => {
                    fs::write(self.state.join("pid"), std::process::id().to_string())
                        .expect("write pid");
                    if self.behavior == "slow-start" {
                        self.await_signal("finish-start");
                    }
                    self.instance = fs::read_to_string(self.state.join("received"))
                        .expect("read message log")
                        .lines()
                        .filter(|line| *line == "initialize")
                        .count();
                    let pull = matches!(
                        self.behavior.as_str(),
                        "indexing"
                            | "hybrid"
                            | "rejects-pull"
                            | "refreshes"
                            | "refreshes-in-flight"
                            | "rechecks"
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
                "initialized" if self.behavior == "asks-configuration" => send(&json!({
                    "jsonrpc": "2.0",
                    "id": "configuration",
                    "method": "workspace/configuration",
                    "params": { "items": [
                        { "section": "formattingOptions" },
                        { "section": "vtsls.autoUseWorkspaceTsdk" },
                        { "section": "unknown" }
                    ]}
                })),
                "textDocument/didOpen" | "textDocument/didChange" => {
                    self.report(uri, version);
                }
                "textDocument/diagnostic" if self.behavior == "rejects-pull" => send(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "unhandled method" }
                })),
                // Answers the first pull too early and announces so, after or before the answer.
                "textDocument/diagnostic" if self.behavior.starts_with("refreshes") => {
                    self.pulls += 1;
                    if self.pulls == 1 {
                        let early = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "kind": "full", "resultId": "early", "items": [] }
                        });
                        let refresh = json!({
                            "jsonrpc": "2.0",
                            "id": "refresh",
                            "method": "workspace/diagnostic/refresh"
                        });
                        if self.behavior == "refreshes" {
                            send(&early);
                            send(&refresh);
                        } else {
                            send(&refresh);
                            send(&early);
                        }
                        return;
                    }
                    let previous = &message["params"]["previousResultId"];
                    let text = format!("pull {} after {previous}", self.pulls);
                    respond(id, json!({ "kind": "full", "items": [diagnostic(&text)] }));
                }
                // Withdraws its report while the compiler runs again, and announces the end of
                // that run just before the results.
                "textDocument/diagnostic" if self.behavior == "rechecks" => {
                    self.pulls += 1;
                    if self.pulls == 2 {
                        progress("begin");
                        notify(
                            "textDocument/publishDiagnostics",
                            json!({ "uri": uri, "diagnostics": [] }),
                        );
                        let uri = uri.to_string();
                        std::thread::spawn(move || {
                            std::thread::sleep(PUSH_DELAY);
                            progress("end");
                            std::thread::sleep(Duration::from_millis(10));
                            publish(&uri, None, "second run");
                        });
                    }
                    respond(id, json!({ "kind": "full", "items": [] }));
                }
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
                "textDocument/documentSymbol" if self.behavior == "slow-symbols" => {
                    self.await_signal("finish-symbols");
                    respond(id, json!([]));
                }
                _ if !id.is_null() => respond(id, Value::Null),
                _ => {}
            }
        }

        fn report(&self, uri: &str, version: Option<i64>) {
            let (folder, name) = uri.rsplit_once('/').expect("document URI");
            match self.behavior.as_str() {
                "indexing" | "refreshes" | "refreshes-in-flight" => {}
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
        let mut params = json!({ "uri": uri, "diagnostics": [diagnostic(message)] });
        if let Some(version) = version {
            params["version"] = json!(version);
        }
        notify("textDocument/publishDiagnostics", params);
    }

    fn diagnostic(message: &str) -> Value {
        json!({
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 6 }
            },
            "severity": 1,
            "code": "E0382",
            "source": "fake",
            "message": message
        })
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
