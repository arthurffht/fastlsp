use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::time::{interval, sleep};

use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::daemon::registry::{
    default_global_config_path, load_global_config, parse_repo_config, resolve_server, RepoConfig,
};
use crate::daemon::root::{
    confine_path_to_workspace, is_path_within_root, resolve_workspace, resolve_workspace_root,
    GitHeadWatcher, WorkspaceKey,
};
use crate::daemon::sync::{DocumentSyncState, SyncAction, WorkspaceWatcher};
use crate::error::{FastLspError, Result};
use crate::ipc::{
    evaluate_handshake, ipc_endpoint_display, process_rss_bytes, read_frame, write_frame,
    HandshakeAction, HandshakeRequest, HandshakeResponse, IpcRequest, IpcResponse,
};
use crate::lsp::client::LspClient;
use crate::lsp::diagnostics::MAX_DIAGNOSTICS_CAP;
use crate::lsp::encoding::Position;
use crate::lsp::fuzzy::locate_symbol_1based;
use crate::lsp::uri::path_to_uri;

/// Environment variable overriding the idle eviction and daemon shutdown timeout in seconds.
pub const IDLE_TIMEOUT_ENV_VAR: &str = "FASTLSP_IDLE_TIMEOUT_SECS";

/// Default idle timeout in seconds (15 minutes).
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 15 * 60;

/// Minimum allowed idle timeout in seconds (prevents thrashing active LSP servers).
pub const MIN_IDLE_TIMEOUT_SECS: u64 = 30;

/// Maximum allowed idle timeout in seconds (24 hours).
pub const MAX_IDLE_TIMEOUT_SECS: u64 = 24 * 60 * 60;

/// Default maximum number of concurrently warm `(manifest_root, language)` sessions.
pub const DEFAULT_MAX_WORKSPACES: usize = 3;

/// Default idle timeout before evicting inactive workspaces and shutting down the daemon.
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS);

/// Default per-child language server RSS watchdog threshold (2 GiB).
pub const DEFAULT_MAX_CHILD_RSS_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Parses and clamps an optional `FASTLSP_IDLE_TIMEOUT_SECS` value into a safe `Duration`.
///
/// Missing, empty, or invalid values fall back to `DEFAULT_IDLE_TTL` (900s).
/// Valid integers are clamped to `[MIN_IDLE_TIMEOUT_SECS, MAX_IDLE_TIMEOUT_SECS]`.
pub fn parse_idle_timeout_secs(raw: Option<&str>) -> Duration {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_IDLE_TTL;
    };
    match trimmed.parse::<u64>() {
        Ok(secs) => Duration::from_secs(secs.clamp(MIN_IDLE_TIMEOUT_SECS, MAX_IDLE_TIMEOUT_SECS)),
        Err(_) => DEFAULT_IDLE_TTL,
    }
}

/// Reads `FASTLSP_IDLE_TIMEOUT_SECS` from the process environment with clamping and default fallback.
pub fn resolve_idle_timeout_from_env() -> Duration {
    let raw = std::env::var(IDLE_TIMEOUT_ENV_VAR).ok();
    parse_idle_timeout_secs(raw.as_deref())
}

/// Runtime configuration for the persistent `fastlsp` daemon.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub max_workspaces: usize,
    pub idle_ttl: Duration,
    pub max_child_rss_bytes: u64,
    pub log_dir: PathBuf,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            max_workspaces: DEFAULT_MAX_WORKSPACES,
            idle_ttl: resolve_idle_timeout_from_env(),
            max_child_rss_bytes: DEFAULT_MAX_CHILD_RSS_BYTES,
            log_dir: default_log_dir(),
        }
    }
}

/// Deterministic LRU + idle-TTL eviction tracker for active workspace sessions.
#[derive(Debug)]
pub struct WorkspaceLru<K: Eq + std::hash::Hash + Clone> {
    max_entries: usize,
    last_used: HashMap<K, Instant>,
}

impl<K: Eq + std::hash::Hash + Clone> WorkspaceLru<K> {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            last_used: HashMap::new(),
        }
    }

    /// Marks `key` as recently used at `now`. If inserting `key` exceeds `max_entries`,
    /// evicts and returns the least-recently-used key.
    pub fn touch(&mut self, key: K, now: Instant) -> Option<K> {
        if let Some(slot) = self.last_used.get_mut(&key) {
            *slot = now;
            return None;
        }

        let evicted = if self.last_used.len() >= self.max_entries {
            self.last_used
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
        } else {
            None
        };

        if let Some(ref old_key) = evicted {
            self.last_used.remove(old_key);
        }

        self.last_used.insert(key, now);
        evicted
    }

    pub fn remove(&mut self, key: &K) {
        self.last_used.remove(key);
    }

    /// Removes and returns all keys idle for at least `ttl`.
    pub fn evict_idle(&mut self, now: Instant, ttl: Duration) -> Vec<K> {
        let expired: Vec<K> = self
            .last_used
            .iter()
            .filter_map(|(k, ts)| {
                if now.saturating_duration_since(*ts) >= ttl {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();

        for key in &expired {
            self.last_used.remove(key);
        }
        expired
    }

    pub fn len(&self) -> usize {
        self.last_used.len()
    }

    pub fn is_empty(&self) -> bool {
        self.last_used.is_empty()
    }
}

/// Active workspace snapshot reported by `daemon/status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveWorkspaceInfo {
    pub manifest_root: String,
    pub language: String,
    pub preset: String,
    pub readiness: String,
    pub pid: Option<u32>,
    pub rss_bytes: Option<u64>,
}

struct WorkspaceSession {
    client: Arc<LspClient>,
    sync: DocumentSyncState,
    watcher: Option<WorkspaceWatcher>,
    git_head: Option<GitHeadWatcher>,
    preset_id: String,
}

struct SessionPool {
    sessions: HashMap<WorkspaceKey, WorkspaceSession>,
    lru: WorkspaceLru<WorkspaceKey>,
}

impl SessionPool {
    fn new(max_workspaces: usize) -> Self {
        Self {
            sessions: HashMap::new(),
            lru: WorkspaceLru::new(max_workspaces),
        }
    }
}

/// Shared daemon state handling multi-workspace LSP routing, watchdogs, and shutdown.
pub struct DaemonState {
    config: DaemonConfig,
    logger: FileLogger,
    started_at: Instant,
    last_activity: AsyncMutex<Instant>,
    pool: AsyncMutex<SessionPool>,
    shutdown_tx: watch::Sender<bool>,
    #[cfg(windows)]
    job_object: Option<Arc<crate::ipc::windows::ChildJobObject>>,
}

impl DaemonState {
    pub fn new(config: DaemonConfig, logger: FileLogger) -> (Arc<Self>, watch::Receiver<bool>) {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        #[cfg(windows)]
        let job_object = match crate::ipc::windows::ChildJobObject::create() {
            Ok(job) => Some(Arc::new(job)),
            Err(err) => {
                logger.warn(
                    "daemon:init",
                    &format!("failed to create Win32 Job Object: {err}"),
                );
                None
            }
        };

        let now = Instant::now();
        let state = Arc::new(Self {
            pool: AsyncMutex::new(SessionPool::new(config.max_workspaces)),
            config,
            logger,
            started_at: now,
            last_activity: AsyncMutex::new(now),
            shutdown_tx,
            #[cfg(windows)]
            job_object,
        });
        (state, shutdown_rx)
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    async fn record_activity(&self) {
        let mut guard = self.last_activity.lock().await;
        *guard = Instant::now();
    }

    /// Gracefully shuts down every active child language server.
    pub async fn shutdown_all_sessions(&self) {
        let clients: Vec<Arc<LspClient>> = {
            let mut pool = self.pool.lock().await;
            let drained: Vec<Arc<LspClient>> =
                pool.sessions.drain().map(|(_, s)| s.client).collect();
            pool.lru = WorkspaceLru::new(self.config.max_workspaces);
            drained
        };

        for client in clients {
            client.shutdown().await;
        }
    }

    async fn run_watchdog_tick(&self) {
        let now = Instant::now();
        let mut to_shutdown: Vec<(WorkspaceKey, Arc<LspClient>, String)> = Vec::new();

        {
            let mut pool = self.pool.lock().await;

            // 1. Evict workspaces exceeding idle TTL (default 15 minutes).
            let idle_keys = pool.lru.evict_idle(now, self.config.idle_ttl);
            for key in idle_keys {
                if let Some(session) = pool.sessions.remove(&key) {
                    to_shutdown.push((key, session.client, "idle TTL expired".to_string()));
                }
            }

            // 2. Per-child RSS watchdog check.
            let mut rss_exceeded = Vec::new();
            for (key, session) in &pool.sessions {
                if let Some(pid) = session.client.child_pid() {
                    if let Some(rss) = process_rss_bytes(pid) {
                        if rss > self.config.max_child_rss_bytes {
                            rss_exceeded.push((key.clone(), pid, rss));
                        }
                    }
                }
            }

            for (key, pid, rss) in rss_exceeded {
                pool.lru.remove(&key);
                if let Some(session) = pool.sessions.remove(&key) {
                    to_shutdown.push((
                        key,
                        session.client,
                        format!(
                            "child PID {pid} RSS ({} MB) exceeded limit ({} MB)",
                            rss / (1024 * 1024),
                            self.config.max_child_rss_bytes / (1024 * 1024)
                        ),
                    ));
                }
            }

            // 3. Shutdown daemon itself if completely idle for TTL with zero active sessions.
            if pool.sessions.is_empty() {
                let last = *self.last_activity.lock().await;
                if now.saturating_duration_since(last) >= self.config.idle_ttl {
                    self.logger
                        .info("daemon:watchdog", "daemon idle TTL reached; shutting down");
                    self.request_shutdown();
                }
            }
        }

        for (key, client, reason) in to_shutdown {
            self.logger.warn(
                "daemon:watchdog",
                &format!(
                    "evicting workspace {} ({:?}): {reason}",
                    key.manifest_root.display(),
                    key.language
                ),
            );
            client.shutdown().await;
        }
    }

    /// Ensures a language server session is warm for `file_path`, enforces strict
    /// workspace path confinement, synchronizes disk edits and watched file events,
    /// and returns `(client, canonical_uri, file_content)`.
    async fn ensure_synced_file(
        &self,
        file_path: &Path,
        workspace_root: Option<&Path>,
    ) -> Result<(Arc<LspClient>, String, String)> {
        let canonical_file = confine_daemon_file_path(file_path, workspace_root)?;
        let key = resolve_workspace(&canonical_file)?;
        if !is_path_within_root(&canonical_file, &key.manifest_root) {
            return Err(FastLspError::SecurityPolicy(format!(
                "path '{}' resolves outside resolved workspace manifest root '{}'",
                file_path.display(),
                key.manifest_root.display()
            )));
        }
        let mut evicted_client: Option<Arc<LspClient>> = None;

        let (client, sync_action, watched_events) = {
            let mut pool = self.pool.lock().await;

            // Detect `.git/HEAD` branch switch -> invalidate session & re-open cleanly.
            let branch_switched = pool
                .sessions
                .get_mut(&key)
                .and_then(|s| s.git_head.as_mut())
                .and_then(GitHeadWatcher::check_changed);

            if let Some(sw) = branch_switched {
                self.logger.info(
                    "daemon:git",
                    &format!(
                        "branch switch detected in {}: {} -> {}; recycling server",
                        key.manifest_root.display(),
                        sw.previous,
                        sw.current
                    ),
                );
                pool.lru.remove(&key);
                if let Some(old) = pool.sessions.remove(&key) {
                    evicted_client = Some(old.client);
                }
            }

            if !pool.sessions.contains_key(&key) {
                let global_cfg = load_global_config(&default_global_config_path())?;
                let repo_cfg = load_repo_config_if_present(&key.manifest_root, &global_cfg)?;
                let resolved = resolve_server(
                    key.language,
                    &key.manifest_root,
                    &global_cfg,
                    repo_cfg.as_ref(),
                )?;

                let new_client = Arc::new(
                    LspClient::spawn_and_initialize(
                        &resolved,
                        &key.manifest_root,
                        key.language,
                        self.logger.clone(),
                    )
                    .await?,
                );

                #[cfg(windows)]
                if let (Some(job), Some(pid)) = (&self.job_object, new_client.child_pid()) {
                    if let Err(err) = job.assign_pid(pid) {
                        self.logger.warn(
                            "daemon:job",
                            &format!("failed to assign child PID {pid} to Win32 Job Object: {err}"),
                        );
                    }
                }

                let watcher = WorkspaceWatcher::watch(&key.manifest_root).ok();
                let git_head = GitHeadWatcher::for_workspace(&key.manifest_root);

                if let Some(evicted_key) = pool.lru.touch(key.clone(), Instant::now()) {
                    if let Some(old) = pool.sessions.remove(&evicted_key) {
                        self.logger.info(
                            "daemon:lru",
                            &format!(
                                "evicted LRU workspace {} ({:?})",
                                evicted_key.manifest_root.display(),
                                evicted_key.language
                            ),
                        );
                        evicted_client = Some(old.client);
                    }
                }

                pool.sessions.insert(
                    key.clone(),
                    WorkspaceSession {
                        client: Arc::clone(&new_client),
                        sync: DocumentSyncState::new(),
                        watcher,
                        git_head,
                        preset_id: resolved.preset_id,
                    },
                );
            } else {
                pool.lru.touch(key.clone(), Instant::now());
            }

            let session = pool.sessions.get_mut(&key).ok_or_else(|| {
                FastLspError::Protocol("workspace session unexpectedly missing".to_string())
            })?;

            let watched = session
                .watcher
                .as_mut()
                .map(|w| {
                    w.drain_pending()
                        .into_iter()
                        .map(|ev| (ev.uri, ev.change_type))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            let action = session.sync.diff_file(&canonical_file, key.language)?;
            (Arc::clone(&session.client), action, watched)
        };

        if let Some(old) = evicted_client {
            tokio::spawn(async move {
                old.shutdown().await;
            });
        }

        if !watched_events.is_empty() {
            let _ = client.did_change_watched_files(&watched_events).await;
        }

        let content = fs::read_to_string(&canonical_file)?;
        let uri = match sync_action {
            SyncAction::Open {
                uri,
                language_id,
                version,
                text,
            } => {
                client.did_open(&uri, &language_id, version, &text).await?;
                uri
            }
            SyncAction::Change { uri, version, text } => {
                client.did_change(&uri, version, &text).await?;
                uri
            }
            SyncAction::Unchanged { uri, .. } => uri,
        };

        Ok((client, uri, content))
    }

    pub async fn handle_rpc(self: &Arc<Self>, req: IpcRequest) -> IpcResponse {
        self.record_activity().await;
        let id = req.id;

        let outcome = match req.method.as_str() {
            "daemon/status" => self.rpc_status().await,
            "daemon/shutdown" => {
                self.logger
                    .info("daemon:rpc", "shutdown requested by client");
                self.request_shutdown();
                Ok(json!({ "stopping": true }))
            }
            "lsp/check" => self.rpc_check(&req.params).await,
            "lsp/impact" => self.rpc_impact(&req.params).await,
            "lsp/context" => self.rpc_context(&req.params).await,
            "lsp/outline" => self.rpc_outline(&req.params).await,
            other => Err(FastLspError::Protocol(format!(
                "unknown RPC method: {other}"
            ))),
        };

        match outcome {
            Ok(val) => IpcResponse::ok(id, val),
            Err(err) => IpcResponse::err(id, -32000, err.to_string()),
        }
    }

    async fn rpc_status(&self) -> Result<Value> {
        let pool = self.pool.lock().await;
        let mut active = Vec::with_capacity(pool.sessions.len());
        for (key, session) in &pool.sessions {
            let pid = session.client.child_pid();
            active.push(ActiveWorkspaceInfo {
                manifest_root: key.manifest_root.display().to_string(),
                language: key.language.config_key().to_string(),
                preset: session.preset_id.clone(),
                readiness: format!("{:?}", session.client.readiness()).to_lowercase(),
                pid,
                rss_bytes: pid.and_then(process_rss_bytes),
            });
        }

        Ok(json!({
            "pid": std::process::id(),
            "rss_bytes": process_rss_bytes(std::process::id()),
            "binary_version": crate::BINARY_VERSION,
            "protocol_version": crate::PROTOCOL_VERSION,
            "uptime_secs": self.started_at.elapsed().as_secs(),
            "ipc_endpoint": ipc_endpoint_display(),
            "log_file": self.logger.log_file_path().map(|p| p.display().to_string()),
            "max_workspaces": self.config.max_workspaces,
            "idle_ttl_secs": self.config.idle_ttl.as_secs(),
            "active_workspaces": active
        }))
    }

    async fn rpc_check(&self, params: &Value) -> Result<Value> {
        let file = required_str_param(params, "file")?;
        let workspace_root = optional_path_param(params, "workspace_root");
        let workspace_wide = params
            .get("workspace_wide")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let path = PathBuf::from(file);
        let (client, uri, _content) = self
            .ensure_synced_file(&path, workspace_root.as_deref())
            .await?;

        // Hybrid push + pull: try LSP 3.17 pull diagnostics first; fall back smoothly to push store.
        if client.pull_diagnostics(&uri).await.is_err() {
            sleep(Duration::from_millis(80)).await;
        }

        let target_uri = if workspace_wide {
            None
        } else {
            Some(uri.as_str())
        };
        let summary = client
            .diagnostics_store()
            .lock()
            .map_err(|_| FastLspError::Protocol("diagnostics store lock poisoned".to_string()))?
            .query(target_uri, MAX_DIAGNOSTICS_CAP);

        Ok(serde_json::to_value(summary)?)
    }

    async fn rpc_impact(&self, params: &Value) -> Result<Value> {
        let file = required_str_param(params, "file")?;
        let workspace_root = optional_path_param(params, "workspace_root");
        let symbol = required_str_param(params, "symbol")?;
        let line_hint = params
            .get("line_hint")
            .or_else(|| params.get("line"))
            .and_then(Value::as_u64)
            .map(|v| v as u32);
        let path = PathBuf::from(file);

        let (client, uri, content) = self
            .ensure_synced_file(&path, workspace_root.as_deref())
            .await?;
        let located = locate_symbol_1based(&content, symbol, line_hint).ok_or_else(|| {
            FastLspError::Protocol(format!("symbol '{symbol}' not found in {file}"))
        })?;
        let pos = Position {
            line: located.line,
            character: located.utf16_col,
        };

        let refs = client.references(&uri, pos, true).await?;
        Ok(json!({
            "uri": uri,
            "symbol": symbol,
            "position": pos,
            "references": refs
        }))
    }

    async fn rpc_context(&self, params: &Value) -> Result<Value> {
        let file = required_str_param(params, "file")?;
        let workspace_root = optional_path_param(params, "workspace_root");
        let symbol = required_str_param(params, "symbol")?;
        let line_hint = params
            .get("line_hint")
            .or_else(|| params.get("line"))
            .and_then(Value::as_u64)
            .map(|v| v as u32);
        let path = PathBuf::from(file);

        let (client, uri, content) = self
            .ensure_synced_file(&path, workspace_root.as_deref())
            .await?;
        let located = locate_symbol_1based(&content, symbol, line_hint).ok_or_else(|| {
            FastLspError::Protocol(format!("symbol '{symbol}' not found in {file}"))
        })?;
        let pos = Position {
            line: located.line,
            character: located.utf16_col,
        };

        let hover = client.hover(&uri, pos).await.unwrap_or(Value::Null);
        let definition = client.definition(&uri, pos).await.unwrap_or(Value::Null);
        Ok(json!({
            "uri": uri,
            "symbol": symbol,
            "position": pos,
            "hover": hover,
            "definition": definition
        }))
    }

    async fn rpc_outline(&self, params: &Value) -> Result<Value> {
        let file = required_str_param(params, "file")?;
        let workspace_root = optional_path_param(params, "workspace_root");
        let path = PathBuf::from(file);

        let (client, uri, _content) = self
            .ensure_synced_file(&path, workspace_root.as_deref())
            .await?;
        let symbols = client.document_symbol(&uri).await?;
        let normalized = path_to_uri(&fs::canonicalize(&path)?).unwrap_or(uri);
        Ok(json!({
            "uri": normalized,
            "symbols": symbols
        }))
    }
}

fn optional_path_param(params: &Value, field: &str) -> Option<PathBuf> {
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Validates and canonicalizes a daemon RPC file path, confining it against either the
/// caller-supplied `workspace_root` or the workspace enclosing the path's apparent parent.
pub fn confine_daemon_file_path(
    file_path: &Path,
    workspace_root: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(root) = workspace_root {
        return confine_path_to_workspace(file_path, root);
    }

    if file_path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(FastLspError::SecurityPolicy(format!(
            "path '{}' contains parent-directory traversal outside a declared workspace root",
            file_path.display()
        )));
    }

    if let Some(parent) = file_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(apparent_root) = resolve_workspace_root(parent) {
            return confine_path_to_workspace(file_path, &apparent_root);
        }
    }

    Ok(fs::canonicalize(file_path)?)
}

fn load_repo_config_if_present(
    manifest_root: &Path,
    global: &crate::daemon::registry::GlobalConfig,
) -> Result<Option<RepoConfig>> {
    let repo_file = manifest_root.join("fastlsp.toml");
    if !repo_file.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&repo_file)?;
    Ok(Some(parse_repo_config(&raw, global)?))
}

fn required_str_param<'a>(params: &'a Value, field: &str) -> Result<&'a str> {
    params
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| FastLspError::Protocol(format!("missing required parameter '{field}'")))
}

async fn handle_connection<S>(mut stream: S, state: Arc<DaemonState>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let req: HandshakeRequest = match read_frame(&mut stream).await {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err(err) => {
            state
                .logger
                .warn("daemon:ipc", &format!("handshake read error: {err}"));
            return;
        }
    };

    let reply = evaluate_handshake(
        &req,
        crate::PROTOCOL_VERSION,
        crate::BINARY_VERSION,
        std::process::id(),
    );
    if let Err(err) = write_frame(&mut stream, &reply).await {
        state
            .logger
            .warn("daemon:ipc", &format!("handshake write error: {err}"));
        return;
    }

    if !reply.compatible {
        state.logger.warn(
            "daemon:ipc",
            &format!(
                "version skew detected: client(proto={}, ver={}) vs daemon(proto={}, ver={}); initiating graceful shutdown",
                req.protocol_version,
                req.binary_version,
                crate::PROTOCOL_VERSION,
                crate::BINARY_VERSION
            ),
        );
        state.request_shutdown();
        return;
    }

    loop {
        match read_frame::<_, IpcRequest>(&mut stream).await {
            Ok(Some(ipc_req)) => {
                let response = state.handle_rpc(ipc_req).await;
                if let Err(err) = write_frame(&mut stream, &response).await {
                    state
                        .logger
                        .warn("daemon:ipc", &format!("response write error: {err}"));
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                state
                    .logger
                    .warn("daemon:ipc", &format!("request read error: {err}"));
                break;
            }
        }
    }
}

/// Runs the persistent daemon in the foreground until shutdown signal or idle TTL.
///
/// Strictly writes zero output to `stdout`; all telemetry goes to rotating log files.
pub async fn run_foreground_daemon(config: DaemonConfig) -> Result<()> {
    let logger = FileLogger::new(config.log_dir.clone());
    logger.info(
        "daemon:start",
        &format!(
            "starting fastlsp daemon v{} (proto={}) on {}",
            crate::BINARY_VERSION,
            crate::PROTOCOL_VERSION,
            ipc_endpoint_display()
        ),
    );

    let (state, mut shutdown_rx) = DaemonState::new(config, logger.clone());

    // Periodic idle-TTL & per-child RSS watchdog.
    let watchdog_state = Arc::clone(&state);
    let mut watchdog_shutdown = shutdown_rx.clone();
    let watchdog_handle = tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    watchdog_state.run_watchdog_tick().await;
                }
                _ = watchdog_shutdown.changed() => {
                    if *watchdog_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    // Ctrl-C / SIGINT handler.
    let sig_state = Arc::clone(&state);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            sig_state
                .logger
                .info("daemon:signal", "received interrupt signal; shutting down");
            sig_state.request_shutdown();
        }
    });

    let serve_result = run_platform_accept_loop(Arc::clone(&state), &mut shutdown_rx).await;

    watchdog_handle.abort();
    state.shutdown_all_sessions().await;
    logger.info("daemon:stop", "fastlsp daemon exited cleanly");
    serve_result
}

#[cfg(windows)]
async fn run_platform_accept_loop(
    state: Arc<DaemonState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<()> {
    let mut server = crate::ipc::windows::create_pipe_server(true)?;
    loop {
        tokio::select! {
            res = server.connect() => {
                match res {
                    Ok(()) => {
                        let connected = server;
                        server = crate::ipc::windows::create_pipe_server(false)?;
                        let conn_state = Arc::clone(&state);
                        tokio::spawn(async move {
                            handle_connection(connected, conn_state).await;
                        });
                    }
                    Err(err) => {
                        state.logger.warn("daemon:pipe", &format!("pipe connect error: {err}"));
                        sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn run_platform_accept_loop(
    state: Arc<DaemonState>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Result<()> {
    let listener = crate::ipc::unix::bind_unix_server()?;
    loop {
        tokio::select! {
            res = listener.accept() => {
                match res {
                    Ok((stream, _addr)) => {
                        let conn_state = Arc::clone(&state);
                        tokio::spawn(async move {
                            handle_connection(stream, conn_state).await;
                        });
                    }
                    Err(err) => {
                        state.logger.warn("daemon:unix", &format!("accept error: {err}"));
                        sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    let _ = fs::remove_file(crate::ipc::unix::socket_path());
    Ok(())
}

/// Sends a single RPC request over IPC to the persistent daemon without invoking
/// a one-shot in-process fallback on `SandboxFallback`.
///
/// Long-lived processes (such as `fastlsp mcp`) use this so they can maintain a
/// warm single-workspace in-process `DaemonState` if OS sandboxing blocks IPC.
pub async fn send_daemon_request_ipc_only(
    method: &str,
    params: Value,
    auto_start: bool,
) -> Result<Value> {
    match send_over_ipc(method, params.clone()).await {
        Ok(val) => Ok(val),
        Err(FastLspError::SandboxFallback(msg)) => Err(FastLspError::SandboxFallback(msg)),
        Err(FastLspError::VersionSkew { .. }) if auto_start => {
            // Wait briefly for the outdated daemon to finish graceful shutdown, then respawn.
            sleep(Duration::from_millis(200)).await;
            ensure_daemon_started().await?;
            send_over_ipc(method, params).await
        }
        Err(_) if auto_start => {
            ensure_daemon_started().await?;
            send_over_ipc(method, params).await
        }
        Err(err) => Err(err),
    }
}

/// Sends a single RPC request from the thin CLI shim to the persistent daemon.
///
/// Automatically handles:
/// - Lazy background daemon startup with atomic startup lock (when `auto_start` is true).
/// - Graceful daemon restart and retry on protocol/binary version skew.
/// - Transparent in-process sandbox fallback if IPC returns `EACCES` / `EPERM` / `ERROR_ACCESS_DENIED`.
pub async fn send_daemon_request(method: &str, params: Value, auto_start: bool) -> Result<Value> {
    match send_daemon_request_ipc_only(method, params.clone(), auto_start).await {
        Ok(val) => Ok(val),
        Err(FastLspError::SandboxFallback(_)) => execute_in_process_fallback(method, params).await,
        Err(err) => Err(err),
    }
}

/// Asks a running daemon to shut down. Returns `false` when none was running.
pub async fn stop_daemon_if_running() -> bool {
    // A daemon of another version shuts itself down on the failed handshake.
    matches!(
        send_daemon_request("daemon/shutdown", json!({}), false).await,
        Ok(_) | Err(FastLspError::VersionSkew { .. })
    )
}

/// Queries running daemon status without auto-starting a daemon.
pub async fn query_daemon_status_if_running() -> Option<Value> {
    send_over_ipc("daemon/status", json!({})).await.ok()
}

async fn send_over_ipc(method: &str, params: Value) -> Result<Value> {
    #[cfg(windows)]
    let mut stream = crate::ipc::windows::connect_pipe_client().await?;
    #[cfg(unix)]
    let mut stream = crate::ipc::unix::connect_unix_client().await?;

    let hs_req = HandshakeRequest::current();
    write_frame(&mut stream, &hs_req).await?;
    let hs_resp: HandshakeResponse = read_frame(&mut stream).await?.ok_or_else(|| {
        FastLspError::Protocol("daemon closed stream during handshake".to_string())
    })?;

    if !hs_resp.compatible || hs_resp.action == HandshakeAction::RestartRequired {
        return Err(FastLspError::VersionSkew {
            daemon_protocol: hs_resp.protocol_version,
            daemon_version: hs_resp.binary_version,
            client_protocol: crate::PROTOCOL_VERSION,
            client_version: crate::BINARY_VERSION.to_string(),
        });
    }

    let req = IpcRequest {
        id: 1,
        method: method.to_string(),
        params,
    };
    write_frame(&mut stream, &req).await?;
    let resp: IpcResponse = read_frame(&mut stream).await?.ok_or_else(|| {
        FastLspError::Protocol("daemon closed stream before response".to_string())
    })?;

    if let Some(err) = resp.error {
        return Err(FastLspError::Protocol(format!(
            "daemon error ({}): {}",
            err.code, err.message
        )));
    }

    Ok(resp.result.unwrap_or(Value::Null))
}

async fn ensure_daemon_started() -> Result<()> {
    #[cfg(windows)]
    let _guard = crate::ipc::windows::StartupMutex::acquire()?;
    #[cfg(unix)]
    let _guard = crate::ipc::unix::StartupLock::acquire()?;

    // Re-check after acquiring startup lock in case another process just launched it.
    if send_over_ipc("daemon/status", json!({})).await.is_ok() {
        return Ok(());
    }

    let exe = std::env::current_exe()?;
    #[cfg(windows)]
    {
        crate::ipc::windows::spawn_detached_daemon(&exe)?;
    }
    #[cfg(not(windows))]
    {
        use std::process::Stdio;
        let mut cmd = std::process::Command::new(exe);
        cmd.args(["daemon", "--foreground"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn()?;
    }

    for _ in 0..40 {
        sleep(Duration::from_millis(50)).await;
        if send_over_ipc("daemon/status", json!({})).await.is_ok() {
            return Ok(());
        }
    }

    Err(FastLspError::DaemonUnavailable(
        "timed out waiting for background fastlsp daemon to accept connections".to_string(),
    ))
}

async fn execute_in_process_fallback(method: &str, params: Value) -> Result<Value> {
    let (state, _rx) = DaemonState::new(DaemonConfig::default(), FileLogger::noop());
    let resp = state
        .handle_rpc(IpcRequest {
            id: 1,
            method: method.to_string(),
            params,
        })
        .await;
    state.shutdown_all_sessions().await;

    if let Some(err) = resp.error {
        return Err(FastLspError::Protocol(err.message));
    }
    Ok(resp.result.unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_lru_evicts_least_recently_used_above_capacity() {
        let mut lru = WorkspaceLru::new(DEFAULT_MAX_WORKSPACES);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(2);
        let t3 = t0 + Duration::from_secs(3);
        let t4 = t0 + Duration::from_secs(4);

        assert!(lru.touch("ws-a", t0).is_none());
        assert!(lru.touch("ws-b", t1).is_none());
        assert!(lru.touch("ws-c", t2).is_none());
        // Refresh ws-a so ws-b becomes the oldest
        assert!(lru.touch("ws-a", t3).is_none());

        let evicted = lru.touch("ws-d", t4);
        assert_eq!(evicted, Some("ws-b"));
        assert_eq!(lru.len(), 3);
    }

    #[test]
    fn workspace_lru_evicts_idle_entries_after_ttl() {
        let mut lru = WorkspaceLru::new(3);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(10 * 60);
        let t2 = t0 + Duration::from_secs(16 * 60);

        lru.touch("old-ws", t0);
        lru.touch("fresh-ws", t1);

        let expired = lru.evict_idle(t2, DEFAULT_IDLE_TTL);
        assert_eq!(expired, vec!["old-ws"]);
        assert_eq!(lru.len(), 1);
    }

    #[test]
    fn idle_timeout_env_parsing_defaults_and_clamps() {
        assert_eq!(parse_idle_timeout_secs(None), DEFAULT_IDLE_TTL);
        assert_eq!(parse_idle_timeout_secs(Some("")), DEFAULT_IDLE_TTL);
        assert_eq!(parse_idle_timeout_secs(Some("   ")), DEFAULT_IDLE_TTL);
        assert_eq!(parse_idle_timeout_secs(Some("invalid")), DEFAULT_IDLE_TTL);
        assert_eq!(parse_idle_timeout_secs(Some("-50")), DEFAULT_IDLE_TTL);

        // Clamps below minimum to MIN_IDLE_TIMEOUT_SECS (30s)
        assert_eq!(
            parse_idle_timeout_secs(Some("0")),
            Duration::from_secs(MIN_IDLE_TIMEOUT_SECS)
        );
        assert_eq!(
            parse_idle_timeout_secs(Some("5")),
            Duration::from_secs(MIN_IDLE_TIMEOUT_SECS)
        );

        // Accepts in-range values verbatim
        assert_eq!(
            parse_idle_timeout_secs(Some("120")),
            Duration::from_secs(120)
        );
        assert_eq!(
            parse_idle_timeout_secs(Some(" 600 ")),
            Duration::from_secs(600)
        );

        // Clamps above maximum to MAX_IDLE_TIMEOUT_SECS (86400s)
        assert_eq!(
            parse_idle_timeout_secs(Some("9999999")),
            Duration::from_secs(MAX_IDLE_TIMEOUT_SECS)
        );
    }

    #[test]
    fn daemon_file_confinement_rejects_traversal_and_outside_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let valid = ws.join("src").join("main.rs");
        fs::write(&valid, "fn main() {}").unwrap();
        let secret = outside.join("secret.rs");
        fs::write(&secret, "fn secret() {}").unwrap();

        let confined = confine_daemon_file_path(&valid, Some(&ws)).unwrap();
        assert_eq!(confined, fs::canonicalize(&valid).unwrap());

        let err_out = confine_daemon_file_path(&secret, Some(&ws)).unwrap_err();
        assert!(matches!(err_out, FastLspError::SecurityPolicy(_)));

        let err_rel =
            confine_daemon_file_path(Path::new("../../etc/passwd"), Some(&ws)).unwrap_err();
        assert!(matches!(err_rel, FastLspError::SecurityPolicy(_)));

        let err_no_root =
            confine_daemon_file_path(Path::new("../outside/secret.rs"), None).unwrap_err();
        assert!(matches!(err_no_root, FastLspError::SecurityPolicy(_)));
    }
}
