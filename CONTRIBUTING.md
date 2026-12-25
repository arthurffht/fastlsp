# Contributing to fastlsp

Thank you for your interest in contributing to `fastlsp`. This project follows a [Code of Conduct](CODE_OF_CONDUCT.md). Please report vulnerabilities [privately](SECURITY.md) and not in an issue.

## Development Setup

Install a recent stable Rust toolchain via `rustup` with `rustfmt` and `clippy` components enabled. The oldest supported version is `rust-version` in `Cargo.toml`, and CI checks that the code compiles with it.

```bash
git clone https://github.com/arthurffht/fastlsp.git
cd fastlsp
cargo test --all-targets
```

## Finding Your Way Around

| To change | Start in |
| --- | --- |
| Commands and options | `src/cli.rs` |
| Tool output | `src/tools/` |
| MCP protocol and tool schema | `src/mcp/stdio.rs` |
| Daemon and warm sessions | `src/daemon/server/` |
| Language server discovery | `src/daemon/registry.rs` |
| Communication with language servers | `src/lsp/` |
| Unix sockets and named pipes | `src/ipc/` |

[AGENTS.md](AGENTS.md) has the full map, the invariants of the project and tips for running your build. It is written for coding agents but just as useful to people. [ARCHITECTURE.md](ARCHITECTURE.md) explains how the parts work together.

## Code Quality Checks

All pull requests must pass the full local verification suite with zero warnings:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

### Engineering Standards

- **Zero `unwrap()` / `expect()` in production paths**: Return structured `thiserror` error types and handle edge cases explicitly.
- **`unsafe` only for system calls**: It is denied by default. Allow it on the item that needs it, with a reason, and explain every block in a `SAFETY` comment. Only `src/ipc/windows.rs`, which consists of Win32 wrappers, is allowed as a whole.
- **No stdout logging in daemon or LSP paths**: `stdout` is strictly reserved for CLI and MCP protocol payloads. Daemon diagnostics must write only to the rotating log files.
- **Cross-platform safety**: Ensure Windows, macOS, and Linux code paths compile cleanly. Start language servers and helper processes directly and not through shell wrappers (`cmd /c`, `sh -c`). The only exception is opening the default browser on Windows.
- **Security first**: Never allow repository-local configuration to execute arbitrary binaries or bypass the user allowlist.

## Pull Request Hygiene

- Write clear, concise commit messages in English following Conventional Commits (e.g., `feat:`, `fix:`, `refactor:`, `test:`, `docs:`).
- Keep PRs focused on a single concern and include unit tests covering new behavior or bug fixes.
- Ensure `.github/scripts/check-hygiene.sh` passes before opening a PR.
- Run `cargo deny check` when you change dependencies (`cargo install cargo-deny --locked`). CI runs it on every pull request.
- Describe changes that users notice under `[Unreleased]` in `CHANGELOG.md`.
