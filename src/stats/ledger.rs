//! In-memory ledger model: cumulative totals, breakdowns, and derived metrics.

use std::collections::{BTreeMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::client::normalize_client_label;
use super::workspace::{normalize_workspace_key, parent_normalized_path};

/// Schema version for persisted `stats.json` files.
pub const STATS_LEDGER_VERSION: u32 = 2;

/// Maximum number of recent tool invocations kept in the rolling ring buffer.
pub const MAX_RECENT_CALLS: usize = 50;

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

    /// Normalizes persisted client labels, merging the aliases of known
    /// clients while preserving arbitrary custom MCP client names verbatim.
    pub(super) fn normalize_clients(&mut self) {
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

// Only `check` and `hook` replace a CLI check run measured by `fastlsp bench`.
fn is_check_comparable_tool(tool: &str) -> bool {
    matches!(tool, "check" | "hook")
}

// Convert only measured byte reductions to four-byte token equivalents.
pub(super) fn tokens_saved(raw: Option<u64>, output: u64) -> u64 {
    raw.unwrap_or_default().saturating_sub(output) / 4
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

pub(super) fn now_unix_ms() -> u64 {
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
    use crate::stats::tests::sample_record;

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
}
