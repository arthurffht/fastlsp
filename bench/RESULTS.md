# fastlsp Benchmark Results

All numbers in this report are measured directly on real hardware using `target/release/fastlsp.exe`, `fastlsp bench`, and [`bench/run_bench.py`](run_bench.py) (Python 3 stdlib only, zero third-party packages).

## Test Environment

| Component | Exact Value |
| --- | --- |
| Timestamp (UTC) | `2026-12-23T23:43:38Z` |
| Operating System | Microsoft Windows 11 Pro Insider Preview (Build 26340, AMD64) |
| CPU | Intel(R) Core(TM) i7-3770 CPU @ 3.40GHz (4 physical cores / 8 logical CPUs) |
| RAM | 15.89 GB |
| `fastlsp` Binary | `0.1.0` (`target/release/fastlsp.exe`, **1,386,496 bytes** / **1.32 MiB** / **1.39 MB**) |
| Rust Toolchain | `rustc 1.100.1 (20ddd0171 2026-11-25)` / `cargo 1.100.1 (3acc79c0c 2026-11-05)` |
| Language Servers Installed | `rust-analyzer 1.100.1 (20ddd0171 2026-11-25)` |
| Language Servers Not Installed | `basedpyright-langserver`, `pyright-langserver`, `vtsls`, `typescript-language-server`, `gopls` |
| Python | `3.14.5` |
| Git | `git version 2.56.1.windows.2` |

## Pinned Repository Commits

| Target | Repository | Language | Pinned Commit SHA | Status |
| --- | --- | --- | --- | --- |
| `self` | `arthurffht/fastlsp` | Rust | `a651e74491acbce971b3135ac1b8b490021dee7d` | Measured |
| `ripgrep` | `BurntSushi/ripgrep` | Rust | `496a9db8afade4e21334133af92fabff15f7cf4e` | Measured |
| `fastapi` | `fastapi/fastapi` | Python | `7cc661ea2f63568045e62e654fb1f5dc7beabc71` | Skipped (`pyright-langserver` / `basedpyright-langserver` not installed) |
| `zod` | `colinhacks/zod` | TypeScript | `43ef1883df72bf73116cd49c5f9e5be057a6ced1` | Skipped (`vtsls` / `typescript-language-server` not installed) |

## 1. Diagnostics Latency: Baseline CLI vs. Warm `fastlsp check`

Two measurement paths are reported for transparency:

- **Persistent IPC / MCP path (`fastlsp bench`, median of 3 runs)**: measures the warm Named Pipe RPC round-trip inside a single process (matches persistent `fastlsp mcp` tool call latency, with zero per-call OS process spawn).
- **Subprocess CLI path (`bench/run_bench.py --runs 5`, median / p95)**: spawns a fresh `fastlsp.exe check <file>` child process on every iteration (includes ~18–20 ms Windows `CreateProcess` overhead per call).

| Repository | Baseline Cold CLI (`cargo check`, clean target) | Baseline Incremental CLI (`cargo check`, median / p95) | Warm `fastlsp check` CLI Subprocess (median / p95) | Warm `fastlsp check` IPC (`fastlsp bench`, median) | Speedup (CLI vs. Cold / Incr.) | Speedup (IPC vs. Incr.) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `self` (`fastlsp`) | 36,409.30 ms | 284.47 ms / 316.56 ms | 20.48 ms / 23.51 ms | **3.2 ms** (vs. 297.1 ms CLI) | **1,777.4x** / **13.9x** | **92.0x** |
| `ripgrep` | 24,131.20 ms | 361.86 ms / 372.38 ms | 23.04 ms / 23.52 ms | — | **1,047.2x** / **15.7x** | — |

## 2. Token & Latency Efficiency: `fastlsp outline` vs. Full File Read

Estimated tokens use `ceil(chars / 4)` to match `fastlsp`'s internal schema accounting.

| Repository | Target File | Warm `fastlsp outline` (median / p95) | Outline Output (bytes / ~tokens) | Raw Full-File Read (bytes / ~tokens) | Token Reduction |
| --- | --- | ---: | ---: | ---: | ---: |
| `self` | `src/cli.rs` (76 symbol lines) | 26.67 ms / 27.94 ms | 2,233 B (~559 tok) | 15,420 B (~3,855 tok) | **85.5%** |
| `ripgrep` | `crates/searcher/src/searcher/mod.rs` (103 symbol lines) | 27.50 ms / 28.18 ms | 3,754 B (~939 tok) | 43,685 B (~10,922 tok) | **91.4%** |

## 3. Token & Latency Efficiency: `fastlsp impact` vs. Raw Repository Grep

`fastlsp impact` resolves exact semantic LSP references capped to the top 30 call sites with per-file overflow counts, compared against `git grep -n -w <symbol>` across the repository.

| Repository | Target File & Symbol | Warm `fastlsp impact` (median / p95) | Impact Output (bytes / ~tokens) | Raw `git grep` Output (bytes / ~tokens) | Token Reduction |
| --- | --- | ---: | ---: | ---: | ---: |
| `self` | `src/error.rs` (`FastLspError`) | 38.04 ms / 38.67 ms | 2,874 B (~719 tok) | 11,334 B (~2,834 tok) | **74.6%** |
| `ripgrep` | `crates/searcher/src/searcher/mod.rs` (`Searcher`) | 46.44 ms / 49.03 ms | 5,770 B (~1,443 tok) | 9,062 B (~2,266 tok) | **36.3%** |

## 4. MCP Stdio Handshake & Schema Footprint

Measured across 5 cold spawns of `fastlsp.exe mcp` sending JSON-RPC 2.0 `initialize` followed by `tools/list`:

| Metric | Measured Value |
| --- | --- |
| `initialize` latency (median / p95, 5 runs) | **16.20 ms** / **18.63 ms** |
| Exposed MCP tools | **4** (`check`, `impact`, `context`, `outline`) |
| `tools/list` serialized JSON payload | **1,072 bytes** / **1,072 chars** (**~268 tokens**) |

## 5. Memory Footprint (RSS)

Measured while each workspace was warm and fully indexed (`lsp_ready = true`):

| Repository | `fastlsp` Daemon RSS | Direct Child PID RSS (`rustup` proxy) | Full LSP Process-Tree RSS (`rust-analyzer`) | Warmup Indexing Time |
| --- | ---: | ---: | ---: | ---: |
| `self` | **7.77 MB** | 11.81 MB | 917.04 MB | 16.79 s |
| `ripgrep` | **8.01 MB** | 23.61 MB | 1,514.21 MB | 38.78 s |

> Note: On Windows `rustup` toolchains, `~/.cargo/bin/rust-analyzer.exe` is a lightweight proxy that spawns the actual toolchain `rust-analyzer.exe` child process. Both the direct child RSS reported by `fastlsp daemon --status` and the full process-tree RSS walked via `Win32_Process` are reported above for full transparency.

## Local `fastlsp bench` Output

Exact terminal output of `target\release\fastlsp.exe bench` on `self`:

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
