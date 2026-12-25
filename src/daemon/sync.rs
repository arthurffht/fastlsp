use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

use crate::daemon::root::Language;
use crate::error::{FastLspError, Result};
use crate::lsp::uri::path_to_uri;

/// Default maximum number of documents kept open in one language server.
pub const DEFAULT_MAX_OPEN_DOCUMENTS: usize = 128;

/// Maximum number of distinct changed paths remembered between two requests.
pub const MAX_PENDING_WATCHED_PATHS: usize = 8192;

/// Leading bytes searched for a NUL, which source code does not contain but nearly every binary
/// format does.
const BINARY_PROBE_BYTES: usize = 8192;

/// Reads a source file, which has to be UTF-8 text because LSP cannot transfer anything else.
pub fn read_source_text(path: &Path) -> Result<String> {
    let bytes = fs::read(path).map_err(|err| FastLspError::file_access(path, err))?;
    if bytes.iter().take(BINARY_PROBE_BYTES).any(|byte| *byte == 0) {
        return Err(FastLspError::NotText(path.to_path_buf()));
    }
    String::from_utf8(bytes).map_err(|_| FastLspError::NotText(path.to_path_buf()))
}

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
    /// Returns the file content read for this sync, or `None` when the document was
    /// unchanged and nothing had to be read.
    pub fn into_text(self) -> Option<String> {
        match self.action {
            SyncAction::Open { text, .. } | SyncAction::Change { text, .. } => Some(text),
            SyncAction::Unchanged { .. } => None,
        }
    }
}

#[derive(Debug)]
struct TrackedDocument {
    snapshot: FileSnapshot,
    /// Value of the use counter when the document was last requested.
    last_used: u64,
}

/// Tracks open documents via disk `mtime` and file `size` diffing so the daemon
/// emits `textDocument/didOpen` or `textDocument/didChange` only when needed.
///
/// `diff_file` never changes the tracked state. Callers send the returned action and
/// then `commit` it, so content the server never received is not recorded as synced.
///
/// At most `max_open` documents should stay open. Before opening another one, callers
/// close and `forget` the documents returned by `excess_documents`.
#[derive(Debug)]
pub struct DocumentSyncState {
    documents: HashMap<PathBuf, TrackedDocument>,
    max_open: usize,
    uses: u64,
}

impl Default for DocumentSyncState {
    fn default() -> Self {
        Self::with_max_open(DEFAULT_MAX_OPEN_DOCUMENTS)
    }
}

impl DocumentSyncState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_open(max_open: usize) -> Self {
        Self {
            documents: HashMap::new(),
            max_open: max_open.max(1),
            uses: 0,
        }
    }

    /// Computes whether `path` needs `didOpen`, `didChange`, or is already synced.
    ///
    /// The file is read at most once: its content travels in the returned action.
    pub fn diff_file(&self, path: &Path, language: Language) -> Result<PendingSync> {
        let path = fs::canonicalize(path)?;
        let meta = fs::metadata(&path)?;
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let size = meta.len();
        let uri = path_to_uri(&path)?;

        let action = match self.documents.get(&path).map(|doc| doc.snapshot) {
            Some(prev) if prev.mtime == mtime && prev.size == size => SyncAction::Unchanged {
                uri,
                version: prev.version,
            },
            Some(prev) => SyncAction::Change {
                uri,
                version: prev.version.saturating_add(1),
                text: read_source_text(&path)?,
            },
            None => SyncAction::Open {
                uri,
                language_id: language.lsp_language_id(&path).to_string(),
                version: 1,
                text: read_source_text(&path)?,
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
    pub fn commit(&mut self, pending: &PendingSync, push_baseline: u64) -> FileSnapshot {
        self.uses += 1;
        let version = match pending.action {
            SyncAction::Open { version, .. } | SyncAction::Change { version, .. } => version,
            SyncAction::Unchanged { version, .. } => {
                if let Some(existing) = self.documents.get_mut(&pending.path) {
                    existing.last_used = self.uses;
                    return existing.snapshot;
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
        let document = TrackedDocument {
            snapshot,
            last_used: self.uses,
        };
        self.documents.insert(pending.path.clone(), document);
        snapshot
    }

    /// Returns the least recently used documents to close so that `pending` can be sent
    /// without exceeding the limit. Empty unless `pending` opens a document.
    pub fn excess_documents(&self, pending: &PendingSync) -> Vec<PathBuf> {
        if !matches!(pending.action, SyncAction::Open { .. }) {
            return Vec::new();
        }
        let excess = (self.documents.len() + 1).saturating_sub(self.max_open);
        if excess == 0 {
            return Vec::new();
        }
        let mut by_use: Vec<_> = self
            .documents
            .iter()
            .map(|(path, doc)| (doc.last_used, path))
            .collect();
        by_use.sort_unstable();
        by_use
            .into_iter()
            .take(excess)
            .map(|(_, path)| path.clone())
            .collect()
    }

    /// Returns tracked documents that no longer exist on disk.
    pub fn deleted_files(&self) -> Vec<PathBuf> {
        self.documents
            .keys()
            .filter(|path| {
                fs::metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            })
            .cloned()
            .collect()
    }

    /// Stops tracking `path`, so a later sync opens it again.
    pub fn forget(&mut self, path: &Path) {
        self.documents.remove(path);
    }

    #[cfg(test)]
    fn tracked_count(&self) -> usize {
        self.documents.len()
    }
}

/// Bounded set of changed paths, keeping one net change per path.
#[derive(Debug)]
struct PendingChanges {
    by_path: BTreeMap<PathBuf, NetChange>,
    capacity: usize,
    overflowed: bool,
}

#[derive(Debug, Clone, Copy)]
struct NetChange {
    /// The first event was a creation, so the path is new since the last drain.
    is_new: bool,
    /// The latest event was a deletion.
    is_gone: bool,
}

impl NetChange {
    fn change_type(self) -> FileChangeType {
        match (self.is_new, self.is_gone) {
            // Reported even for a new path: some platforms announce replacing an existing
            // file as a creation, and deleting an unknown file is harmless.
            (_, true) => FileChangeType::Deleted,
            (true, false) => FileChangeType::Created,
            (false, false) => FileChangeType::Changed,
        }
    }
}

impl PendingChanges {
    fn new(capacity: usize) -> Self {
        Self {
            by_path: BTreeMap::new(),
            capacity,
            overflowed: false,
        }
    }

    fn record(&mut self, path: PathBuf, change_type: FileChangeType) {
        if self.overflowed {
            return;
        }
        let is_gone = change_type == FileChangeType::Deleted;
        if let Some(change) = self.by_path.get_mut(&path) {
            change.is_gone = is_gone;
        } else if self.by_path.len() < self.capacity {
            let is_new = change_type == FileChangeType::Created;
            self.by_path.insert(path, NetChange { is_new, is_gone });
        } else {
            // An incomplete list is useless, so do not keep the memory either.
            self.overflowed = true;
            self.by_path = BTreeMap::new();
        }
    }
}

/// Filesystem watcher wrapping `notify::RecommendedWatcher` that collects LSP-compatible
/// `WatchedFileEvent` items until the next request forwards them.
///
/// Repeated changes of a path are merged, and the number of remembered paths is bounded,
/// so a workspace that nobody queries cannot accumulate events without limit.
pub struct WorkspaceWatcher {
    _watcher: RecommendedWatcher,
    pending: Arc<Mutex<PendingChanges>>,
}

impl WorkspaceWatcher {
    /// Starts watching `root` recursively for file create/modify/delete events.
    pub fn watch(root: &Path) -> Result<Self> {
        Self::with_capacity(root, MAX_PENDING_WATCHED_PATHS)
    }

    fn with_capacity(root: &Path, capacity: usize) -> Result<Self> {
        let pending = Arc::new(Mutex::new(PendingChanges::new(capacity)));
        let sink = Arc::clone(&pending);
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            let Some(change_type) = map_event_kind(&event.kind) else {
                return;
            };
            let mut pending = lock(&sink);
            for path in event.paths {
                if !should_ignore_watched_path(&path) {
                    pending.record(path, change_type);
                }
            }
        })
        .map_err(|e| FastLspError::Protocol(format!("failed to initialize file watcher: {e}")))?;

        watcher
            .watch(root, RecursiveMode::Recursive)
            .map_err(|e| FastLspError::Protocol(format!("failed to watch workspace root: {e}")))?;

        Ok(Self {
            _watcher: watcher,
            pending,
        })
    }

    /// Takes the net change of every path touched since the last call, ordered by path.
    pub fn drain_pending(&self) -> Vec<WatchedFileEvent> {
        let changes = std::mem::take(&mut lock(&self.pending).by_path);
        changes
            .into_iter()
            .filter_map(|(path, change)| {
                Some(WatchedFileEvent {
                    uri: path_to_uri(&path).ok()?,
                    path,
                    change_type: change.change_type(),
                })
            })
            .collect()
    }

    /// Returns true once more paths changed than can be remembered. The language server
    /// can then no longer be told what changed and has to load the workspace again.
    pub fn overflowed(&self) -> bool {
        lock(&self.pending).overflowed
    }
}

fn lock(pending: &Mutex<PendingChanges>) -> MutexGuard<'_, PendingChanges> {
    // Every update leaves the set consistent, so a panic elsewhere does not matter.
    pending.lock().unwrap_or_else(PoisonError::into_inner)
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
    fn only_utf8_text_is_read_as_source() {
        let tmp = tempfile::tempdir().unwrap();
        let read = |name: &str, content: &[u8]| {
            let path = tmp.path().join(name);
            fs::write(&path, content).unwrap();
            read_source_text(&path)
        };
        assert_eq!(read("utf8.py", "# café\n".as_bytes()).unwrap(), "# café\n");
        assert_eq!(read("empty.py", b"").unwrap(), "");
        for (name, content) in [
            ("latin1.py", b"# caf\xe9\n".as_slice()),
            ("utf16.py", b"\xff\xfe#\0\n\0"),
            ("binary.ts", b"G\0\x11"),
        ] {
            let err = read(name, content).unwrap_err();
            assert!(matches!(err, FastLspError::NotText(_)), "{name}: {err}");
            assert!(err.to_string().contains(name), "{err}");
        }
        let err = read_source_text(&tmp.path().join("gone.py")).unwrap_err();
        assert!(matches!(err, FastLspError::FileNotFound(_)), "{err}");
    }

    #[test]
    fn diff_file_transitions_open_unchanged_change() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut sync = DocumentSyncState::new();
        let first = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(first.action, SyncAction::Open { version: 1, .. }));
        let opened = sync.commit(&first, 7);
        // The content is handed on instead of being read again.
        assert_eq!(first.into_text().as_deref(), Some("fn main() {}\n"));

        let second = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(
            second.action,
            SyncAction::Unchanged { version: 1, .. }
        ));
        // Committing a no-op keeps the baseline of the version the server has.
        assert_eq!(sync.commit(&second, 99), opened);
        assert_eq!(second.into_text(), None);

        fs::write(&file, "fn main() { println!(\"changed\"); }\n").unwrap();
        let third = sync.diff_file(&file, Language::Rust).unwrap();
        assert!(matches!(
            third.action,
            SyncAction::Change { version: 2, .. }
        ));
        assert_eq!(sync.commit(&third, 9).push_baseline, 9);
    }

    #[test]
    fn least_recently_used_documents_make_room_for_new_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let file = |name: &str| {
            let path = root.join(name);
            fs::write(&path, "fn main() {}\n").unwrap();
            path
        };
        let (a, b, c) = (file("a.rs"), file("b.rs"), file("c.rs"));

        let mut sync = DocumentSyncState::with_max_open(2);
        for path in [&a, &b, &a] {
            let pending = sync.diff_file(path, Language::Rust).unwrap();
            assert!(sync.excess_documents(&pending).is_empty());
            sync.commit(&pending, 0);
        }

        // `a` was used after `b`, although it was opened first.
        let pending = sync.diff_file(&c, Language::Rust).unwrap();
        assert_eq!(sync.excess_documents(&pending), vec![b.clone()]);
        sync.forget(&b);
        sync.commit(&pending, 0);
        assert_eq!(sync.tracked_count(), 2);

        // An evicted document is opened from scratch.
        let reopened = sync.diff_file(&b, Language::Rust).unwrap();
        assert!(matches!(
            reopened.action,
            SyncAction::Open { version: 1, .. }
        ));
        assert_eq!(sync.excess_documents(&reopened), vec![a]);
    }

    #[test]
    fn pending_changes_keep_one_net_change_per_path() {
        use FileChangeType::{Changed, Created, Deleted};
        let net = |events: &[FileChangeType]| {
            let mut pending = PendingChanges::new(4);
            for event in events {
                pending.record(PathBuf::from("a.rs"), *event);
            }
            assert_eq!(pending.by_path.len(), 1);
            pending.by_path[Path::new("a.rs")].change_type()
        };
        assert_eq!(net(&[Changed, Changed, Changed]), Changed);
        assert_eq!(net(&[Created, Changed, Changed]), Created);
        assert_eq!(net(&[Created, Deleted, Created]), Created);
        assert_eq!(net(&[Changed, Deleted]), Deleted);
        assert_eq!(net(&[Created, Deleted]), Deleted);
        // Replacing a file by deleting and creating it again is a change of its content.
        assert_eq!(net(&[Deleted, Created]), Changed);
    }

    #[test]
    fn pending_changes_are_bounded_and_report_overflow() {
        let mut pending = PendingChanges::new(2);
        for _ in 0..100 {
            pending.record(PathBuf::from("a.rs"), FileChangeType::Changed);
            pending.record(PathBuf::from("b.rs"), FileChangeType::Changed);
        }
        assert_eq!(pending.by_path.len(), 2);
        assert!(!pending.overflowed);

        for i in 0..100 {
            pending.record(PathBuf::from(format!("{i}.rs")), FileChangeType::Changed);
        }
        assert!(pending.overflowed);
        assert!(pending.by_path.is_empty());
    }

    #[test]
    fn watcher_collects_real_events_until_drained() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let watcher = WorkspaceWatcher::with_capacity(&root, 8).unwrap();
        let wait_for = |what: &str, done: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + std::time::Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };

        let file = root.join("lib.rs");
        fs::write(&file, "pub fn a() {}\n").unwrap();
        wait_for("event", &mut || {
            watcher.drain_pending().iter().any(|ev| ev.path == file)
        });

        for i in 0..20 {
            fs::write(root.join(format!("{i}.rs")), "").unwrap();
        }
        wait_for("overflow", &mut || watcher.overflowed());
        assert!(watcher.drain_pending().is_empty());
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
        sync.commit(&open, 0);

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
        sync.commit(&open, 0);
        assert!(sync.deleted_files().is_empty());

        fs::remove_file(&file).unwrap();
        let deleted = sync.deleted_files();
        assert_eq!(deleted.len(), 1);
        sync.forget(&deleted[0]);
        assert_eq!(sync.tracked_count(), 0);
    }
}
