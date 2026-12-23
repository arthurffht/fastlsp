use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item};

use crate::daemon::root::{canonicalize_best_effort, Language};
use crate::error::{FastLspError, Result};

/// Built-in trusted language server preset definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerPreset {
    pub id: &'static str,
    pub binary_name: &'static str,
    pub default_args: &'static [&'static str],
    pub languages: &'static [Language],
}

/// All trusted built-in language server presets.
pub const BUILTIN_PRESETS: &[ServerPreset] = &[
    ServerPreset {
        id: "vtsls",
        binary_name: "vtsls",
        default_args: &["--stdio"],
        languages: &[Language::TypeScript, Language::JavaScript],
    },
    ServerPreset {
        id: "typescript-language-server",
        binary_name: "typescript-language-server",
        default_args: &["--stdio"],
        languages: &[Language::TypeScript, Language::JavaScript],
    },
    ServerPreset {
        id: "basedpyright",
        binary_name: "basedpyright-langserver",
        default_args: &["--stdio"],
        languages: &[Language::Python],
    },
    ServerPreset {
        id: "pyright",
        binary_name: "pyright-langserver",
        default_args: &["--stdio"],
        languages: &[Language::Python],
    },
    ServerPreset {
        id: "rust-analyzer",
        binary_name: "rust-analyzer",
        default_args: &[],
        languages: &[Language::Rust],
    },
    ServerPreset {
        id: "gopls",
        binary_name: "gopls",
        default_args: &["serve"],
        languages: &[Language::Go],
    },
];

/// Looks up a trusted built-in preset by identifier.
pub fn preset_by_id(id: &str) -> Option<&'static ServerPreset> {
    BUILTIN_PRESETS.iter().find(|p| p.id == id)
}

/// Returns built-in presets ordered by preference for `language`.
pub fn presets_for_language(language: Language) -> Vec<&'static ServerPreset> {
    BUILTIN_PRESETS
        .iter()
        .filter(|p| p.languages.contains(&language))
        .collect()
}

/// User-level global configuration (`~/.config/fastlsp/config.toml` or
/// `%APPDATA%\fastlsp\config.toml`).
///
/// Only the user's global configuration may allowlist custom binary paths.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GlobalConfig {
    pub allowlisted_binaries: Vec<PathBuf>,
    pub preferred_presets: HashMap<String, String>,
}

/// Returns the platform-standard global user configuration path.
pub fn default_global_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = env::var("APPDATA") {
            if !appdata.is_empty() {
                return PathBuf::from(appdata).join("fastlsp").join("config.toml");
            }
        }
        if let Ok(profile) = env::var("USERPROFILE") {
            if !profile.is_empty() {
                return PathBuf::from(profile)
                    .join(".config")
                    .join("fastlsp")
                    .join("config.toml");
            }
        }
        PathBuf::from("fastlsp-config.toml")
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("fastlsp").join("config.toml");
            }
        }
        if let Ok(home) = env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join(".config")
                    .join("fastlsp")
                    .join("config.toml");
            }
        }
        PathBuf::from("fastlsp-config.toml")
    }
}

/// Loads `GlobalConfig` from disk if present, otherwise returns defaults.
pub fn load_global_config(path: &Path) -> Result<GlobalConfig> {
    if !path.is_file() {
        return Ok(GlobalConfig::default());
    }
    let raw = fs::read_to_string(path)?;
    parse_global_config(&raw)
}

/// Parses user global TOML configuration.
pub fn parse_global_config(toml_str: &str) -> Result<GlobalConfig> {
    let doc = toml_str
        .parse::<DocumentMut>()
        .map_err(|e| FastLspError::Config(format!("invalid global config TOML: {e}")))?;

    let mut cfg = GlobalConfig::default();

    if let Some(arr) = doc
        .get("security")
        .and_then(Item::as_table)
        .and_then(|t| t.get("allowlisted_binaries"))
        .and_then(Item::as_array)
        .or_else(|| doc.get("allowlisted_binaries").and_then(Item::as_array))
    {
        for val in arr.iter() {
            let s = val.as_str().ok_or_else(|| {
                FastLspError::Config("allowlisted_binaries entries must be strings".to_string())
            })?;
            cfg.allowlisted_binaries.push(PathBuf::from(s));
        }
    }

    if let Some(presets_tbl) = doc.get("presets").and_then(Item::as_table) {
        for (lang, item) in presets_tbl.iter() {
            let preset_id = item.as_str().ok_or_else(|| {
                FastLspError::Config(format!("preset for '{lang}' must be a string"))
            })?;
            if preset_by_id(preset_id).is_none() {
                return Err(FastLspError::Config(format!(
                    "unknown built-in preset '{preset_id}' in global config"
                )));
            }
            cfg.preferred_presets
                .insert(lang.to_string(), preset_id.to_string());
        }
    }

    Ok(cfg)
}

/// Validated per-language selection from a repository `fastlsp.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoServerSelection {
    Preset(&'static str),
    AllowlistedBinary(PathBuf),
}

/// Validated repository configuration parsed under the strict anti-RCE policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoConfig {
    pub servers: HashMap<String, RepoServerSelection>,
}

const ALWAYS_FORBIDDEN_KEYS: &[&str] = &["cmd", "exec", "shell", "args"];

/// Parses and validates a repository `fastlsp.toml` against the anti-RCE policy.
///
/// Security rules:
/// - Rejects any `cmd`, `exec`, `shell`, or `args` directives unconditionally.
/// - Rejects any `command` or `binary` directive unless its normalized path is
///   explicitly present in `global.allowlisted_binaries`.
/// - Only accepts known built-in presets in `preset = "..."`.
pub fn parse_repo_config(toml_str: &str, global: &GlobalConfig) -> Result<RepoConfig> {
    let doc = toml_str
        .parse::<DocumentMut>()
        .map_err(|e| FastLspError::Config(format!("invalid repo fastlsp.toml: {e}")))?;

    // Check top-level keys for prohibited command execution attempts.
    for (key, item) in doc.iter() {
        if ALWAYS_FORBIDDEN_KEYS.contains(&key) {
            return Err(FastLspError::SecurityPolicy(format!(
                "repository fastlsp.toml cannot specify '{key}'"
            )));
        }
        if key == "command" || key == "binary" {
            let raw = item.as_str().ok_or_else(|| {
                FastLspError::SecurityPolicy(format!(
                    "repository fastlsp.toml '{key}' is not allowed"
                ))
            })?;
            verify_allowlisted_binary(Path::new(raw), global)?;
        }
    }

    let mut cfg = RepoConfig::default();

    if let Some(servers_tbl) = doc.get("servers").and_then(Item::as_table) {
        for (lang, entry) in servers_tbl.iter() {
            let tbl = entry.as_table().ok_or_else(|| {
                FastLspError::Config(format!("[servers.{lang}] must be a TOML table"))
            })?;

            for (k, _) in tbl.iter() {
                if ALWAYS_FORBIDDEN_KEYS.contains(&k) {
                    return Err(FastLspError::SecurityPolicy(format!(
                        "repository fastlsp.toml cannot specify '[servers.{lang}].{k}'"
                    )));
                }
            }

            if let Some(cmd_item) = tbl.get("command").or_else(|| tbl.get("binary")) {
                let raw_path = cmd_item.as_str().ok_or_else(|| {
                    FastLspError::SecurityPolicy(format!(
                        "non-string command/binary rejected in [servers.{lang}]"
                    ))
                })?;
                let verified = verify_allowlisted_binary(Path::new(raw_path), global)?;
                cfg.servers.insert(
                    lang.to_string(),
                    RepoServerSelection::AllowlistedBinary(verified),
                );
                continue;
            }

            if let Some(preset_item) = tbl.get("preset") {
                let preset_id = preset_item.as_str().ok_or_else(|| {
                    FastLspError::Config(format!("[servers.{lang}].preset must be a string"))
                })?;
                let preset = preset_by_id(preset_id).ok_or_else(|| {
                    FastLspError::SecurityPolicy(format!(
                        "untrusted preset '{preset_id}' in [servers.{lang}]"
                    ))
                })?;
                cfg.servers
                    .insert(lang.to_string(), RepoServerSelection::Preset(preset.id));
            }
        }
    }

    Ok(cfg)
}

fn verify_allowlisted_binary(candidate: &Path, global: &GlobalConfig) -> Result<PathBuf> {
    if !candidate.is_absolute() {
        return Err(FastLspError::SecurityPolicy(format!(
            "repository binary '{}' must be an absolute path explicitly allowlisted in global config",
            candidate.display()
        )));
    }
    let normalized_candidate = normalize_for_allowlist(candidate);
    for allowed in &global.allowlisted_binaries {
        if normalize_for_allowlist(allowed) == normalized_candidate {
            return Ok(candidate.to_path_buf());
        }
    }

    Err(FastLspError::SecurityPolicy(format!(
        "repository binary '{}' is not allowlisted in user global config",
        candidate.display()
    )))
}

fn normalize_for_allowlist(path: &Path) -> String {
    let canonical = canonicalize_best_effort(path);
    let raw = canonical.to_string_lossy();
    let stripped = crate::lsp::uri::strip_windows_verbatim_prefix(&raw).replace('\\', "/");
    #[cfg(windows)]
    {
        stripped.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped
    }
}

/// Resolved executable command ready to spawn directly (never through a shell).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedServer {
    pub preset_id: String,
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub source: ResolutionSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionSource {
    WorkspaceVenv,
    WorkspaceNodeModules,
    SystemPath,
    AllowlistedConfig,
}

/// Resolves the best available language server executable for `language` within `workspace_root`.
pub fn resolve_server(
    language: Language,
    workspace_root: &Path,
    global: &GlobalConfig,
    repo: Option<&RepoConfig>,
) -> Result<ResolvedServer> {
    let lang_key = language.config_key();

    // 1. Honor validated repository config first (preset or user-allowlisted binary).
    if let Some(repo_cfg) = repo {
        if let Some(selection) = repo_cfg.servers.get(lang_key) {
            match selection {
                RepoServerSelection::AllowlistedBinary(path) => {
                    return Ok(ResolvedServer {
                        preset_id: "custom-allowlisted".to_string(),
                        executable: path.clone(),
                        args: Vec::new(),
                        source: ResolutionSource::AllowlistedConfig,
                    });
                }
                RepoServerSelection::Preset(preset_id) => {
                    if let Some(preset) = preset_by_id(preset_id) {
                        if let Some(found) = locate_preset_binary(preset, language, workspace_root)
                        {
                            return Ok(found);
                        }
                        return Err(FastLspError::ServerNotFound {
                            language: lang_key.to_string(),
                            tried: vec![preset.binary_name.to_string()],
                        });
                    }
                }
            }
        }
    }

    // 2. Build ordered preset list honoring user global preference.
    let mut presets = presets_for_language(language);
    if let Some(preferred) = global.preferred_presets.get(lang_key) {
        if let Some(pos) = presets.iter().position(|p| p.id == preferred) {
            let p = presets.remove(pos);
            presets.insert(0, p);
        }
    }

    let mut tried = Vec::new();
    for preset in presets {
        tried.push(preset.binary_name.to_string());
        if let Some(found) = locate_preset_binary(preset, language, workspace_root) {
            return Ok(found);
        }
    }

    Err(FastLspError::ServerNotFound {
        language: lang_key.to_string(),
        tried,
    })
}

fn locate_preset_binary(
    preset: &ServerPreset,
    language: Language,
    workspace_root: &Path,
) -> Option<ResolvedServer> {
    let args: Vec<String> = preset
        .default_args
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    // Workspace-local discovery first (`.venv` for Python, `node_modules/.bin` for TS/JS).
    match language {
        Language::Python => {
            for venv_name in [".venv", "venv"] {
                let bin_dir = if cfg!(windows) {
                    workspace_root.join(venv_name).join("Scripts")
                } else {
                    workspace_root.join(venv_name).join("bin")
                };
                if let Some(exe) = find_executable_in_dir(&bin_dir, preset.binary_name) {
                    return Some(ResolvedServer {
                        preset_id: preset.id.to_string(),
                        executable: exe,
                        args,
                        source: ResolutionSource::WorkspaceVenv,
                    });
                }
            }
        }
        Language::TypeScript | Language::JavaScript => {
            for ancestor in workspace_root.ancestors().take(4) {
                let nm_bin = ancestor.join("node_modules").join(".bin");
                if let Some(exe) = find_executable_in_dir(&nm_bin, preset.binary_name) {
                    return Some(ResolvedServer {
                        preset_id: preset.id.to_string(),
                        executable: exe,
                        args,
                        source: ResolutionSource::WorkspaceNodeModules,
                    });
                }
            }
        }
        Language::Rust | Language::Go => {}
    }

    // Fallback to system PATH using native PATHEXT resolution (no `cmd /c`).
    // Scan every PATH entry so a broken rustup proxy earlier in PATH does not
    // shadow a working `rust-analyzer` binary later in PATH.
    for exe in resolve_all_in_path(preset.binary_name) {
        if preset.id == "rust-analyzer" && !is_runnable_rust_analyzer(&exe) {
            continue;
        }
        return Some(ResolvedServer {
            preset_id: preset.id.to_string(),
            executable: exe,
            args,
            source: ResolutionSource::SystemPath,
        });
    }

    None
}

/// Verifies that a discovered `rust-analyzer` executable is genuinely installed
/// and runnable rather than an unpopulated `rustup` proxy shim (which may live
/// in `~/.cargo/bin`, Homebrew's `opt/rustup/bin`, or a custom `CARGO_HOME`).
pub fn is_runnable_rust_analyzer(exe: &Path) -> bool {
    let Ok(output) = std::process::Command::new(exe)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
    else {
        return false;
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    is_valid_rust_analyzer_version_output(output.status.success(), &stdout, &stderr)
}

fn is_valid_rust_analyzer_version_output(success: bool, stdout: &str, stderr: &str) -> bool {
    if !success || stdout.trim().is_empty() {
        return false;
    }
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    !combined.contains("unknown binary") && !combined.contains("not installed")
}

/// Probes `PATH` directories for the first matching `binary_name` without spawning any shell.
pub fn resolve_in_path(binary_name: &str) -> Option<PathBuf> {
    resolve_all_in_path(binary_name).into_iter().next()
}

/// Probes all `PATH` directories for matching `binary_name` executables in order.
pub fn resolve_all_in_path(binary_name: &str) -> Vec<PathBuf> {
    let Some(path_var) = env::var_os("PATH") else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    for dir in env::split_paths(&path_var) {
        if let Some(found) = find_executable_in_dir(&dir, binary_name) {
            matches.push(found);
        }
    }
    matches
}

/// Probes a single directory for an executable using native Windows `PATHEXT`
/// (without `cmd /c`) or Unix executable permission checks.
pub fn find_executable_in_dir(dir: &Path, binary_name: &str) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }

    #[cfg(windows)]
    {
        let direct = dir.join(binary_name);
        if direct.extension().is_some() && direct.is_file() {
            return Some(direct);
        }

        let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_string());
        for ext in pathext.split(';').filter(|s| !s.is_empty()) {
            let ext_clean = if ext.starts_with('.') {
                ext.to_string()
            } else {
                format!(".{ext}")
            };
            let candidate_lower =
                dir.join(format!("{binary_name}{}", ext_clean.to_ascii_lowercase()));
            if candidate_lower.is_file() {
                return Some(candidate_lower);
            }
            let candidate_orig = dir.join(format!("{binary_name}{ext_clean}"));
            if candidate_orig.is_file() {
                return Some(candidate_orig);
            }
        }
        if direct.is_file() {
            return Some(direct);
        }
        None
    }

    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let candidate = dir.join(binary_name);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
                return Some(candidate);
            }
        }
        None
    }
}

/// Diagnostic status of a single built-in server preset reported by `fastlsp doctor`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerDetection {
    pub preset_id: String,
    pub binary_name: String,
    pub languages: Vec<String>,
    pub installed: bool,
    pub resolved_path: Option<PathBuf>,
    pub source: Option<ResolutionSource>,
}

/// Scans all built-in presets against `workspace_root` (optional) and system `PATH`.
pub fn detect_installed_servers(workspace_root: Option<&Path>) -> Vec<ServerDetection> {
    let fallback_root = workspace_root.unwrap_or_else(|| Path::new("."));
    BUILTIN_PRESETS
        .iter()
        .map(|preset| {
            let primary_lang = preset.languages[0];
            let found = locate_preset_binary(preset, primary_lang, fallback_root);
            ServerDetection {
                preset_id: preset.id.to_string(),
                binary_name: preset.binary_name.to_string(),
                languages: preset
                    .languages
                    .iter()
                    .map(|l| l.display_name().to_string())
                    .collect(),
                installed: found.is_some(),
                resolved_path: found.as_ref().map(|r| r.executable.clone()),
                source: found.map(|r| r.source),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_arbitrary_command_in_repo_config() {
        let global = GlobalConfig::default();
        let malicious = r#"
[servers.rust]
command = "C:/Windows/System32/calc.exe"
"#;
        let err = parse_repo_config(malicious, &global).unwrap_err();
        assert!(matches!(err, FastLspError::SecurityPolicy(_)));
    }

    #[test]
    fn rejects_shell_or_args_in_repo_config() {
        let global = GlobalConfig::default();
        let malicious = r#"
[servers.python]
preset = "basedpyright"
args = ["--malicious"]
"#;
        let err = parse_repo_config(malicious, &global).unwrap_err();
        assert!(matches!(err, FastLspError::SecurityPolicy(_)));
    }

    #[test]
    fn accepts_valid_builtin_preset_in_repo_config() {
        let global = GlobalConfig::default();
        let valid = r#"
[servers.typescript]
preset = "vtsls"

[servers.python]
preset = "basedpyright"
"#;
        let parsed = parse_repo_config(valid, &global).unwrap();
        assert_eq!(
            parsed.servers.get("typescript"),
            Some(&RepoServerSelection::Preset("vtsls"))
        );
        assert_eq!(
            parsed.servers.get("python"),
            Some(&RepoServerSelection::Preset("basedpyright"))
        );
    }

    #[test]
    fn rejects_unknown_preset_in_repo_config() {
        let global = GlobalConfig::default();
        let invalid = r#"
[servers.rust]
preset = "evil-custom-lsp"
"#;
        let err = parse_repo_config(invalid, &global).unwrap_err();
        assert!(matches!(err, FastLspError::SecurityPolicy(_)));
    }

    #[test]
    fn permits_binary_explicitly_allowlisted_in_global_config() {
        let tmp = tempfile::tempdir().unwrap();
        let custom_bin = tmp.path().join("my-custom-lsp");
        fs::write(&custom_bin, "binary").unwrap();

        let global = GlobalConfig {
            allowlisted_binaries: vec![custom_bin.clone()],
            preferred_presets: HashMap::new(),
        };

        let escaped = custom_bin.display().to_string().replace('\\', "\\\\");
        let repo_toml = format!("[servers.rust]\nbinary = \"{escaped}\"\n");
        let parsed = parse_repo_config(&repo_toml, &global).unwrap();
        assert_eq!(
            parsed.servers.get("rust"),
            Some(&RepoServerSelection::AllowlistedBinary(custom_bin))
        );
    }

    #[test]
    fn discovers_workspace_local_venv_and_node_modules_binaries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let venv_bin = if cfg!(windows) {
            root.join(".venv").join("Scripts")
        } else {
            root.join(".venv").join("bin")
        };
        fs::create_dir_all(&venv_bin).unwrap();
        let py_bin_name = if cfg!(windows) {
            "basedpyright-langserver.exe"
        } else {
            "basedpyright-langserver"
        };
        let py_exe = venv_bin.join(py_bin_name);
        fs::write(&py_exe, "stub").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&py_exe, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let resolved =
            resolve_server(Language::Python, root, &GlobalConfig::default(), None).unwrap();
        assert_eq!(resolved.source, ResolutionSource::WorkspaceVenv);
        assert_eq!(resolved.executable, py_exe);
    }

    #[test]
    fn parses_global_config_allowlist_and_presets() {
        let toml = r#"
[security]
allowlisted_binaries = ["/opt/custom/lsp-server"]

[presets]
python = "basedpyright"
typescript = "vtsls"
"#;
        let cfg = parse_global_config(toml).unwrap();
        assert_eq!(
            cfg.allowlisted_binaries,
            vec![PathBuf::from("/opt/custom/lsp-server")]
        );
        assert_eq!(
            cfg.preferred_presets.get("python").map(String::as_str),
            Some("basedpyright")
        );
    }

    #[test]
    fn validates_rust_analyzer_version_output_against_rustup_proxies() {
        assert!(is_valid_rust_analyzer_version_output(
            true,
            "rust-analyzer 1.100.1 (20ddd0171 2026-11-25)\n",
            ""
        ));
        assert!(!is_valid_rust_analyzer_version_output(
            false,
            "",
            "error: Unknown binary 'rust-analyzer' in official toolchain 'stable'.\n"
        ));
        assert!(!is_valid_rust_analyzer_version_output(
            true,
            "",
            "error: component 'rust-analyzer' is not installed\n"
        ));
        assert!(!is_valid_rust_analyzer_version_output(
            true,
            "error: 'rust-analyzer' is not installed for the toolchain 'stable'\n",
            ""
        ));
        assert!(!is_valid_rust_analyzer_version_output(true, "   \n", ""));
    }
}
