# Contributing to fastlsp

Thank you for your interest in contributing to `fastlsp`.

## Development Setup

Install a recent stable Rust toolchain via `rustup` with `rustfmt` and `clippy` components enabled.

```bash
git clone https://github.com/arthurffht/fastlsp.git
cd fastlsp
cargo test --all-targets
```

## Code Quality Checks

All pull requests must pass the full local verification suite with zero warnings:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

### Engineering Standards

- **Zero `unwrap()` / `expect()` in production paths**: Return structured `thiserror` error types and handle edge cases explicitly.
- **No stdout logging in daemon or LSP paths**: `stdout` is strictly reserved for CLI and MCP protocol payloads. Daemon diagnostics must write only to the rotating log files.
- **Cross-platform safety**: Ensure Windows, macOS, and Linux code paths compile cleanly without relying on shell wrappers (`cmd /c`, `sh -c`).
- **Security first**: Never allow repository-local configuration to execute arbitrary binaries or bypass the user allowlist.

## Pull Request Hygiene

- Write clear, concise commit messages in English following Conventional Commits (e.g., `feat:`, `fix:`, `refactor:`, `test:`, `docs:`).
- Keep PRs focused on a single concern and include unit tests covering new behavior or bug fixes.
- Ensure `.github/scripts/check-hygiene.sh` passes before opening a PR.
