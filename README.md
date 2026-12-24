<img src="assets/fastlsp.svg" width="56" alt="fastlsp logo">

# fastlsp

Keeps your language servers warm, so coding agents get compiler-accurate answers without a cold start on every call.

One Rust binary: a background LSP daemon, an MCP server with four tools, and a CLI. It works with TypeScript, JavaScript, Python, Rust and Go through the language servers you already have installed.

## Live demo

<a href="https://arthurffht.github.io/fastlsp/#demos"><img src="https://arthurffht.github.io/fastlsp/media/fastlsp-v060-speed-preview.gif" width="100%" alt="Speed race in Windows 11 Terminal on fastapi/fastapi: pyright finishes the whole package in 10.27 s while fastlsp check returns in 1.37 s through a warm daemon"></a>

<p align="center"><sub>Real Windows 11 Terminal recording on <code>fastapi/fastapi</code> &middot; fastlsp v0.6.0 warm daemon (<b>1.37 s</b>) vs <code>pyright</code> whole package (<b>10.27 s</b>) &middot; <a href="https://arthurffht.github.io/fastlsp/#demos">Click for 60 fps HD with audio</a></sub></p>

<table>
  <tr>
    <td width="33%" align="center" valign="top">
      <a href="https://arthurffht.github.io/fastlsp/#demos"><img src="https://arthurffht.github.io/fastlsp/media/fastlsp-v060-clip1-speed-poster.webp" alt="Speed race: pyright 10.27 s vs fastlsp 1.37 s"></a><br>
      <b>Speed Race</b><br>
      <code>1.37 s</code> vs <code>10.27 s</code><br>
      <sub><code>fastapi/fastapi</code>, Windows 11</sub>
    </td>
    <td width="33%" align="center" valign="top">
      <a href="https://arthurffht.github.io/fastlsp/#demos"><img src="https://arthurffht.github.io/fastlsp/media/fastlsp-v060-clip2-tokens-poster.webp" alt="Token savings: outline -94.5%, impact -98.4%"></a><br>
      <b>Token Savings</b><br>
      <code>-94.5%</code> (<code>outline</code>) &middot; <code>-98.4%</code> (<code>impact</code>)<br>
      <sub>vs reading the whole file, <code>tiktoken</code> <code>o200k_base</code></sub>
    </td>
    <td width="33%" align="center" valign="top">
      <a href="https://arthurffht.github.io/fastlsp/#demos"><img src="https://arthurffht.github.io/fastlsp/media/fastlsp-v060-clip3-setup-poster.webp" alt="Zero-config setup: fastlsp --version, fastlsp doctor, fastlsp check"></a><br>
      <b>Zero-Config Setup</b><br>
      <code>doctor</code> auto-detects installed LSPs, instant <code>check</code><br>
      <sub>One binary, no configuration file</sub>
    </td>
  </tr>
</table>

<p align="center"><a href="https://arthurffht.github.io/fastlsp/#demos">Watch all three clips on the live demo page &rarr;</a></p>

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

Keep it current, or stop the background daemon:

```bash
fastlsp update --check       # report whether a newer release is available
fastlsp update               # install it, SHA-256 verified (Homebrew: brew upgrade arthurffht/tap/fastlsp)
fastlsp stop                 # same as fastlsp daemon --stop
```

`doctor` and `ui` also look for a new release at most once a day. Set `FASTLSP_NO_UPDATE_CHECK=1` to turn that off.

## Benchmarks

### Whole-Task Benchmark (10-Cycle Agent Loop)

Ten consecutive agent coding cycles (`check` + `outline` + `impact` vs. baseline CLI checker + full file read + `git grep`), measured with `fastlsp 0.4.0` via [`bench/whole_task.sh`](bench/whole_task.sh):

| Repository | Baseline 10 cycles | Warm `fastlsp` 10 cycles | One-time cold warmup | Whole-task speedup | Context tokens (10 cycles) | Token reduction |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `fastapi` (`pyright`) | 88.70 s | **1.41 s** | 2.38 s | **63.1x** (23.4x incl. cold) | 2,082,415 → **50,958** | **97.6%** |
| `zod` (`tsc --noEmit`) | 107.44 s | **3.33 s** | 0.78 s | **32.3x** (26.1x incl. cold) | 1,018,465 → **94,971** | **90.7%** |

### Single-Call Latency & Context Footprint

| | ripgrep (Rust) | fastapi (Python) | zod (TypeScript) |
| --- | ---: | ---: | ---: |
| Checker CLI (repeat median) | `cargo check` (362 ms) | `pyright` (9,124 ms) | `tsc --noEmit` (11,666 ms) |
| Warm `fastlsp check` | **23.0 ms** | **2.3 ms** | **84.1 ms** |
| Tokens: full file → `outline` | 10,922 → **939** | 49,770 → **3,779** | 25,880 → **8,369** |
| Tokens: `git grep` → `impact` | 2,266 → **1,443** | 29,141 → **718** | 25,392 → **941** |

- Repeat and warm single-call times are medians of 5 runs; MCP schema for all four tools is ~369 tokens.
- Reproduce locally with [`bench/whole_task.sh`](bench/whole_task.sh) / [`bench/whole_task.ps1`](bench/whole_task.ps1) or `fastlsp bench`. Full pinned commits, hardware, p95 values, and RSS live in [`bench/RESULTS.md`](bench/RESULTS.md).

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

Use `fastlsp install --print-config json|toml` or `fastlsp install --client <name>`. See [docs/CONFIGURATION.md](docs/CONFIGURATION.md).

| Tool | Returns |
| --- | --- |
| `check` | Diagnostics for a file or workspace, errors first, up to 20 |
| `impact` | References to a symbol, counted per file with production code first, then up to 30 call sites (more with `limit` and `offset`) |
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

## Trade-offs & when not to use fastlsp

- **Requires an existing language server.** fastlsp wraps `rust-analyzer`, `basedpyright`/`pyright`, `vtsls`/`typescript-language-server`, or `gopls` — it has no parser or type checker of its own.
- **One-time cold start & RAM.** The first call loads the project (2.4s on FastAPI, 39s and ~1.5 GB for `rust-analyzer` on ripgrep). Up to three workspaces stay warm, and idle children exit automatically (`FASTLSP_IDLE_TIMEOUT_SECS`, default 15 minutes).
- **Read-only by design.** fastlsp caps output and does not rewrite code; use `ast-grep` or `cargo fix` for bulk codemods.

## Documentation

- [Configuration](docs/CONFIGURATION.md) · [Security Policy](SECURITY.md) · [Threat Model](docs/SECURITY.md) · [Benchmarks](bench/RESULTS.md) · [Contributing](CONTRIBUTING.md)

## License

[MIT](LICENSE)

<!-- mcp-name: io.github.arthurffht/fastlsp -->
