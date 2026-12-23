# fastlsp

**Zero-Tax Code Intelligence** — a persistent, sub-10ms polyglot Language Server Protocol (LSP) daemon and ultra-lean 4-tool Model Context Protocol (MCP) server in a single **1.32 MiB** Rust binary.

`fastlsp` keeps language servers warm in the background across CLI invocations and MCP tool calls. Coding agents get compiler-accurate diagnostics, semantic symbol outlines, type signatures, and cross-file reference impact without paying cold-start compiler latency, multi-thousand-token MCP schema bloat, or pipe deadlocks.

- **Single static binary**: **1,386,496 bytes (1.32 MiB)** release build (`opt-level = "z"`, LTO, stripped), zero runtime dependencies.
- **Sub-10ms warm diagnostics**: **3.2 ms** median warm IPC check (`fastlsp bench`), **20.5–23.0 ms** full CLI subprocess round-trip, and **16.2 ms** MCP stdio `initialize` handshake.
- **Minimal MCP schema tax**: exactly **4 tools** (`check`, `impact`, `context`, `outline`) in **1,072 chars (~268 tokens)** total `tools/list` schema payload.
- **Deadlock-free daemon**: dedicated background `stderr` drain on every LSP child process, rotating log files (silent `stderr` during `fastlsp mcp`), LRU workspace eviction (max 3 warm workspaces), 15-minute idle TTL, and per-child RSS watchdog.
- **Monorepo & git worktree aware**: resolves workspaces by `(nearest_manifest_root, language)` and tracks git `HEAD` switches automatically.

---

## Measured Benchmarks

All numbers below are real measurements recorded on **Windows 11 Pro (Build 26340, AMD64)**, **Intel Core i7-3770 (4C/8T @ 3.40 GHz)**, **15.89 GB RAM**, `rustc 1.100.1`, `rust-analyzer 1.100.1`, `fastlsp 0.1.0` (`1.32 MiB` binary). Full methodology, process-tree RSS, skipped targets, and pinned SHAs are documented in [`bench/RESULTS.md`](bench/RESULTS.md).

| Benchmark | Baseline | Warm `fastlsp` | Improvement |
| --- | ---: | ---: | ---: |
| `self` diagnostics (`fastlsp bench`, IPC median) | 297.1 ms (`cargo check`) | **3.2 ms** | **92.0x faster** |
| `self` diagnostics (CLI subprocess, 5-run median) | 36,409.3 ms cold / 284.5 ms incr. | **20.5 ms** (p95: 23.5 ms) | **1,777x** cold / **13.9x** incr. |
| `ripgrep` diagnostics (CLI subprocess, 5-run median) | 24,131.2 ms cold / 361.9 ms incr. | **23.0 ms** (p95: 23.5 ms) | **1,047x** cold / **15.7x** incr. |
| `self` outline (`src/cli.rs`) vs. full file read | 15,420 B (~3,855 tok) | **2,233 B (~559 tok)** in 26.7 ms | **85.5% fewer tokens** |
| `ripgrep` outline (`searcher/mod.rs`) vs. full file read | 43,685 B (~10,922 tok) | **3,754 B (~939 tok)** in 27.5 ms | **91.4% fewer tokens** |
| `self` impact (`FastLspError`) vs. `git grep` | 11,334 B (~2,834 tok) | **2,874 B (~719 tok)** in 38.0 ms | **74.6% fewer tokens** |
| `ripgrep` impact (`Searcher`) vs. `git grep` | 9,062 B (~2,266 tok) | **5,770 B (~1,443 tok)** in 46.4 ms | **36.3% fewer tokens** |
| MCP stdio `initialize` (5-run median / p95) | — | **16.2 ms** / **18.6 ms** | Non-blocking startup |
| MCP `tools/list` schema footprint | — | **4 tools / 1,072 chars (~268 tok)** | Minimal context overhead |
| Daemon steady-state RSS | — | **7.4–8.0 MB** | Negligible resident memory |

Reproduce locally on your own hardware in one command:

```bash
# Local repository benchmark (cold CLI vs. warm fastlsp IPC + RSS + MCP schema)
fastlsp bench

# Public multi-repo reproducible benchmark harness (Python 3 stdlib only)
python3 bench/run_bench.py --repo all --runs 5
```

---

## Quickstart

### Install

**From crates.io:**

```bash
cargo install fastlsp
```

**From GitHub Releases:**

Download the precompiled archive for your target (`x86_64` / `aarch64` on Windows, macOS, and Linux musl) along with `SHA256SUMS.txt` from the [GitHub Releases](https://github.com/arthurffht/fastlsp/releases) page and place `fastlsp` on your `PATH`.

**From source:**

```bash
cargo build --release --locked
```

### Verify Your Environment

```bash
# Inspect detected language servers, IPC path, log directory, and daemon state
fastlsp doctor

# Measure local cold CLI vs. warm fastlsp latency on the current repository
fastlsp bench
```

### Configure Your MCP Host

Print a ready-to-paste configuration block for any JSON- or TOML-based MCP host:

```bash
fastlsp install --print-config json
fastlsp install --print-config toml
```

Or use the built-in config installer (supports automatic `<file>.fastlsp.bak` backups, lossless TOML/JSON edits, `--dry-run`, `--with-rules`, and `--uninstall`):

```bash
# Preview changes without modifying files
fastlsp install --client <client> --with-rules --dry-run

# Apply configuration and optional reversible behavioral rules
fastlsp install --client <client> --with-rules

# Remove fastlsp configuration and managed rules block cleanly
fastlsp install --client <client> --uninstall --with-rules
```

Run `fastlsp install --help` to list supported `--client` targets.

---

## MCP Tools & Post-Edit Hook

`fastlsp mcp` exposes 4 compact tools over newline-delimited JSON-RPC 2.0 stdio (each also available directly as a CLI subcommand with optional `--json`):

| Tool / Subcommand | Purpose | Key Guarantees |
| --- | --- | --- |
| `check` (`fastlsp check [path]`) | Prioritized diagnostics for a file or workspace | Hybrid LSP 3.17 pull + push store; ordered `Error > Warning > Info > Hint`, target file first, capped at top 20 |
| `impact` (`fastlsp impact <file> <symbol>`) | All semantic references and call sites before a refactor | Fuzzy identifier + UTF-16 position resolution; deduplicated, capped at 30 with per-file overflow counts |
| `context` (`fastlsp context <file> <symbol>`) | Hover type signature, documentation, and definition preview | Fuzzy identifier lookup; avoids opening external files to inspect signatures |
| `outline` (`fastlsp outline <file>`) | Compact hierarchical symbol table and line ranges | Normalizes `DocumentSymbol` / `SymbolInformation` into an indented outline |

### Zero-Noise Post-Edit Hook

```bash
fastlsp hook --file src/lib.rs
```

- Emits **0 bytes** to `stdout` and `stderr` (exit code `0`) when the edited file has zero `Error`-severity diagnostics, is a non-code file, or has no installed language server.
- Emits a compact `[fastlsp]` error block to `stdout` only when real compiler/type errors are present.

---

## Architecture

```text
+-----------------------------------+
|  MCP Host / Coding Agent / Shell  |
+-----------------+-----------------+
                  |
        MCP stdio (JSON-RPC 2.0)   or   CLI invocation
        (silent stderr -> file log)     (check/impact/context/outline/hook)
                  |
                  v
+-----------------------------------+
|   fastlsp Thin Shim (same binary) |
|   - Sub-20ms MCP initialize       |
|   - Auto-start & version check    |
|   - In-process sandbox fallback   |
+-----------------+-----------------+
                  |
        Length-prefixed JSON-RPC IPC (64 MB cap)
        Windows: Named Pipe (user-SID DACL)
        Unix:    Domain Socket (0600 in 0700 dir, flock)
                  |
                  v
+-----------------------------------+
|   fastlsp Persistent Daemon       |
|   - Workspace LRU Pool (max 3)    |
|   - 15m Idle TTL & RSS Watchdog   |
|   - File Watcher & Git HEAD Sync  |
+-----------------+-----------------+
                  |
        Stdio LSP 3.17 + dedicated stderr drain thread
                  |
    +-------------+-------------+-------------+
    v                           v             v
[rust-analyzer]           [basedpyright /   [vtsls / ts-ls /
                           pyright]          gopls]
(manifest_root, rust)     (root, python)    (root, ts/js/go)
```

### Supported Language Servers

| Language | Built-in Presets | Workspace Root Manifests |
| --- | --- | --- |
| TypeScript / JavaScript | `vtsls`, `typescript-language-server` | `tsconfig.json`, `jsconfig.json`, `package.json` |
| Python | `basedpyright`, `pyright` | `pyproject.toml`, `pyrightconfig.json` |
| Rust | `rust-analyzer` | `Cargo.toml` |
| Go | `gopls` | `go.mod` |

Workspace discovery resolves local `.venv` and `node_modules/.bin` executables alongside system `PATH` binaries without spawning shell wrappers.

---

## Security & Isolation Guarantees

`fastlsp` is designed under the assumption that opened repositories may be untrusted:

- **Strict anti-RCE repository configuration policy**: Repository-level `fastlsp.toml` files can never declare arbitrary executables, command strings, or shell wrappers. They may only select trusted built-in presets or reference paths explicitly allowlisted in the user's global configuration (`~/.config/fastlsp/config.toml` or `%APPDATA%\fastlsp\config.toml`).
- **User-isolated local IPC**:
  - **Windows**: Named Pipe (`\\.\pipe\fastlsp-<user-hash>`) secured with an explicit user-SID-only DACL (`D:P(A;;GA;;;<USER_SID>)`), plus Win32 Job Object attachment (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) so child language servers never outlive the daemon.
  - **Unix (Linux / macOS)**: Unix domain socket with `0600` permissions inside a `0700` runtime directory, guarded by `flock` startup serialization.
- **Version-skew auto-restart**: Clients handshake `(binary_version, protocol_version)` on every IPC connection and automatically restart a stale daemon after upgrades.
- **Sandbox in-process fallback**: When restricted agent sandboxes deny local IPC socket creation (`PermissionDenied`), `fastlsp` transparently falls back to an in-process workspace session with no configuration changes required.
- **Zero telemetry and zero network sockets**: Strictly local execution with a hard 64 MB maximum JSON-RPC frame cap.

See [SECURITY.md](SECURITY.md) for the complete threat model and vulnerability disclosure policy.

---

## When NOT to Use `fastlsp`

`fastlsp` is purpose-built for iterative engineering on real codebases with installed language servers. Skip it when:

- **Single-file throwaway scripts**: Spawning a workspace language server for a one-off 20-line script outside any project manifest adds warmup overhead with little benefit.
- **Repositories with no language server installed**: `fastlsp` wraps real LSP servers (`rust-analyzer`, `basedpyright`/`pyright`, `vtsls`/`typescript-language-server`, `gopls`); it does not bundle its own parser or type checker. Run `fastlsp doctor` to check what is available.
- **Bulk AST rewrites or large-scale codemods**: `fastlsp` is read-only code intelligence (`check`, `impact`, `context`, `outline`) with intentionally capped outputs; use dedicated refactoring/codemod tools (`ast-grep`, `libcst`, `jscodeshift`, `cargo fix`) for automated multi-file edits.

---

## License

MIT — Copyright (c) 2026 Arthur S. Santos. See [LICENSE](LICENSE).

<!-- mcp-name: io.github.arthurffht/fastlsp -->
