use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{watch, Mutex as AsyncMutex, OnceCell, Semaphore};
use tokio::time::{interval, sleep, timeout};

use crate::daemon::logger::{default_log_dir, FileLogger};
use crate::daemon::registry::{
    default_global_config_path, load_global_config, parse_repo_config, resolve_server, RepoConfig,
};
use crate::daemon::root::{
    confine_path_to_workspace, is_path_within_root, resolve_workspace, resolve_workspace_root,
    GitHeadWatcher, Language, WorkspaceKey,
};
use crate::daemon::sync::{
    DocumentSyncState, FileChangeType, FileSnapshot, SyncAction, WorkspaceWatcher,
    DEFAULT_MAX_OPEN_DOCUMENTS,
};
use crate::error::{FastLspError, Result};
use crate::ipc::{
    evaluate_handshake, ipc_endpoint_display, process_rss_bytes, read_frame, write_frame,
    HandshakeAction, HandshakeRequest, IpcRequest, IpcResponse,
};
use crate::lsp::client::LspClient;
use crate::lsp::diagnostics::MAX_DIAGNOSTICS_CAP;
use crate::lsp::encoding::Position;
use crate::lsp::fuzzy::locate_symbol_1based;
use crate::lsp::settle::{DiagnosticsTarget, DiagnosticsWait};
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

/// Maximum number of requests handled at the same time for one client connection.
const MAX_CONNECTION_REQUESTS: usize = 32;

/// Time granted to open connections to deliver their last responses on shutdown.
const CONNECTION_DRAIN_LIMIT: Duration = Duration::from_secs(1);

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
    /// Documents kept open per language server before the least recently used is closed.
    pub max_open_documents: usize,
    pub idle_ttl: Duration,
    pub max_child_rss_bytes: u64,
    pub log_dir: PathBuf,
    pub diagnostics_wait: DiagnosticsWait,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            max_workspaces: DEFAULT_MAX_WORKSPACES,
            max_open_documents: DEFAULT_MAX_OPEN_DOCUMENTS,
            idle_ttl: resolve_idle_timeout_from_env(),
            max_child_rss_bytes: DEFAULT_MAX_CHILD_RSS_BYTES,
            log_dir: default_log_dir(),
            diagnostics_wait: DiagnosticsWait::default(),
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

/// A running language server together with everything needed to keep it in sync.
///
/// Sessions are shared by concurrent requests. Only document synchronization takes a lock,
/// and only the one of the session concerned.
struct WorkspaceSession {
    client: Arc<LspClient>,
    preset_id: String,
    watcher: Option<WorkspaceWatcher>,
    /// Records the branch the server was started on.
    git_head: Option<GitHeadWatcher>,
    /// Held while sending document notifications, so concurrent requests cannot reorder
    /// them or observe a version before the server has received it.
    documents: AsyncMutex<DocumentSyncState>,
}

impl WorkspaceSession {
    /// Returns why this session can no longer be used, if that is the case.
    fn stale_reason(&self) -> Option<String> {
        // Never serve results cached by a process that no longer exists.
        if !self.client.is_alive() {
            return Some("language server exited".to_string());
        }
        if self
            .watcher
            .as_ref()
            .is_some_and(WorkspaceWatcher::overflowed)
        {
            return Some("too many files changed to report them one by one".to_string());
        }
        // Compare against the branch at startup without updating it, so that every
        // concurrent request notices the switch.
        let switch = self.git_head.clone()?.check_changed()?;
        Some(format!(
            "branch switched from {} to {}",
            switch.previous, switch.current
        ))
    }

    fn take_watched_events(&self) -> Vec<(String, FileChangeType)> {
        self.watcher
            .iter()
            .flat_map(WorkspaceWatcher::drain_pending)
            .map(|event| (event.uri, event.change_type))
            .collect()
    }

    /// Sends `didClose` for `path` and forgets the document and its diagnostics.
    async fn close_document(&self, documents: &mut DocumentSyncState, path: &Path) -> Result<()> {
        let uri = path_to_uri(path)?;
        self.client.did_close(&uri).await?;
        documents.forget(path);
        if let Ok(mut store) = self.client.diagnostics_store().lock() {
            store.clear_uri(&uri);
        }
        Ok(())
    }

    /// Closes tracked documents that were deleted from disk.
    async fn close_deleted(&self, documents: &mut DocumentSyncState) -> Result<()> {
        for path in documents.deleted_files() {
            self.close_document(documents, &path).await?;
        }
        Ok(())
    }
}

/// Place of one workspace in the pool.
///
/// The cell is filled by the first request for the workspace while concurrent ones wait for
/// its outcome, so a server is never started twice. A failed start is shared with those
/// waiting and then removed from the pool, which lets later requests try again.
type SessionSlot = OnceCell<std::result::Result<Arc<WorkspaceSession>, Arc<FastLspError>>>;

fn ready_session(slot: &SessionSlot) -> Option<&Arc<WorkspaceSession>> {
    slot.get().and_then(|outcome| outcome.as_ref().ok())
}

/// Bookkeeping of all sessions. Its lock only guards lookups and is never held while
/// waiting for a language server or the disk.
struct SessionPool {
    slots: HashMap<WorkspaceKey, Arc<SessionSlot>>,
    /// Use order of the sessions that finished starting.
    lru: WorkspaceLru<WorkspaceKey>,
    /// Set on shutdown, after which no session is started anymore.
    closed: bool,
}

impl SessionPool {
    fn new(max_workspaces: usize) -> Self {
        Self {
            slots: HashMap::new(),
            lru: WorkspaceLru::new(max_workspaces),
            closed: false,
        }
    }

    fn remove(&mut self, key: &WorkspaceKey) -> Option<Arc<WorkspaceSession>> {
        self.lru.remove(key);
        ready_session(&*self.slots.remove(key)?).cloned()
    }

    /// Returns true while `slot` has not been removed or replaced.
    fn is_current(&self, key: &WorkspaceKey, slot: &Arc<SessionSlot>) -> bool {
        self.slots
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
    }

    fn ready(&self) -> Vec<(WorkspaceKey, Arc<WorkspaceSession>)> {
        self.slots
            .iter()
            .filter_map(|(key, slot)| Some((key.clone(), Arc::clone(ready_session(slot)?))))
            .collect()
    }

    /// Removes every session whose language server process is gone.
    fn take_dead(&mut self) -> Vec<(WorkspaceKey, Arc<WorkspaceSession>)> {
        let mut dead = self.ready();
        dead.retain(|(_, session)| !session.client.is_alive());
        for (key, _) in &dead {
            self.remove(key);
        }
        dead
    }

    /// Drops slots left empty by requests that were cancelled while starting a server.
    fn drop_abandoned(&mut self) {
        self.slots
            .retain(|_, slot| slot.initialized() || Arc::strong_count(slot) > 1);
    }
}

/// A document the language server has received, ready to be queried.
struct SyncedDocument {
    client: Arc<LspClient>,
    path: PathBuf,
    uri: String,
    /// Content read while syncing, or `None` when the document was already up to date.
    text: Option<String>,
    snapshot: FileSnapshot,
}

impl SyncedDocument {
    /// Returns the document content, reading the file only if syncing did not.
    fn take_text(&mut self) -> Result<String> {
        match self.text.take() {
            Some(text) => Ok(text),
            None => Ok(fs::read_to_string(&self.path)?),
        }
    }
}

/// Shared daemon state handling multi-workspace LSP routing, watchdogs, and shutdown.
pub struct DaemonState {
    config: DaemonConfig,
    logger: FileLogger,
    started_at: Instant,
    last_activity: Mutex<Instant>,
    pool: Mutex<SessionPool>,
    shutdown_tx: watch::Sender<bool>,
    connections_accepted: AtomicU64,
    open_connections: watch::Sender<usize>,
    #[cfg(windows)]
    job_object: Option<Arc<crate::ipc::windows::ChildJobObject>>,
}

/// Locks daemon bookkeeping, which every critical section leaves in a consistent state.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shuts down replaced sessions in the background.
fn retire_sessions(sessions: impl IntoIterator<Item = Arc<WorkspaceSession>>) {
    for session in sessions {
        tokio::spawn(async move { session.client.shutdown().await });
    }
}

/// Counts a client connection as open until its last response has been written.
struct ConnectionGuard(Arc<DaemonState>);

impl ConnectionGuard {
    fn new(state: Arc<DaemonState>) -> Self {
        state.connections_accepted.fetch_add(1, Ordering::Relaxed);
        state.open_connections.send_modify(|open| *open += 1);
        Self(state)
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.open_connections.send_modify(|open| *open -= 1);
    }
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
            pool: Mutex::new(SessionPool::new(config.max_workspaces)),
            config,
            logger,
            started_at: now,
            last_activity: Mutex::new(now),
            shutdown_tx,
            connections_accepted: AtomicU64::new(0),
            open_connections: watch::Sender::new(0),
            #[cfg(windows)]
            job_object,
        });
        (state, shutdown_rx)
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    fn record_activity(&self) {
        *lock(&self.last_activity) = Instant::now();
    }

    /// Gracefully shuts down every active child language server and refuses to start more.
    pub async fn shutdown_all_sessions(&self) {
        let slots = {
            let mut pool = lock(&self.pool);
            pool.closed = true;
            pool.lru = WorkspaceLru::new(self.config.max_workspaces);
            std::mem::take(&mut pool.slots)
        };
        // A server that is still starting is shut down by the request that starts it.
        let shutdowns: Vec<_> = slots
            .values()
            .filter_map(|slot| ready_session(slot).cloned())
            .map(|session| tokio::spawn(async move { session.client.shutdown().await }))
            .collect();
        for shutdown in shutdowns {
            let _ = shutdown.await;
        }
    }

    /// Waits up to `limit` for open connections to deliver their last responses.
    async fn drain_connections(&self, limit: Duration) {
        let mut open = self.open_connections.subscribe();
        let _ = timeout(limit, open.wait_for(|open| *open == 0)).await;
    }

    fn run_watchdog_tick(&self) {
        let now = Instant::now();
        let mut evicted: Vec<(WorkspaceKey, Arc<WorkspaceSession>, String)> = Vec::new();

        let sessions = {
            let mut pool = lock(&self.pool);
            pool.drop_abandoned();

            // 1. Evict workspaces exceeding idle TTL (default 15 minutes).
            for key in pool.lru.evict_idle(now, self.config.idle_ttl) {
                if let Some(session) = pool.remove(&key) {
                    evicted.push((key, session, "idle TTL expired".to_string()));
                }
            }

            // 2. Drop sessions whose language server exited on its own.
            for (key, session) in pool.take_dead() {
                evicted.push((key, session, "language server exited".to_string()));
            }
            pool.ready()
        };

        // 3. Per-child RSS watchdog check.
        for (key, session) in sessions {
            let Some(pid) = session.client.child_pid() else {
                continue;
            };
            let Some(rss) = process_rss_bytes(pid) else {
                continue;
            };
            if rss > self.config.max_child_rss_bytes && self.remove_session(&key, &session) {
                let reason = format!(
                    "child PID {pid} RSS ({} MB) exceeded limit ({} MB)",
                    rss / (1024 * 1024),
                    self.config.max_child_rss_bytes / (1024 * 1024)
                );
                evicted.push((key, session, reason));
            }
        }

        // 4. Shutdown daemon itself if completely idle for TTL with zero active sessions.
        let idle_for = now.saturating_duration_since(*lock(&self.last_activity));
        if idle_for >= self.config.idle_ttl && lock(&self.pool).slots.is_empty() {
            self.logger
                .info("daemon:watchdog", "daemon idle TTL reached; shutting down");
            self.request_shutdown();
        }

        for (key, session, reason) in evicted {
            self.logger.warn(
                "daemon:watchdog",
                &format!(
                    "evicting workspace {} ({:?}): {reason}",
                    key.manifest_root.display(),
                    key.language
                ),
            );
            retire_sessions([session]);
        }
    }

    /// Ensures a language server session is warm for `file_path`, enforces strict
    /// workspace path confinement, and synchronizes disk edits and watched file events.
    async fn ensure_synced_file(
        &self,
        file_path: &Path,
        workspace_root: Option<&Path>,
    ) -> Result<SyncedDocument> {
        let canonical_file = match confine_daemon_file_path(file_path, workspace_root) {
            Err(FastLspError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                // The requested file is gone, and a server may still have it open.
                self.close_deleted_documents();
                return Err(FastLspError::Io(err));
            }
            other => other?,
        };
        let key = resolve_workspace(&canonical_file)?;
        if !is_path_within_root(&canonical_file, &key.manifest_root) {
            return Err(FastLspError::SecurityPolicy(format!(
                "path '{}' resolves outside resolved workspace manifest root '{}'",
                file_path.display(),
                key.manifest_root.display()
            )));
        }

        let session = self.acquire_session(&key).await?;
        let client = Arc::clone(&session.client);

        let mut documents = session.documents.lock().await;
        client
            .did_change_watched_files(&session.take_watched_events())
            .await?;
        session.close_deleted(&mut documents).await?;

        // The session may cover several languages, so go by the file itself.
        let language = Language::from_path(&canonical_file)?;
        let pending = documents.diff_file(&canonical_file, language)?;
        for path in documents.excess_documents(&pending) {
            session.close_document(&mut documents, &path).await?;
        }
        let push_baseline = client
            .diagnostics_store()
            .lock()
            .map_err(|_| FastLspError::Protocol("diagnostics store lock poisoned".to_string()))?
            .revision();
        let uri = match &pending.action {
            SyncAction::Open {
                uri,
                language_id,
                version,
                text,
            } => {
                client.did_open(uri, language_id, *version, text).await?;
                uri.clone()
            }
            SyncAction::Change { uri, version, text } => {
                client.did_change(uri, *version, text).await?;
                uri.clone()
            }
            SyncAction::Unchanged { uri, .. } => uri.clone(),
        };
        let snapshot = documents.commit(&pending, push_baseline);
        if let SyncAction::Change { uri, text, .. } = &pending.action {
            // Synced content always comes from disk. Without the save notification,
            // servers that run a compiler on save would keep reporting its old results.
            // Opening a document needs none: those servers run it once on startup anyway.
            client.did_save(uri, text).await?;
        }
        drop(documents);

        Ok(SyncedDocument {
            client,
            path: canonical_file,
            uri,
            text: pending.into_text(),
            snapshot,
        })
    }

    /// Returns the warm session for `key`, starting one when there is none, its process
    /// died, or it can no longer be kept in sync.
    ///
    /// Concurrent requests for the same workspace share a single start, while requests for
    /// other workspaces are never held up by it.
    async fn acquire_session(&self, key: &WorkspaceKey) -> Result<Arc<WorkspaceSession>> {
        loop {
            let slot = {
                let mut pool = lock(&self.pool);
                if pool.closed {
                    return Err(FastLspError::DaemonUnavailable(
                        "the daemon is shutting down".to_string(),
                    ));
                }
                Arc::clone(pool.slots.entry(key.clone()).or_default())
            };

            let was_ready = slot.initialized();
            let mut started_here = false;
            let outcome = slot
                .get_or_init(|| {
                    started_here = true;
                    async {
                        self.start_session(key)
                            .await
                            .map(Arc::new)
                            .map_err(Arc::new)
                    }
                })
                .await;
            let session = match outcome {
                Ok(session) => session,
                Err(err) => {
                    self.remove_slot(key, &slot);
                    if was_ready {
                        // This failure belongs to an earlier request.
                        continue;
                    }
                    return Err(FastLspError::SessionStart(Arc::clone(err)));
                }
            };

            // A server that dies right after its start is left to the retry limit of the
            // request, or a broken one would be started over and over here.
            if let Some(reason) = was_ready.then(|| session.stale_reason()).flatten() {
                if self.remove_slot(key, &slot) {
                    self.logger.warn(
                        "daemon:session",
                        &format!(
                            "restarting language server for {} ({:?}): {reason}",
                            key.manifest_root.display(),
                            key.language
                        ),
                    );
                    retire_sessions([Arc::clone(session)]);
                }
                continue;
            }

            let evicted = {
                let mut pool = lock(&self.pool);
                if !pool.is_current(key, &slot) {
                    drop(pool);
                    // Removed in the meantime. Whoever removes a slot also shuts down its
                    // session, unless the server was still starting at that point.
                    if started_here {
                        retire_sessions([Arc::clone(session)]);
                    }
                    continue;
                }
                pool.lru
                    .touch(key.clone(), Instant::now())
                    .and_then(|key| pool.remove(&key).map(|session| (key, session)))
            };
            if let Some((evicted_key, evicted_session)) = evicted {
                self.logger.info(
                    "daemon:lru",
                    &format!(
                        "evicted LRU workspace {} ({:?})",
                        evicted_key.manifest_root.display(),
                        evicted_key.language
                    ),
                );
                retire_sessions([evicted_session]);
            }
            return Ok(Arc::clone(session));
        }
    }

    /// Removes `slot` from the pool. Returns false if it had already been removed.
    fn remove_slot(&self, key: &WorkspaceKey, slot: &Arc<SessionSlot>) -> bool {
        let mut pool = lock(&self.pool);
        let current = pool.is_current(key, slot);
        if current {
            pool.remove(key);
        }
        current
    }

    /// Removes `session` from the pool. Returns false if it had already been removed.
    fn remove_session(&self, key: &WorkspaceKey, session: &Arc<WorkspaceSession>) -> bool {
        let mut pool = lock(&self.pool);
        let current = pool
            .slots
            .get(key)
            .and_then(|slot| ready_session(slot))
            .is_some_and(|current| Arc::ptr_eq(current, session));
        if current {
            pool.remove(key);
        }
        current
    }

    async fn start_session(&self, key: &WorkspaceKey) -> Result<WorkspaceSession> {
        // Reading configuration and probing for servers block, the latter even runs
        // `rust-analyzer --version`, so keep them away from the threads serving requests.
        let (language, root) = (key.language, key.manifest_root.clone());
        let (resolved, git_head, diagnostics_root) = run_blocking(move || {
            let global_cfg = load_global_config(&default_global_config_path())?;
            let repo_cfg = load_repo_config_if_present(&root, &global_cfg)?;
            let resolved = resolve_server(language, &root, &global_cfg, repo_cfg.as_ref())?;
            // Servers may load the project around a package, e.g. a whole Cargo workspace.
            let diagnostics_root = resolve_workspace_root(&root)?;
            Ok((
                resolved,
                GitHeadWatcher::for_workspace(&root),
                diagnostics_root,
            ))
        })
        .await?;

        // Watch from the start: files may change while the server is loading them. Setting
        // up the watcher walks the whole tree on some platforms.
        let root = key.manifest_root.clone();
        let watcher = tokio::task::spawn_blocking(move || WorkspaceWatcher::watch(&root).ok());
        // The server itself has to be started from a long-lived runtime thread, because
        // Linux ties its life to the thread that spawned it.
        let client = LspClient::spawn_and_initialize(
            &resolved,
            &key.manifest_root,
            &diagnostics_root,
            key.language,
            self.logger.clone(),
        )
        .await?;

        #[cfg(windows)]
        if let (Some(job), Some(pid)) = (&self.job_object, client.child_pid()) {
            if let Err(err) = job.assign_pid(pid) {
                self.logger.warn(
                    "daemon:job",
                    &format!("failed to assign child PID {pid} to Win32 Job Object: {err}"),
                );
            }
        }

        Ok(WorkspaceSession {
            client: Arc::new(client),
            preset_id: resolved.preset_id,
            watcher: watcher.await.unwrap_or_default(),
            git_head,
            documents: AsyncMutex::new(DocumentSyncState::with_max_open(
                self.config.max_open_documents,
            )),
        })
    }

    /// Closes documents deleted from disk in every live session. Runs in the background so
    /// that the caller does not wait for sessions of other workspaces.
    fn close_deleted_documents(&self) {
        let sessions = lock(&self.pool).ready();
        for (_, session) in sessions {
            let logger = self.logger.clone();
            tokio::spawn(async move {
                let mut documents = session.documents.lock().await;
                if let Err(err) = session.close_deleted(&mut documents).await {
                    logger.warn(
                        "daemon:sync",
                        &format!("failed to close deleted documents: {err}"),
                    );
                }
            });
        }
    }

    pub async fn handle_rpc(self: &Arc<Self>, req: IpcRequest) -> IpcResponse {
        self.record_activity();
        let id = req.id;

        let mut outcome = self.dispatch_rpc(&req).await;
        if let Err(FastLspError::ServerExited(reason)) = &outcome {
            // The server died while handling the request. Retry once on a new session;
            // a second death is most likely caused by the request itself.
            self.logger.warn(
                "daemon:rpc",
                &format!("retrying {} on a new session: {reason}", req.method),
            );
            outcome = self.dispatch_rpc(&req).await;
        }

        match outcome {
            Ok(val) => IpcResponse::ok(id, val),
            Err(err) => IpcResponse::err(id, -32000, err.to_string()),
        }
    }

    async fn dispatch_rpc(&self, req: &IpcRequest) -> Result<Value> {
        match req.method.as_str() {
            "daemon/status" => Ok(self.rpc_status()),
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
        }
    }

    fn rpc_status(&self) -> Value {
        let (dead, sessions) = {
            let mut pool = lock(&self.pool);
            (pool.take_dead(), pool.ready())
        };
        retire_sessions(dead.into_iter().map(|(_, session)| session));
        let active: Vec<ActiveWorkspaceInfo> = sessions
            .into_iter()
            .map(|(key, session)| {
                let pid = session.client.child_pid();
                ActiveWorkspaceInfo {
                    manifest_root: key.manifest_root.display().to_string(),
                    language: key.language.config_key().to_string(),
                    preset: session.preset_id.clone(),
                    readiness: format!("{:?}", session.client.readiness()).to_lowercase(),
                    pid,
                    rss_bytes: pid.and_then(process_rss_bytes),
                }
            })
            .collect();

        json!({
            "pid": std::process::id(),
            "rss_bytes": process_rss_bytes(std::process::id()),
            "binary_version": crate::BINARY_VERSION,
            "protocol_version": crate::PROTOCOL_VERSION,
            "uptime_secs": self.started_at.elapsed().as_secs(),
            "connections_accepted": self.connections_accepted.load(Ordering::Relaxed),
            "ipc_endpoint": ipc_endpoint_display(),
            "log_file": self.logger.log_file_path().map(|p| p.display().to_string()),
            "max_workspaces": self.config.max_workspaces,
            "idle_ttl_secs": self.config.idle_ttl.as_secs(),
            "active_workspaces": active
        })
    }

    async fn rpc_check(&self, params: &Value) -> Result<Value> {
        let workspace_wide = params
            .get("workspace_wide")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let SyncedDocument {
            client,
            uri,
            snapshot,
            ..
        } = self.sync_requested_file(params).await?;

        let target = DiagnosticsTarget {
            uri: &uri,
            version: snapshot.version,
            push_baseline: snapshot.push_baseline,
            sent_at: snapshot.sent_at,
            workspace_wide,
        };
        let indexing = client
            .settle_diagnostics(&target, &self.config.diagnostics_wait)
            .await?;

        let target_uri = (!workspace_wide).then_some(uri.as_str());
        let mut summary = client
            .diagnostics_store()
            .lock()
            .map_err(|_| FastLspError::Protocol("diagnostics store lock poisoned".to_string()))?
            .query(target_uri, MAX_DIAGNOSTICS_CAP);
        summary.indexing = indexing;

        Ok(serde_json::to_value(summary)?)
    }

    async fn rpc_impact(&self, params: &Value) -> Result<Value> {
        let symbol = required_str_param(params, "symbol")?;
        let mut document = self.sync_requested_file(params).await?;
        let pos = locate_requested_symbol(params, symbol, &document.take_text()?)?;

        let refs = document.client.references(&document.uri, pos, true).await?;
        Ok(json!({
            "uri": document.uri,
            "symbol": symbol,
            "position": pos,
            "references": refs
        }))
    }

    async fn rpc_context(&self, params: &Value) -> Result<Value> {
        let symbol = required_str_param(params, "symbol")?;
        let mut document = self.sync_requested_file(params).await?;
        let pos = locate_requested_symbol(params, symbol, &document.take_text()?)?;

        let SyncedDocument { client, uri, .. } = document;
        let hover = null_unless_exited(client.hover(&uri, pos).await)?;
        let definition = null_unless_exited(client.definition(&uri, pos).await)?;
        Ok(json!({
            "uri": uri,
            "symbol": symbol,
            "position": pos,
            "hover": hover,
            "definition": definition
        }))
    }

    async fn rpc_outline(&self, params: &Value) -> Result<Value> {
        let SyncedDocument { client, uri, .. } = self.sync_requested_file(params).await?;
        let symbols = client.document_symbol(&uri).await?;
        Ok(json!({
            "uri": uri,
            "symbols": symbols
        }))
    }

    /// Syncs the file named by the `file` and `workspace_root` parameters.
    async fn sync_requested_file(&self, params: &Value) -> Result<SyncedDocument> {
        let file = required_str_param(params, "file")?;
        let workspace_root = optional_path_param(params, "workspace_root");
        self.ensure_synced_file(Path::new(file), workspace_root.as_deref())
            .await
    }
}

/// Finds `symbol` in `text`, honoring the optional one-based `line_hint` parameter.
fn locate_requested_symbol(params: &Value, symbol: &str, text: &str) -> Result<Position> {
    let line_hint = params
        .get("line_hint")
        .or_else(|| params.get("line"))
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let located = locate_symbol_1based(text, symbol, line_hint).ok_or_else(|| {
        let file = params["file"].as_str().unwrap_or_default();
        FastLspError::Protocol(format!("symbol '{symbol}' not found in {file}"))
    })?;
    Ok(Position {
        line: located.line,
        character: located.utf16_col,
    })
}

/// Runs blocking file system or process work on the thread pool meant for it.
async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| FastLspError::Protocol(format!("background task failed: {err}")))?
}

/// Treats a failed optional lookup as absent, but reports the death of the server so the
/// request can be retried on a new session.
fn null_unless_exited(result: Result<Value>) -> Result<Value> {
    match result {
        Err(FastLspError::ServerExited(reason)) => Err(FastLspError::ServerExited(reason)),
        other => Ok(other.unwrap_or(Value::Null)),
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

/// Serves one client. Requests are handled concurrently, and each response is written as
/// soon as it is ready, so clients have to match responses by request id.
async fn handle_connection<S>(mut stream: S, state: Arc<DaemonState>)
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let guard = Arc::new(ConnectionGuard::new(Arc::clone(&state)));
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

    if req.binary_version != crate::BINARY_VERSION || !reply.compatible {
        state.logger.warn(
            "daemon:ipc",
            &format!(
                "version skew: client(proto={}, ver={}) vs daemon(proto={}, ver={}); {}",
                req.protocol_version,
                req.binary_version,
                crate::PROTOCOL_VERSION,
                crate::BINARY_VERSION,
                match reply.action {
                    HandshakeAction::Accepted => "serving older client",
                    HandshakeAction::RestartRequired => "shutting down for newer client",
                    HandshakeAction::ClientOutdated => "rejecting incompatible older client",
                }
            ),
        );
    }
    if reply.action == HandshakeAction::RestartRequired {
        state.request_shutdown();
    }
    if !reply.compatible {
        return;
    }

    let mut shutdown = state.shutdown_tx.subscribe();
    let (mut reader, writer) = tokio::io::split(stream);
    let writer = Arc::new(AsyncMutex::new(writer));
    let permits = Arc::new(Semaphore::new(MAX_CONNECTION_REQUESTS));
    loop {
        // Leaves further requests in the pipe while the client has too many in flight.
        let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
            break;
        };
        let request = tokio::select! {
            request = read_frame::<_, IpcRequest>(&mut reader) => request,
            // Clients may keep idle connections open; closing them makes the clients
            // reconnect to the next daemon. Responses in flight are still delivered.
            _ = shutdown.wait_for(|stop| *stop) => break,
        };
        let request = match request {
            Ok(Some(request)) => request,
            Ok(None) => break,
            Err(err) => {
                state
                    .logger
                    .warn("daemon:ipc", &format!("request read error: {err}"));
                break;
            }
        };

        let state = Arc::clone(&state);
        let writer = Arc::clone(&writer);
        let guard = Arc::clone(&guard);
        tokio::spawn(async move {
            let response = state.handle_rpc(request).await;
            let written = write_frame(&mut *writer.lock().await, &response).await;
            if let Err(err) = written {
                state
                    .logger
                    .warn("daemon:ipc", &format!("response write error: {err}"));
            }
            drop((permit, writer, guard));
        });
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
                    watchdog_state.run_watchdog_tick();
                }
                _ = watchdog_shutdown.changed() => {
                    if *watchdog_shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });

    // Ctrl-C handler, plus SIGTERM and SIGHUP on Unix.
    #[cfg(unix)]
    let mut signals = crate::ipc::unix::ShutdownSignals::register()?;
    let sig_state = Arc::clone(&state);
    tokio::spawn(async move {
        #[cfg(unix)]
        let name = signals.recv().await;
        #[cfg(not(unix))]
        let name = match tokio::signal::ctrl_c().await {
            Ok(()) => "Ctrl-C",
            Err(_) => return,
        };
        sig_state
            .logger
            .info("daemon:signal", &format!("received {name}; shutting down"));
        sig_state.request_shutdown();
    });

    let serve_result = run_platform_accept_loop(Arc::clone(&state), &mut shutdown_rx).await;

    watchdog_handle.abort();
    state.shutdown_all_sessions().await;
    state.drain_connections(CONNECTION_DRAIN_LIMIT).await;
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
    let server = crate::ipc::unix::UnixServer::bind()?;
    loop {
        tokio::select! {
            res = server.accept() => {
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
    Ok(())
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
