//! A single language server session and how it is started.

use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::Mutex as AsyncMutex;

use super::DaemonState;
use crate::daemon::registry::{
    default_global_config_path, load_global_config, parse_repo_config, resolve_server,
    GlobalConfig, RepoConfig, SearchPath,
};
use crate::daemon::root::{
    cargo_workspace_root, resolve_workspace_root, GitHeadWatcher, Language, WorkspaceKey,
};
use crate::daemon::sync::{DocumentSyncState, FileChangeType, SyncAction, WorkspaceWatcher};
use crate::error::{DaemonError, Result};
use crate::lsp::client::LspClient;
use crate::lsp::uri::path_to_uri;

/// A running language server together with everything needed to keep it in sync.
///
/// Sessions are shared by concurrent requests. Only document synchronization takes a lock,
/// and only the one of the session concerned.
pub(super) struct WorkspaceSession {
    pub(super) client: Arc<LspClient>,
    pub(super) preset_id: String,
    pub(super) executable: PathBuf,
    watcher: Option<WorkspaceWatcher>,
    /// Records the branch the server was started on.
    git_head: Option<GitHeadWatcher>,
    /// Held while sending document notifications, so concurrent requests cannot reorder
    /// them or observe a version before the server has received it.
    pub(super) documents: AsyncMutex<DocumentSyncState>,
    /// Number of [`SessionLease`]s.
    leases: AtomicUsize,
}

/// Use of a session by one request. The session is not evicted until all of them are dropped.
pub(super) struct SessionLease(Arc<WorkspaceSession>);

impl SessionLease {
    /// Must only be called for a session in the pool while holding the lock of the pool.
    pub(super) fn new(session: &Arc<WorkspaceSession>) -> Self {
        session.leases.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(session))
    }
}

impl Deref for SessionLease {
    type Target = WorkspaceSession;

    fn deref(&self) -> &WorkspaceSession {
        &self.0
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        self.0.leases.fetch_sub(1, Ordering::SeqCst);
    }
}

impl WorkspaceSession {
    /// Returns true while any request is using this session.
    pub(super) fn is_in_use(&self) -> bool {
        self.leases.load(Ordering::SeqCst) > 0
    }

    /// Returns why this session can no longer be used, if that is the case.
    pub(super) fn stale_reason(&self) -> Option<String> {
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

    pub(super) fn take_watched_events(&self) -> Vec<(String, FileChangeType)> {
        self.watcher
            .iter()
            .flat_map(WorkspaceWatcher::drain_pending)
            .map(|event| (event.uri, event.change_type))
            .collect()
    }

    /// Returns true if changes of files that are not open are noticed.
    pub(super) fn watches_files(&self) -> bool {
        self.watcher.is_some()
    }

    /// Returns true if files changed that the server has not been told about yet.
    pub(super) fn has_unsent_changes(&self) -> bool {
        self.watcher
            .as_ref()
            .is_some_and(|watcher| watcher.has_relevant_changes() || watcher.overflowed())
    }

    /// Sends `didClose` for `path` and forgets the document and its diagnostics.
    pub(super) async fn close_document(
        &self,
        documents: &mut DocumentSyncState,
        path: &Path,
    ) -> Result<()> {
        let uri = path_to_uri(path)?;
        self.client.did_close(&uri).await?;
        documents.forget(path);
        if let Ok(mut store) = self.client.lock_diagnostics() {
            store.clear_uri(&uri);
        }
        Ok(())
    }

    /// Closes tracked documents that were deleted from disk.
    pub(super) async fn close_deleted(&self, documents: &mut DocumentSyncState) -> Result<()> {
        for path in documents.deleted_files() {
            self.close_document(documents, &path).await?;
            documents.note_change();
        }
        Ok(())
    }

    /// Sends the new content of open documents other than `requested` that changed on disk.
    pub(super) async fn update_other_documents(
        &self,
        documents: &mut DocumentSyncState,
        requested: &Path,
    ) -> Result<()> {
        for path in documents.outdated_documents(requested) {
            let language = Language::from_path(&path)?;
            let Ok(pending) = documents.diff_file(&path, language) else {
                // Deleted right now or no longer text. The server can read it from disk.
                self.close_document(documents, &path).await?;
                documents.note_change();
                continue;
            };
            if let SyncAction::Change { uri, version, text } = &pending.action {
                let push_baseline = self.client.lock_diagnostics()?.revision();
                self.client.did_change(uri, *version, text).await?;
                documents.note_change();
                documents.commit(&pending, push_baseline);
                self.client.did_save(uri, text).await?;
            }
        }
        Ok(())
    }
}

impl DaemonState {
    pub(super) async fn start_session(
        &self,
        key: &WorkspaceKey,
        client_path: Option<&str>,
    ) -> Result<WorkspaceSession> {
        // Reading configuration and probing for servers block, the latter even runs
        // `rust-analyzer --version`, so keep them away from the threads serving requests.
        let (language, root) = (key.language, key.manifest_root.clone());
        let search = SearchPath::from_env(client_path);
        let (resolved, git_head, diagnostics_root) = run_blocking(move || {
            let global_cfg = load_global_config(&default_global_config_path())?;
            let repo_cfg = load_repo_config_if_present(&root, &global_cfg)?;
            let resolved =
                resolve_server(language, &root, &global_cfg, repo_cfg.as_ref(), &search)?;
            // Servers may load the project around a package, e.g. a whole Cargo workspace.
            let diagnostics_root = resolve_workspace_root(&root)?;
            Ok((
                resolved,
                GitHeadWatcher::for_workspace(&root),
                diagnostics_root,
            ))
        })
        .await?;
        self.logger.info(
            "daemon:session",
            &format!(
                "starting {} for {}: {} (found in {})",
                resolved.preset_id,
                key.manifest_root.display(),
                resolved.executable.display(),
                resolved.source.label()
            ),
        );

        // Watch from the start: files may change while the server is loading them. Setting
        // up the watcher walks the whole tree on some platforms.
        let root = match key.language {
            // The server loads all packages of the workspace, wherever it is started.
            Language::Rust => cargo_workspace_root(&key.manifest_root),
            _ => key.manifest_root.clone(),
        };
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

        Ok(WorkspaceSession {
            client: Arc::new(client),
            preset_id: resolved.preset_id,
            executable: resolved.executable,
            watcher: watcher.await.unwrap_or_default(),
            git_head,
            documents: AsyncMutex::new(DocumentSyncState::with_max_open(
                self.config.max_open_documents,
            )),
            leases: AtomicUsize::new(0),
        })
    }
}

/// Runs blocking file system or process work on the thread pool meant for it.
async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(DaemonError::BackgroundTask)?
}

fn load_repo_config_if_present(
    manifest_root: &Path,
    global: &GlobalConfig,
) -> Result<Option<RepoConfig>> {
    let repo_file = manifest_root.join("fastlsp.toml");
    if !repo_file.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&repo_file)?;
    Ok(Some(parse_repo_config(&raw, global)?))
}
