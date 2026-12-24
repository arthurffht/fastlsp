//! On-disk ledger and its append-only journal.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
#[cfg(windows)]
use std::time::Duration;

use super::ledger::{
    now_unix_ms, CallRecord, StatsLedger, ToolStats, WorkspaceBaseline, MAX_RECENT_CALLS,
    STATS_LEDGER_VERSION,
};
use super::workspace::normalize_display_path;
use crate::error::{FastLspError, Result};

/// Journal size at which recorded calls are folded into the ledger, a few hundred calls.
const MAX_JOURNAL_BYTES: u64 = 64 * 1024;

/// Environment variable override for the local stats file path (useful for isolated tests).
pub const STATS_PATH_ENV: &str = "FASTLSP_STATS_PATH";

/// Process-local mutex serializing read-modify-write updates to the stats ledger.
static LEDGER_LOCK: Mutex<()> = Mutex::new(());

/// Monotonic counter for unique atomic temporary filenames within a process.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolves the platform-standard local data path for `stats.json`, honoring `FASTLSP_STATS_PATH`.
///
/// - Env override: `$FASTLSP_STATS_PATH`
/// - Windows: `%LOCALAPPDATA%\fastlsp\stats.json`
/// - macOS: `~/Library/Application Support/fastlsp/stats.json`
/// - Linux / other Unix: `$XDG_DATA_HOME/fastlsp/stats.json` or `~/.local/share/fastlsp/stats.json`
pub fn default_stats_path() -> PathBuf {
    if let Ok(override_path) = std::env::var(STATS_PATH_ENV) {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    #[cfg(windows)]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            if !local_app_data.is_empty() {
                return PathBuf::from(local_app_data)
                    .join("fastlsp")
                    .join("stats.json");
            }
        }
        std::env::temp_dir().join("fastlsp").join("stats.json")
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("fastlsp")
                    .join("stats.json");
            }
        }
        std::env::temp_dir().join("fastlsp").join("stats.json")
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg_data) = std::env::var("XDG_DATA_HOME") {
            if !xdg_data.is_empty() {
                return PathBuf::from(xdg_data).join("fastlsp").join("stats.json");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("fastlsp")
                    .join("stats.json");
            }
        }
        std::env::temp_dir().join("fastlsp").join("stats.json")
    }
}

/// Loads the ledger from the default stats path (or returns a fresh empty ledger if absent).
pub fn load_default_ledger() -> Result<StatsLedger> {
    load_ledger_from(&default_stats_path())
}

/// Loads the ledger at `path` including the calls still waiting in its journal, returning a
/// fresh empty ledger if neither file exists.
pub fn load_ledger_from(path: &Path) -> Result<StatsLedger> {
    let pending = read_journal(&journal_path(path))?;
    load_with_pending(path, pending)
}

/// Loads the ledger file at `path` and applies `pending` calls in order.
fn load_with_pending(path: &Path, pending: Vec<CallRecord>) -> Result<StatsLedger> {
    let mut ledger = load_ledger_file(path)?;
    if let Some(first) = pending.first().filter(|_| ledger.total_calls == 0) {
        ledger.started_at_unix_ms = ledger.started_at_unix_ms.min(first.timestamp_unix_ms);
    }
    for record in pending {
        ledger.record(record);
    }
    Ok(ledger)
}

/// Path of the append-only journal that belongs to the ledger at `path`.
fn journal_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".pending");
    path.with_file_name(name)
}

/// Reads journaled calls, skipping lines cut short by a crash.
fn read_journal(journal: &Path) -> Result<Vec<CallRecord>> {
    match fs::read(journal) {
        Ok(raw) => Ok(raw
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err.into()),
    }
}

fn load_ledger_file(path: &Path) -> Result<StatsLedger> {
    if !path.is_file() {
        return Ok(StatsLedger::new(now_unix_ms()));
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(StatsLedger::new(now_unix_ms()));
    }
    let mut ledger: StatsLedger = serde_json::from_str(&raw)?;
    if ledger.version < STATS_LEDGER_VERSION {
        // v1 saved estimates cannot be recovered as measurements.
        ledger.version = STATS_LEDGER_VERSION;
        ledger.total_baseline_ms = 0;
        ledger.total_saved_ms = 0;
        ledger.comparable_output_bytes = 0;
        ledger.total_baseline_bytes = 0;
        ledger.total_tokens_saved = 0;
        for entry in ledger
            .by_tool
            .values_mut()
            .chain(ledger.by_language.values_mut())
        {
            entry.tokens_saved = 0;
            entry.time_saved_ms = 0;
        }
        for call in &mut ledger.recent_calls {
            call.saved_ms = None;
            call.raw_bytes = None;
            call.tokens_saved = 0;
            call.client = "Unknown".into();
        }
        if ledger.total_calls > 0 {
            ledger.by_client.insert(
                "Unknown".into(),
                ToolStats {
                    calls: ledger.total_calls,
                    duration_ms: ledger.total_duration_ms,
                    ..Default::default()
                },
            );
        }
    }
    ledger.unify_workspaces();
    ledger.normalize_clients();
    ledger.has_measured_baseline = !ledger.workspace_baselines.is_empty();
    while ledger.recent_calls.len() > MAX_RECENT_CALLS {
        ledger.recent_calls.pop_front();
    }
    Ok(ledger)
}

/// Atomically persists `ledger` to `path` via write-to-temp-file and rename in the same directory.
///
/// Readers always see a complete file. The data is deliberately not flushed to the device:
/// an `fsync` costs more than most semantic calls, and all that a power failure can lose
/// here is usage statistics.
pub fn save_ledger_atomic(path: &Path, ledger: &StatsLedger) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let mut payload = serde_json::to_vec(ledger)?;
    payload.push(b'\n');
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("stats.json");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{}", std::process::id(), seq));

    {
        let mut tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        tmp_file.write_all(&payload)?;
    }

    if let Err(err) = replace_file_atomic(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

fn replace_file_atomic(tmp_path: &Path, target: &Path) -> std::io::Result<()> {
    match fs::rename(tmp_path, target) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            #[cfg(windows)]
            {
                // Retry briefly for concurrent readers or Windows antivirus handles.
                for attempt in 0..5u64 {
                    std::thread::sleep(Duration::from_millis(5 * (attempt + 1)));
                    if fs::rename(tmp_path, target).is_ok() {
                        return Ok(());
                    }
                    if target.exists()
                        && fs::remove_file(target).is_ok()
                        && fs::rename(tmp_path, target).is_ok()
                    {
                        return Ok(());
                    }
                }
                Err(first_err)
            }
            #[cfg(not(windows))]
            {
                Err(first_err)
            }
        }
    }
}

/// Resets the ledger at the default path to a fresh empty state.
pub fn reset_default_ledger() -> Result<StatsLedger> {
    reset_ledger_at(&default_stats_path())
}

/// Resets the ledger at `path` to a fresh empty state and writes it atomically.
pub fn reset_ledger_at(path: &Path) -> Result<StatsLedger> {
    let _guard = LEDGER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match fs::remove_file(journal_path(path)) {
        Err(err) if err.kind() != ErrorKind::NotFound => return Err(err.into()),
        _ => {}
    }
    let fresh = StatsLedger::new(now_unix_ms());
    save_ledger_atomic(path, &fresh)?;
    Ok(fresh)
}

pub(crate) fn record_baseline(
    path: &Path,
    root: &Path,
    command: String,
    baseline_ms: u64,
) -> Result<()> {
    let _guard = LEDGER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Calls made before the baseline existed must not be compared with it.
    update_ledger(path, |ledger| {
        let timestamp_unix_ms = now_unix_ms();
        ledger.updated_at_unix_ms = timestamp_unix_ms;
        ledger.workspace_baselines.insert(
            normalize_display_path(root),
            WorkspaceBaseline {
                baseline_ms,
                command,
                timestamp_unix_ms,
            },
        );
        ledger.unify_workspaces();
        ledger.has_measured_baseline = true;
    })
}

/// Folds the journal into the ledger at `path`, applies `change`, and saves the result.
///
/// The journal is renamed first, so calls other processes record meanwhile start a new one.
fn update_ledger(path: &Path, change: impl FnOnce(&mut StatsLedger)) -> Result<()> {
    let journal = journal_path(path);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let claimed = journal.with_extension(format!("pending.{}.{seq}", std::process::id()));
    let has_pending = match fs::rename(&journal, &claimed) {
        Ok(()) => true,
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };

    let folded = read_journal(&claimed).and_then(|pending| {
        let mut ledger = match load_with_pending(path, pending.clone()) {
            // A damaged ledger cannot be recovered; start over instead of never recording again.
            Err(FastLspError::Json(_)) => {
                let mut fresh = StatsLedger::new(now_unix_ms());
                pending.into_iter().for_each(|record| fresh.record(record));
                fresh
            }
            loaded => loaded?,
        };
        change(&mut ledger);
        save_ledger_atomic(path, &ledger)
    });
    if has_pending {
        if folded.is_ok() {
            let _ = fs::remove_file(&claimed);
        } else if let Ok(raw) = fs::read(&claimed) {
            // Keep the calls for the next attempt.
            if append_to_file(&journal, &raw).is_ok() {
                let _ = fs::remove_file(&claimed);
            }
        }
    }
    folded
}

/// Appends `bytes` with a single write and returns the resulting file size.
fn append_to_file(path: &Path, bytes: &[u8]) -> std::io::Result<u64> {
    let open = || OpenOptions::new().append(true).create(true).open(path);
    let mut file = match open() {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            open()?
        }
        opened => opened?,
    };
    file.write_all(bytes)?;
    Ok(file.metadata()?.len())
}

/// Records a call for the ledger stored at `path`.
///
/// Only a line is appended to the journal. Rewriting the ledger on every call would also
/// mean reading back a file that was just modified, which on-access virus scanners make
/// slower than the rest of a warm call.
pub fn append_record_to(path: &Path, record: CallRecord) -> Result<()> {
    let mut line = serde_json::to_vec(&record)?;
    line.push(b'\n');
    let _guard = LEDGER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if append_to_file(&journal_path(path), &line)? >= MAX_JOURNAL_BYTES {
        // The call is recorded either way; a failed fold is retried by the next one.
        let _ = update_ledger(path, |_| {});
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::tests::sample_record;

    #[test]
    fn atomic_persistence_and_reload_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let stats_path = tmp.path().join("nested").join("stats.json");

        let rec1 = sample_record(1, "outline", "rust", 12);
        let rec2 = sample_record(2, "check", "rust", 28);
        append_record_to(&stats_path, rec1).unwrap();
        append_record_to(&stats_path, rec2).unwrap();

        let loaded = load_ledger_from(&stats_path).unwrap();
        assert_eq!(loaded.version, STATS_LEDGER_VERSION);
        assert_eq!(loaded.total_calls, 2);
        assert_eq!(loaded.total_duration_ms, 40);
        assert_eq!(loaded.recent_calls.len(), 2);
        assert_eq!(loaded.by_tool.get("outline").unwrap().calls, 1);
        assert_eq!(loaded.by_tool.get("check").unwrap().calls, 1);
        assert_eq!(loaded.by_language.get("rust").unwrap().calls, 2);

        // Ensure no stray temp files remain in the directory.
        let entries: Vec<_> = fs::read_dir(stats_path.parent().unwrap())
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn ledger_is_stored_compactly_and_reads_pretty_printed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stats.json");
        append_record_to(&path, sample_record(1, "check", "rust", 28)).unwrap();
        update_ledger(&path, |_| {}).unwrap();

        let raw = fs::read_to_string(&path).unwrap();
        assert_eq!(raw.lines().count(), 1, "expected compact JSON: {raw}");

        // Ledgers written by earlier releases are indented.
        let ledger = load_ledger_from(&path).unwrap();
        fs::write(&path, serde_json::to_vec_pretty(&ledger).unwrap()).unwrap();
        assert_eq!(load_ledger_from(&path).unwrap(), ledger);
        append_record_to(&path, sample_record(2, "check", "rust", 28)).unwrap();
        assert_eq!(load_ledger_from(&path).unwrap().total_calls, 2);
    }

    #[test]
    fn recording_leaves_the_ledger_alone_until_the_journal_is_full() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stats.json");
        let journal = journal_path(&path);
        reset_ledger_at(&path).unwrap();
        let untouched = fs::read(&path).unwrap();

        let mut calls = 0;
        loop {
            append_record_to(&path, sample_record(calls, "check", "rust", 5)).unwrap();
            calls += 1;
            if !journal.exists() {
                break;
            }
            assert_eq!(fs::read(&path).unwrap(), untouched);
            assert!(fs::metadata(&journal).unwrap().len() < MAX_JOURNAL_BYTES);
        }
        assert!(calls > 100, "folded after only {calls} calls");
        assert_eq!(load_ledger_file(&path).unwrap().total_calls, calls);

        // Nothing is lost or counted twice across the fold.
        append_record_to(&path, sample_record(calls, "check", "rust", 5)).unwrap();
        assert_eq!(load_ledger_from(&path).unwrap().total_calls, calls + 1);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
    }

    #[test]
    fn journal_survives_torn_lines_failed_folds_and_damaged_ledgers() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stats.json");
        let journal = journal_path(&path);
        append_record_to(&path, sample_record(1, "check", "rust", 5)).unwrap();
        append_to_file(&journal, b"{\"timestamp_unix_ms\":17\n").unwrap();
        append_record_to(&path, sample_record(2, "check", "rust", 5)).unwrap();
        let ledger = load_ledger_from(&path).unwrap();
        assert_eq!(ledger.total_calls, 2);
        assert_eq!(
            ledger.started_at_unix_ms,
            sample_record(1, "check", "rust", 5).timestamp_unix_ms
        );

        // A directory in place of the ledger makes saving fail.
        fs::create_dir_all(path.join("blocked")).unwrap();
        assert!(update_ledger(&path, |_| {}).is_err());
        fs::remove_dir_all(&path).unwrap();
        assert_eq!(load_ledger_from(&path).unwrap().total_calls, 2);

        fs::write(&path, "{ damaged").unwrap();
        update_ledger(&path, |_| {}).unwrap();
        assert_eq!(load_ledger_from(&path).unwrap().total_calls, 2);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn reset_clears_totals_and_persists_clean_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let stats_path = tmp.path().join("stats.json");
        append_record_to(&stats_path, sample_record(1, "impact", "python", 15)).unwrap();
        assert_eq!(load_ledger_from(&stats_path).unwrap().total_calls, 1);

        let cleared = reset_ledger_at(&stats_path).unwrap();
        assert_eq!(cleared.total_calls, 0);
        assert!(cleared.by_tool.is_empty());
        assert!(cleared.recent_calls.is_empty());

        let reloaded = load_ledger_from(&stats_path).unwrap();
        assert_eq!(reloaded.total_calls, 0);
    }

    #[test]
    fn migration_discards_estimates_but_keeps_measurements() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger");
        let mut old = StatsLedger::new(1);
        old.record(sample_record(1, "check", "rust", 12));
        let mut data = serde_json::to_value(old).unwrap();
        data["version"] = 1.into();
        data["total_time_saved_ms"] = 99.into();
        data["total_tokens_saved"] = 42.into();
        data["recent_calls"][0]
            .as_object_mut()
            .unwrap()
            .retain(|k, _| !matches!(k.as_str(), "raw_bytes" | "client" | "saved_ms"));
        fs::write(&path, data.to_string()).unwrap();
        let ledger = load_ledger_from(&path).unwrap();
        assert_eq!(
            (
                ledger.total_duration_ms,
                ledger.total_saved_ms,
                ledger.total_tokens_saved
            ),
            (12, 0, 0)
        );
        assert_eq!(ledger.recent_calls[0].client, "Unknown");
    }

    #[test]
    fn env_override_controls_default_stats_path() {
        let _guard = LEDGER_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prev = std::env::var_os(STATS_PATH_ENV);
        let custom = std::env::temp_dir().join("fastlsp-unit-test-stats.json");
        std::env::set_var(STATS_PATH_ENV, &custom);
        let resolved = default_stats_path();
        match prev {
            Some(v) => std::env::set_var(STATS_PATH_ENV, v),
            None => std::env::remove_var(STATS_PATH_ENV),
        }
        assert_eq!(resolved, custom);
    }
}
