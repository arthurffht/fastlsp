# fastlsp Benchmark Results

All numbers in this report are measured directly on real hardware using `fastlsp` release binaries, `fastlsp bench`, and [`bench/run_bench.py`](run_bench.py) (Python 3 stdlib only, zero third-party packages).

## Test Environments

### Environment A — Windows x86_64 (Rust targets: `self`, `ripgrep`)

| Component | Exact Value |
| --- | --- |
| Timestamp (UTC) | `2026-12-23T23:43:38Z` |
| Operating System | Microsoft Windows 11 Pro Insider Preview (Build 26340, AMD64) |
| CPU | Intel(R) Core(TM) i7-3770 CPU @ 3.40GHz (4 physical cores / 8 logical CPUs) |
| RAM | 15.89 GB |
| `fastlsp` Binary | `0.1.0` (`target/release/fastlsp.exe`, **1,386,496 bytes** / **1.32 MiB** / **1.39 MB**) |
| Rust Toolchain | `rustc 1.100.1 (20ddd0171 2026-11-25)` / `cargo 1.100.1 (3acc79c0c 2026-11-05)` |
| Language Servers Measured | `rust-analyzer 1.100.1 (20ddd0171 2026-11-25)` |
| Python | `3.14.5` |
| Git | `git version 2.56.1.windows.2` |

### Environment B — Linux x86_64 (Python & TypeScript targets: `fastapi`, `zod`)

| Component | Exact Value |
| --- | --- |
| Operating System | Linux 6.12 x86_64 |
| CPU | Intel Xeon (8 logical CPUs) |
| RAM | 15.63 GB |
| `fastlsp` Binary | `0.1.0` (`target/release/fastlsp`, **1,649,264 bytes** / **1.57 MiB**) |
| Language Servers Measured | `pyright-langserver` (Python), `typescript-language-server` (TypeScript) |
| Baseline CLIs Measured | `pyright`, `tsc --noEmit` |

## Pinned Repository Commits

| Target | Repository | Language | Pinned Commit SHA | Environment | Status |
| --- | --- | --- | --- | --- | --- |
| `self` | `arthurffht/fastlsp` | Rust | `a651e74491acbce971b3135ac1b8b490021dee7d` | Windows x86_64 | Measured |
| `ripgrep` | `BurntSushi/ripgrep` | Rust | `496a9db8afade4e21334133af92fabff15f7cf4e` | Windows x86_64 | Measured |
| `fastapi` | `fastapi/fastapi` | Python | `7cc661ea2f63568045e62e654fb1f5dc7beabc71` | Linux 6.12 x86_64 | Measured |
| `zod` | `colinhacks/zod` | TypeScript | `43ef1883df72bf73116cd49c5f9e5be057a6ced1` | Linux 6.12 x86_64 | Measured |

## Later Measurements (0.6.0 and 0.7.0)

The sections below were measured with `0.1.0` unless they say otherwise. These newer results were taken on Windows 11 with an Intel Core i7-3770 and 16 GB of RAM.

| Measurement | Version | Baseline | `fastlsp` | Change |
| --- | --- | ---: | ---: | ---: |
| Check after an edit, `fastapi/fastapi` | `0.6.0` | 10.27 s (`pyright fastapi`, whole package) | **1.37 s** (`fastlsp check fastapi/applications.py`, edited file) | **7.5x** |
| References to `match`, `honojs/hono` at `4e045df` | `0.7.0` | 11,115 tokens (`git grep -nw match -- src`) | **169 tokens** (`fastlsp impact src/router.ts match --summary-only`) | **-98.5%** |
| `fastlsp daemon --status` round trip | `0.7.0` | | **18.7 ms** (median of 31 runs, process start included) | |
| `tools/list` schema, four tools | `0.7.0` | | **1,475 chars** (~369 tokens) | |
| Release binary, Windows x86_64 | `0.7.0` | | **1,847,808 bytes** | |

- The FastAPI check is a single recorded run. Both commands started together, right after the same edit, with the daemon already warm.
- Tokens in this table are counted with the `o200k_base` encoding, on output with LF line endings. The schema estimate uses `ceil(chars / 4)`.

## Whole-Task Benchmark (10-Cycle Agent Loop)

Single-call speedups show peak latency, while a realistic coding session repeats `check → outline → impact` across multiple edit cycles. Measured with `fastlsp 0.4.0` on Linux 6.12 x86_64 using [`bench/whole_task.sh`](whole_task.sh):

| Repository (Commit) | Baseline 10 Cycles (CLI + full read + `git grep`) | Warm `fastlsp` 10 Cycles (`check` + `outline` + `impact`) | One-Time Cold Warmup | Whole-Task Speedup (Warm / Incl. Cold) | Baseline Context (~tokens) | `fastlsp` Context (~tokens) | Token Reduction |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `fastapi` (`7cc661e`, `pyright`) | 88.70 s (88,704 ms) | **1.41 s** (1,405 ms) | 2.38 s (2,381 ms) | **63.1x** / **23.4x** | 2,082,415 (8.33 MB) | **50,958** (203.8 KB) | **97.6%** |
| `zod` (`43ef188`, `tsc --noEmit`) | 107.44 s (107,440 ms) | **3.33 s** (3,330 ms) | 0.78 s (780 ms) | **32.3x** / **26.1x** | 1,018,465 (4.07 MB) | **94,971** (379.9 KB) | **90.7%** |

- **Honest trade-offs:** `fastlsp` requires the language's existing LSP server installed locally and pays the normal LSP project-load cold start once per workspace (reported separately above and included in the `Incl. Cold` ratio).
- **Reproduce:** run [`bench/whole_task.sh`](whole_task.sh) (macOS/Linux) or [`bench/whole_task.ps1`](whole_task.ps1) (Windows) on any repository.

## 1. Diagnostics Latency: Baseline CLI vs. Warm `fastlsp check`

Two measurement paths are reported for transparency:

- **Persistent IPC / MCP path (`fastlsp bench`, median of 3 runs)**: measures the warm Named Pipe RPC round-trip inside a single process (matches persistent `fastlsp mcp` tool call latency, with zero per-call OS process spawn).
- **Subprocess CLI path (`bench/run_bench.py --runs 5`, median / p95)**: spawns a fresh `fastlsp check <file>` child process on every iteration (includes ~18–20 ms Windows `CreateProcess` overhead on Windows, and ~1–2 ms process spawn on Linux).

### Rust — Windows x86_64 (`rust-analyzer` vs. `cargo check`)

| Repository | Baseline Cold CLI (`cargo check`, clean target) | Baseline Incremental CLI (`cargo check`, median / p95) | Warm `fastlsp check` CLI Subprocess (median / p95) | Warm `fastlsp check` IPC (`fastlsp bench`, median) | Speedup (CLI vs. Cold / Incr.) | Speedup (IPC vs. Incr.) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `self` (`fastlsp`) | 36,409.30 ms | 284.47 ms / 316.56 ms | 20.48 ms / 23.51 ms | **3.2 ms** (vs. 297.1 ms CLI) | **1,777.4x** / **13.9x** | **92.0x** |
| `ripgrep` | 24,131.20 ms | 361.86 ms / 372.38 ms | 23.04 ms / 23.52 ms | — | **1,047.2x** / **15.7x** | — |

### Python & TypeScript — Linux 6.12 x86_64 (`pyright-langserver` / `typescript-language-server`)

| Repository | Language / LSP | Baseline Cold CLI | Baseline CLI (median / p95) | Warm `fastlsp check` CLI Subprocess (median / p95) | Speedup (vs. Cold / Median CLI) |
| --- | --- | ---: | ---: | ---: | ---: |
| `fastapi` (`fastapi/fastapi`) | Python / `pyright-langserver` (`pyright`) | 9,207.19 ms | 9,124.30 ms / 9,207.19 ms | **2.32 ms** / **2.90 ms** | **3,971.4x** / **3,935.7x** |
| `zod` (`colinhacks/zod`) | TypeScript / `typescript-language-server` (`tsc --noEmit`) | 11,665.75 ms | 11,665.75 ms / 11,909.24 ms | **84.07 ms** / **90.19 ms** | **138.8x** / **138.8x** |

## 2. Token & Latency Efficiency: `fastlsp outline` vs. Full File Read

Estimated tokens use `ceil(chars / 4)` to match `fastlsp`'s internal schema accounting.

| Repository | Environment | Target File | Warm `fastlsp outline` (median / p95) | Outline Output (bytes / ~tokens) | Raw Full-File Read (bytes / ~tokens) | Token Reduction |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| `self` | Windows x86_64 | `src/cli.rs` (76 symbol lines) | 26.67 ms / 27.94 ms | 2,233 B (~559 tok) | 15,420 B (~3,855 tok) | **85.5%** |
| `ripgrep` | Windows x86_64 | `crates/searcher/src/searcher/mod.rs` (103 symbol lines) | 27.50 ms / 28.18 ms | 3,754 B (~939 tok) | 43,685 B (~10,922 tok) | **91.4%** |
| `fastapi` | Linux 6.12 x86_64 | `fastapi/applications.py` | **8.11 ms** / **10.36 ms** | 15,113 B (~3,779 tok) | 199,134 B (~49,770 tok) | **92.4%** |
| `zod` | Linux 6.12 x86_64 | `packages/zod/src/v4/classic/schemas.ts` | **21.63 ms** / **25.87 ms** | 33,475 B (~8,369 tok) | 103,521 B (~25,880 tok) | **67.7%** |

## 3. Token & Latency Efficiency: `fastlsp impact` vs. Raw Repository Grep

`fastlsp impact` resolves exact semantic LSP references capped to the top 30 call sites with per-file overflow counts, compared against `git grep -n -w <symbol>` across the repository.

| Repository | Environment | Target File & Symbol | Warm `fastlsp impact` (median / p95) | Impact Output (bytes / ~tokens) | Raw `git grep` Output (bytes / ~tokens) | Token Reduction |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| `self` | Windows x86_64 | `src/error.rs` (`FastLspError`) | 38.04 ms / 38.67 ms | 2,874 B (~719 tok) | 11,334 B (~2,834 tok) | **74.6%** |
| `ripgrep` | Windows x86_64 | `crates/searcher/src/searcher/mod.rs` (`Searcher`) | 46.44 ms / 49.03 ms | 5,770 B (~1,443 tok) | 9,062 B (~2,266 tok) | **36.3%** |
| `fastapi` | Linux 6.12 x86_64 | `fastapi/routing.py` (`APIRouter`) | **64.24 ms** / **66.27 ms** | 2,872 B (~718 tok) | 135,528 B (~29,141 tok) | **97.5%** |
| `zod` | Linux 6.12 x86_64 | `packages/zod/src/v4/classic/schemas.ts` (`ZodType`) | **18.70 ms** / 1,449.39 ms | 3,763 B (~941 tok) | 101,942 B (~25,392 tok) | **96.3%** |

## 4. MCP Stdio Handshake & Schema Footprint

Measured across 5 cold spawns of `fastlsp mcp` sending JSON-RPC 2.0 `initialize` followed by `tools/list`:

| Metric | Windows x86_64 | Linux 6.12 x86_64 |
| --- | --- | --- |
| `initialize` latency (median / p95, 5 runs) | **16.20 ms** / **18.63 ms** | **1.27–1.30 ms** / **1.53 ms** |
| Exposed MCP tools | **4** (`check`, `impact`, `context`, `outline`) | **4** (`check`, `impact`, `context`, `outline`) |
| `tools/list` serialized JSON payload | **1,072 bytes** / **1,072 chars** (**~268 tokens**) | **1,072 bytes** / **1,072 chars** (**~268 tokens**) |

## 5. Memory Footprint (RSS)

Measured while each workspace was warm and fully indexed (`lsp_ready = true`):

| Repository | Environment | Language Server | `fastlsp` Daemon RSS | Direct Child PID RSS | Full LSP Process-Tree RSS | Warmup Indexing Time |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| `self` | Windows x86_64 | `rust-analyzer` | **7.77 MB** | 11.81 MB (`rustup` proxy) | 917.04 MB | 16.79 s |
| `ripgrep` | Windows x86_64 | `rust-analyzer` | **8.01 MB** | 23.61 MB (`rustup` proxy) | 1,514.21 MB | 38.78 s |
| `fastapi` | Linux 6.12 x86_64 | `pyright-langserver` | **13.20 MB** | — | 429.69 MB | — |
| `zod` | Linux 6.12 x86_64 | `typescript-language-server` | **23.79 MB** | 78.49 MB | 985.18 MB | — |

> Note: On Windows `rustup` toolchains, `~/.cargo/bin/rust-analyzer.exe` is a lightweight proxy that spawns the actual toolchain `rust-analyzer.exe` child process. Similarly, `typescript-language-server` spawns `tsserver` child processes. Both direct child RSS reported by `fastlsp daemon --status` and full process-tree RSS are reported above for full transparency.

## Local `fastlsp bench` Output

Exact terminal output of `target\release\fastlsp.exe bench` on `self` (Windows x86_64):

```text
fastlsp bench v0.1.0 (windows/x86_64)
+-------------------------------------------------+-----------------------------------------------------+
| Metric                                          | Value                                               |
+-------------------------------------------------+-----------------------------------------------------+
| Repository                                      | C:\Users\arthurffht\.t3\projects\fastlsp            |
| Language / Manifest                             | rust (Cargo.toml)                                   |
| Target File                                     | C:\Users\arthurffht\.t3\projects\fastlsp\src/lib.rs |
| Cold CLI (cargo check)                          | 297.1 ms                                            |
| Warm fastlsp check (rust-analyzer, median of 3) | 3.2 ms                                              |
| Speedup                                         | 92.0x faster                                        |
| Daemon RSS                                      | 7.37 MB (pid 5532)                                  |
| LSP Child RSS                                   | 11.84 MB                                            |
| MCP Schema Footprint                            | 4 tools / 1072 chars (~268 tokens)                  |
+-------------------------------------------------+-----------------------------------------------------+
```

## Reproduction

```bash
# 1. Build the optimized release binary
cargo build --release --locked

# 2. Run the in-process local benchmark on the current repository
./target/release/fastlsp bench

# 3. Run the public reproducible benchmark suite (Python 3 stdlib only)
python3 bench/run_bench.py --repo all --runs 5 --json bench-report.json
```

Repositories whose language server or baseline CLI is not installed on your machine are automatically skipped with a clear `[SKIP]` diagnostic.
