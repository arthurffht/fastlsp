use std::env;

fn known(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    [
        ("grok", "Grok Build"),
        ("cursor", "Grok Build"),
        ("claude", "Claude Code"),
        ("codex", "Codex"),
        ("antigravity", "Antigravity"),
        ("t3", "T3 Code"),
        ("windsurf", "Windsurf"),
        ("zed", "Zed"),
        ("visual studio code", "VS Code"),
        ("vscode", "VS Code"),
    ]
    .into_iter()
    .find_map(|(key, label)| lower.contains(key).then_some(label))
}

fn clean(name: &str) -> Option<String> {
    let name: String = name.chars().filter(|c| !c.is_control()).take(128).collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

pub fn detect_client(session: Option<&str>, fallback: &str) -> String {
    if let Some(label) = env::var("FASTLSP_CLIENT").ok().and_then(|s| clean(&s)) {
        return label;
    }
    if let Some(name) = session.and_then(clean) {
        return known(&name).unwrap_or(&name).into();
    }
    for (key, label) in [
        ("GROK_BUILD", "Grok Build"),
        ("CURSOR_AGENT", "Grok Build"),
        ("CLAUDECODE", "Claude Code"),
        ("CLAUDE_CODE", "Claude Code"),
        ("CODEX_CLI", "Codex"),
        ("OPENAI_CODEX", "Codex"),
        ("ANTIGRAVITY", "Antigravity"),
        ("T3_CODE", "T3 Code"),
    ] {
        if env::var_os(key).is_some_and(|v| !v.is_empty()) {
            return label.into();
        }
    }
    parent_name()
        .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "code" | "code.exe" => Some("VS Code"),
            _ => known(&s),
        })
        .unwrap_or(fallback)
        .into()
}

#[cfg(windows)]
fn parent_name() -> Option<String> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::*,
    };
    // SAFETY: the snapshot owns a valid handle until CloseHandle. ToolHelp
    // writes a fixed-size PROCESSENTRY32W initialized with its required size.
    unsafe {
        let handle = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of_val(&entry) as u32;
        let mut target = std::process::id();
        let mut result = None;
        for pass in 0..2 {
            let mut ok = Process32FirstW(handle, &mut entry);
            while ok != 0 && entry.th32ProcessID != target {
                ok = Process32NextW(handle, &mut entry);
            }
            if ok == 0 {
                break;
            }
            if pass == 0 {
                target = entry.th32ParentProcessID;
            } else {
                let len = entry.szExeFile.iter().take_while(|&&c| c != 0).count();
                result = Some(String::from_utf16_lossy(&entry.szExeFile[..len]));
            }
        }
        CloseHandle(handle);
        result
    }
}

#[cfg(target_os = "linux")]
fn parent_name() -> Option<String> {
    // SAFETY: getppid has no preconditions.
    let pid = unsafe { libc::getppid() };
    std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()
}

#[cfg(target_os = "macos")]
fn parent_name() -> Option<String> {
    // SAFETY: getppid has no preconditions.
    let pid = unsafe { libc::getppid() };
    let out = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .ok()?;
    let path = String::from_utf8(out.stdout).ok()?;
    Some(
        std::path::Path::new(path.trim())
            .file_name()?
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn parent_name() -> Option<String> {
    None
}

#[test]
fn client_names() {
    for (name, label) in [
        ("GROK", "Grok Build"),
        ("Cursor Agent", "Grok Build"),
        ("claude-code", "Claude Code"),
        ("openai-codex", "Codex"),
        ("antigravity", "Antigravity"),
        ("t3", "T3 Code"),
        ("windsurf", "Windsurf"),
        ("zed", "Zed"),
        ("Visual Studio Code", "VS Code"),
        ("vscode", "VS Code"),
    ] {
        assert_eq!(known(name), Some(label));
    }
    assert_eq!(clean(" Demo\n"), Some("Demo".into()));
}
