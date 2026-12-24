use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::daemon::root::Language;
use crate::error::{FastLspError, Result};
use crate::lsp::uri::path_to_uri;

/// LSP `FileChangeType` numeric codes for `workspace/didChangeWatchedFiles`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum FileChangeType {
    Created = 1,
    Changed = 2,
    Deleted = 3,
}

/// Normalized watched-file event forwarded to an active language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedFileEvent {
    pub path: PathBuf,
    pub uri: String,
    pub change_type: FileChangeType,
}

/// Snapshot of a tracked document's on-disk metadata and LSP document version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSnapshot {
    pub mtime: SystemTime,
    pub size: u64,
    pub version: i32,
    /// Diagnostics store revision observed just before this version was sent.
    pub push_baseline: u64,
    /// When this version was sent to the language server.
    pub sent_at: Instant,
}

/// Action required to bring a language server's view of a file up to date with disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    Open {
        uri: String,
        language_id: String,
        version: i32,
        text: String,
    },
    Change {
        uri: String,
        version: i32,
        text: String,
    },
    Unchanged {
        uri: String,
        version: i32,
    },
}

/// A computed `SyncAction` plus the disk metadata to record once it has been sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSync {
    pub action: SyncAction,
    path: PathBuf,
    mtime: SystemTime,
    size: u64,
}

impl PendingSync {
    /// Modification time of the file content being synced.
    pub fn mtime(&self) -> SystemTime {
        self.mtime
    }
}

/// Tracks open documents via disk `mtime` and file `size` diffing so the daemon
/// emits `textDocument/didOpen` or `textDocument/didChange` only when needed.
///
/// `diff_file` never changes the tracked state. Callers send the returned action and
/// then `commit` it, so content the server never received is not recorded as synced.
#[derive(Debug, Default)]
pub struct DocumentSyncState {
    snapshots: HashMap<PathBuf, FileSnapshot>,
}

impl DocumentSyncState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Computes whether `path` needs `didOpen`, `didChange`, or is already synced.
    pub fn diff_file(&self, path: &Path, language: Language) -> Result<PendingSync> {
        let path = fs::canonicalize(path)?;
        let meta = fs::metadata(&path)?;
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let size = meta.len();
        let uri = path_to_uri(&path)?;

        let action = match self.snapshots.get(&path) {
            Some(prev) if prev.mtime == mtime && prev.size == size => SyncAction::Unchanged {
                uri,
                version: prev.version,
            },
            Some(prev) => SyncAction::Change {
                uri,
                version: prev.version.saturating_add(1),
                text: fs::read_to_string(&path)?,
            },
            None => SyncAction::Open {
                uri,
                language_id: language.lsp_language_id(&path).to_string(),
                version: 1,
                text: fs::read_to_string(&path)?,
            },
        };

        Ok(PendingSync {
            action,
            path,
            mtime,
            size,
        })
    }

    /// Records `pending` after its action was delivered and returns the current snapshot.
    /// `push_baseline` is the diagnostics store revision read before sending.
    pub fn commit(&mut self, pending: PendingSync, push_baseline: u64) -> FileSnapshot {
        let version = match pending.action {
            SyncAction::Open { version, .. } | SyncAction::Change { version, .. } => version,
            SyncAction::Unchanged { version, .. } => {
                if let Some(existing) = self.snapshots.get(&pending.path) {
                    return *existing;
                }
                version
            }
        };
        let snapshot = FileSnapshot {
            mtime: pending.mtime,
            size: pending.size,
            version,
            push_baseline,
            sent_at: Instant::now(),
        };
        self.snapshots.insert(pending.path, snapshot);
        snapshot
    }

    /// Returns tracked documents that no longer exist on disk.
    pub fn deleted_files(&self) -> Vec<PathBuf> {
        self.snapshots
            .keys()
            .filter(|path| {
                fs::metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
            .cloned()
            .collect()
    }

    /// Stops tracking `path`, so a later sync opens it again.
    pub fn forget(&mut self, path: &Path) {
        self.snapshots.remove(path);
    }

    /// Returns the number of currently tracked documents.
    pub fn tracked_count(&self) -> usize {
        self.snapshots.len()
    }
}

/// Filesystem watcher wrapping `notify::RecommendedWatcher` that emits
/// LSP-compatible `WatchedFileEvent` items over an async channel.
pub struct WorkspaceWatcher {
    _watcher: RecommendedWatcher,
    rx: mpsc::UnboundedReceiver<WatchedFileEvent>,
}

impl WorkspaceWatcher {
    /// Starts watching `root` recursively for file create/modify/delete events.
    pub fn watch(root: &Path) -> Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            let Some(change_type) = map_event_kind(&event.kind) else {
                return;
            };
            for path in event.paths {
                if should_ignore_watched_path(&path) {
                    continue;
                }
                if let Ok(uri) = path_to_uri(&path) {
                    let _ = tx.send(WatchedFileEvent {
                        path,
                        uri,
                        change_type,
                    });
                }
            }
        })
        .map_err(|e| FastLspError::Protocol(format!("failed to initialize file watcher: {e}")))?;

        watcher
            .watch(root, RecursiveMode::Recursive)
            .map_err(|e| FastLspError::Protocol(format!("failed to watch workspace root: {e}")))?;

        Ok(Self {
            _watcher: watcher,
            rx,
        })
    }

    /// Drains all currently queued watched file events without blocking.
    pub fn drain_pending(&mut self) -> Vec<WatchedFileEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

fn map_event_kind(kind: &EventKind) -> Option<FileChangeType> {
    match kind {
        EventKind::Create(_) => Some(FileChangeType::Created),
        EventKind::Modify(_) => Some(FileChangeType::Changed),
        EventKind::Remove(_) => Some(FileChangeType::Deleted),
        _ => None,
    }
}

fn should_ignore_watched_path(path: &Path) -> bool {
    const IGNORED_DIRS: &[&str] = &[
        ".git",
        "node_modules",
        "target",
        ".venv",
        "venv",
        "__pycache__",
        "dist",
        "build",
        ".next",
    ];
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| IGNORED_DIRS.contains(&s))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_file_transitions_open_unchanged_change() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::new();
        let first = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(first.action, SyncAction::Open { version: 1, .. }));
        let opened = sync.commit(first, 7);

        let second = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(
            second.action,
            SyncAction::Unchanged { version: 1, .. }
        ));
        // Committing a no-op keeps the baseline of the version the server has.
        assert_eq!(sync.commit(second, 99), opened);

        fs::write(&file, "fn main() { println!(\"changed\"); }\n").unwrap();
        let third = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(
            third.action,
            SyncAction::Change { version: 2, .. }
        ));
        assert_eq!(sync.commit(third, 9).push_baseline, 9);
    }

    #[test]
    fn uncommitted_sync_is_retried_instead_of_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::new();
        // A failed `didOpen` never commits, so the next attempt is still an open.
        sync.diff_file(&file, Language::Rust).unwrap();
        assert_eq!(sync.tracked_count(), 0);
        let open = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(open.action, SyncAction::Open { version: 1, .. }));
        sync.commit(open, 0);

        // A failed `didChange` is likewise resent with the same version and content.
        fs::write(&file, "fn main() { todo!() }\n").unwrap();
        let lost = sync.diff_file(&file, Language::Rust).unwrap();
        let retried = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(lost.action, SyncAction::Change { version: 2, .. }));
        assert_eq!(lost, retried);
    }

    #[test]
    fn deleted_files_are_reported_until_forgotten() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::new();
        let open = sync.diff_file(&file, Language::Rust).unwrap();
        sync.commit(open, 0);
        assert!(sync.deleted_files().is_empty());

        fs::remove_file(&file).unwrap();
        let deleted = sync.deleted_files();
        assert_eq!(deleted.len(), 1);
        sync.forget(&deleted[0]);
        assert_eq!(sync.tracked_count(), 0);
    }
}
