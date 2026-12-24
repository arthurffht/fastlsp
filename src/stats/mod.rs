mod client;
pub use client::{detect_client, normalize_client_label};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::daemon::root::{
    canonicalize_best_effort, detect_git_worktree, resolve_workspace, Language,
};
use crate::error::{FastLspError, Result};
use crate::lsp::uri::strip_windows_verbatim_prefix;

/// Schema version for persisted `stats.json` files.
pub const STATS_LEDGER_VERSION: u32 = 2;

/// Maximum number of recent tool invocations kept in the rolling ring buffer.
pub const MAX_RECENT_CALLS: usize = 50;

/// Journal size at which recorded calls are folded into the ledger, a few hundred calls.
const MAX_JOURNAL_BYTES: u64 = 64 * 1024;

/// Environment variable override for the local stats file path (useful for isolated tests).
pub const STATS_PATH_ENV: &str = "FASTLSP_STATS_PATH";

/// Process-local mutex serializing read-modify-write updates to the stats ledger.
static LEDGER_LOCK: Mutex<()> = Mutex::new(());

/// Monotonic counter for unique atomic temporary filenames within a process.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Aggregated statistics for a single semantic tool (`check`, `impact`, `context`, `outline`, `hook`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStats {
    pub calls: u64,
    pub duration_ms: u64,
    pub time_saved_ms: u64,
    pub tokens_saved: u64,
}

pub type LanguageStats = ToolStats;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceBaseline {
    pub baseline_ms: u64,
    pub command: String,
    pub timestamp_unix_ms: u64,
}

/// Individual recorded semantic tool invocation stored in the recent-calls ring buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallRecord {
    pub timestamp_unix_ms: u64,
    pub tool: String,
    pub workspace: String,
    pub language: String,
    pub duration_ms: u64,
    #[serde(default)]
    pub saved_ms: Option<u64>,
    #[serde(default)]
    pub client: String,
    pub output_bytes: u64,
    #[serde(default)]
    pub raw_bytes: Option<u64>,
    pub tokens_saved: u64,
}

/// Local, zero-telemetry cumulative savings ledger persisted as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsLedger {
    pub version: u32,
    pub started_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    pub total_calls: u64,
    pub total_duration_ms: u64,
    pub total_baseline_ms: u64,
    #[serde(default)]
    pub total_saved_ms: u64,
    #[serde(default)]
    pub has_measured_baseline: bool,
    #[serde(default)]
    pub workspace_baselines: BTreeMap<String, WorkspaceBaseline>,
    #[serde(default)]
    pub by_client: BTreeMap<String, ToolStats>,
    #[serde(default)]
    pub by_workspace: BTreeMap<String, ToolStats>,
    #[serde(default)]
    pub comparable_output_bytes: u64,
    pub total_output_bytes: u64,
    pub total_baseline_bytes: u64,
    pub total_tokens_saved: u64,
    pub by_tool: BTreeMap<String, ToolStats>,
    pub by_language: BTreeMap<String, LanguageStats>,
    pub recent_calls: VecDeque<CallRecord>,
}

impl StatsLedger {
    /// Creates an empty ledger initialized at `now_unix_ms`.
    pub fn new(now_unix_ms: u64) -> Self {
        Self {
            version: STATS_LEDGER_VERSION,
            started_at_unix_ms: now_unix_ms,
            updated_at_unix_ms: now_unix_ms,
            total_calls: 0,
            total_duration_ms: 0,
            total_baseline_ms: 0,
            total_saved_ms: 0,
            has_measured_baseline: false,
            workspace_baselines: BTreeMap::new(),
            by_client: BTreeMap::new(),
            by_workspace: BTreeMap::new(),
            comparable_output_bytes: 0,
            total_output_bytes: 0,
            total_baseline_bytes: 0,
            total_tokens_saved: 0,
            by_tool: BTreeMap::new(),
            by_language: BTreeMap::new(),
            recent_calls: VecDeque::new(),
        }
    }

    /// Appends a measured call record into cumulative totals, breakdowns, and the 50-entry ring buffer.
    pub fn record(&mut self, mut record: CallRecord) {
        let matched_baseline_key =
            find_matching_baseline_key(&self.workspace_baselines, &record.workspace)
                .map(str::to_owned);
        record.workspace = matched_baseline_key
            .clone()
            .unwrap_or_else(|| normalize_workspace_key(&record.workspace));
        record.client = normalize_client_label(&record.client);

        let baseline = if is_check_comparable_tool(&record.tool) {
            matched_baseline_key
                .as_deref()
                .and_then(|key| self.workspace_baselines.get(key))
                .map(|b| b.baseline_ms)
        } else {
            None
        };
        record.saved_ms = baseline.map(|ms| ms.saturating_sub(record.duration_ms));
        let time_saved_ms = record.saved_ms.unwrap_or_default();
        record.tokens_saved = tokens_saved(record.raw_bytes, record.output_bytes);
        let tokens_saved = record.tokens_saved;
        if record.raw_bytes.is_some() {
            self.comparable_output_bytes = self
                .comparable_output_bytes
                .saturating_add(record.output_bytes);
        }
        if self.started_at_unix_ms == 0 {
            self.started_at_unix_ms = record.timestamp_unix_ms;
        }
        self.updated_at_unix_ms = record.timestamp_unix_ms;

        self.total_calls = self.total_calls.saturating_add(1);
        self.total_duration_ms = self.total_duration_ms.saturating_add(record.duration_ms);
        self.total_baseline_ms = self
            .total_baseline_ms
            .saturating_add(baseline.unwrap_or_default());
        self.total_saved_ms = self.total_saved_ms.saturating_add(time_saved_ms);
        self.total_output_bytes = self.total_output_bytes.saturating_add(record.output_bytes);
        self.total_baseline_bytes = self
            .total_baseline_bytes
            .saturating_add(record.raw_bytes.unwrap_or_default());
        self.total_tokens_saved = self.total_tokens_saved.saturating_add(tokens_saved);

        for (map, key) in [
            (&mut self.by_tool, &record.tool),
            (&mut self.by_language, &record.language),
            (&mut self.by_client, &record.client),
            (&mut self.by_workspace, &record.workspace),
        ] {
            let entry = map.entry(key.clone()).or_default();
            entry.calls = entry.calls.saturating_add(1);
            entry.duration_ms = entry.duration_ms.saturating_add(record.duration_ms);
            entry.time_saved_ms = entry.time_saved_ms.saturating_add(time_saved_ms);
            entry.tokens_saved = entry.tokens_saved.saturating_add(tokens_saved);
        }

        if self.recent_calls.len() >= MAX_RECENT_CALLS {
            self.recent_calls.pop_front();
        }
        self.recent_calls.push_back(record);
    }

    /// Unifies sub-package workspace entries under matching ancestor baseline roots
    /// so monorepos collapse into a single workspace row with both calls and baseline.
    pub fn unify_workspaces(&mut self) {
        let mut normalized_baselines: BTreeMap<String, WorkspaceBaseline> = BTreeMap::new();
        for (raw_key, baseline) in std::mem::take(&mut self.workspace_baselines) {
            let key = normalize_workspace_key(&raw_key);
            normalized_baselines
                .entry(key)
                .and_modify(|existing| {
                    if baseline.timestamp_unix_ms >= existing.timestamp_unix_ms {
                        *existing = baseline.clone();
                    }
                })
                .or_insert(baseline);
        }
        self.workspace_baselines = normalized_baselines;

        let mut merged_workspaces: BTreeMap<String, ToolStats> = BTreeMap::new();
        for (raw_ws, stats) in std::mem::take(&mut self.by_workspace) {
            let canonical = find_matching_baseline_key(&self.workspace_baselines, &raw_ws)
                .map(str::to_owned)
                .unwrap_or_else(|| normalize_workspace_key(&raw_ws));
            merge_tool_stats(merged_workspaces.entry(canonical).or_default(), &stats);
        }
        self.by_workspace = merged_workspaces;

        for call in &mut self.recent_calls {
            call.workspace = find_matching_baseline_key(&self.workspace_baselines, &call.workspace)
                .map(str::to_owned)
                .unwrap_or_else(|| normalize_workspace_key(&call.workspace));
        }
    }

    /// Normalizes persisted client labels (e.g. legacy `Cursor` -> `Grok Build`)
    /// while preserving arbitrary custom MCP client names verbatim.
    fn normalize_clients(&mut self) {
        let mut merged_clients: BTreeMap<String, ToolStats> = BTreeMap::new();
        for (raw_client, stats) in std::mem::take(&mut self.by_client) {
            let label = normalize_client_label(&raw_client);
            merge_tool_stats(merged_clients.entry(label).or_default(), &stats);
        }
        self.by_client = merged_clients;

        for call in &mut self.recent_calls {
            call.client = normalize_client_label(&call.client);
        }
    }

    /// Computes average call latency in milliseconds across all recorded calls.
    pub fn avg_latency_ms(&self) -> f64 {
        if self.total_calls == 0 {
            return 0.0;
        }
        round_one_decimal(self.total_duration_ms as f64 / self.total_calls as f64)
    }

    /// Computes median latency in milliseconds from the rolling recent-calls buffer.
    pub fn median_latency_ms(&self) -> f64 {
        if self.recent_calls.is_empty() {
            return self.avg_latency_ms();
        }
        let mut samples: Vec<u64> = self.recent_calls.iter().map(|c| c.duration_ms).collect();
        samples.sort_unstable();
        let mid = samples.len() / 2;
        let raw = if samples.len() % 2 == 1 {
            samples[mid] as f64
        } else {
            (samples[mid - 1] as f64 + samples[mid] as f64) / 2.0
        };
        round_one_decimal(raw)
    }

    /// Computes conservative percentage reduction in response bytes relative to baseline bytes.
    pub fn token_reduction_pct(&self) -> f64 {
        if self.total_baseline_bytes == 0 {
            return 0.0;
        }
        let saved = self
            .total_baseline_bytes
            .saturating_sub(self.comparable_output_bytes);
        round_one_decimal((saved as f64 / self.total_baseline_bytes as f64) * 100.0)
    }

    /// Wraps this ledger with computed summary metrics for JSON APIs and CLI `--json`.
    pub fn into_snapshot(self) -> StatsSnapshot {
        let avg_latency_ms = self.avg_latency_ms();
        let median_latency_ms = self.median_latency_ms();
        let token_reduction_pct = self.token_reduction_pct();
        StatsSnapshot {
            ledger: self,
            avg_latency_ms,
            median_latency_ms,
            token_reduction_pct,
        }
    }
}

/// Full `StatsLedger` payload enriched with computed latency and reduction summary fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsSnapshot {
    #[serde(flatten)]
    pub ledger: StatsLedger,
    pub avg_latency_ms: f64,
    pub median_latency_ms: f64,
    pub token_reduction_pct: f64,
}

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

// Only `check` and `hook` replace a CLI check run measured by `fastlsp bench`.
fn is_check_comparable_tool(tool: &str) -> bool {
    matches!(tool, "check" | "hook")
}

// Convert only measured byte reductions to four-byte token equivalents.
fn tokens_saved(raw: Option<u64>, output: u64) -> u64 {
    raw.unwrap_or_default().saturating_sub(output) / 4
}

/// Builds a `CallRecord` from a real measured invocation.
pub fn build_call_record(
    tool: &str,
    target_file: Option<&Path>,
    duration: Duration,
    output_bytes: u64,
) -> CallRecord {
    let language = target_file
        .and_then(|p| Language::from_path(p).ok())
        .map(|l| l.display_name().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let workspace = resolve_workspace_label(target_file);
    let raw_bytes = match tool {
        "outline" | "context" => target_file
            .and_then(|p| fs::metadata(p).ok())
            .filter(|m| m.is_file())
            .map(|m| m.len()),
        _ => None,
    };
    let duration_ms = duration.as_millis().min(u64::MAX as u128) as u64;
    CallRecord {
        timestamp_unix_ms: now_unix_ms(),
        tool: tool.to_string(),
        workspace,
        language,
        duration_ms,
        saved_ms: None,
        client: "Unknown".into(),
        output_bytes,
        raw_bytes,
        tokens_saved: tokens_saved(raw_bytes, output_bytes),
    }
}

/// Records a completed tool invocation into the default local stats ledger.
///
/// Best-effort by design: filesystem errors are never propagated so recording
/// can never fail or break any CLI, hook, or MCP tool invocation.
pub fn record_tool_invocation(
    tool: &str,
    target_file: Option<&Path>,
    duration: Duration,
    output_bytes: u64,
) {
    record_for_client(
        tool,
        target_file,
        duration,
        output_bytes,
        &detect_client(None, "CLI"),
    );
}

pub(crate) fn record_for_client(
    tool: &str,
    target_file: Option<&Path>,
    duration: Duration,
    output_bytes: u64,
    client: &str,
) {
    let mut record = build_call_record(tool, target_file, duration, output_bytes);
    record.client = client.into();
    let _ = append_record_to(&default_stats_path(), record);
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

/// Formats a `StatsSnapshot` into a clean, readable terminal summary table.
pub fn format_stats_table(snapshot: &StatsSnapshot) -> String {
    let ledger = &snapshot.ledger;
    let mut lines = Vec::new();
    lines.push(format!(
        "fastlsp stats v{} (local ledger: {})",
        crate::BINARY_VERSION,
        default_stats_path().display()
    ));

    let saved = |ms| {
        if ledger.has_measured_baseline {
            format_duration_ms(ms)
        } else {
            "not measured".into()
        }
    };
    let summary_rows = vec![
        ("Total Semantic Calls", format_count(ledger.total_calls)),
        ("Total Time Saved", saved(ledger.total_saved_ms)),
        (
            "Total Tokens Saved",
            format!(
                "{} ({:.1}% smaller responses)",
                format_count(ledger.total_tokens_saved),
                snapshot.token_reduction_pct
            ),
        ),
        (
            "Median / Avg Latency",
            format!(
                "{:.1} ms / {:.1} ms",
                snapshot.median_latency_ms, snapshot.avg_latency_ms
            ),
        ),
    ];

    let k_width = summary_rows
        .iter()
        .map(|(k, _)| k.len())
        .max()
        .unwrap_or(20)
        .max(20);
    let v_width = summary_rows
        .iter()
        .map(|(_, v)| v.len())
        .max()
        .unwrap_or(24)
        .max(24);
    let sep = format!("+-{}-+-{}-+", "-".repeat(k_width), "-".repeat(v_width));

    lines.push(sep.clone());
    lines.push(format!(
        "| {:<k_width$} | {:<v_width$} |",
        "Metric", "Value"
    ));
    lines.push(sep.clone());
    for (k, v) in summary_rows {
        lines.push(format!("| {:<k_width$} | {:<v_width$} |", k, v));
    }
    lines.push(sep);

    if !ledger.by_tool.is_empty() {
        lines.push(String::new());
        lines.push("By Tool:".to_string());
        lines.push(format!(
            "  {:<10} {:>8} {:>12} {:>14} {:>12}",
            "Tool", "Calls", "Avg ms", "Time Saved", "Tokens Saved"
        ));
        for (tool, st) in &ledger.by_tool {
            let avg = if st.calls > 0 {
                st.duration_ms as f64 / st.calls as f64
            } else {
                0.0
            };
            lines.push(format!(
                "  {:<10} {:>8} {:>11.1} {:>14} {:>12}",
                tool,
                format_count(st.calls),
                avg,
                saved(st.time_saved_ms),
                format_count(st.tokens_saved)
            ));
        }
    }

    if !ledger.by_language.is_empty() {
        lines.push(String::new());
        lines.push("By Language:".to_string());
        lines.push(format!(
            "  {:<12} {:>8} {:>12} {:>14} {:>12}",
            "Language", "Calls", "Avg ms", "Time Saved", "Tokens Saved"
        ));
        for (lang, st) in &ledger.by_language {
            let avg = if st.calls > 0 {
                st.duration_ms as f64 / st.calls as f64
            } else {
                0.0
            };
            lines.push(format!(
                "  {:<12} {:>8} {:>11.1} {:>14} {:>12}",
                lang,
                format_count(st.calls),
                avg,
                saved(st.time_saved_ms),
                format_count(st.tokens_saved)
            ));
        }
    }

    if ledger.total_calls == 0 {
        lines.push(String::new());
        lines.push(
            "No semantic calls recorded yet. Run `fastlsp check`, `outline`, `impact`, or `context` to start tracking."
                .to_string(),
        );
    }

    lines.join("\n")
}

/// Formats a millisecond duration into a compact human-readable string (`42 ms`, `3.2 s`, `1m 24s`, `2h 15m`).
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms} ms");
    }
    let total_secs = ms / 1_000;
    if total_secs < 60 {
        return format!("{:.1} s", ms as f64 / 1_000.0);
    }
    let mins = total_secs / 60;
    let rem_secs = total_secs % 60;
    if mins < 60 {
        return format!("{mins}m {rem_secs}s");
    }
    let hours = mins / 60;
    let rem_mins = mins % 60;
    format!("{hours}h {rem_mins}m")
}

/// Formats an unsigned integer with ASCII comma thousands separators.
#[allow(unknown_lints, clippy::manual_is_multiple_of)]
pub fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    let len = digits.len();
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn resolve_workspace_label(target_file: Option<&Path>) -> String {
    if let Some(file) = target_file {
        let abs = if file.is_relative() {
            std::env::current_dir()
                .map(|cwd| cwd.join(file))
                .unwrap_or_else(|_| file.to_path_buf())
        } else {
            file.to_path_buf()
        };
        let abs = canonicalize_best_effort(&abs);
        let start_dir = if abs.is_dir() {
            abs.as_path()
        } else {
            abs.parent().unwrap_or(abs.as_path())
        };
        if let Some(wt) = detect_git_worktree(start_dir) {
            return normalize_display_path(&wt.worktree_root);
        }
        if let Ok(key) = resolve_workspace(&abs) {
            return normalize_display_path(&key.manifest_root);
        }
        return normalize_display_path(start_dir);
    }
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(wt) = detect_git_worktree(&cwd) {
            return normalize_display_path(&wt.worktree_root);
        }
        return normalize_display_path(&cwd);
    }
    "unknown".to_string()
}

fn normalize_display_path(path: &Path) -> String {
    let canonical = fs::canonicalize(path).ok();
    let raw = canonical.as_deref().unwrap_or(path).to_string_lossy();
    normalize_workspace_key(&raw)
}

fn is_windows_drive_root(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/'
}

fn trim_trailing_slash(s: &str) -> &str {
    if s == "/" || is_windows_drive_root(s) {
        return s;
    }
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() && s.starts_with('/') {
        "/"
    } else if trimmed.len() == 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
        && s.len() > 2
    {
        &s[..3]
    } else {
        trimmed
    }
}

fn normalize_workspace_key(path: &str) -> String {
    let stripped = strip_windows_verbatim_prefix(path).replace('\\', "/");
    trim_trailing_slash(&stripped).to_string()
}

fn parent_normalized_path(path: &str) -> Option<&str> {
    let trimmed = trim_trailing_slash(path);
    if trimmed.is_empty() || trimmed == "/" || is_windows_drive_root(trimmed) {
        return None;
    }
    let idx = trimmed.rfind('/')?;
    if idx == 0 {
        Some("/")
    } else {
        let parent = &trimmed[..idx];
        if parent.len() == 2
            && parent.as_bytes()[0].is_ascii_alphabetic()
            && parent.as_bytes()[1] == b':'
        {
            Some(&trimmed[..=idx])
        } else {
            Some(parent)
        }
    }
}

fn find_matching_baseline_key<'a>(
    baselines: &'a BTreeMap<String, WorkspaceBaseline>,
    workspace: &str,
) -> Option<&'a str> {
    let normalized = normalize_workspace_key(workspace);
    let mut current: Option<&str> = Some(normalized.as_str());
    while let Some(dir) = current {
        if let Some((key, _)) = baselines.get_key_value(dir) {
            return Some(key.as_str());
        }
        current = parent_normalized_path(dir);
    }
    None
}

fn merge_tool_stats(dst: &mut ToolStats, src: &ToolStats) {
    dst.calls = dst.calls.saturating_add(src.calls);
    dst.duration_ms = dst.duration_ms.saturating_add(src.duration_ms);
    dst.time_saved_ms = dst.time_saved_ms.saturating_add(src.time_saved_ms);
    dst.tokens_saved = dst.tokens_saved.saturating_add(src.tokens_saved);
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn round_one_decimal(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(idx: u64, tool: &str, lang: &str, duration_ms: u64) -> CallRecord {
        CallRecord {
            timestamp_unix_ms: 1_700_000_000_000 + idx * 1000,
            tool: tool.to_string(),
            workspace: "/repo/demo".to_string(),
            language: lang.to_string(),
            duration_ms,
            saved_ms: None,
            client: "CLI".into(),
            output_bytes: 200,
            raw_bytes: None,
            tokens_saved: 0,
        }
    }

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
    fn ring_buffer_caps_at_50_while_preserving_cumulative_totals() {
        let mut ledger = StatsLedger::new(1_700_000_000_000);
        for i in 0..75u64 {
            ledger.record(sample_record(i, "check", "typescript", 10 + (i % 5)));
        }

        assert_eq!(ledger.total_calls, 75);
        assert_eq!(ledger.recent_calls.len(), MAX_RECENT_CALLS);
        // Oldest retained entry should be index 25 (75 - 50).
        assert_eq!(
            ledger.recent_calls.front().unwrap().timestamp_unix_ms,
            1_700_000_000_000 + 25 * 1000
        );
        assert_eq!(
            ledger.recent_calls.back().unwrap().timestamp_unix_ms,
            1_700_000_000_000 + 74 * 1000
        );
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
    fn summary_math_computes_avg_median_and_token_reduction() {
        let mut ledger = StatsLedger::new(1_700_000_000_000);
        // Durations: 10, 30, 50, 20 -> sorted [10, 20, 30, 50] -> median = 25.0, avg = 27.5
        for (idx, dur) in [10u64, 30, 50, 20].into_iter().enumerate() {
            ledger.record(CallRecord {
                timestamp_unix_ms: 1_700_000_000_000 + idx as u64,
                tool: "outline".to_string(),
                workspace: "/repo".to_string(),
                language: "rust".to_string(),
                duration_ms: dur,
                saved_ms: None,
                client: "CLI".into(),
                output_bytes: 200,
                raw_bytes: Some(1_000),
                tokens_saved: 200,
            });
        }

        let snap = ledger.into_snapshot();
        assert_eq!(snap.avg_latency_ms, 27.5);
        assert_eq!(snap.median_latency_ms, 25.0);
        assert_eq!(snap.token_reduction_pct, 80.0);
        assert_eq!(snap.ledger.total_saved_ms, 0);
        assert_eq!(snap.ledger.total_tokens_saved, 800);
    }

    #[test]
    fn time_saved_only_counts_check_and_hook_against_measured_baseline() {
        let mut ledger = StatsLedger::new(1_700_000_000_000);
        ledger.workspace_baselines.insert(
            "/repo/measured".to_string(),
            WorkspaceBaseline {
                baseline_ms: 1_000,
                command: "cargo check".to_string(),
                timestamp_unix_ms: 1_700_000_000_000,
            },
        );
        ledger.has_measured_baseline = true;

        let make =
            |idx: u64, tool: &str, workspace: &str, language: &str, client: &str, duration_ms| {
                CallRecord {
                    timestamp_unix_ms: 1_700_000_000_000 + idx * 1_000,
                    tool: tool.to_string(),
                    workspace: workspace.to_string(),
                    language: language.to_string(),
                    duration_ms,
                    saved_ms: None,
                    client: client.to_string(),
                    output_bytes: 100,
                    raw_bytes: None,
                    tokens_saved: 0,
                }
            };

        ledger.record(make(
            1,
            "check",
            "/repo/measured",
            "rust",
            "Claude Code",
            50,
        ));
        ledger.record(make(
            2,
            "hook",
            "/repo/measured",
            "rust",
            "Claude Code",
            100,
        ));
        ledger.record(make(
            3,
            "outline",
            "/repo/measured",
            "rust",
            "Claude Code",
            10,
        ));
        ledger.record(make(
            4,
            "impact",
            "/repo/measured",
            "typescript",
            "Codex",
            15,
        ));
        ledger.record(make(5, "context", "/repo/measured", "python", "CLI", 20));
        ledger.record(make(6, "check", "/repo/unmeasured", "go", "CLI", 30));
        ledger.record(make(7, "hook", "/repo/unmeasured", "go", "CLI", 40));
        ledger.record(make(
            8,
            "check",
            "/repo/measured",
            "rust",
            "Claude Code",
            1_200,
        ));

        assert_eq!(ledger.recent_calls[0].saved_ms, Some(950));
        assert_eq!(ledger.recent_calls[1].saved_ms, Some(900));
        assert_eq!(ledger.recent_calls[2].saved_ms, None);
        assert_eq!(ledger.recent_calls[3].saved_ms, None);
        assert_eq!(ledger.recent_calls[4].saved_ms, None);
        assert_eq!(ledger.recent_calls[5].saved_ms, None);
        assert_eq!(ledger.recent_calls[6].saved_ms, None);
        assert_eq!(ledger.recent_calls[7].saved_ms, Some(0));

        assert_eq!(ledger.total_calls, 8);
        assert_eq!(ledger.total_baseline_ms, 3_000);
        assert_eq!(ledger.total_saved_ms, 1_850);

        assert_eq!(ledger.by_tool["check"].time_saved_ms, 950);
        assert_eq!(ledger.by_tool["hook"].time_saved_ms, 900);
        assert_eq!(ledger.by_tool["outline"].time_saved_ms, 0);
        assert_eq!(ledger.by_tool["impact"].time_saved_ms, 0);
        assert_eq!(ledger.by_tool["context"].time_saved_ms, 0);

        assert_eq!(ledger.by_language["rust"].time_saved_ms, 1_850);
        assert_eq!(ledger.by_language["typescript"].time_saved_ms, 0);
        assert_eq!(ledger.by_language["python"].time_saved_ms, 0);
        assert_eq!(ledger.by_language["go"].time_saved_ms, 0);

        assert_eq!(ledger.by_client["Claude Code"].time_saved_ms, 1_850);
        assert_eq!(ledger.by_client["Codex"].time_saved_ms, 0);
        assert_eq!(ledger.by_client["CLI"].time_saved_ms, 0);

        assert_eq!(ledger.by_workspace["/repo/measured"].time_saved_ms, 1_850);
        assert_eq!(ledger.by_workspace["/repo/unmeasured"].time_saved_ms, 0);
    }

    #[test]
    fn savings_require_measurements() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.rs");
        fs::write(&file, "fn main() {}").unwrap();
        let mut ledger = StatsLedger::new(1);
        for tool in ["check", "hook", "impact", "context", "outline"] {
            let rec = build_call_record(tool, None, Duration::ZERO, 1);
            assert_eq!((rec.raw_bytes, rec.tokens_saved), (None, 0));
            ledger.record(rec);
            assert_eq!(ledger.recent_calls.back().unwrap().saved_ms, None);
        }
        assert!(format_stats_table(&ledger.into_snapshot()).contains("not measured"));
        let rec = build_call_record("outline", Some(&file), Duration::ZERO, 4);
        assert_eq!((rec.raw_bytes, rec.tokens_saved), (Some(12), 2));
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
    fn formats_duration_and_counts_cleanly() {
        assert_eq!(format_duration_ms(14), "14 ms");
        assert_eq!(format_duration_ms(2_500), "2.5 s");
        assert_eq!(format_duration_ms(84_000), "1m 24s");
        assert_eq!(format_duration_ms(7_500_000), "2h 5m");
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(48_200), "48,200");
        assert_eq!(format_count(1_234_567), "1,234,567");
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

    #[test]
    fn monorepo_subpackage_calls_merge_with_ancestor_baseline() {
        let mut ledger = StatsLedger::new(1_700_000_000_000);
        ledger.workspace_baselines.insert(
            "/repo/zod".to_string(),
            WorkspaceBaseline {
                baseline_ms: 11_300,
                command: "tsc --noEmit".to_string(),
                timestamp_unix_ms: 1_700_000_000_000,
            },
        );
        ledger.has_measured_baseline = true;

        ledger.record(CallRecord {
            timestamp_unix_ms: 1_700_000_001_000,
            tool: "check".to_string(),
            workspace: "/repo/zod/packages/zod".to_string(),
            language: "typescript".to_string(),
            duration_ms: 85,
            saved_ms: None,
            client: "Grok Build".into(),
            output_bytes: 120,
            raw_bytes: None,
            tokens_saved: 0,
        });
        ledger.record(CallRecord {
            timestamp_unix_ms: 1_700_000_002_000,
            tool: "check".to_string(),
            workspace: "/repo/zod/packages/zod".to_string(),
            language: "typescript".to_string(),
            duration_ms: 115,
            saved_ms: None,
            client: "Grok Build".into(),
            output_bytes: 96,
            raw_bytes: None,
            tokens_saved: 0,
        });
        ledger.record(CallRecord {
            timestamp_unix_ms: 1_700_000_003_000,
            tool: "outline".to_string(),
            workspace: "/repo/zod/packages/zod".to_string(),
            language: "typescript".to_string(),
            duration_ms: 12,
            saved_ms: None,
            client: "Grok Build".into(),
            output_bytes: 200,
            raw_bytes: Some(2_200),
            tokens_saved: 500,
        });

        // All sub-package calls collapse into the single ancestor workspace row.
        assert_eq!(ledger.by_workspace.len(), 1);
        let ws = ledger
            .by_workspace
            .get("/repo/zod")
            .expect("unified ancestor workspace row");
        assert_eq!(ws.calls, 3);
        assert_eq!(ws.duration_ms, 212);
        let expected_saved = (11_300 - 85) + (11_300 - 115);
        assert_eq!(ws.time_saved_ms, expected_saved);
        assert_eq!(ws.tokens_saved, 500);
        assert_eq!(ledger.total_saved_ms, expected_saved);
        assert_eq!(ledger.total_baseline_ms, 22_600);
        assert!(ledger
            .recent_calls
            .iter()
            .all(|call| call.workspace == "/repo/zod"));

        // Sibling directory sharing only a string prefix must NOT match `/repo/zod`.
        ledger.record(CallRecord {
            timestamp_unix_ms: 1_700_000_004_000,
            tool: "check".to_string(),
            workspace: "/repo/zod-extra".to_string(),
            language: "typescript".to_string(),
            duration_ms: 50,
            saved_ms: None,
            client: "CLI".into(),
            output_bytes: 64,
            raw_bytes: None,
            tokens_saved: 0,
        });
        assert_eq!(ledger.by_workspace.len(), 2);
        assert_eq!(ledger.by_workspace["/repo/zod-extra"].time_saved_ms, 0);
        assert_eq!(ledger.recent_calls.back().unwrap().saved_ms, None);
    }

    #[test]
    fn recording_ancestor_baseline_unifies_prior_subpackage_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let stats_path = tmp.path().join("stats.json");
        let repo_root = tmp.path().join("zod");
        let sub_pkg = repo_root.join("packages").join("zod");
        fs::create_dir_all(&sub_pkg).unwrap();

        let sub_ws = normalize_display_path(&sub_pkg);
        let root_ws = normalize_display_path(&repo_root);

        append_record_to(
            &stats_path,
            CallRecord {
                timestamp_unix_ms: 1_700_000_001_000,
                tool: "outline".to_string(),
                workspace: sub_ws.clone(),
                language: "typescript".to_string(),
                duration_ms: 18,
                saved_ms: None,
                client: "Cursor".into(),
                output_bytes: 100,
                raw_bytes: Some(900),
                tokens_saved: 200,
            },
        )
        .unwrap();

        record_baseline(&stats_path, &repo_root, "tsc --noEmit".into(), 11_300).unwrap();

        let loaded = load_ledger_from(&stats_path).unwrap();
        assert_eq!(loaded.by_workspace.len(), 1);
        assert!(loaded.by_workspace.contains_key(&root_ws));
        assert!(!loaded.by_workspace.contains_key(&sub_ws));
        assert_eq!(loaded.by_workspace[&root_ws].calls, 1);
        assert_eq!(loaded.recent_calls[0].workspace, root_ws);
        // Legacy "Cursor" client is merged into "Grok Build".
        assert_eq!(loaded.by_client.get("Grok Build").unwrap().calls, 1);
        assert!(!loaded.by_client.contains_key("Cursor"));
        assert_eq!(loaded.recent_calls[0].client, "Grok Build");
    }

    #[test]
    fn resolve_workspace_label_prefers_git_root_for_monorepo_subpackages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("zod");
        fs::create_dir_all(root.join(".git")).unwrap();
        let sub_src = root.join("packages").join("zod").join("src");
        fs::create_dir_all(&sub_src).unwrap();
        fs::write(root.join("package.json"), "{}").unwrap();
        fs::write(root.join("packages").join("zod").join("package.json"), "{}").unwrap();
        fs::write(
            root.join("packages").join("zod").join("tsconfig.json"),
            "{}",
        )
        .unwrap();
        let ts_file = sub_src.join("index.ts");
        fs::write(&ts_file, "export const z = 1;").unwrap();

        let label = resolve_workspace_label(Some(&ts_file));
        assert_eq!(label, normalize_display_path(&root));
    }
}
