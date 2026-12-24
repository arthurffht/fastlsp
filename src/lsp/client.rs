use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tokio::time::{sleep, timeout};

use crate::daemon::logger::FileLogger;
use crate::daemon::registry::ResolvedServer;
use crate::daemon::root::Language;
use crate::daemon::sync::FileChangeType;
use crate::error::{FastLspError, Result};
use crate::lsp::diagnostics::{DiagnosticItem, DiagnosticsStore};
use crate::lsp::encoding::Position;
use crate::lsp::uri::normalize_uri;

/// Hard frame size cap (64 MB) for incoming and outgoing LSP JSON-RPC messages.
pub const MAX_LSP_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Bounded wait for LSP `shutdown` RPC response during teardown.
pub const LSP_SHUTDOWN_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// Bounded wait for writing LSP `exit` notification during teardown.
pub const LSP_EXIT_NOTIFY_TIMEOUT: Duration = Duration::from_millis(500);

/// Bounded wait for graceful child exit after `exit` notification before forced kill.
pub const LSP_GRACEFUL_EXIT_WAIT: Duration = Duration::from_secs(1);

/// Bounded wait after forced termination to reap the child process cleanly.
pub const LSP_FORCE_KILL_WAIT: Duration = Duration::from_millis(500);

/// Standard LSP JSON-RPC error code: document content modified while request was in flight.
pub const LSP_ERR_CONTENT_MODIFIED: i64 = -32801;

/// Standard LSP JSON-RPC error code: request cancelled by the server.
pub const LSP_ERR_SERVER_CANCELLED: i64 = -32802;

/// Lifecycle state of an LSP server tracked via `initialize` and `$/progress`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerReadiness {
    Cold,
    Indexing,
    Ready,
}

/// Deterministic `$/progress` state machine: `Cold -> Indexing -> Ready`.
#[derive(Debug, Clone)]
pub struct ProgressTracker {
    state: ServerReadiness,
    initialized: bool,
    active_tokens: HashSet<String>,
    last_message: Option<String>,
}

impl Default for ProgressTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ProgressTracker {
    pub fn new() -> Self {
        Self {
            state: ServerReadiness::Cold,
            initialized: false,
            active_tokens: HashSet::new(),
            last_message: None,
        }
    }

    pub fn state(&self) -> &ServerReadiness {
        &self.state
    }

    pub fn last_message(&self) -> Option<&str> {
        self.last_message.as_deref()
    }

    pub fn active_token_count(&self) -> usize {
        self.active_tokens.len()
    }

    /// Marks the server as initialized. If no background indexing tokens are active,
    /// transitions directly to `Ready`.
    pub fn on_initialized(&mut self) {
        self.initialized = true;
        if self.active_tokens.is_empty() {
            self.state = ServerReadiness::Ready;
        } else {
            self.state = ServerReadiness::Indexing;
        }
    }

    /// Processes a `$/progress` notification payload.
    pub fn on_progress(&mut self, token: String, kind: &str, message: Option<String>) {
        if let Some(msg) = message {
            self.last_message = Some(msg);
        }

        match kind {
            "begin" => {
                self.active_tokens.insert(token);
                self.state = ServerReadiness::Indexing;
            }
            "report" => {
                if !self.active_tokens.contains(&token) {
                    self.active_tokens.insert(token);
                }
                self.state = ServerReadiness::Indexing;
            }
            "end" => {
                self.active_tokens.remove(&token);
                if self.active_tokens.is_empty() && self.initialized {
                    self.state = ServerReadiness::Ready;
                } else if self.active_tokens.is_empty() {
                    self.state = ServerReadiness::Cold;
                }
            }
            _ => {}
        }
    }
}

/// Returns true when an LSP JSON-RPC error code is transient and safe to retry.
pub fn is_retryable_lsp_error(code: i64) -> bool {
    matches!(code, LSP_ERR_CONTENT_MODIFIED | LSP_ERR_SERVER_CANCELLED)
}

/// Bounded exponential backoff retry configuration for transient LSP failures.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_delay: Duration::from_millis(25),
            max_delay: Duration::from_millis(250),
        }
    }
}

impl RetryPolicy {
    /// Computes bounded exponential backoff delay for 1-based retry attempt number.
    pub fn delay_for_attempt(self, attempt: usize) -> Duration {
        let shift = attempt.saturating_sub(1).min(10) as u32;
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }
}

/// Default exclude globs injected into `initializationOptions` so language servers
/// do not waste CPU/memory indexing build artifacts or VCS metadata.
pub const DEFAULT_EXCLUDE_GLOBS: &[&str] = &[
    "**/.git/**",
    "**/node_modules/**",
    "**/target/**",
    "**/.venv/**",
    "**/venv/**",
    "**/__pycache__/**",
    "**/dist/**",
    "**/build/**",
    "**/.next/**",
    "**/.cache/**",
];

/// Builds language-specific `initializationOptions` with default exclude patterns injected.
pub fn default_initialization_options(language: Language) -> Value {
    let excludes: Vec<&str> = DEFAULT_EXCLUDE_GLOBS.to_vec();
    match language {
        Language::TypeScript | Language::JavaScript => json!({
            "preferences": {
                "includePackageJsonAutoImports": "auto"
            },
            "files": {
                "exclude": excludes
            },
            "vtsls": {
                "autoUseWorkspaceTsdk": true
            }
        }),
        Language::Python => json!({
            "python": {
                "analysis": {
                    "autoSearchPaths": true,
                    "diagnosticMode": "openFilesOnly",
                    "exclude": excludes
                }
            }
        }),
        Language::Rust => json!({
            "files": {
                "excludeDirs": [".git", "node_modules", "target", ".venv", "dist", "build"]
            },
            "cargo": {
                "buildScripts": { "enable": true }
            }
        }),
        Language::Go => json!({
            "directoryFilters": [
                "-.git",
                "-node_modules",
                "-target",
                "-.venv",
                "-dist",
                "-build"
            ]
        }),
    }
}

/// Writes a single Content-Length framed LSP JSON-RPC payload.
pub async fn write_lsp_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_LSP_FRAME_BYTES {
        return Err(FastLspError::FrameTooLarge {
            size: payload.len(),
            limit: MAX_LSP_FRAME_BYTES,
        });
    }

    let header = format!("Content-Length: {}\r\n\r\n", payload.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single Content-Length framed LSP JSON-RPC payload.
///
/// Returns `Ok(None)` on clean EOF before any header bytes are read.
pub async fn read_lsp_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();
    let mut saw_any_header = false;

    loop {
        header_line.clear();
        let bytes_read = reader.read_line(&mut header_line).await?;
        if bytes_read == 0 {
            if !saw_any_header {
                return Ok(None);
            }
            return Err(FastLspError::Protocol(
                "unexpected EOF while reading LSP headers".to_string(),
            ));
        }

        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_any_header {
                break;
            }
            continue;
        }

        saw_any_header = true;
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("Content-Length") {
                let len = val.trim().parse::<usize>().map_err(|_| {
                    FastLspError::Protocol(format!("invalid Content-Length header: {val}"))
                })?;
                if len > MAX_LSP_FRAME_BYTES {
                    return Err(FastLspError::FrameTooLarge {
                        size: len,
                        limit: MAX_LSP_FRAME_BYTES,
                    });
                }
                content_length = Some(len);
            }
        }
    }

    let len = content_length
        .ok_or_else(|| FastLspError::Protocol("missing Content-Length header".to_string()))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Ok(Some(body))
}

type ServerRequestHandler = Arc<dyn Fn(&Value) -> Value + Send + Sync>;

/// Pre-registered handlers for server-to-client LSP requests (registered BEFORE `initialize`).
pub fn build_default_server_handlers(language: Language) -> HashMap<String, ServerRequestHandler> {
    let mut map: HashMap<String, ServerRequestHandler> = HashMap::new();

    let init_opts = default_initialization_options(language);
    map.insert(
        "workspace/configuration".to_string(),
        Arc::new(move |params: &Value| {
            let count = params
                .get("items")
                .and_then(Value::as_array)
                .map_or(1, Vec::len);
            let mut results = Vec::with_capacity(count);
            for _ in 0..count {
                results.push(init_opts.clone());
            }
            Value::Array(results)
        }),
    );

    map.insert(
        "client/registerCapability".to_string(),
        Arc::new(|_| Value::Null),
    );
    map.insert(
        "client/unregisterCapability".to_string(),
        Arc::new(|_| Value::Null),
    );
    map.insert(
        "window/workDoneProgress/create".to_string(),
        Arc::new(|_| Value::Null),
    );
    map.insert(
        "window/showMessageRequest".to_string(),
        Arc::new(|_| Value::Null),
    );

    map
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>;

/// Asynchronous LSP 3.17 JSON-RPC 2.0 client managing a child language server process.
pub struct LspClient {
    child: AsyncMutex<Child>,
    child_pid: Option<u32>,
    stdin: Arc<AsyncMutex<ChildStdin>>,
    next_id: AtomicU64,
    pending: PendingMap,
    diagnostics: Arc<Mutex<DiagnosticsStore>>,
    progress: Arc<Mutex<ProgressTracker>>,
    retry_policy: RetryPolicy,
    request_timeout: Duration,
    logger: FileLogger,
    language: Language,
}

impl LspClient {
    /// Spawns a language server binary directly (never via a shell), pre-registers
    /// all server-to-client handlers, starts dedicated stdout/stderr background tasks,
    /// and executes the LSP `initialize` + `initialized` handshake.
    pub async fn spawn_and_initialize(
        server: &ResolvedServer,
        workspace_root: &Path,
        language: Language,
        logger: FileLogger,
    ) -> Result<Self> {
        let mut cmd = Command::new(&server.executable);
        cmd.args(&server.args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        #[cfg(unix)]
        {
            // Run each language server in its own process group so descendant workers
            // (e.g. tsserver, proc-macro-srv) are torn down cleanly on shutdown/eviction.
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|e| {
            FastLspError::Protocol(format!(
                "failed to spawn language server '{}': {e}",
                server.executable.display()
            ))
        })?;

        let child_pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| {
            FastLspError::Protocol("failed to capture language server stdin".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            FastLspError::Protocol("failed to capture language server stdout".to_string())
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            FastLspError::Protocol("failed to capture language server stderr".to_string())
        })?;

        let stdin = Arc::new(AsyncMutex::new(stdin));
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let diagnostics = Arc::new(Mutex::new(DiagnosticsStore::new()));
        let progress = Arc::new(Mutex::new(ProgressTracker::new()));

        // Pre-register server-to-client request handlers BEFORE sending `initialize`.
        let server_handlers = Arc::new(build_default_server_handlers(language));

        // Dedicated async stderr drain task -> writes exclusively to FileLogger (never stdout).
        let stderr_logger = logger.clone();
        let preset_tag = server.preset_id.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let msg = line.trim();
                        if !msg.is_empty() {
                            stderr_logger.info(&format!("lsp:{preset_tag}:stderr"), msg);
                        }
                    }
                }
            }
        });

        // Dedicated async stdout reader task dispatching responses, server requests, and notifications.
        let reader_stdin = Arc::clone(&stdin);
        let reader_pending = Arc::clone(&pending);
        let reader_diagnostics = Arc::clone(&diagnostics);
        let reader_progress = Arc::clone(&progress);
        let reader_handlers = Arc::clone(&server_handlers);
        let reader_logger = logger.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_lsp_frame(&mut reader).await {
                    Ok(Some(bytes)) => {
                        let Ok(msg) = serde_json::from_slice::<Value>(&bytes) else {
                            reader_logger.warn("lsp:reader", "failed to decode JSON-RPC frame");
                            continue;
                        };
                        dispatch_incoming_message(
                            msg,
                            &reader_stdin,
                            &reader_pending,
                            &reader_diagnostics,
                            &reader_progress,
                            &reader_handlers,
                            &reader_logger,
                        )
                        .await;
                    }
                    Ok(None) => break,
                    Err(err) => {
                        reader_logger.warn("lsp:reader", &format!("frame read error: {err}"));
                        break;
                    }
                }
            }

            // Fail any remaining waiters cleanly on stream close.
            if let Ok(mut guard) = reader_pending.lock() {
                for (_, tx) in guard.drain() {
                    let _ = tx.send(Err(FastLspError::Protocol(
                        "language server closed stdout unexpectedly".to_string(),
                    )));
                }
            }
        });

        let client = Self {
            child: AsyncMutex::new(child),
            child_pid,
            stdin,
            next_id: AtomicU64::new(1),
            pending,
            diagnostics,
            progress,
            retry_policy: RetryPolicy::default(),
            request_timeout: Duration::from_secs(20),
            logger,
            language,
        };

        client.initialize(workspace_root).await?;
        Ok(client)
    }

    pub fn child_pid(&self) -> Option<u32> {
        self.child_pid
    }

    pub fn diagnostics_store(&self) -> Arc<Mutex<DiagnosticsStore>> {
        Arc::clone(&self.diagnostics)
    }

    pub fn readiness(&self) -> ServerReadiness {
        self.progress
            .lock()
            .map(|p| p.state().clone())
            .unwrap_or(ServerReadiness::Cold)
    }

    async fn initialize(&self, workspace_root: &Path) -> Result<Value> {
        let root_uri = crate::lsp::uri::path_to_uri(workspace_root)?;
        let root_name = workspace_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace");

        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {
                "name": "fastlsp",
                "version": crate::BINARY_VERSION
            },
            "rootUri": root_uri,
            "workspaceFolders": [{
                "uri": root_uri,
                "name": root_name
            }],
            "initializationOptions": default_initialization_options(self.language),
            "capabilities": {
                "window": {
                    "workDoneProgress": true
                },
                "workspace": {
                    "configuration": true,
                    "workspaceFolders": true,
                    "didChangeWatchedFiles": {
                        "dynamicRegistration": true
                    }
                },
                "textDocument": {
                    "synchronization": {
                        "didSave": true,
                        "dynamicRegistration": false
                    },
                    "publishDiagnostics": {
                        "relatedInformation": true
                    },
                    "diagnostic": {
                        "dynamicRegistration": false
                    },
                    "hover": {
                        "contentFormat": ["markdown", "plaintext"]
                    },
                    "definition": {
                        "linkSupport": true
                    },
                    "references": {},
                    "documentSymbol": {
                        "hierarchicalDocumentSymbolSupport": true
                    }
                }
            }
        });

        let init_result = self.send_request_once("initialize", params).await?;
        self.notify("initialized", json!({})).await?;

        if let Ok(mut tracker) = self.progress.lock() {
            tracker.on_initialized();
        }
        self.logger
            .info("lsp:client", "initialized language server");
        Ok(init_result)
    }

    /// Sends a JSON-RPC request with bounded exponential backoff retry on
    /// `-32801` (`ContentModified`) and `-32802` (`ServerCancelled`).
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match self.send_request_once(method, params.clone()).await {
                Ok(val) => return Ok(val),
                Err(FastLspError::LspRpc { code, message })
                    if is_retryable_lsp_error(code) && attempt < self.retry_policy.max_attempts =>
                {
                    let delay = self.retry_policy.delay_for_attempt(attempt);
                    self.logger.warn(
                        "lsp:retry",
                        &format!(
                            "retrying {method} after code {code} ({message}); attempt {attempt} in {}ms",
                            delay.as_millis()
                        ),
                    );
                    sleep(delay).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn send_request_once(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .map_err(|_| FastLspError::Protocol("pending request map poisoned".to_string()))?;
            guard.insert(id, tx);
        }

        let payload = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;

        {
            let mut stdin = self.stdin.lock().await;
            if let Err(err) = write_lsp_frame(&mut *stdin, &payload).await {
                if let Ok(mut guard) = self.pending.lock() {
                    guard.remove(&id);
                }
                return Err(err);
            }
        }

        match timeout(self.request_timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(FastLspError::Protocol(format!(
                "response channel dropped for '{method}'"
            ))),
            Err(_) => {
                if let Ok(mut guard) = self.pending.lock() {
                    guard.remove(&id);
                }
                Err(FastLspError::Timeout(format!(
                    "LSP request '{method}' timed out after {}s",
                    self.request_timeout.as_secs()
                )))
            }
        }
    }

    /// Sends a JSON-RPC notification (no response expected).
    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))?;
        let mut stdin = self.stdin.lock().await;
        write_lsp_frame(&mut *stdin, &payload).await
    }

    pub async fn did_open(
        &self,
        uri: &str,
        language_id: &str,
        version: i32,
        text: &str,
    ) -> Result<()> {
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": version,
                    "text": text
                }
            }),
        )
        .await
    }

    pub async fn did_change(&self, uri: &str, version: i32, text: &str) -> Result<()> {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": {
                    "uri": uri,
                    "version": version
                },
                "contentChanges": [{
                    "text": text
                }]
            }),
        )
        .await
    }

    pub async fn did_change_watched_files(
        &self,
        changes: &[(String, FileChangeType)],
    ) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let entries: Vec<Value> = changes
            .iter()
            .map(|(uri, kind)| {
                json!({
                    "uri": uri,
                    "type": *kind as u8
                })
            })
            .collect();
        self.notify(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": entries }),
        )
        .await
    }

    /// Attempts an LSP 3.17 pull diagnostic request (`textDocument/diagnostic`) and
    /// merges any returned items into the hybrid `DiagnosticsStore`.
    pub async fn pull_diagnostics(&self, uri: &str) -> Result<()> {
        let prev_id = self
            .diagnostics
            .lock()
            .ok()
            .and_then(|s| s.previous_result_id(uri).map(ToString::to_string));

        let mut params = json!({
            "textDocument": { "uri": uri }
        });
        if let Some(id) = prev_id {
            if let Some(obj) = params.as_object_mut() {
                obj.insert("previousResultId".to_string(), Value::String(id));
            }
        }

        let resp = self.request("textDocument/diagnostic", params).await?;
        let canonical = normalize_uri(uri).unwrap_or_else(|_| uri.to_string());
        let kind = resp.get("kind").and_then(Value::as_str).unwrap_or("full");
        let result_id = resp
            .get("resultId")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        if kind == "unchanged" {
            if let Ok(mut store) = self.diagnostics.lock() {
                store.update_pull(canonical, result_id, None);
            }
            return Ok(());
        }

        let items = resp
            .get("items")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| DiagnosticItem::from_lsp_value(canonical.clone(), v))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        if let Ok(mut store) = self.diagnostics.lock() {
            store.update_pull(canonical, result_id, Some(items));
        }
        Ok(())
    }

    pub async fn hover(&self, uri: &str, pos: Position) -> Result<Value> {
        self.request(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character }
            }),
        )
        .await
    }

    pub async fn definition(&self, uri: &str, pos: Position) -> Result<Value> {
        self.request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character }
            }),
        )
        .await
    }

    pub async fn references(&self, uri: &str, pos: Position, include_decl: bool) -> Result<Value> {
        self.request(
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": pos.line, "character": pos.character },
                "context": { "includeDeclaration": include_decl }
            }),
        )
        .await
    }

    pub async fn document_symbol(&self, uri: &str) -> Result<Value> {
        self.request(
            "textDocument/documentSymbol",
            json!({
                "textDocument": { "uri": uri }
            }),
        )
        .await
    }

    /// Gracefully shuts down the child language server (`shutdown` + `exit`), falling
    /// back to forced process-tree / process-group termination if it does not exit promptly.
    pub async fn shutdown(&self) {
        let _ = timeout(
            LSP_SHUTDOWN_REQUEST_TIMEOUT,
            self.send_request_once("shutdown", Value::Null),
        )
        .await;
        let _ = timeout(LSP_EXIT_NOTIFY_TIMEOUT, self.notify("exit", Value::Null)).await;

        let mut child = self.child.lock().await;
        terminate_child_with_bounds(&mut child, self.child_pid).await;
    }
}

/// Waits briefly for `child` to exit cleanly, then escalates to process-tree (Windows)
/// or process-group (Unix) termination and reaps the child so no zombies remain.
pub async fn terminate_child_with_bounds(child: &mut Child, pid: Option<u32>) {
    if matches!(
        timeout(LSP_GRACEFUL_EXIT_WAIT, child.wait()).await,
        Ok(Ok(_))
    ) {
        #[cfg(unix)]
        if let Some(p) = pid {
            crate::ipc::unix::terminate_process_group(p);
        }
        return;
    }

    #[cfg(windows)]
    if let Some(p) = pid {
        crate::ipc::windows::terminate_process_tree(p);
    }

    #[cfg(unix)]
    if let Some(p) = pid {
        crate::ipc::unix::terminate_process_group(p);
        if matches!(
            timeout(Duration::from_millis(300), child.wait()).await,
            Ok(Ok(_))
        ) {
            return;
        }
        crate::ipc::unix::force_kill_process_group(p);
    }

    let _ = child.kill().await;
    let _ = timeout(LSP_FORCE_KILL_WAIT, child.wait()).await;
}

async fn dispatch_incoming_message(
    msg: Value,
    stdin: &Arc<AsyncMutex<ChildStdin>>,
    pending: &PendingMap,
    diagnostics: &Arc<Mutex<DiagnosticsStore>>,
    progress: &Arc<Mutex<ProgressTracker>>,
    server_handlers: &HashMap<String, ServerRequestHandler>,
    logger: &FileLogger,
) {
    let has_method = msg.get("method").and_then(Value::as_str);
    let has_id = msg.get("id");

    match (has_method, has_id) {
        // Server-to-client request: reply immediately using pre-registered handlers.
        (Some(method), Some(id)) => {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let result = if let Some(handler) = server_handlers.get(method) {
                handler(&params)
            } else {
                logger.info(
                    "lsp:server_req",
                    &format!("returning null for unhandled server request '{method}'"),
                );
                Value::Null
            };

            let response = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            });
            if let Ok(bytes) = serde_json::to_vec(&response) {
                let mut writer = stdin.lock().await;
                let _ = write_lsp_frame(&mut *writer, &bytes).await;
            }
        }
        // Response to one of our outgoing requests.
        (None, Some(id_val)) => {
            let Some(id) = id_val.as_u64() else {
                return;
            };
            let sender = pending.lock().ok().and_then(|mut m| m.remove(&id));
            if let Some(tx) = sender {
                if let Some(err_obj) = msg.get("error") {
                    let code = err_obj
                        .get("code")
                        .and_then(Value::as_i64)
                        .unwrap_or(-32603);
                    let message = err_obj
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown LSP error")
                        .to_string();
                    let _ = tx.send(Err(FastLspError::LspRpc { code, message }));
                } else {
                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(Ok(result));
                }
            }
        }
        // Server-to-client notification (`publishDiagnostics`, `$/progress`, etc.).
        (Some(method), None) => {
            let params = msg.get("params").unwrap_or(&Value::Null);
            handle_notification(method, params, diagnostics, progress, logger);
        }
        (None, None) => {}
    }
}

fn handle_notification(
    method: &str,
    params: &Value,
    diagnostics: &Arc<Mutex<DiagnosticsStore>>,
    progress: &Arc<Mutex<ProgressTracker>>,
    logger: &FileLogger,
) {
    match method {
        "textDocument/publishDiagnostics" => {
            let Some(raw_uri) = params.get("uri").and_then(Value::as_str) else {
                return;
            };
            let canonical_uri = normalize_uri(raw_uri).unwrap_or_else(|_| raw_uri.to_string());
            let items = params
                .get("diagnostics")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| DiagnosticItem::from_lsp_value(canonical_uri.clone(), v))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            if let Ok(mut store) = diagnostics.lock() {
                store.update_push(canonical_uri, items);
            }
        }
        "$/progress" => {
            let token = match params.get("token") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => return,
            };
            let val = params.get("value").unwrap_or(&Value::Null);
            let kind = val.get("kind").and_then(Value::as_str).unwrap_or("");
            let msg = val
                .get("message")
                .or_else(|| val.get("title"))
                .and_then(Value::as_str)
                .map(ToString::to_string);

            if let Ok(mut tracker) = progress.lock() {
                tracker.on_progress(token, kind, msg);
            }
        }
        "window/logMessage" | "window/showMessage" => {
            if let Some(m) = params.get("message").and_then(Value::as_str) {
                logger.info("lsp:notify", m);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn content_length_frame_round_trip_and_size_cap() {
        let mut buf = Vec::new();
        let payload = br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;
        write_lsp_frame(&mut buf, payload).await.unwrap();

        let mut reader = BufReader::new(buf.as_slice());
        let decoded = read_lsp_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!(decoded, payload);
        assert!(read_lsp_frame(&mut reader).await.unwrap().is_none());

        // Oversized header must be rejected before allocating body
        let oversized = format!("Content-Length: {}\r\n\r\n", MAX_LSP_FRAME_BYTES + 1);
        let mut bad_reader = BufReader::new(oversized.as_bytes());
        let err = read_lsp_frame(&mut bad_reader).await.unwrap_err();
        assert!(matches!(err, FastLspError::FrameTooLarge { .. }));
    }

    #[test]
    fn retry_classification_and_bounded_backoff() {
        assert!(is_retryable_lsp_error(LSP_ERR_CONTENT_MODIFIED));
        assert!(is_retryable_lsp_error(LSP_ERR_SERVER_CANCELLED));
        assert!(!is_retryable_lsp_error(-32601));
        assert!(!is_retryable_lsp_error(-32603));

        let policy = RetryPolicy::default();
        assert_eq!(policy.delay_for_attempt(1), Duration::from_millis(25));
        assert_eq!(policy.delay_for_attempt(2), Duration::from_millis(50));
        assert_eq!(policy.delay_for_attempt(3), Duration::from_millis(100));
        assert_eq!(policy.delay_for_attempt(4), Duration::from_millis(200));
        assert_eq!(policy.delay_for_attempt(5), Duration::from_millis(250));
    }

    #[test]
    fn progress_state_machine_cold_indexing_ready() {
        let mut tracker = ProgressTracker::new();
        assert_eq!(tracker.state(), &ServerReadiness::Cold);

        tracker.on_progress("tok1".to_string(), "begin", Some("Indexing".to_string()));
        assert_eq!(tracker.state(), &ServerReadiness::Indexing);
        assert_eq!(tracker.active_token_count(), 1);

        tracker.on_initialized();
        // Still indexing until tok1 finishes
        assert_eq!(tracker.state(), &ServerReadiness::Indexing);

        tracker.on_progress("tok2".to_string(), "begin", Some("Building".to_string()));
        assert_eq!(tracker.active_token_count(), 2);

        tracker.on_progress("tok1".to_string(), "end", None);
        assert_eq!(tracker.state(), &ServerReadiness::Indexing);
        assert_eq!(tracker.active_token_count(), 1);

        tracker.on_progress("tok2".to_string(), "end", None);
        assert_eq!(tracker.state(), &ServerReadiness::Ready);
        assert_eq!(tracker.active_token_count(), 0);
    }

    #[test]
    fn default_server_handlers_pre_registered_for_core_methods() {
        let handlers = build_default_server_handlers(Language::Rust);
        assert!(handlers.contains_key("workspace/configuration"));
        assert!(handlers.contains_key("client/registerCapability"));
        assert!(handlers.contains_key("window/workDoneProgress/create"));

        let cfg_handler = &handlers["workspace/configuration"];
        let resp = cfg_handler(&json!({ "items": [{}, {}] }));
        assert_eq!(resp.as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn initialization_options_inject_default_excludes() {
        let ts_opts = default_initialization_options(Language::TypeScript);
        let excludes = ts_opts["files"]["exclude"].as_array().unwrap();
        assert!(excludes.iter().any(|v| v == "**/node_modules/**"));
        assert!(excludes.iter().any(|v| v == "**/.git/**"));

        let rs_opts = default_initialization_options(Language::Rust);
        let rs_excludes = rs_opts["files"]["excludeDirs"].as_array().unwrap();
        assert!(rs_excludes.iter().any(|v| v == "target"));
    }

    #[tokio::test]
    async fn terminate_child_with_bounds_forces_clean_reap_on_long_running_child() {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("powershell.exe");
            c.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ]);
            c
        };
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "sleep 30"]);
            c.process_group(0);
            c
        };

        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().expect("spawn test child");
        let pid = child.id();
        terminate_child_with_bounds(&mut child, pid).await;

        // After bounded teardown, child must already be reaped with an exit status.
        assert!(
            child.try_wait().expect("try_wait").is_some(),
            "expected child process to be terminated and reaped"
        );
    }
}
