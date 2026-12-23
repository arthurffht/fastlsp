# fastlsp

Persistent, sub-50ms polyglot Language Server Protocol (LSP) daemon and Model Context Protocol (MCP) server in a single Rust binary.

`fastlsp` keeps language servers warm in the background across CLI invocations and agent tool calls, eliminating cold-start indexing overhead and returning compact, deterministic code-intelligence outputs.

## Architecture

`fastlsp` splits execution into two components compiled into one static binary:

1. **Thin CLI / MCP Shim**: Invoked on demand (`fastlsp check`, `fastlsp impact`, `fastlsp context`, `fastlsp outline`, `fastlsp doctor`). Connects to the persistent local daemon over a user-isolated IPC channel using length-prefixed JSON-RPC framing with automatic startup and protocol-version skew recovery.
2. **Persistent Polyglot Daemon**: Manages long-lived language server instances keyed by `(manifest_root, language)` with nearest-manifest monorepo root resolution, git worktree awareness, disk/watcher document synchronization, LRU workspace eviction (max 3 active workspaces), 15-minute idle TTL shutdown, and per-child RSS watchdog monitoring.

`stdout` is strictly reserved for CLI and MCP payloads; daemon logs write exclusively to rotating log files under `%LOCALAPPDATA%\fastlsp\logs` (Windows) or `~/.cache/fastlsp/logs` (Unix).

## Supported Language Servers

| Language | Built-in Presets | Workspace Root Manifests |
| --- | --- | --- |
| TypeScript / JavaScript | `vtsls`, `typescript-language-server` | `tsconfig.json`, `jsconfig.json`, `package.json` |
| Python | `basedpyright`, `pyright` | `pyproject.toml`, `pyrightconfig.json` |
| Rust | `rust-analyzer` | `Cargo.toml` |
| Go | `gopls` | `go.mod` |

Workspace discovery automatically resolves local project virtual environments (`.venv`) and `node_modules/.bin` executables alongside system `PATH` binaries.

## Security Guarantees

- **Zero telemetry and zero network sockets**: Strictly local execution.
- **User-isolated IPC**: Windows Named Pipes (`\\.\pipe\fastlsp-<user-hash>`) enforce a user-SID-only DACL and Win32 Job Object child cleanup (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`); Unix domain sockets use `0600` permissions inside a `0700` runtime directory with `flock` startup serialization.
- **Strict anti-RCE config policy**: Repository `fastlsp.toml` files can never declare arbitrary executable commands or shell wrappers. Only trusted built-in presets or paths explicitly allowlisted in the user's global config (`~/.config/fastlsp/config.toml` or `%APPDATA%\fastlsp\config.toml`) are permitted.
- **Bounded framing**: Hard 64 MB cap on both IPC and LSP JSON-RPC frames.

See [SECURITY.md](SECURITY.md) for the complete threat model.

## Building from Source

Requires Rust (stable toolchain):

```bash
cargo build --release
```

Or install directly into your Cargo binary path:

```bash
cargo install --path .
```

## CLI Overview

```text
fastlsp doctor [--json]               Inspect installed language servers, IPC path, and environment
fastlsp daemon [--foreground]         Manage the persistent background daemon (--status, --stop)
fastlsp check <file> [--json]         Retrieve prioritized diagnostics (capped to top 20)
fastlsp impact <file> <symbol>        Find references and call-site impact for a symbol
fastlsp context <file> <symbol>       Inspect hover signature, definition, and surrounding context
fastlsp outline <file>                List document symbols in a compact outline
fastlsp mcp                           Start MCP stdio server (Phase 2)
fastlsp hook                          Editor / agent lifecycle hook adapter (Phase 2)
fastlsp bench                         Reproducible warm vs. cold latency benchmarks (Phase 2)
fastlsp install                       Guided language server & client setup (Phase 2)
```

## Roadmap Status

Phase 1 delivers the core persistent daemon, user-isolated Windows/Unix IPC, nearest-manifest monorepo and git worktree resolver, anti-RCE registry, file synchronization, and LSP 3.17 transport/diagnostics engine.

Reproducible `fastlsp bench` latency measurements, the full MCP stdio server (`fastlsp mcp`), and hook/install adapters are arriving in the upcoming `v0.1.0` Phase 2 release.

## License

MIT — Copyright (c) 2026 Arthur S. Santos. See [LICENSE](LICENSE).
