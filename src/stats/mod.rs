//! Local, zero-telemetry usage statistics.
//!
//! - `client`: detection and labels of the calling client
//! - `record`: turns tool invocations into calls
//! - `ledger`: cumulative totals and derived metrics
//! - `storage`: the ledger file and its journal
//! - `workspace`: workspace labels and path keys
//! - `format`: terminal output

mod client;
mod format;
mod ledger;
mod record;
mod storage;
mod workspace;

pub use self::client::{detect_client, normalize_client_label};
pub use self::format::{format_count, format_duration_ms, format_stats_table};
pub use self::ledger::{
    CallRecord, LanguageStats, StatsLedger, StatsSnapshot, ToolStats, WorkspaceBaseline,
    MAX_RECENT_CALLS, STATS_LEDGER_VERSION,
};
pub(crate) use self::record::record_for_client;
pub use self::record::{build_call_record, record_tool_invocation};
pub(crate) use self::storage::record_baseline;
pub use self::storage::{
    append_record_to, default_stats_path, load_default_ledger, load_ledger_from,
    reset_default_ledger, reset_ledger_at, save_ledger_atomic, STATS_PATH_ENV,
};

#[cfg(test)]
mod tests {
    use std::fs;

    use super::workspace::normalize_display_path;
    use super::*;

    pub(super) fn sample_record(idx: u64, tool: &str, lang: &str, duration_ms: u64) -> CallRecord {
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
}
