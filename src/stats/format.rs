//! Terminal output of the stats summary.

use super::ledger::StatsSnapshot;
use super::storage::default_stats_path;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
