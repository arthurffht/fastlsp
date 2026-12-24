//! Turns completed tool invocations into recorded calls.

use std::fs;
use std::path::Path;
use std::time::Duration;

use super::client::detect_client;
use super::ledger::{now_unix_ms, tokens_saved, CallRecord};
use super::storage::{append_record_to, default_stats_path};
use super::workspace::resolve_workspace_label;
use crate::daemon::root::Language;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{format_stats_table, StatsLedger};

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
}
