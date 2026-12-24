# Security Policy

## Supported Versions

Security fixes are released for the latest minor version on the `main` branch (`0.5.x`).

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Report vulnerabilities privately through GitHub Security Advisories for `arthurffht/fastlsp` (**Security** → **Advisories** → **Report a vulnerability**). Include:

- Affected version, OS, and component (daemon, MCP server, CLI, or local dashboard)
- Minimal reproduction steps or proof-of-concept
- Expected vs. actual behavior and security impact

We aim to acknowledge reports within 48 hours and coordinate a fix before public disclosure.

## Threat Model & Security Boundaries

Full details live in [docs/SECURITY.md](docs/SECURITY.md). In brief:

- **Zero telemetry:** `fastlsp` sends no analytics. Its only outbound requests go to GitHub Releases: `fastlsp update`, and a once-a-day version check in `doctor` and `ui` that `FASTLSP_NO_UPDATE_CHECK=1` disables. The optional dashboard (`fastlsp ui`) binds strictly to `127.0.0.1` with Host/Origin validation.
- **Workspace path confinement:** Semantic tools (`check`, `impact`, `context`, `outline`) canonicalize requested paths and reject traversal outside the active workspace root.
- **No untrusted binary execution:** Repository-level `fastlsp.toml` files cannot override or spawn arbitrary executables; language servers are resolved only from trusted user PATH or user-scoped configuration.
- **Per-user IPC & idle teardown:** Daemon sockets use `0600` permissions on Unix and current-user DACL Named Pipes on Windows. Idle language server children are torn down cleanly (`FASTLSP_IDLE_TIMEOUT_SECS`).
