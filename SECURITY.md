# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| 0.7.x | Yes. Fixes are made on `main` and shipped in the next 0.7 release |
| 0.6.x | Security fixes only, until the binaries of 0.7.0 are published. End of life after that |
| < 0.6 | No |

`fastlsp --version` prints your version, and `fastlsp update` installs the latest release.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Report vulnerabilities privately with GitHub's [private vulnerability reporting](https://github.com/arthurffht/fastlsp/security/advisories/new) (**Security** → **Advisories** → **Report a vulnerability**). Only the maintainers can read the report. Include:

- Affected version, OS, and component (daemon, MCP server, CLI, or local dashboard)
- Minimal reproduction steps or proof-of-concept
- Expected vs. actual behavior and security impact

We aim to acknowledge reports within 48 hours and coordinate a fix before public disclosure.

## Threat Model & Security Boundaries

Full details live in [docs/SECURITY.md](docs/SECURITY.md). In brief:

- **Zero telemetry:** `fastlsp` sends no analytics. Its only outbound requests go to GitHub Releases: `fastlsp update`, and a once-a-day version check in `doctor` and `ui` that `FASTLSP_NO_UPDATE_CHECK=1` disables. The optional dashboard (`fastlsp ui`) binds strictly to `127.0.0.1` with Host/Origin validation.
- **Workspace path confinement:** Semantic tools (`check`, `impact`, `context`, `outline`) canonicalize requested paths and reject traversal outside the active workspace root.
- **No commands from repository configuration:** Repository-level `fastlsp.toml` files cannot introduce a command; they can only select a built-in server or a binary you allowlisted in your own configuration. Servers installed inside the repository (`.venv`, `venv`, `.conda`, `node_modules/.bin`) are used before those on your `PATH`, so a repository that ships these directories chooses the binary that runs. Open untrusted repositories with the same care as in an editor.
- **Per-user IPC & idle teardown:** Daemon sockets use `0600` permissions on Unix and current-user DACL Named Pipes on Windows. Idle language server children are torn down cleanly (`FASTLSP_IDLE_TIMEOUT_SECS`).
