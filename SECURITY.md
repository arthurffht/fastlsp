# Security Policy

## Threat Model

`fastlsp` runs a persistent local daemon that manages language server child processes on behalf of CLI invocations and MCP clients. Its design assumes that repositories opened by the user may be untrusted.

### Core Security Guarantees

1. **Zero Telemetry and Zero Network Access**
   - `fastlsp` does not phone home, collect analytics, or open any TCP/UDP network sockets.
   - All communication between the CLI shim and the daemon stays strictly local to the user session.

2. **User-Isolated Local IPC**
   - **Windows**: Uses a Named Pipe (`\\.\pipe\fastlsp-<user-hash>`) created with an explicit Discretionary Access Control List (DACL) granting access exclusively to the current user's SID (`D:P(A;;GA;;;<USER_SID>)`). Child language servers are attached to a Win32 Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so no orphaned processes survive daemon exit.
   - **Unix (Linux / macOS)**: Uses a Unix domain socket inside a `0700` directory (`$XDG_RUNTIME_DIR/fastlsp` or `~/.cache/fastlsp`) with `0600` socket permissions and an `flock`-guarded startup lock.

3. **Strict Anti-RCE Configuration Policy**
   - A repository-level `fastlsp.toml` file can **never** specify arbitrary executable commands, shell wrappers, or unapproved binary paths.
   - Repository configuration may only select trusted built-in server presets (such as `vtsls`, `typescript-language-server`, `basedpyright`, `pyright`, `rust-analyzer`, `gopls`) or reference an executable path explicitly allowlisted in the user's global configuration (`~/.config/fastlsp/config.toml` or `%APPDATA%\fastlsp\config.toml`).
   - Binary resolution on Windows uses native `PATHEXT` path probing without spawning `cmd /c` shells.

4. **Bounded Framing and Resource Limits**
   - IPC and LSP frames enforce a hard 64 MB maximum frame cap to prevent memory exhaustion from malformed streams.
   - Daemon instances enforce an LRU workspace cap (default: 3 active workspaces), idle TTL shutdown (15 minutes), and per-child RSS watchdog monitoring.

## Supported Versions

Security fixes are provided for the latest minor release on the `main` branch.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately via GitHub Security Advisories for `arthurffht/fastlsp` (`Security` -> `Advisories` -> `Report a vulnerability`). Include:

- A clear description of the vulnerability and affected component
- Minimal reproduction steps or proof-of-concept
- Expected vs. actual behavior and potential security impact

We aim to acknowledge reports within 48 hours and provide a coordinated remediation timeline once confirmed.
