# fastlsp

Persistent, sub-50ms polyglot Language Server Protocol (LSP) daemon and Model Context Protocol (MCP) server in a single Rust binary.

`fastlsp` keeps language servers warm in the background across CLI invocations and agent tool calls, eliminating cold-start indexing overhead and returning compact, deterministic code-intelligence outputs.

## Architecture

`fastlsp` splits execution into two components compiled into one static binary:

1. **Thin CLI / MCP Shim**: Invoked on demand (`fastlsp mcp`, `fastlsp check`, `fastlsp impact`, `fastlsp context`, `fastlsp outline`, `fastlsp hook`, `fastlsp bench`, `fastlsp install`, `fastlsp doctor`). Connects to the persistent local daemon over a user-isolated IPC channel using length-prefixed JSON-RPC framing with automatic startup, protocol-version skew recovery, and transparent in-process sandbox fallback on `PermissionDenied`.
2. **Persistent Polyglot Daemon**: Manages long-lived language server instances keyed by `(manifest_root, language)` with nearest-manifest monorepo root resolution, git worktree awareness, disk/watcher document synchronization, LRU workspace eviction (max 3 active workspaces), 15-minute idle TTL shutdown, and per-child RSS watchdog monitoring.

`stdout` is strictly reserved for CLI and MCP payloads; daemon and MCP logs write exclusively to rotating log files under `%LOCALAPPDATA%\fastlsp\logs` (Windows) or `~/.cache/fastlsp/logs` (Unix), keeping `stderr` completely silent during `fastlsp mcp` operation so anonymous pipes never deadlock.

## MCP Server (`fastlsp mcp`)

`fastlsp mcp` implements JSON-RPC 2.0 over newline-delimited stdio:

- Responds to `initialize` in `<20 ms` without waiting for any language server to spawn or warm up.
- Answers `resources/list`, `resources/templates/list`, `prompts/list`, and `ping` cleanly (zero `-32601` errors).
- Exposes exactly **4 compact tools** (`<1,600` chars / `<400` tokens total schema):
  - `check`: prioritized diagnostics (`Error` > `Warning` > `Info` > `Hint`, target file first, capped at top 20).
  - `impact`: symbol references and call sites via fuzzy identifier lookup (capped at 30 with per-file counts).
  - `context`: hover type signature, definition location, and preview via fuzzy identifier lookup.
  - `outline`: compact hierarchical document symbols and line ranges.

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

## Client Installation (`fastlsp install`)

Configure Tier-1 verified MCP clients with automatic `<file>.fastlsp.bak` backups and lossless edits (`toml_edit` for TOML comments, surgical JSON merge for JSON configs):

```bash
# Install for a single client or all Tier-1 clients (codex, claude, antigravity)
fastlsp install --client codex --with-rules
fastlsp install --client claude --with-rules
fastlsp install --client antigravity --with-rules
fastlsp install --client all --dry-run

# Cleanly remove fastlsp entry and managed rules block
fastlsp install --client all --uninstall --with-rules

# Print ready-to-paste snippets for other MCP clients (e.g. cursor)
fastlsp install --print-config json
fastlsp install --print-config toml
```

## CLI Overview

```text
fastlsp mcp                           Start the ultra-fast MCP JSON-RPC 2.0 stdio server
fastlsp doctor [--json]               Inspect installed language servers, IPC path, and environment
fastlsp daemon [--foreground]         Manage the persistent background daemon (--status, --stop)
fastlsp check [path] [--json]         Retrieve prioritized diagnostics (capped to top 20)
fastlsp impact <file> <symbol>        Find references and call-site impact (capped to 30)
fastlsp context <file> <symbol>       Inspect hover signature, definition, and surrounding context
fastlsp outline <file>                List document symbols in a compact outline
fastlsp hook --file <path>            Post-edit hook (0 bytes on clean files, compact block on errors)
fastlsp bench [--json]                Measure cold CLI vs. warm fastlsp check latency and RSS
fastlsp install --client <target>     Configure Tier-1 MCP clients (--dry-run, --uninstall, --with-rules)
```

## License

MIT — Copyright (c) 2026 Arthur S. Santos. See [LICENSE](LICENSE).
