<img src="assets/fastlsp.svg" width="56" alt="fastlsp logo">

# fastlsp

Keeps your language servers warm, so coding agents get compiler-accurate answers without a cold start on every call.

One Rust binary: a background LSP daemon, an MCP server with four tools, and a CLI. It works with TypeScript, JavaScript, Python, Rust and Go through the language servers you already have installed.

## Why?

**Every check starts cold.** An agent that runs `cargo check`, `pyright` or `tsc` after an edit pays for process startup and project loading each time. On FastAPI, a `pyright` run takes about 9 seconds, and the next run takes just as long. fastlsp loads the project once and keeps the server running between calls.

**Raw text fills the context window.** Reading a whole file to find one signature, or grepping a common identifier, spends tokens on text the agent does not need. fastlsp returns a symbol outline, a type signature or a capped list of real references instead.

## Install

```bash
# Homebrew (macOS, Linux)
brew install arthurffht/tap/fastlsp

# Cargo (builds the current main branch)
cargo install --git https://github.com/arthurffht/fastlsp --locked
```

Prebuilt archives for Windows, macOS and Linux (x86_64 and ARM64), with SHA-256 checksums, are on [GitHub Releases](https://github.com/arthurffht/fastlsp/releases).

Then check which language servers fastlsp can find:

```bash
fastlsp doctor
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
- `impact` stops at 30 references, which accounts for part of its saving on common names.
- The MCP schema for all four tools is about 268 tokens.
- ripgrep ran on Windows, fastapi and zod on Linux, on different machines. Compare within a column, not across.

Pinned commits, hardware, p95 values and memory use are in [bench/RESULTS.md](bench/RESULTS.md). To measure your own repository:

```bash
fastlsp bench
```

## Usage

fastlsp works with **any MCP-compatible coding agent or editor** over standard `stdio` MCP (Grok Build, Claude Code, Codex, or any custom MCP client):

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

Use `fastlsp install --print-config json|toml` to print a snippet, or `fastlsp install --client <name>` for automatic setup. See [docs/CONFIGURATION.md](docs/CONFIGURATION.md).

| Tool | Returns |
| --- | --- |
| `check` | Diagnostics for a file or workspace, errors first, up to 20 |
| `impact` | References and call sites of a symbol, up to 30 |
| `context` | Type signature, documentation and definition of a symbol |
| `outline` | Symbols in a file with their line ranges |

Each tool is also a CLI command:

```bash
fastlsp check src/lib.rs
fastlsp impact src/error.rs FastLspError
fastlsp context src/error.rs FastLspError
fastlsp outline src/lib.rs
```

`fastlsp hook --file <path>` is made for post-edit hooks. It prints nothing unless the file has errors.

## Local app & savings dashboard

```bash
fastlsp ui       # dashboard at http://127.0.0.1:4747
fastlsp stats    # the same totals in the terminal
```

On Windows, running `fastlsp` with no arguments opens the dashboard.

- **No telemetry.** Calls are recorded in a JSON file on your machine, and the dashboard only listens on `127.0.0.1`.
- **Usage by agent and workspace.** See which client made each call, in which project, and how long it took.
- **Tokens saved** compares the size of `outline` and `context` output with the size of the file on disk, at 4 bytes per token.
- **Time saved** stays empty until you run `fastlsp bench` in a workspace. After that, each `check` or `hook` call there is compared with the CLI check time measured by that run.

## When not to use fastlsp

- **No language server installed.** fastlsp has no parser or type checker of its own. It needs `rust-analyzer`, `basedpyright` or `pyright`, `vtsls` or `typescript-language-server`, or `gopls`.
- **Short scripts and one-off checks.** The first call has to load the project, which took 39 seconds for ripgrep. That only pays off if more calls follow.
- **Machines short on memory.** The daemon is small, but warm language servers are not: `rust-analyzer` used about 1.5 GB on ripgrep. Up to three workspaces stay warm, and the daemon exits after 15 idle minutes.
- **Codemods and bulk rewrites.** fastlsp is read-only and caps its output. Use a tool such as `ast-grep` or `cargo fix`.

## Documentation

- [Configuration](docs/CONFIGURATION.md): MCP clients, hooks, language servers, file locations
- [Security](docs/SECURITY.md): threat model, IPC isolation, repository config rules
- [Benchmark results](bench/RESULTS.md) and [contributing](CONTRIBUTING.md)

## License

[MIT](LICENSE)

<!-- mcp-name: io.github.arthurffht/fastlsp -->
