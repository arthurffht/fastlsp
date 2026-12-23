use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::lsp::encoding::{Position, Range};

/// Hard output cap to prevent diagnostic floods from bloating agent context.
pub const MAX_DIAGNOSTICS_CAP: usize = 20;

/// LSP diagnostic severity ordered from highest to lowest priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error = 1,
    Warning = 2,
    Information = 3,
    Hint = 4,
}

impl DiagnosticSeverity {
    /// Converts a raw LSP integer severity (`1..=4`) into `DiagnosticSeverity`.
    pub fn from_lsp_u64(value: u64) -> Self {
        match value {
            1 => Self::Error,
            2 => Self::Warning,
            3 => Self::Information,
            4 => Self::Hint,
            _ => Self::Warning,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Information => "info",
            Self::Hint => "hint",
        }
    }
}

/// Normalized diagnostic entry stored in `DiagnosticsStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticItem {
    pub uri: String,
    pub range: Range,
    pub severity: DiagnosticSeverity,
    pub code: Option<String>,
    pub source: Option<String>,
    pub message: String,
}

impl DiagnosticItem {
    /// Parses a single LSP `Diagnostic` JSON object associated with `uri`.
    pub fn from_lsp_value(uri: String, value: &Value) -> Option<Self> {
        let range = parse_lsp_range(value.get("range")?)?;
        let message = value.get("message")?.as_str()?.to_string();
        let severity = value
            .get("severity")
            .and_then(Value::as_u64)
            .map_or(DiagnosticSeverity::Error, DiagnosticSeverity::from_lsp_u64);
        let code = value.get("code").and_then(|c| match c {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });
        let source = value
            .get("source")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        Some(Self {
            uri,
            range,
            severity,
            code,
            source,
            message,
        })
    }
}

/// Deterministic, capped diagnostic report returned by `fastlsp check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsSummary {
    pub diagnostics: Vec<DiagnosticItem>,
    pub total_count: usize,
    pub truncated_count: usize,
    pub overflow_notice: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct UriDiagnosticsEntry {
    items: Vec<DiagnosticItem>,
    pull_result_id: Option<String>,
}

/// Hybrid diagnostics store supporting both push (`publishDiagnostics`) and
/// LSP 3.17 pull (`textDocument/diagnostic`) reports.
#[derive(Debug, Default)]
pub struct DiagnosticsStore {
    by_uri: HashMap<String, UriDiagnosticsEntry>,
}

impl DiagnosticsStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces diagnostics for `uri` from a `textDocument/publishDiagnostics` push notification.
    pub fn update_push(&mut self, uri: String, items: Vec<DiagnosticItem>) {
        let entry = self.by_uri.entry(uri).or_default();
        entry.items = items;
    }

    /// Updates diagnostics for `uri` from an LSP 3.17 `textDocument/diagnostic` pull response.
    ///
    /// When `items` is `None` (an `"unchanged"` report), retains existing diagnostics
    /// while updating `result_id`.
    pub fn update_pull(
        &mut self,
        uri: String,
        result_id: Option<String>,
        items: Option<Vec<DiagnosticItem>>,
    ) {
        let entry = self.by_uri.entry(uri).or_default();
        if let Some(id) = result_id {
            entry.pull_result_id = Some(id);
        }
        if let Some(new_items) = items {
            entry.items = new_items;
        }
    }

    /// Returns the last LSP 3.17 pull `resultId` recorded for `uri`, if any.
    pub fn previous_result_id(&self, uri: &str) -> Option<&str> {
        self.by_uri
            .get(uri)
            .and_then(|e| e.pull_result_id.as_deref())
    }

    /// Removes all stored diagnostics for `uri`.
    pub fn clear_uri(&mut self, uri: &str) {
        self.by_uri.remove(uri);
    }

    /// Returns prioritized diagnostics capped at `limit` (default `MAX_DIAGNOSTICS_CAP`).
    ///
    /// Priority order:
    /// 1. Diagnostics in `edited_uri` first.
    /// 2. Severity: `Error` > `Warning` > `Information` > `Hint`.
    /// 3. URI, start line, start character, message (for complete determinism).
    pub fn query(&self, edited_uri: Option<&str>, limit: usize) -> DiagnosticsSummary {
        let mut all: Vec<DiagnosticItem> = self
            .by_uri
            .values()
            .flat_map(|entry| entry.items.iter().cloned())
            .collect();

        all.sort_by(|a, b| {
            let a_edited = usize::from(edited_uri != Some(a.uri.as_str()));
            let b_edited = usize::from(edited_uri != Some(b.uri.as_str()));
            a_edited
                .cmp(&b_edited)
                .then_with(|| a.severity.cmp(&b.severity))
                .then_with(|| a.uri.cmp(&b.uri))
                .then_with(|| a.range.start.cmp(&b.range.start))
                .then_with(|| a.message.cmp(&b.message))
        });

        let total_count = all.len();
        let cap = limit.min(MAX_DIAGNOSTICS_CAP);
        let truncated_count = total_count.saturating_sub(cap);
        all.truncate(cap);

        let overflow_notice = if truncated_count > 0 {
            Some(format!("...and {truncated_count} more"))
        } else {
            None
        };

        DiagnosticsSummary {
            diagnostics: all,
            total_count,
            truncated_count,
            overflow_notice,
        }
    }
}

fn parse_lsp_range(val: &Value) -> Option<Range> {
    let start = parse_lsp_position(val.get("start")?)?;
    let end = parse_lsp_position(val.get("end")?)?;
    Some(Range { start, end })
}

fn parse_lsp_position(val: &Value) -> Option<Position> {
    let line = val.get("line")?.as_u64()? as u32;
    let character = val.get("character")?.as_u64()? as u32;
    Some(Position { line, character })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_diag(uri: &str, line: u32, severity: DiagnosticSeverity, msg: &str) -> DiagnosticItem {
        DiagnosticItem {
            uri: uri.to_string(),
            range: Range {
                start: Position { line, character: 0 },
                end: Position { line, character: 5 },
            },
            severity,
            code: None,
            source: Some("test".to_string()),
            message: msg.to_string(),
        }
    }

    #[test]
    fn enforces_top_20_cap_and_overflow_notice() {
        let mut store = DiagnosticsStore::new();
        let mut items = Vec::new();
        for i in 0..35u32 {
            items.push(mk_diag(
                "file:///a.rs",
                i,
                DiagnosticSeverity::Warning,
                &format!("warn {i}"),
            ));
        }
        store.update_push("file:///a.rs".to_string(), items);

        let summary = store.query(Some("file:///a.rs"), MAX_DIAGNOSTICS_CAP);
        assert_eq!(summary.total_count, 35);
        assert_eq!(summary.diagnostics.len(), 20);
        assert_eq!(summary.truncated_count, 15);
        assert_eq!(summary.overflow_notice.as_deref(), Some("...and 15 more"));
    }

    #[test]
    fn prioritizes_edited_file_and_severity() {
        let mut store = DiagnosticsStore::new();
        store.update_push(
            "file:///other.rs".to_string(),
            vec![mk_diag(
                "file:///other.rs",
                0,
                DiagnosticSeverity::Error,
                "other error",
            )],
        );
        store.update_push(
            "file:///edited.rs".to_string(),
            vec![
                mk_diag("file:///edited.rs", 2, DiagnosticSeverity::Hint, "hint"),
                mk_diag("file:///edited.rs", 1, DiagnosticSeverity::Warning, "warn"),
                mk_diag(
                    "file:///edited.rs",
                    3,
                    DiagnosticSeverity::Information,
                    "info",
                ),
                mk_diag("file:///edited.rs", 5, DiagnosticSeverity::Error, "err"),
            ],
        );

        let summary = store.query(Some("file:///edited.rs"), MAX_DIAGNOSTICS_CAP);
        let ordered: Vec<&str> = summary
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(ordered, vec!["err", "warn", "info", "hint", "other error"]);
    }

    #[test]
    fn pull_unchanged_preserves_existing_items_and_result_id() {
        let mut store = DiagnosticsStore::new();
        store.update_pull(
            "file:///x.ts".to_string(),
            Some("r1".to_string()),
            Some(vec![mk_diag(
                "file:///x.ts",
                1,
                DiagnosticSeverity::Error,
                "type error",
            )]),
        );
        assert_eq!(store.previous_result_id("file:///x.ts"), Some("r1"));

        store.update_pull("file:///x.ts".to_string(), Some("r2".to_string()), None);
        assert_eq!(store.previous_result_id("file:///x.ts"), Some("r2"));
        let summary = store.query(Some("file:///x.ts"), MAX_DIAGNOSTICS_CAP);
        assert_eq!(summary.total_count, 1);
    }
}
