use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::daemon::root::{resolve_workspace, Language};
use crate::error::Result;
use crate::lsp::uri::strip_windows_verbatim_prefix;

/// Schema version for persisted `stats.json` files.
pub const STATS_LEDGER_VERSION: u32 = 1;

/// Maximum number of recent tool invocations kept in the rolling ring buffer.
pub const MAX_RECENT_CALLS: usize = 50;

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

/// Aggregated statistics for a single programming language.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageStats {
    pub calls: u64,
    pub duration_ms: u64,
    pub time_saved_ms: u64,
    pub tokens_saved: u64,
}

/// Individual recorded semantic tool invocation stored in the recent-calls ring buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallRecord {
    pub timestamp_unix_ms: u64,
    pub tool: String,
    pub workspace: String,
    pub language: String,
    pub duration_ms: u64,
    pub baseline_ms: u64,
    pub output_bytes: u64,
    pub baseline_bytes: u64,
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
    pub total_time_saved_ms: u64,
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
            total_time_saved_ms: 0,
            total_output_bytes: 0,
            total_baseline_bytes: 0,
            total_tokens_saved: 0,
            by_tool: BTreeMap::new(),
            by_language: BTreeMap::new(),
            recent_calls: VecDeque::new(),
        }
    }

    /// Appends a measured call record into cumulative totals, breakdowns, and the 50-entry ring buffer.
    pub fn record(&mut self, record: CallRecord) {
        let time_saved_ms = record.baseline_ms.saturating_sub(record.duration_ms);
        let tokens_saved = record.tokens_saved;

        if self.started_at_unix_ms == 0 {
            self.started_at_unix_ms = record.timestamp_unix_ms;
        }
        self.updated_at_unix_ms = record.timestamp_unix_ms;

        self.total_calls = self.total_calls.saturating_add(1);
        self.total_duration_ms = self.total_duration_ms.saturating_add(record.duration_ms);
        self.total_baseline_ms = self.total_baseline_ms.saturating_add(record.baseline_ms);
        self.total_time_saved_ms = self.total_time_saved_ms.saturating_add(time_saved_ms);
        self.total_output_bytes = self.total_output_bytes.saturating_add(record.output_bytes);
        self.total_baseline_bytes = self
            .total_baseline_bytes
            .saturating_add(record.baseline_bytes);
        self.total_tokens_saved = self.total_tokens_saved.saturating_add(tokens_saved);

        let tool_entry = self.by_tool.entry(record.tool.clone()).or_default();
        tool_entry.calls = tool_entry.calls.saturating_add(1);
        tool_entry.duration_ms = tool_entry.duration_ms.saturating_add(record.duration_ms);
        tool_entry.time_saved_ms = tool_entry.time_saved_ms.saturating_add(time_saved_ms);
        tool_entry.tokens_saved = tool_entry.tokens_saved.saturating_add(tokens_saved);

        let lang_entry = self.by_language.entry(record.language.clone()).or_default();
        lang_entry.calls = lang_entry.calls.saturating_add(1);
        lang_entry.duration_ms = lang_entry.duration_ms.saturating_add(record.duration_ms);
        lang_entry.time_saved_ms = lang_entry.time_saved_ms.saturating_add(time_saved_ms);
        lang_entry.tokens_saved = lang_entry.tokens_saved.saturating_add(tokens_saved);

        if self.recent_calls.len() >= MAX_RECENT_CALLS {
            self.recent_calls.pop_front();
        }
        self.recent_calls.push_back(record);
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
            .saturating_sub(self.total_output_bytes);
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

/// Loads a `StatsLedger` from `path`, returning a fresh empty ledger if the file does not exist.
pub fn load_ledger_from(path: &Path) -> Result<StatsLedger> {
    if !path.is_file() {
        return Ok(StatsLedger::new(now_unix_ms()));
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(StatsLedger::new(now_unix_ms()));
    }
    let mut ledger: StatsLedger = serde_json::from_str(&raw)?;
    if ledger.version == 0 {
        ledger.version = STATS_LEDGER_VERSION;
    }
    while ledger.recent_calls.len() > MAX_RECENT_CALLS {
        ledger.recent_calls.pop_front();
    }
    Ok(ledger)
}

/// Atomically persists `ledger` to `path` via write-to-temp-file and rename in the same directory.
pub fn save_ledger_atomic(path: &Path, ledger: &StatsLedger) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let payload = serde_json::to_vec_pretty(ledger)?;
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
        tmp_file.write_all(b"\n")?;
        tmp_file.sync_all()?;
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
    let fresh = StatsLedger::new(now_unix_ms());
    save_ledger_atomic(path, &fresh)?;
    Ok(fresh)
}

/// Estimates conservative, honest `(baseline_ms, baseline_bytes)` for a semantic tool call.
pub fn estimate_baseline(
    tool: &str,
    language: &str,
    output_bytes: u64,
    target_file_bytes: Option<u64>,
) -> (u64, u64) {
    match tool {
        "outline" => {
            let baseline_bytes =
                target_file_bytes.unwrap_or_else(|| output_bytes.saturating_mul(4).max(1024));
            (150, baseline_bytes)
        }
        "check" | "hook" => {
            let baseline_ms = match language {
                "rust" => 4_000,
                "typescript" | "javascript" => 2_500,
                "python" => 1_800,
                "go" => 2_000,
                _ => 1_500,
            };
            let baseline_bytes = output_bytes.max(1_024);
            (baseline_ms, baseline_bytes)
        }
        "impact" => {
            let baseline_bytes = output_bytes.saturating_mul(3).max(2_048);
            (1_200, baseline_bytes)
        }
        "context" => {
            let baseline_bytes =
                target_file_bytes.unwrap_or_else(|| output_bytes.saturating_mul(4).max(2_048));
            (800, baseline_bytes)
        }
        _ => (500, output_bytes),
    }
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
    let target_file_bytes = target_file.and_then(|p| fs::metadata(p).ok().map(|m| m.len()));

    let duration_ms = duration.as_millis().min(u64::MAX as u128) as u64;
    let (baseline_ms, baseline_bytes) =
        estimate_baseline(tool, &language, output_bytes, target_file_bytes);
    let bytes_saved = baseline_bytes.saturating_sub(output_bytes);
    let tokens_saved = bytes_saved / 4;

    CallRecord {
        timestamp_unix_ms: now_unix_ms(),
        tool: tool.to_string(),
        workspace,
        language,
        duration_ms,
        baseline_ms,
        output_bytes,
        baseline_bytes,
        tokens_saved,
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
    let record = build_call_record(tool, target_file, duration, output_bytes);
    let _ = append_record_to(&default_stats_path(), record);
}

/// Appends `record` atomically to the ledger stored at `path`.
pub fn append_record_to(path: &Path, record: CallRecord) -> Result<StatsLedger> {
    let _guard = LEDGER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut ledger = load_ledger_from(path).unwrap_or_else(|_| StatsLedger::new(now_unix_ms()));
    ledger.record(record);
    save_ledger_atomic(path, &ledger)?;
    Ok(ledger)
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

    let summary_rows = vec![
        ("Total Semantic Calls", format_count(ledger.total_calls)),
        (
            "Total Time Saved",
            format_duration_ms(ledger.total_time_saved_ms),
        ),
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
                format_duration_ms(st.time_saved_ms),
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
                format_duration_ms(st.time_saved_ms),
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
        if let Ok(key) = resolve_workspace(file) {
            return normalize_display_path(&key.manifest_root);
        }
        if let Some(parent) = file.parent() {
            return normalize_display_path(parent);
        }
    }
    std::env::current_dir()
        .map(|p| normalize_display_path(&p))
        .unwrap_or_else(|_| "unknown".to_string())
}

fn normalize_display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    strip_windows_verbatim_prefix(&raw).replace('\\', "/")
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
        let (baseline_ms, baseline_bytes) = estimate_baseline(tool, lang, 200, Some(4_200));
        let tokens_saved = baseline_bytes.saturating_sub(200) / 4;
        CallRecord {
            timestamp_unix_ms: 1_700_000_000_000 + idx * 1000,
            tool: tool.to_string(),
            workspace: "/repo/demo".to_string(),
            language: lang.to_string(),
            duration_ms,
            baseline_ms,
            output_bytes: 200,
            baseline_bytes,
            tokens_saved,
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
                baseline_ms: 150,
                output_bytes: 200,
                baseline_bytes: 1_000,
                tokens_saved: 200,
            });
        }

        let snap = ledger.into_snapshot();
        assert_eq!(snap.avg_latency_ms, 27.5);
        assert_eq!(snap.median_latency_ms, 25.0);
        assert_eq!(snap.token_reduction_pct, 80.0);
        assert_eq!(snap.ledger.total_time_saved_ms, 490);
        assert_eq!(snap.ledger.total_tokens_saved, 800);
    }

    #[test]
    fn baseline_estimation_clamps_honestly_and_uses_file_size() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("demo.rs");
        fs::write(&file, "pub fn hi() {}\n".repeat(100)).unwrap();
        let file_len = fs::metadata(&file).unwrap().len();

        let rec = build_call_record("outline", Some(&file), Duration::from_millis(200), 100);
        assert_eq!(rec.language, "rust");
        assert_eq!(rec.baseline_ms, 150);
        assert_eq!(rec.baseline_bytes, file_len);
        assert_eq!(rec.tokens_saved, (file_len - 100) / 4);

        // Slow duration > baseline must saturate time_saved_ms to 0.
        let mut ledger = StatsLedger::new(1);
        ledger.record(rec);
        assert_eq!(ledger.total_time_saved_ms, 0);

        // Check with output larger than 1024 bytes must produce 0 tokens_saved (never negative).
        let (check_ms, check_bytes) = estimate_baseline("check", "rust", 2_000, None);
        assert_eq!(check_ms, 4_000);
        assert_eq!(check_bytes, 2_000);
        assert_eq!(check_bytes.saturating_sub(2_000) / 4, 0);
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
}
