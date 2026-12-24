<img src="assets/fastlsp.svg" width="56" alt="fastlsp logo">

# fastlsp

Keeps your language servers warm, so coding agents get compiler-accurate answers without a cold start on every call.

One Rust binary: a background LSP daemon, an MCP server with four tools, and a CLI. It works with TypeScript, JavaScript, Python, Rust and Go through the language servers you already have installed.

![Real terminal benchmark: pyright vs fastlsp check](assets/demo-bench.gif)

## Why?

**Every check starts cold.** An agent that runs `cargo check`, `pyright` or `tsc` after an edit pays for process startup and project loading each time. On FastAPI, a `pyright` run takes about 9 seconds, and the next run takes just as long. fastlsp loads the project once and keeps the server running between calls.

**Raw text fills the context window.** Reading a whole file to find one signature, or grepping a common identifier, spends tokens on text the agent does not need. fastlsp returns a symbol outline, a type signature or a capped list of real references instead.

## Install

**Install with your AI agent** — paste this into your coding agent:

```text
Install fastlsp from https://github.com/arthurffht/fastlsp, run fastlsp doctor, and configure it as an MCP server for this workspace.
```

Or install directly from your terminal (SHA-256 verified):

```bash
# macOS / Linux
curl -fsSL https://raw.githubusercontent.com/arthurffht/fastlsp/main/install.sh | sh

# Homebrew (macOS, Linux)
brew install arthurffht/tap/fastlsp
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/arthurffht/fastlsp/main/install.ps1 | iex
```

Prebuilt archives with SHA-256 checksums are on [GitHub Releases](https://github.com/arthurffht/fastlsp/releases), or build from source with `cargo install --git https://github.com/arthurffht/fastlsp --locked`.

Verify detected language servers and configure MCP clients safely:

```bash
fastlsp doctor               # check installed language servers
fastlsp install --dry-run    # preview client config changes before writing
fastlsp install              # apply setup with reversible .fastlsp.bak backups
```

## Benchmarks

| | ripgrep (Rust) | fastapi (Python) | zod (TypeScript) |
| --- | ---: | ---: | ---: |
| Checker CLI | `cargo check` | `pyright` | `tsc --noEmit` |
| First run | 24,131 ms | 9,207 ms | 11,666 ms |
| Repeat run | 362 ms | 9,124 ms | 11,666 ms |
| Warm `fastlsp check` | **23.0 ms** | **2.3 ms** | **84.1 ms** |
| Tokens, full file read | 10,922 | 49,770 | 25,880 |
| Tokens, `fastlsp outline` | **939** | **3,779** | **8,369** |
| Tokens, `git grep` for a symbol | 2,266 | 29,141 | 25,392 |
| Tokens, `fastlsp impact` | **1,443** | **718** | **941** |

- Repeat and warm times are medians of 5 runs. Every warm run is a new `fastlsp check` process talking to a running daemon.
- `impact` stops at 30 references; the MCP schema for all four tools is about 268 tokens.
- ripgrep ran on Windows, fastapi and zod on Linux, on different machines. Compare within a column, not across.

Reproduce these numbers in 30 seconds with [`bench/reproduce.sh`](bench/reproduce.sh) (macOS/Linux) or [`bench/reproduce.ps1`](bench/reproduce.ps1) (Windows), read pinned commits, hardware, p95 latency and memory in [`bench/RESULTS.md`](bench/RESULTS.md), or run `fastlsp bench` on your own repository.

## Usage

fastlsp works with **any MCP-compatible coding agent or editor** over standard `stdio` MCP:

```json
{
  "mcpServers": {
    "fastlsp": {
      "command": "fastlsp",
      "args": ["mcp"]
    }
  }
}
```

Use `fastlsp install --print-config json|toml` to print a snippet, or `fastlsp install --client <name>` to write a specific client config. See [docs/CONFIGURATION.md](docs/CONFIGURATION.md).

| Tool | Returns |
| --- | --- |
| `check` | Diagnostics for a file or workspace, errors first, up to 20 |
| `impact` | References and call sites of a symbol, up to 30 |
| `context` | Type signature, documentation and definition of a symbol |
| `outline` | Symbols in a file with their line ranges |

Each tool is also a CLI command (`fastlsp check <file>`, `fastlsp impact <file> <symbol>`, `fastlsp context <file> <symbol>`, `fastlsp outline <file>`), and `fastlsp hook --file <path>` stays silent unless the file has errors.

## Local app & savings dashboard

```bash
fastlsp ui       # opens the local dashboard in a native desktop app window (127.0.0.1:4747)
fastlsp stats    # prints the same totals in the terminal
```

- **No telemetry.** Calls are recorded locally in JSON, and the dashboard only binds to `127.0.0.1`.
- **Usage by agent and workspace.** Inspect latency, call counts, and warm LSP memory per workspace.
- **Tokens & time saved.** Token savings compare `outline`/`context` output against the source file on disk (4 bytes/token); time saved compares `check`/`hook` calls against the baseline measured by `fastlsp bench`.

## When not to use fastlsp

- **No language server installed.** fastlsp wraps `rust-analyzer`, `basedpyright`/`pyright`, `vtsls`/`typescript-language-server`, or `gopls` — it has no parser of its own.
- **One-off checks or tight RAM.** The first call loads the project (39s and ~1.5 GB for `rust-analyzer` on ripgrep). Up to three workspaces stay warm, and the daemon exits after 15 idle minutes (`FASTLSP_IDLE_TIMEOUT_SECS`).
- **Bulk rewrites.** fastlsp is read-only and caps output; use `ast-grep` or `cargo fix` for codemods.

## Documentation

- [Configuration](docs/CONFIGURATION.md) · [Security](docs/SECURITY.md) · [Benchmarks](bench/RESULTS.md) · [Contributing](CONTRIBUTING.md)

## License

[MIT](LICENSE)

<!-- mcp-name: io.github.arthurffht/fastlsp -->
