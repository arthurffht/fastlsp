//! Runtime configuration of the daemon and its defaults.

use std::path::PathBuf;
use std::time::Duration;

use crate::daemon::logger::default_log_dir;
use crate::daemon::sync::DEFAULT_MAX_OPEN_DOCUMENTS;
use crate::lsp::settle::WaitLimits;

/// Environment variable overriding the idle eviction and daemon shutdown timeout in seconds.
pub const IDLE_TIMEOUT_ENV_VAR: &str = "FASTLSP_IDLE_TIMEOUT_SECS";

/// Default idle timeout in seconds (15 minutes).
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 15 * 60;

/// Minimum allowed idle timeout in seconds (prevents thrashing active LSP servers).
pub const MIN_IDLE_TIMEOUT_SECS: u64 = 30;

/// Maximum allowed idle timeout in seconds (24 hours).
pub const MAX_IDLE_TIMEOUT_SECS: u64 = 24 * 60 * 60;

/// Environment variable overriding how many language servers are kept warm.
pub const MAX_SERVERS_ENV_VAR: &str = "FASTLSP_MAX_SERVERS";

/// Default maximum number of concurrently warm `(manifest_root, language)` sessions. Every
/// package of a monorepo takes one.
pub const DEFAULT_MAX_WORKSPACES: usize = 6;

/// Highest number of warm language servers that can be configured.
pub const MAX_MAX_SERVERS: usize = 64;

/// Default idle timeout before evicting inactive workspaces and shutting down the daemon.
pub const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS);

/// Default memory limit of one language server including its child processes (2 GiB).
pub const DEFAULT_MAX_CHILD_RSS_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Environment variable overriding how many seconds requests wait for a language server to
/// load a project.
pub const INDEXING_TIMEOUT_ENV_VAR: &str = "FASTLSP_INDEXING_TIMEOUT_SECS";

/// Maximum time requests can be made to wait for a language server to load a project.
pub const MAX_INDEXING_TIMEOUT_SECS: u64 = 10 * 60;

/// Parses and clamps an optional `FASTLSP_INDEXING_TIMEOUT_SECS` value. Missing or invalid
/// values stand for the default of each language.
pub fn parse_indexing_timeout_secs(raw: Option<&str>) -> Option<Duration> {
    let secs = raw?.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(
        secs.clamp(1, MAX_INDEXING_TIMEOUT_SECS),
    ))
}

/// Parses and clamps an optional `FASTLSP_MAX_SERVERS` value. Missing or invalid values stand
/// for `DEFAULT_MAX_WORKSPACES`.
pub fn parse_max_servers(raw: Option<&str>) -> usize {
    raw.and_then(|raw| raw.trim().parse::<usize>().ok())
        .map_or(DEFAULT_MAX_WORKSPACES, |max| max.clamp(1, MAX_MAX_SERVERS))
}

/// Parses and clamps an optional `FASTLSP_IDLE_TIMEOUT_SECS` value into a safe `Duration`.
///
/// Missing, empty, or invalid values fall back to `DEFAULT_IDLE_TTL` (900s).
/// Valid integers are clamped to `[MIN_IDLE_TIMEOUT_SECS, MAX_IDLE_TIMEOUT_SECS]`.
pub fn parse_idle_timeout_secs(raw: Option<&str>) -> Duration {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_IDLE_TTL;
    };
    match trimmed.parse::<u64>() {
        Ok(secs) => Duration::from_secs(secs.clamp(MIN_IDLE_TIMEOUT_SECS, MAX_IDLE_TIMEOUT_SECS)),
        Err(_) => DEFAULT_IDLE_TTL,
    }
}

/// Reads `FASTLSP_IDLE_TIMEOUT_SECS` from the process environment with clamping and default fallback.
pub fn resolve_idle_timeout_from_env() -> Duration {
    let raw = std::env::var(IDLE_TIMEOUT_ENV_VAR).ok();
    parse_idle_timeout_secs(raw.as_deref())
}

/// Runtime configuration for the persistent `fastlsp` daemon.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub max_workspaces: usize,
    /// Documents kept open per language server before the least recently used is closed.
    pub max_open_documents: usize,
    pub idle_ttl: Duration,
    /// Memory a language server may use together with its child processes.
    pub max_child_rss_bytes: u64,
    pub log_dir: PathBuf,
    pub wait_limits: WaitLimits,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            max_workspaces: parse_max_servers(std::env::var(MAX_SERVERS_ENV_VAR).ok().as_deref()),
            max_open_documents: DEFAULT_MAX_OPEN_DOCUMENTS,
            idle_ttl: resolve_idle_timeout_from_env(),
            max_child_rss_bytes: DEFAULT_MAX_CHILD_RSS_BYTES,
            log_dir: default_log_dir(),
            wait_limits: WaitLimits {
                cold_start: parse_indexing_timeout_secs(
                    std::env::var(INDEXING_TIMEOUT_ENV_VAR).ok().as_deref(),
                ),
                ..WaitLimits::default()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_servers_env_parsing_defaults_and_clamps() {
        for invalid in [None, Some(""), Some("many"), Some("-1"), Some("2.5")] {
            assert_eq!(parse_max_servers(invalid), DEFAULT_MAX_WORKSPACES);
        }
        for (raw, max) in [("0", 1), (" 1 ", 1), ("12", 12), ("9999", MAX_MAX_SERVERS)] {
            assert_eq!(parse_max_servers(Some(raw)), max);
        }
    }

    #[test]
    fn indexing_timeout_env_is_optional_and_clamped() {
        for invalid in [None, Some(""), Some("soon"), Some("-1")] {
            assert_eq!(parse_indexing_timeout_secs(invalid), None);
        }
        for (raw, secs) in [
            ("0", 1),
            (" 45 ", 45),
            ("9999999", MAX_INDEXING_TIMEOUT_SECS),
        ] {
            assert_eq!(
                parse_indexing_timeout_secs(Some(raw)),
                Some(Duration::from_secs(secs))
            );
        }
    }

    #[test]
    fn idle_timeout_env_parsing_defaults_and_clamps() {
        assert_eq!(parse_idle_timeout_secs(None), DEFAULT_IDLE_TTL);
        assert_eq!(parse_idle_timeout_secs(Some("")), DEFAULT_IDLE_TTL);
        assert_eq!(parse_idle_timeout_secs(Some("   ")), DEFAULT_IDLE_TTL);
        assert_eq!(parse_idle_timeout_secs(Some("invalid")), DEFAULT_IDLE_TTL);
        assert_eq!(parse_idle_timeout_secs(Some("-50")), DEFAULT_IDLE_TTL);

        // Clamps below minimum to MIN_IDLE_TIMEOUT_SECS (30s)
        assert_eq!(
            parse_idle_timeout_secs(Some("0")),
            Duration::from_secs(MIN_IDLE_TIMEOUT_SECS)
        );
        assert_eq!(
            parse_idle_timeout_secs(Some("5")),
            Duration::from_secs(MIN_IDLE_TIMEOUT_SECS)
        );

        // Accepts in-range values verbatim
        assert_eq!(
            parse_idle_timeout_secs(Some("120")),
            Duration::from_secs(120)
        );
        assert_eq!(
            parse_idle_timeout_secs(Some(" 600 ")),
            Duration::from_secs(600)
        );

        // Clamps above maximum to MAX_IDLE_TIMEOUT_SECS (86400s)
        assert_eq!(
            parse_idle_timeout_secs(Some("9999999")),
            Duration::from_secs(MAX_IDLE_TIMEOUT_SECS)
        );
    }
}
