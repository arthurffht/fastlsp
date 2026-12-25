use std::env;

const MAX_ANCESTOR_DEPTH: usize = 6;

const ENV_CLIENTS: &[(&str, &str)] = &[
    ("GROK_BUILD", "Grok Build"),
    ("OPENCODE", "OpenCode"),
    ("OPENCODE_CLIENT", "OpenCode"),
    ("CURSOR_AGENT", "Grok Build"),
    ("CURSOR_TRACE_ID", "Grok Build"),
    ("CLAUDECODE", "Claude Code"),
    ("CLAUDE_CODE", "Claude Code"),
    ("CODEX_CLI", "Codex"),
    ("OPENAI_CODEX", "Codex"),
    ("ANTIGRAVITY", "Antigravity"),
    ("T3_CODE", "T3 Code"),
    ("WINDSURF_SESSION", "Windsurf"),
    ("ZED_TERM", "Zed"),
];

#[derive(Debug, Clone)]
struct AncestorProcess {
    name: String,
    cmdline: Option<Vec<String>>,
}

fn has_token(lower: &str, token: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part == token)
}

fn known(name: &str) -> Option<&'static str> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    // Check more specific names before broader or overlapping terms (e.g. "opencode" before "code").
    for (key, label) in [
        ("grok build", "Grok Build"),
        ("grok-build", "Grok Build"),
        ("grok", "Grok Build"),
        ("opencode", "OpenCode"),
        ("open-code", "OpenCode"),
        ("open code", "OpenCode"),
        ("claude code", "Claude Code"),
        ("claude-code", "Claude Code"),
        ("claude", "Claude Code"),
        ("openai-codex", "Codex"),
        ("codex", "Codex"),
        ("antigravity", "Antigravity"),
        ("t3 code", "T3 Code"),
        ("t3-code", "T3 Code"),
        ("t3code", "T3 Code"),
        ("cursor", "Grok Build"),
        ("windsurf", "Windsurf"),
        ("visual studio code", "VS Code"),
        ("vs code", "VS Code"),
        ("vs-code", "VS Code"),
        ("vscode", "VS Code"),
        ("code-insiders", "VS Code"),
        ("code - insiders", "VS Code"),
    ] {
        if lower.contains(key) {
            return Some(label);
        }
    }
    if has_token(&lower, "t3") {
        return Some("T3 Code");
    }
    if has_token(&lower, "zed") {
        return Some("Zed");
    }
    if matches!(lower.as_str(), "code" | "code.exe") {
        return Some("VS Code");
    }
    if lower == "cli" {
        return Some("CLI");
    }
    None
}

fn clean(name: &str) -> Option<String> {
    let name: String = name.chars().filter(|c| !c.is_control()).take(128).collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn exe_stem(name: &str) -> String {
    let base = name
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base).to_owned()
}

fn is_shell_wrapper(stem: &str) -> bool {
    matches!(
        stem,
        "cmd"
            | "powershell"
            | "pwsh"
            | "bash"
            | "zsh"
            | "sh"
            | "dash"
            | "ash"
            | "fish"
            | "nu"
            | "elvish"
            | "tcsh"
            | "csh"
            | "ksh"
            | "conhost"
            | "openconsole"
            | "mintty"
            | "tmux"
            | "screen"
    )
}

fn is_runtime_wrapper(stem: &str) -> bool {
    matches!(
        stem,
        "node"
            | "nodejs"
            | "bun"
            | "deno"
            | "npx"
            | "npm"
            | "pnpm"
            | "yarn"
            | "env"
            | "electron"
            | "python"
            | "python3"
            | "ruby"
            | "mainthread"
    )
}

fn match_process_name(name: &str) -> Option<&'static str> {
    let stem = exe_stem(name);
    if is_shell_wrapper(&stem) {
        return None;
    }
    if matches!(stem.as_str(), "code" | "code-insiders" | "code - insiders") {
        return Some("VS Code");
    }
    if is_runtime_wrapper(&stem) {
        // Still allow bundle paths like `/Applications/Visual Studio Code.app/.../Electron`.
        return known(name);
    }
    known(name)
}

fn match_ancestor(proc_info: &AncestorProcess) -> Option<&'static str> {
    let stem = exe_stem(&proc_info.name);
    if is_shell_wrapper(&stem) {
        return None;
    }
    if let Some(label) = match_process_name(&proc_info.name) {
        return Some(label);
    }
    if let Some(args) = proc_info.cmdline.as_deref() {
        // Check argv[0] (handles Linux 15-char comm truncation) and, for runtime
        // wrappers like node/bun/python/electron, the first non-flag script path.
        if let Some(arg0) = args.first() {
            if let Some(label) = match_process_name(arg0) {
                return Some(label);
            }
        }
        if is_runtime_wrapper(&stem) {
            if let Some(script) = args.iter().skip(1).find(|a| !a.starts_with('-')) {
                if let Some(label) = known(script) {
                    return Some(label);
                }
            }
        }
    }
    None
}

fn resolve_from_ancestors(ancestors: &[AncestorProcess]) -> Option<&'static str> {
    ancestors
        .iter()
        .take(MAX_ANCESTOR_DEPTH)
        .find_map(match_ancestor)
}

pub fn normalize_client_label(raw: &str) -> String {
    match clean(raw) {
        Some(cleaned) => known(&cleaned).unwrap_or(&cleaned).into(),
        None => "Unknown".into(),
    }
}

fn detect_client_with<F, G>(
    session: Option<&str>,
    fallback: &str,
    get_env: F,
    get_ancestors: G,
) -> String
where
    F: Fn(&str) -> Option<String>,
    G: FnOnce() -> Vec<AncestorProcess>,
{
    if let Some(label) = get_env("FASTLSP_CLIENT").and_then(|s| clean(&s)) {
        return known(&label).unwrap_or(&label).into();
    }
    if let Some(name) = session.and_then(clean) {
        return known(&name).unwrap_or(&name).into();
    }
    for (key, label) in ENV_CLIENTS {
        if get_env(key).is_some_and(|v| !v.is_empty()) {
            return (*label).into();
        }
    }
    resolve_from_ancestors(&get_ancestors())
        .unwrap_or(fallback)
        .into()
}

pub fn detect_client(session: Option<&str>, fallback: &str) -> String {
    detect_client_with(
        session,
        fallback,
        |key| env::var(key).ok(),
        ancestor_processes,
    )
}

#[cfg(windows)]
#[allow(unsafe_code, reason = "walks a Win32 process snapshot")]
fn ancestor_processes() -> Vec<AncestorProcess> {
    use std::collections::{HashMap, HashSet};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::*,
    };

    let mut table: HashMap<u32, (u32, String)> = HashMap::new();
    // SAFETY: CreateToolhelp32Snapshot returns either INVALID_HANDLE_VALUE or a
    // valid snapshot handle that we close before returning. PROCESSENTRY32W is
    // zero-initialized with dwSize set to its exact byte size as required by Win32.
    unsafe {
        let handle = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if handle == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of_val(&entry) as u32;
        let mut ok = Process32FirstW(handle, &mut entry);
        while ok != 0 {
            let len = entry.szExeFile.iter().take_while(|&&c| c != 0).count();
            let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
            table.insert(entry.th32ProcessID, (entry.th32ParentProcessID, exe));
            ok = Process32NextW(handle, &mut entry);
        }
        CloseHandle(handle);
    }

    let mut ancestors = Vec::with_capacity(MAX_ANCESTOR_DEPTH);
    let self_pid = std::process::id();
    let Some(&(mut pid, _)) = table.get(&self_pid) else {
        return ancestors;
    };
    let mut visited = HashSet::new();
    visited.insert(self_pid);

    for _ in 0..MAX_ANCESTOR_DEPTH {
        if pid == 0 || !visited.insert(pid) {
            break;
        }
        let Some((ppid, name)) = table.get(&pid) else {
            break;
        };
        ancestors.push(AncestorProcess {
            name: name.clone(),
            cmdline: None,
        });
        pid = *ppid;
    }
    ancestors
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_ppid(status: &str) -> Option<u32> {
    status.lines().find_map(|line| {
        line.strip_prefix("PPid:")
            .and_then(|rest| rest.trim().parse::<u32>().ok())
    })
}

#[cfg(any(target_os = "linux", test))]
fn parse_cmdline_bytes(bytes: &[u8]) -> Option<Vec<String>> {
    let args: Vec<String> = bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    (!args.is_empty()).then_some(args)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code, reason = "calls `getppid`")]
fn ancestor_processes() -> Vec<AncestorProcess> {
    use std::collections::HashSet;

    let mut ancestors = Vec::with_capacity(MAX_ANCESTOR_DEPTH);
    // SAFETY: getppid has no preconditions.
    let mut pid = unsafe { libc::getppid() }.max(0) as u32;
    let mut visited = HashSet::new();
    visited.insert(std::process::id());

    for _ in 0..MAX_ANCESTOR_DEPTH {
        if pid <= 1 || !visited.insert(pid) {
            break;
        }
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .and_then(|bytes| parse_cmdline_bytes(&bytes));
        if comm.is_empty() && cmdline.is_none() {
            break;
        }
        let name = if comm.is_empty() {
            cmdline
                .as_ref()
                .and_then(|args| args.first())
                .cloned()
                .unwrap_or_default()
        } else {
            comm
        };
        ancestors.push(AncestorProcess { name, cmdline });

        let Some(ppid) = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|s| parse_proc_status_ppid(&s))
        else {
            break;
        };
        pid = ppid;
    }
    ancestors
}

#[cfg(any(target_os = "macos", test))]
fn parse_ps_ppid_comm(output: &str) -> Option<(u32, String)> {
    let line = output.lines().find(|l| !l.trim().is_empty())?.trim();
    let split_idx = line.find(char::is_whitespace)?;
    let ppid = line[..split_idx].trim().parse::<u32>().ok()?;
    let comm = line[split_idx..].trim();
    (!comm.is_empty()).then(|| (ppid, comm.to_owned()))
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "calls `getppid`")]
fn ancestor_processes() -> Vec<AncestorProcess> {
    use std::collections::HashSet;

    let mut ancestors = Vec::with_capacity(MAX_ANCESTOR_DEPTH);
    // SAFETY: getppid has no preconditions.
    let mut pid = unsafe { libc::getppid() }.max(0) as u32;
    let mut visited = HashSet::new();
    visited.insert(std::process::id());

    for _ in 0..MAX_ANCESTOR_DEPTH {
        if pid <= 1 || !visited.insert(pid) {
            break;
        }
        let Ok(out) = std::process::Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "ppid=,comm="])
            .output()
        else {
            break;
        };
        if !out.status.success() {
            break;
        }
        let Ok(stdout) = String::from_utf8(out.stdout) else {
            break;
        };
        let Some((ppid, comm)) = parse_ps_ppid_comm(&stdout) else {
            break;
        };
        ancestors.push(AncestorProcess {
            name: comm,
            cmdline: None,
        });
        pid = ppid;
    }
    ancestors
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn ancestor_processes() -> Vec<AncestorProcess> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_names_map_known_aliases_and_preserve_universal_mcp_clients() {
        for (name, label) in [
            ("GROK", "Grok Build"),
            ("Grok Build", "Grok Build"),
            ("grok-build", "Grok Build"),
            ("Cursor", "Grok Build"),
            ("Cursor Agent", "Grok Build"),
            ("cursor", "Grok Build"),
            ("opencode", "OpenCode"),
            ("OpenCode", "OpenCode"),
            ("opencode-cli", "OpenCode"),
            ("open-code", "OpenCode"),
            ("claude-code", "Claude Code"),
            ("Claude Code", "Claude Code"),
            ("openai-codex", "Codex"),
            ("codex", "Codex"),
            ("antigravity", "Antigravity"),
            ("t3", "T3 Code"),
            ("t3-code", "T3 Code"),
            ("T3 Code", "T3 Code"),
            ("windsurf", "Windsurf"),
            ("zed", "Zed"),
            ("zed-editor", "Zed"),
            ("Visual Studio Code", "VS Code"),
            ("VS Code", "VS Code"),
            ("vscode", "VS Code"),
            ("code", "VS Code"),
            ("code.exe", "VS Code"),
            ("code-insiders", "VS Code"),
            ("CLI", "CLI"),
        ] {
            assert_eq!(known(name), Some(label), "failed for input '{name}'");
        }
        assert_eq!(known("cursor"), Some("Grok Build"));
        assert_eq!(known("cursor"), known("grok-build"));
        assert_ne!(known("opencode"), known("vscode"));
        assert_eq!(known("analyzed"), None);
        assert_eq!(known("gpt3"), None);
        assert_eq!(known("my-custom-agent"), None);
        assert_eq!(known("neovim-mcp"), None);
        assert_eq!(known("cline"), None);
        assert_eq!(known("roo-code"), None);
        assert_eq!(clean(" Demo\n"), Some("Demo".into()));

        // Any custom MCP client name is normalized cleanly and preserved verbatim.
        for custom in ["my-custom-agent", "neovim-mcp", "cline", "roo-code"] {
            assert_eq!(normalize_client_label(custom), custom);
            assert_eq!(
                detect_client_with(Some(custom), "Unknown", |_| None, Vec::new),
                custom
            );
            assert_eq!(
                detect_client_with(
                    None,
                    "Unknown",
                    |k| (k == "FASTLSP_CLIENT").then(|| format!("  {custom}\r\n")),
                    Vec::new
                ),
                custom
            );
        }
        assert_eq!(normalize_client_label("Cursor"), "Grok Build");
        assert_eq!(normalize_client_label(" \t\n "), "Unknown");
    }

    #[test]
    fn detect_priority_override_session_env_ancestors_fallback() {
        let env_none = |_: &str| None;
        let ancestors_cursor = || {
            vec![
                AncestorProcess {
                    name: "powershell.exe".into(),
                    cmdline: None,
                },
                AncestorProcess {
                    name: "Cursor.exe".into(),
                    cmdline: None,
                },
            ]
        };

        // 1. FASTLSP_CLIENT override wins over everything (and normalizes known aliases).
        let label = detect_client_with(
            Some("claude-code"),
            "CLI",
            |k| (k == "FASTLSP_CLIENT").then(|| "Custom Override".into()),
            ancestors_cursor,
        );
        assert_eq!(label, "Custom Override");
        assert_eq!(
            detect_client_with(
                None,
                "CLI",
                |k| (k == "FASTLSP_CLIENT").then(|| "cursor".into()),
                Vec::new,
            ),
            "Grok Build"
        );

        // 2. MCP clientInfo.name wins over env vars and ancestors.
        let label = detect_client_with(
            Some("opencode-mcp"),
            "Unknown",
            |k| (k == "CURSOR_AGENT").then(|| "1".into()),
            ancestors_cursor,
        );
        assert_eq!(label, "OpenCode");

        let custom_label = detect_client_with(
            Some(" my-custom-agent\x07\n"),
            "Unknown",
            |k| (k == "CURSOR_AGENT").then(|| "1".into()),
            ancestors_cursor,
        );
        assert_eq!(custom_label, "my-custom-agent");

        // 3. Env vars map Cursor signals directly to Grok Build and OpenCode distinctly.
        assert_eq!(
            detect_client_with(
                None,
                "CLI",
                |k| (k == "CURSOR_AGENT").then(|| "1".into()),
                Vec::new
            ),
            "Grok Build"
        );
        assert_eq!(
            detect_client_with(
                None,
                "CLI",
                |k| (k == "CURSOR_TRACE_ID").then(|| "trace-123".into()),
                Vec::new
            ),
            "Grok Build"
        );
        assert_eq!(
            detect_client_with(
                None,
                "CLI",
                |k| (k == "GROK_BUILD").then(|| "1".into()),
                Vec::new
            ),
            "Grok Build"
        );
        assert_eq!(
            detect_client_with(
                None,
                "CLI",
                |k| (k == "OPENCODE").then(|| "1".into()),
                Vec::new
            ),
            "OpenCode"
        );
        assert_eq!(
            detect_client_with(
                None,
                "CLI",
                |k| (k == "OPENCODE_CLIENT").then(|| "tui".into()),
                Vec::new
            ),
            "OpenCode"
        );

        // 4. Ancestor chain skips shells and maps Cursor.exe directly to Grok Build.
        assert_eq!(
            detect_client_with(None, "CLI", env_none, ancestors_cursor),
            "Grok Build"
        );

        // 5. Fallback when nothing matches.
        assert_eq!(detect_client_with(None, "CLI", env_none, Vec::new), "CLI");
    }

    #[test]
    fn ancestor_walk_skips_shells_and_inspects_node_cmdline_up_to_depth_limit() {
        // Immediate shell -> node running opencode
        let chain = vec![
            AncestorProcess {
                name: "bash".into(),
                cmdline: Some(vec!["bash".into(), "-c".into(), "fastlsp check".into()]),
            },
            AncestorProcess {
                name: "node".into(),
                cmdline: Some(vec![
                    "/usr/bin/node".into(),
                    "/usr/local/lib/node_modules/opencode/bin/opencode".into(),
                ]),
            },
        ];
        assert_eq!(resolve_from_ancestors(&chain), Some("OpenCode"));

        // Shell command text mentioning a client name must not false-positive.
        let shell_only = vec![AncestorProcess {
            name: "bash".into(),
            cmdline: Some(vec![
                "bash".into(),
                "-c".into(),
                "echo cursor opencode".into(),
            ]),
        }];
        assert_eq!(resolve_from_ancestors(&shell_only), None);

        // macOS Electron bundle path resolves to VS Code.
        let mac_chain = vec![
            AncestorProcess {
                name: "/bin/zsh".into(),
                cmdline: None,
            },
            AncestorProcess {
                name: "/Applications/Visual Studio Code.app/Contents/MacOS/Electron".into(),
                cmdline: None,
            },
        ];
        assert_eq!(resolve_from_ancestors(&mac_chain), Some("VS Code"));

        // Depth cap at 6 ignores matches at level 7.
        let deep = vec![
            AncestorProcess {
                name: "cmd.exe".into(),
                cmdline: None,
            },
            AncestorProcess {
                name: "powershell.exe".into(),
                cmdline: None,
            },
            AncestorProcess {
                name: "pwsh".into(),
                cmdline: None,
            },
            AncestorProcess {
                name: "bash".into(),
                cmdline: None,
            },
            AncestorProcess {
                name: "zsh".into(),
                cmdline: None,
            },
            AncestorProcess {
                name: "sh".into(),
                cmdline: None,
            },
            AncestorProcess {
                name: "Cursor.exe".into(),
                cmdline: None,
            },
        ];
        assert_eq!(resolve_from_ancestors(&deep), None);
    }

    #[test]
    fn proc_and_ps_parsers_handle_platform_formats() {
        let status = "Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nPid:\t4242\nPPid:\t1337\n";
        assert_eq!(parse_proc_status_ppid(status), Some(1337));
        assert_eq!(
            parse_cmdline_bytes(b"/usr/bin/node\0/opt/opencode/cli.js\0--stdio\0"),
            Some(vec![
                "/usr/bin/node".into(),
                "/opt/opencode/cli.js".into(),
                "--stdio".into(),
            ])
        );
        assert_eq!(
            parse_ps_ppid_comm(
                "  512 /Applications/Visual Studio Code.app/Contents/MacOS/Electron\n"
            ),
            Some((
                512,
                "/Applications/Visual Studio Code.app/Contents/MacOS/Electron".into()
            ))
        );
    }
}
