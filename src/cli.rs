use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use serde_json::{json, Value};

use crate::daemon::logger::default_log_dir;
use crate::daemon::registry::{
    default_global_config_path, detect_installed_servers, ServerDetection,
};
use crate::daemon::server::{
    query_daemon_status_if_running, run_foreground_daemon, send_daemon_request, DaemonConfig,
};
use crate::error::Result;
use crate::ipc::ipc_endpoint_display;
use crate::lsp::diagnostics::DiagnosticsSummary;

/// Persistent, sub-50ms polyglot LSP daemon and MCP server.
#[derive(Debug, Parser)]
#[command(name = "fastlsp", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start the MCP stdio server (Phase 2).
    Mcp,

    /// Manage the persistent background LSP daemon.
    Daemon(DaemonArgs),

    /// Retrieve prioritized diagnostics for a file (capped to top 20).
    Check(CheckArgs),

    /// Find references and call-site impact for a symbol.
    Impact(SymbolQueryArgs),

    /// Inspect hover signature, definition, and surrounding context for a symbol.
    Context(SymbolQueryArgs),

    /// List compact document symbols for a file.
    Outline(OutlineArgs),

    /// Editor / agent lifecycle hook adapter (Phase 2).
    Hook,

    /// Diagnose installed language servers, IPC channel, and environment health.
    Doctor(DoctorArgs),

    /// Run reproducible warm vs. cold latency benchmarks (Phase 2).
    Bench,

    /// Guided language server and client installation helper (Phase 2).
    Install,
}

#[derive(Debug, Args)]
pub struct DaemonArgs {
    /// Run the daemon directly in the foreground (logs strictly to rotating files).
    #[arg(long)]
    pub foreground: bool,

    /// Request graceful shutdown of the running background daemon.
    #[arg(long, conflicts_with = "foreground")]
    pub stop: bool,

    /// Query status of the currently running daemon.
    #[arg(long, conflicts_with_all = ["foreground", "stop"])]
    pub status: bool,

    /// Output status as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Path to the source file to check.
    pub file: PathBuf,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SymbolQueryArgs {
    /// Path to the source file containing the symbol.
    pub file: PathBuf,

    /// Identifier name to locate.
    pub symbol: String,

    /// Optional 1-based line hint to disambiguate multiple occurrences.
    #[arg(long)]
    pub line: Option<u32>,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct OutlineArgs {
    /// Path to the source file to outline.
    pub file: PathBuf,

    /// Output structured JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Output machine-readable JSON report.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    binary_version: &'static str,
    protocol_version: u32,
    platform: &'static str,
    arch: &'static str,
    ipc_endpoint: String,
    log_dir: String,
    global_config_path: String,
    cwd: String,
    wsl2_mnt_warning: Option<String>,
    daemon_running: bool,
    daemon_status: Option<Value>,
    servers: Vec<ServerDetection>,
}

/// Executes the parsed CLI subcommand.
pub async fn run() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Daemon(args) => handle_daemon(args).await,
        Commands::Doctor(args) => handle_doctor(args).await,
        Commands::Check(args) => handle_check(args).await,
        Commands::Impact(args) => handle_impact(args).await,
        Commands::Context(args) => handle_context(args).await,
        Commands::Outline(args) => handle_outline(args).await,
        Commands::Mcp => {
            println!("fastlsp mcp: MCP stdio server arrives in Phase 2 (v0.1.0).");
            Ok(())
        }
        Commands::Hook => {
            println!("fastlsp hook: lifecycle hook adapters arrive in Phase 2 (v0.1.0).");
            Ok(())
        }
        Commands::Bench => {
            println!("fastlsp bench: reproducible latency benchmarks arrive in Phase 2 (v0.1.0).");
            Ok(())
        }
        Commands::Install => {
            println!(
                "fastlsp install: guided language server installer arrives in Phase 2 (v0.1.0)."
            );
            Ok(())
        }
    }
}

async fn handle_daemon(args: DaemonArgs) -> Result<()> {
    if args.foreground {
        return run_foreground_daemon(DaemonConfig::default()).await;
    }

    if args.stop {
        match send_daemon_request("daemon/shutdown", json!({}), false).await {
            Ok(_) => {
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({ "stopped": true }))?
                    );
                } else {
                    println!("fastlsp daemon stopped.");
                }
            }
            Err(_) => {
                if args.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({ "stopped": false, "running": false })
                        )?
                    );
                } else {
                    println!("fastlsp daemon is not running.");
                }
            }
        }
        return Ok(());
    }

    if args.status {
        let status = query_daemon_status_if_running().await;
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "running": status.is_some(),
                    "status": status
                }))?
            );
        } else if let Some(st) = status {
            let pid = st.get("pid").and_then(Value::as_u64).unwrap_or(0);
            let uptime = st.get("uptime_secs").and_then(Value::as_u64).unwrap_or(0);
            let count = st
                .get("active_workspaces")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            println!(
                "fastlsp daemon running (pid={pid}, uptime={uptime}s, active_workspaces={count})"
            );
        } else {
            println!("fastlsp daemon is not running.");
        }
        return Ok(());
    }

    // Default `fastlsp daemon`: ensure background daemon is running and print status.
    let status = send_daemon_request("daemon/status", json!({}), true).await?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        let pid = status.get("pid").and_then(Value::as_u64).unwrap_or(0);
        println!(
            "fastlsp daemon active (pid={pid}, ipc={})",
            ipc_endpoint_display()
        );
    }
    Ok(())
}

async fn handle_doctor(args: DoctorArgs) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let servers = detect_installed_servers(Some(&cwd));
    let daemon_status = query_daemon_status_if_running().await;
    let wsl2_mnt_warning = detect_wsl2_mnt_pitfall(&cwd);

    let report = DoctorReport {
        binary_version: crate::BINARY_VERSION,
        protocol_version: crate::PROTOCOL_VERSION,
        platform: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        ipc_endpoint: ipc_endpoint_display(),
        log_dir: default_log_dir().display().to_string(),
        global_config_path: default_global_config_path().display().to_string(),
        cwd: cwd.display().to_string(),
        wsl2_mnt_warning,
        daemon_running: daemon_status.is_some(),
        daemon_status,
        servers,
    };

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!(
        "fastlsp doctor v{} (protocol v{})",
        report.binary_version, report.protocol_version
    );
    println!("Platform:       {}/{}", report.platform, report.arch);
    println!("IPC endpoint:   {}", report.ipc_endpoint);
    println!("Log directory:  {}", report.log_dir);
    println!("Global config:  {}", report.global_config_path);
    println!(
        "Daemon status:  {}",
        if report.daemon_running {
            "running"
        } else {
            "stopped"
        }
    );

    if let Some(warning) = &report.wsl2_mnt_warning {
        println!("WARNING:        {warning}");
    }

    println!("\nLanguage Servers:");
    for srv in &report.servers {
        let langs = srv.languages.join(",");
        if let Some(path) = &srv.resolved_path {
            println!(
                "  [OK]      {:<28} ({:<21}) -> {}",
                srv.preset_id,
                langs,
                path.display()
            );
        } else {
            println!(
                "  [MISSING] {:<28} ({:<21}) -> binary '{}' not found",
                srv.preset_id, langs, srv.binary_name
            );
        }
    }

    Ok(())
}

async fn handle_check(args: CheckArgs) -> Result<()> {
    let abs = std::fs::canonicalize(&args.file)?;
    let resp = send_daemon_request(
        "lsp/check",
        json!({ "file": abs.display().to_string() }),
        true,
    )
    .await?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        return Ok(());
    }

    let summary: DiagnosticsSummary = serde_json::from_value(resp)?;
    if summary.diagnostics.is_empty() {
        println!("No diagnostics.");
        return Ok(());
    }

    for diag in &summary.diagnostics {
        println!(
            "[{}] {}:{}:{} {}",
            diag.severity.label(),
            diag.uri,
            diag.range.start.line + 1,
            diag.range.start.character + 1,
            diag.message
        );
    }
    if let Some(notice) = summary.overflow_notice {
        println!("{notice}");
    }
    Ok(())
}

async fn handle_impact(args: SymbolQueryArgs) -> Result<()> {
    let abs = std::fs::canonicalize(&args.file)?;
    let resp = send_daemon_request(
        "lsp/impact",
        json!({
            "file": abs.display().to_string(),
            "symbol": args.symbol,
            "line": args.line
        }),
        true,
    )
    .await?;

    println!("{}", serde_json::to_string_pretty(&resp)?);
    Ok(())
}

async fn handle_context(args: SymbolQueryArgs) -> Result<()> {
    let abs = std::fs::canonicalize(&args.file)?;
    let resp = send_daemon_request(
        "lsp/context",
        json!({
            "file": abs.display().to_string(),
            "symbol": args.symbol,
            "line": args.line
        }),
        true,
    )
    .await?;

    println!("{}", serde_json::to_string_pretty(&resp)?);
    Ok(())
}

async fn handle_outline(args: OutlineArgs) -> Result<()> {
    let abs = std::fs::canonicalize(&args.file)?;
    let resp = send_daemon_request(
        "lsp/outline",
        json!({ "file": abs.display().to_string() }),
        true,
    )
    .await?;

    println!("{}", serde_json::to_string_pretty(&resp)?);
    Ok(())
}

/// Checks for the WSL2 `/mnt/<drive>/` 9P filesystem performance pitfall.
pub fn detect_wsl2_mnt_pitfall(cwd: &std::path::Path) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let proc_ver = std::fs::read_to_string("/proc/version").unwrap_or_default();
        let is_wsl = proc_ver.to_ascii_lowercase().contains("microsoft")
            || std::env::var_os("WSL_DISTRO_NAME").is_some();
        if is_wsl {
            return check_wsl_mnt_path(&cwd.to_string_lossy());
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cwd;
        None
    }
}

/// Pure path evaluator for WSL2 `/mnt/<drive>/` detection (unit-testable on all OSes).
pub fn check_wsl_mnt_path(cwd_str: &str) -> Option<String> {
    if let Some(rest) = cwd_str.strip_prefix("/mnt/") {
        let mut chars = rest.chars();
        if let (Some(drive), Some('/')) = (chars.next(), chars.next()) {
            if drive.is_ascii_alphabetic() {
                return Some(format!(
                    "Running inside WSL2 on Windows-mounted path '{cwd_str}'. Cross-OS 9P I/O severely degrades LSP indexing and file watching; move the repository to the Linux filesystem (e.g., ~/projects) or run native Windows fastlsp.exe."
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_wsl2_mnt_c_pitfall() {
        assert!(check_wsl_mnt_path("/mnt/c/Users/arthur/repo").is_some());
        assert!(check_wsl_mnt_path("/mnt/d/work/app").is_some());
        assert!(check_wsl_mnt_path("/home/arthur/projects/fastlsp").is_none());
    }
}
