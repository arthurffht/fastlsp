pub mod adapters;
pub mod rules;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::error::{FastLspError, Result};
use crate::install::adapters::{apply_client_config, render_config_snippet, ConfigAction};
use crate::install::rules::{apply_rules_file, RulesAction};

/// Tier-1 verified MCP client targets supported by `fastlsp install`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientTarget {
    Codex,
    Claude,
    Antigravity,
}

impl ClientTarget {
    /// Returns all Tier-1 supported client targets in deterministic order.
    pub const ALL: &'static [ClientTarget] = &[
        ClientTarget::Codex,
        ClientTarget::Claude,
        ClientTarget::Antigravity,
    ];

    /// Canonical CLI identifier for this client.
    pub fn id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
        }
    }

    /// Relative MCP configuration file path under the user's home directory.
    pub fn config_path(self, home: &Path) -> PathBuf {
        match self {
            Self::Codex => home.join(".codex").join("config.toml"),
            Self::Claude => home.join(".claude.json"),
            Self::Antigravity => home.join(".gemini").join("config").join("mcp_config.json"),
        }
    }

    /// Relative behavioral rules file path under the user's home directory.
    pub fn rules_path(self, home: &Path) -> PathBuf {
        match self {
            Self::Codex => home.join(".codex").join("AGENTS.md"),
            Self::Claude => home.join(".claude").join("CLAUDE.md"),
            Self::Antigravity => home.join(".gemini").join("GEMINI.md"),
        }
    }
}

/// Output format for `--print-config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintConfigFormat {
    Json,
    Toml,
}

/// Options controlling `fastlsp install` execution.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub targets: Vec<ClientTarget>,
    pub dry_run: bool,
    pub uninstall: bool,
    pub with_rules: bool,
    pub home_dir: Option<PathBuf>,
}

/// Outcome for a single client target operation.
#[derive(Debug, Clone)]
pub struct ClientOperationReport {
    pub client: ClientTarget,
    pub config_path: PathBuf,
    pub config_backup: Option<PathBuf>,
    pub config_action: ConfigAction,
    pub rules_path: Option<PathBuf>,
    pub rules_backup: Option<PathBuf>,
    pub rules_action: Option<RulesAction>,
}

/// Resolves the user home directory from `override_dir` or platform environment variables.
pub fn resolve_home_dir(override_dir: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }

    #[cfg(windows)]
    {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            if !profile.is_empty() {
                return Ok(PathBuf::from(profile));
            }
        }
        if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
            if !drive.is_empty() && !path.is_empty() {
                return Ok(PathBuf::from(format!("{drive}{path}")));
            }
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home));
        }
    }

    Err(FastLspError::Config(
        "unable to determine user home directory; pass --home <dir>".to_string(),
    ))
}

/// Computes `<file>.fastlsp.bak` backup path for any target path (including dotfiles).
pub fn backup_path(path: &Path) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(".fastlsp.bak");
    PathBuf::from(os)
}

/// Renders a ready-to-paste MCP configuration snippet for `--print-config`.
pub fn print_config_snippet(format: PrintConfigFormat) -> String {
    render_config_snippet(format)
}

/// Executes install or uninstall across all selected Tier-1 client targets.
pub fn run_install(opts: &InstallOptions) -> Result<Vec<ClientOperationReport>> {
    let home = resolve_home_dir(opts.home_dir.as_deref())?;
    let mut reports = Vec::with_capacity(opts.targets.len());

    for &client in &opts.targets {
        let config_path = client.config_path(&home);
        let (config_action, config_backup) =
            apply_client_config(client, &config_path, opts.uninstall, opts.dry_run)?;

        let (rules_path, rules_action, rules_backup) = if opts.with_rules || opts.uninstall {
            let r_path = client.rules_path(&home);
            let should_touch = opts.with_rules || (opts.uninstall && r_path.is_file());
            if should_touch {
                let (action, bak) = apply_rules_file(&r_path, opts.uninstall, opts.dry_run)?;
                (Some(r_path), Some(action), bak)
            } else {
                (None, None, None)
            }
        } else {
            (None, None, None)
        };

        reports.push(ClientOperationReport {
            client,
            config_path,
            config_backup,
            config_action,
            rules_path,
            rules_backup,
            rules_action,
        });
    }

    Ok(reports)
}

/// Formats human-readable summary lines for `fastlsp install`.
pub fn format_install_reports(reports: &[ClientOperationReport], dry_run: bool) -> String {
    let prefix = if dry_run { "[dry-run] " } else { "" };
    let mut lines = Vec::new();
    for r in reports {
        let bak_note = match &r.config_backup {
            Some(b) => format!(" (backup: {})", b.display()),
            None => String::new(),
        };
        lines.push(format!(
            "{prefix}[{}] config {:?}: {}{bak_note}",
            r.client.id(),
            r.config_action,
            r.config_path.display()
        ));

        if let (Some(rp), Some(ra)) = (&r.rules_path, r.rules_action) {
            let r_bak = match &r.rules_backup {
                Some(b) => format!(" (backup: {})", b.display()),
                None => String::new(),
            };
            lines.push(format!(
                "{prefix}[{}] rules  {:?}: {}{r_bak}",
                r.client.id(),
                ra,
                rp.display()
            ));
        }
    }
    lines.join("\n")
}
