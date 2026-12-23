# Changelog

All notable changes to `fastlsp` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2026-12-23

### Added

- **Persistent Polyglot LSP Daemon (`fastlsp daemon`)**:
  - Single-binary Rust architecture splitting a thin CLI/MCP shim from a persistent background daemon over length-prefixed JSON-RPC IPC.
  - Workspace pool keyed by `(manifest_root, language)` with nearest-manifest monorepo resolution, git worktree `.git` awareness, LRU eviction (default: 3 active workspaces), 15-minute idle TTL shutdown, and per-child RSS watchdog monitoring.
  - Automatic language server discovery for TypeScript/JavaScript (`vtsls`, `typescript-language-server`), Python (`basedpyright`, `pyright`), Rust (`rust-analyzer`), and Go (`gopls`), including project `.venv` and `node_modules/.bin` resolution.
  - Dedicated background `stderr` drain task on every language server child process to prevent anonymous pipe deadlocks.
  - Hybrid push (`publishDiagnostics`) + pull (LSP 3.17 `textDocument/diagnostic`) diagnostics engine with deterministic severity ordering and top-20 capping.
  - Disk/watcher document synchronization (`notify`) with UTF-16 column conversion and fuzzy identifier resolution.
- **IPC Security & Sandbox Isolation**:
  - Windows Named Pipe (`\\.\pipe\fastlsp-<user-hash>`) with user-SID-only DACL (`D:P(A;;GA;;;<USER_SID>)`) and Win32 Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) child process cleanup.
  - Unix domain socket inside a `0700` runtime directory with `0600` socket permissions and `flock`-serialized startup.
  - Binary protocol-version skew detection with automatic daemon restart.
  - Transparent in-process sandbox fallback when restricted environments deny local IPC socket creation.
  - Strict anti-RCE repository configuration policy blocking arbitrary executables or shell wrappers in repository `fastlsp.toml` files.
  - Hard 64 MB maximum frame cap on IPC and LSP JSON-RPC streams.
- **MCP Stdio Server (`fastlsp mcp`) & Compact Code-Intelligence Tools**:
  - Newline-delimited JSON-RPC 2.0 MCP server with sub-20ms `initialize` handshake (zero blocking on LSP warmup) and silent `stderr` (logs routed strictly to rotating files).
  - Clean empty-list handlers for `resources/list`, `resources/templates/list`, `prompts/list`, and `ping`.
  - Lean 4-tool MCP schema (`check`, `impact`, `context`, `outline`) fitting under 400 estimated tokens.
  - CLI equivalents for all tools (`fastlsp check`, `fastlsp impact`, `fastlsp context`, `fastlsp outline`, `fastlsp doctor`) with human-readable and `--json` output modes.
  - Zero-noise post-edit hook (`fastlsp hook --file <path>`) emitting 0 bytes to `stdout` when a file has no errors and a compact `[fastlsp]` error block when errors exist.
- **Configuration Installers & Benchmarks**:
  - `fastlsp install` with lossless TOML (`toml_edit`) and surgical JSON config updates, automatic `<file>.fastlsp.bak` backups, `--dry-run`, `--uninstall`, optional reversible rules injection (`--with-rules`), and `--print-config json|toml` for generic MCP hosts.
  - Local benchmark command (`fastlsp bench [--json]`) measuring cold CLI vs. warm `fastlsp check` latency, daemon/LSP RSS, and MCP schema footprint.
  - Reproducible stdlib-only public benchmark harness (`bench/run_bench.py`) and measured results report (`bench/RESULTS.md`).
- **Release & CI Infrastructure**:
  - Cross-platform CI (`ubuntu-24.04`, `windows-latest`, `windows-11-arm`, `macos-15`) running `rustfmt`, `clippy -D warnings`, full tests, and repository hygiene verification.
  - 6-target GitHub Release workflow with `SHA256SUMS.txt` checksums and GitHub build provenance attestations.
  - Official MCP Registry manifest (`server.json`).
