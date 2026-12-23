#!/usr/bin/env python3
"""Reproducible public benchmark harness for fastlsp.

Uses only the Python 3 standard library. Measures:
  1. Cold and incremental CLI type-checking vs. warm `fastlsp check` latency.
  2. Warm `fastlsp outline` latency and token footprint vs. raw full-file reads.
  3. Warm `fastlsp impact` latency and token footprint vs. raw repository grep.
  4. MCP stdio `initialize` latency and `tools/list` JSON schema token footprint.
  5. Daemon and language server process-tree RSS memory footprint.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import math
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple


@dataclasses.dataclass(frozen=True)
class RepoSpec:
    name: str
    language: str
    git_url: Optional[str]
    commit: Optional[str]
    lsp_candidates: Tuple[str, ...]
    cli_candidates: Tuple[Tuple[str, ...], ...]
    check_candidates: Tuple[str, ...]
    outline_candidates: Tuple[str, ...]
    impact_candidates: Tuple[Tuple[str, str], ...]


REPO_SPECS: Dict[str, RepoSpec] = {
    "self": RepoSpec(
        name="self",
        language="rust",
        git_url=None,
        commit=None,
        lsp_candidates=("rust-analyzer",),
        cli_candidates=(("cargo", "check", "--quiet"),),
        check_candidates=("src/lib.rs",),
        outline_candidates=("src/cli.rs",),
        impact_candidates=(("src/error.rs", "FastLspError"),),
    ),
    "ripgrep": RepoSpec(
        name="ripgrep",
        language="rust",
        git_url="https://github.com/BurntSushi/ripgrep.git",
        commit="496a9db8afade4e21334133af92fabff15f7cf4e",
        lsp_candidates=("rust-analyzer",),
        cli_candidates=(("cargo", "check", "--quiet"),),
        check_candidates=("crates/core/main.rs", "crates/searcher/src/lib.rs"),
        outline_candidates=(
            "crates/searcher/src/searcher/mod.rs",
            "crates/core/flags/parse.rs",
            "crates/core/main.rs",
        ),
        impact_candidates=(
            ("crates/searcher/src/searcher/mod.rs", "Searcher"),
            ("crates/core/flags/defs.rs", "Flag"),
        ),
    ),
    "fastapi": RepoSpec(
        name="fastapi",
        language="python",
        git_url="https://github.com/fastapi/fastapi.git",
        commit="7cc661ea2f63568045e62e654fb1f5dc7beabc71",
        lsp_candidates=("basedpyright-langserver", "pyright-langserver"),
        cli_candidates=(("basedpyright",), ("pyright",)),
        check_candidates=("fastapi/applications.py",),
        outline_candidates=("fastapi/applications.py",),
        impact_candidates=(
            ("fastapi/routing.py", "APIRouter"),
            ("fastapi/applications.py", "FastAPI"),
        ),
    ),
    "zod": RepoSpec(
        name="zod",
        language="typescript",
        git_url="https://github.com/colinhacks/zod.git",
        commit="43ef1883df72bf73116cd49c5f9e5be057a6ced1",
        lsp_candidates=("vtsls", "typescript-language-server"),
        cli_candidates=(("tsc", "--noEmit"),),
        check_candidates=(
            "packages/zod/src/v4/classic/schemas.ts",
            "packages/zod/src/index.ts",
            "src/types.ts",
        ),
        outline_candidates=(
            "packages/zod/src/v4/classic/schemas.ts",
            "packages/zod/src/index.ts",
            "src/types.ts",
        ),
        impact_candidates=(
            ("packages/zod/src/v4/classic/schemas.ts", "ZodType"),
            ("packages/zod/src/v4/classic/schemas.ts", "ZodString"),
            ("src/types.ts", "ZodType"),
        ),
    ),
}


def est_tokens(text: str) -> int:
    """Conservative token estimate matching fastlsp (ceil(chars / 4))."""
    return math.ceil(len(text) / 4)


def percentile(samples: Sequence[float], pct: float) -> float:
    """Nearest-rank percentile for non-empty latency samples."""
    if not samples:
        raise ValueError("samples must not be empty")
    ordered = sorted(samples)
    if pct <= 0.0:
        return ordered[0]
    if pct >= 100.0:
        return ordered[-1]
    idx = math.ceil((pct / 100.0) * len(ordered)) - 1
    idx = max(0, min(len(ordered) - 1, idx))
    return ordered[idx]


def median(samples: Sequence[float]) -> float:
    if not samples:
        raise ValueError("samples must not be empty")
    ordered = sorted(samples)
    mid = len(ordered) // 2
    if len(ordered) % 2 == 1:
        return ordered[mid]
    return (ordered[mid - 1] + ordered[mid]) / 2.0


def find_fastlsp_binary(explicit: Optional[str], repo_root: Path) -> Path:
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if not p.is_file():
            raise FileNotFoundError(f"fastlsp binary not found at: {p}")
        return p

    exe_name = "fastlsp.exe" if os.name == "nt" else "fastlsp"
    local_release = repo_root / "target" / "release" / exe_name
    if local_release.is_file():
        return local_release.resolve()

    in_path = shutil.which("fastlsp")
    if in_path:
        return Path(in_path).resolve()

    raise FileNotFoundError(
        f"fastlsp binary not found (checked {local_release} and PATH). "
        "Run `cargo build --release --locked` or pass --fastlsp <path>."
    )


def first_available_tool(candidates: Sequence[str]) -> Optional[Tuple[str, str]]:
    for name in candidates:
        found = shutil.which(name)
        if found:
            return name, found
    return None


def first_available_cli(
    candidates: Sequence[Tuple[str, ...]],
) -> Optional[Tuple[Tuple[str, ...], str]]:
    for cmd in candidates:
        found = shutil.which(cmd[0])
        if found:
            return cmd, found
    return None


def run_capture(
    cmd: Sequence[str],
    cwd: Optional[Path] = None,
    timeout: Optional[float] = None,
) -> Tuple[int, str, str, float]:
    t0 = time.perf_counter()
    proc = subprocess.run(
        list(cmd),
        cwd=str(cwd) if cwd else None,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return proc.returncode, proc.stdout, proc.stderr, elapsed_ms


def get_tool_version(cmd: Sequence[str]) -> Optional[str]:
    if not shutil.which(cmd[0]):
        return None
    try:
        rc, out, err, _ = run_capture(cmd, timeout=10)
        if rc != 0:
            return None
        line = (out or err).strip().splitlines()
        return line[0].strip() if line else None
    except Exception:
        return None


def detect_hardware_info() -> Dict[str, Any]:
    info: Dict[str, Any] = {
        "os": platform.platform(),
        "system": platform.system(),
        "release": platform.release(),
        "machine": platform.machine(),
        "python_version": platform.python_version(),
        "cpu_model": platform.processor() or "unknown",
        "logical_cpus": os.cpu_count(),
        "ram_gb": None,
    }

    if os.name == "nt":
        ps_cmd = (
            "$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1 Name,NumberOfCores,NumberOfLogicalProcessors; "
            "$os = Get-CimInstance Win32_OperatingSystem | Select-Object -First 1 Caption,Version,BuildNumber; "
            "$mem = (Get-CimInstance Win32_ComputerSystem | Select-Object -First 1).TotalPhysicalMemory; "
            "[pscustomobject]@{cpu=$cpu.Name;cores=$cpu.NumberOfCores;logical=$cpu.NumberOfLogicalProcessors;"
            "os_caption=$os.Caption;os_version=$os.Version;os_build=$os.BuildNumber;ram_bytes=$mem} | ConvertTo-Json -Compress"
        )
        try:
            rc, out, _, _ = run_capture(
                ["powershell", "-NoProfile", "-Command", ps_cmd], timeout=15
            )
            if rc == 0 and out.strip():
                parsed = json.loads(out.strip())
                if parsed.get("cpu"):
                    info["cpu_model"] = str(parsed["cpu"]).strip()
                if parsed.get("cores"):
                    info["physical_cores"] = int(parsed["cores"])
                if parsed.get("logical"):
                    info["logical_cpus"] = int(parsed["logical"])
                if parsed.get("os_caption"):
                    info["os"] = (
                        f"{parsed['os_caption']} "
                        f"(Build {parsed.get('os_build', '')})"
                    ).strip()
                if parsed.get("ram_bytes"):
                    info["ram_gb"] = round(
                        int(parsed["ram_bytes"]) / (1024**3), 2
                    )
        except Exception:
            pass
    elif sys.platform == "darwin":
        try:
            _, cpu_out, _, _ = run_capture(
                ["sysctl", "-n", "machdep.cpu.brand_string"], timeout=5
            )
            if cpu_out.strip():
                info["cpu_model"] = cpu_out.strip()
            _, mem_out, _, _ = run_capture(
                ["sysctl", "-n", "hw.memsize"], timeout=5
            )
            if mem_out.strip().isdigit():
                info["ram_gb"] = round(int(mem_out.strip()) / (1024**3), 2)
        except Exception:
            pass
    else:
        try:
            cpuinfo = Path("/proc/cpuinfo").read_text(encoding="utf-8", errors="ignore")
            for line in cpuinfo.splitlines():
                if line.lower().startswith("model name"):
                    info["cpu_model"] = line.split(":", 1)[1].strip()
                    break
            meminfo = Path("/proc/meminfo").read_text(encoding="utf-8", errors="ignore")
            for line in meminfo.splitlines():
                if line.startswith("MemTotal:"):
                    kb = int(line.split()[1])
                    info["ram_gb"] = round(kb / (1024**2), 2)
                    break
        except Exception:
            pass

    return info


def get_process_tree_rss_bytes(root_pid: int) -> Optional[int]:
    """Returns total RSS in bytes for `root_pid` and all descendant processes."""
    if root_pid <= 0:
        return None

    if os.name == "nt":
        ps_cmd = (
            "Get-CimInstance Win32_Process | "
            "Select-Object ProcessId,ParentProcessId,WorkingSetSize | "
            "ConvertTo-Json -Compress"
        )
        try:
            rc, out, _, _ = run_capture(
                ["powershell", "-NoProfile", "-Command", ps_cmd], timeout=15
            )
            if rc != 0 or not out.strip():
                return None
            rows = json.loads(out.strip())
            if isinstance(rows, dict):
                rows = [rows]
            children: Dict[int, List[int]] = {}
            rss_map: Dict[int, int] = {}
            for row in rows:
                pid = int(row.get("ProcessId") or 0)
                ppid = int(row.get("ParentProcessId") or 0)
                ws = int(row.get("WorkingSetSize") or 0)
                rss_map[pid] = ws
                children.setdefault(ppid, []).append(pid)
            if root_pid not in rss_map:
                return None
            total = 0
            stack = [root_pid]
            seen = set()
            while stack:
                cur = stack.pop()
                if cur in seen:
                    continue
                seen.add(cur)
                total += rss_map.get(cur, 0)
                stack.extend(children.get(cur, []))
            return total
        except Exception:
            return None

    # POSIX: parse `ps -eo pid=,ppid=,rss=` (rss in KiB).
    try:
        rc, out, _, _ = run_capture(["ps", "-eo", "pid=,ppid=,rss="], timeout=10)
        if rc != 0:
            return None
        children = {}
        rss_map = {}
        for line in out.splitlines():
            parts = line.split()
            if len(parts) < 3:
                continue
            try:
                pid = int(parts[0])
                ppid = int(parts[1])
                rss_kb = int(parts[2])
            except ValueError:
                continue
            rss_map[pid] = rss_kb * 1024
            children.setdefault(ppid, []).append(pid)
        if root_pid not in rss_map:
            return None
        total = 0
        stack = [root_pid]
        seen = set()
        while stack:
            cur = stack.pop()
            if cur in seen:
                continue
            seen.add(cur)
            total += rss_map.get(cur, 0)
            stack.extend(children.get(cur, []))
        return total
    except Exception:
        return None


def shallow_clone_pinned(url: str, commit: str, dest: Path) -> None:
    if (dest / ".git").is_dir():
        rc, out, _, _ = run_capture(["git", "-C", str(dest), "rev-parse", "HEAD"])
        if rc == 0 and out.strip() == commit:
            return
        shutil.rmtree(dest, ignore_errors=True)

    dest.mkdir(parents=True, exist_ok=True)
    for cmd in (
        ["git", "init", "--quiet", str(dest)],
        ["git", "-C", str(dest), "remote", "add", "origin", url],
        ["git", "-C", str(dest), "fetch", "--depth", "1", "origin", commit],
        ["git", "-C", str(dest), "checkout", "--quiet", "FETCH_HEAD"],
    ):
        rc, _, err, _ = run_capture(cmd, timeout=300)
        if rc != 0:
            raise RuntimeError(f"git command failed ({' '.join(cmd)}): {err.strip()}")


def pick_existing_file(repo_dir: Path, candidates: Sequence[str]) -> Optional[Path]:
    for rel in candidates:
        p = repo_dir / rel
        if p.is_file():
            return p
    return None


def pick_impact_target(
    repo_dir: Path, candidates: Sequence[Tuple[str, str]]
) -> Optional[Tuple[Path, str]]:
    for rel, sym in candidates:
        p = repo_dir / rel
        if p.is_file():
            text = p.read_text(encoding="utf-8", errors="ignore")
            if re.search(rf"\b{re.escape(sym)}\b", text):
                return p, sym
    return None


def raw_grep_output(repo_dir: Path, symbol: str) -> str:
    """Computes raw grep output size across tracked files for `symbol`."""
    if shutil.which("git") and (repo_dir / ".git").exists():
        rc, out, _, _ = run_capture(
            ["git", "-C", str(repo_dir), "grep", "-n", "-w", symbol],
            timeout=60,
        )
        if rc in (0, 1):
            return out

    # Fallback pure-Python regex scan across source files.
    pattern = re.compile(rf"\b{re.escape(symbol)}\b")
    skip_dirs = {".git", "target", "node_modules", ".venv", "venv", "dist", "build"}
    lines: List[str] = []
    for root, dirs, files in os.walk(repo_dir):
        dirs[:] = [d for d in sorted(dirs) if d not in skip_dirs]
        for fname in sorted(files):
            fpath = Path(root) / fname
            try:
                content = fpath.read_text(encoding="utf-8", errors="ignore")
            except OSError:
                continue
            rel = fpath.relative_to(repo_dir).as_posix()
            for idx, line in enumerate(content.splitlines(), start=1):
                if pattern.search(line):
                    lines.append(f"{rel}:{idx}:{line}")
    return "\n".join(lines) + ("\n" if lines else "")


def daemon_stop(fastlsp_bin: Path) -> None:
    try:
        run_capture([str(fastlsp_bin), "daemon", "--stop"], timeout=15)
    except Exception:
        pass


def daemon_status(fastlsp_bin: Path) -> Optional[Dict[str, Any]]:
    try:
        rc, out, _, _ = run_capture(
            [str(fastlsp_bin), "daemon", "--status", "--json"], timeout=15
        )
        if rc != 0 or not out.strip():
            return None
        parsed = json.loads(out)
        if parsed.get("running") and isinstance(parsed.get("status"), dict):
            return parsed["status"]
    except Exception:
        pass
    return None


def wait_for_lsp_warmup(
    fastlsp_bin: Path,
    repo_dir: Path,
    check_file: Path,
    outline_file: Path,
    impact_file: Path,
    impact_symbol: str,
    timeout_secs: float,
) -> Dict[str, Any]:
    """Triggers daemon + LSP startup and waits until indexing produces real symbols & references."""
    t0 = time.perf_counter()
    # Prime daemon & workspace.
    run_capture([str(fastlsp_bin), "check", str(check_file)], cwd=repo_dir, timeout=60)

    ready_seen = False
    outline_ready = False
    impact_ready = False
    deadline = t0 + timeout_secs

    while time.perf_counter() < deadline:
        st = daemon_status(fastlsp_bin)
        if st:
            for ws in st.get("active_workspaces", []):
                if ws.get("readiness") == "ready":
                    ready_seen = True

        if not outline_ready:
            rc_o, out_o, _, _ = run_capture(
                [str(fastlsp_bin), "outline", str(outline_file)],
                cwd=repo_dir,
                timeout=30,
            )
            if rc_o == 0 and out_o.strip() and "(no symbols)" not in out_o:
                outline_ready = True

        rc, out, _, _ = run_capture(
            [str(fastlsp_bin), "impact", str(impact_file), impact_symbol],
            cwd=repo_dir,
            timeout=30,
        )
        if rc == 0 and out.strip() and not out.strip().startswith("No references found"):
            impact_ready = True

        if outline_ready and impact_ready:
            if ready_seen:
                break
            time.sleep(1.5)
            st2 = daemon_status(fastlsp_bin)
            if st2 and any(
                ws.get("readiness") == "ready"
                for ws in st2.get("active_workspaces", [])
            ):
                ready_seen = True
                break

        time.sleep(2.0)

    # Run one priming check, outline, and impact after indexing settles so timed runs are warm.
    run_capture([str(fastlsp_bin), "check", str(check_file)], cwd=repo_dir, timeout=60)
    run_capture([str(fastlsp_bin), "outline", str(outline_file)], cwd=repo_dir, timeout=60)
    run_capture(
        [str(fastlsp_bin), "impact", str(impact_file), impact_symbol],
        cwd=repo_dir,
        timeout=60,
    )

    return {
        "warmup_secs": round(time.perf_counter() - t0, 2),
        "lsp_ready": ready_seen,
        "outline_indexed": outline_ready,
        "impact_indexed": impact_ready,
    }


def benchmark_mcp_stdio(fastlsp_bin: Path, runs: int) -> Dict[str, Any]:
    """Measures MCP stdio `initialize` latency and `tools/list` schema footprint."""
    init_req = (
        json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2024-11-05"},
            },
            separators=(",", ":"),
        )
        + "\n"
    )
    list_req = (
        json.dumps(
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
            separators=(",", ":"),
        )
        + "\n"
    )

    init_samples_ms: List[float] = []
    tools_payload_json = ""
    tool_count = 0

    for idx in range(runs):
        t0 = time.perf_counter()
        proc = subprocess.Popen(
            [str(fastlsp_bin), "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        assert proc.stdin is not None and proc.stdout is not None
        try:
            proc.stdin.write(init_req)
            proc.stdin.flush()
            init_line = proc.stdout.readline()
            elapsed_ms = (time.perf_counter() - t0) * 1000.0
            if not init_line.strip():
                raise RuntimeError("fastlsp mcp closed stdout before initialize reply")
            init_resp = json.loads(init_line)
            if "result" not in init_resp:
                raise RuntimeError(f"unexpected initialize response: {init_resp}")
            init_samples_ms.append(elapsed_ms)

            if idx == 0:
                proc.stdin.write(list_req)
                proc.stdin.flush()
                list_line = proc.stdout.readline()
                list_resp = json.loads(list_line)
                result_obj = list_resp["result"]
                tools_payload_json = json.dumps(result_obj, separators=(",", ":"))
                tool_count = len(result_obj.get("tools", []))
        finally:
            try:
                proc.stdin.close()
            except Exception:
                pass
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)

    chars = len(tools_payload_json)
    return {
        "runs": runs,
        "initialize_median_ms": round(median(init_samples_ms), 2),
        "initialize_p95_ms": round(percentile(init_samples_ms, 95.0), 2),
        "initialize_samples_ms": [round(x, 2) for x in init_samples_ms],
        "tools_count": tool_count,
        "tools_list_bytes": len(tools_payload_json.encode("utf-8")),
        "tools_list_chars": chars,
        "tools_list_tokens_est": est_tokens(tools_payload_json),
    }


def benchmark_repo(
    spec: RepoSpec,
    fastlsp_bin: Path,
    self_root: Path,
    cache_dir: Path,
    runs: int,
    warmup_timeout: float,
) -> Dict[str, Any]:
    lsp = first_available_tool(spec.lsp_candidates)
    if not lsp:
        reason = f"language server not installed (checked: {', '.join(spec.lsp_candidates)})"
        print(f"[SKIP] {spec.name}: {reason}", flush=True)
        return {"repo": spec.name, "language": spec.language, "status": "skipped", "reason": reason}

    cli = first_available_cli(spec.cli_candidates)
    if not cli:
        tried = ", ".join(" ".join(c) for c in spec.cli_candidates)
        reason = f"baseline CLI not installed (checked: {tried})"
        print(f"[SKIP] {spec.name}: {reason}", flush=True)
        return {"repo": spec.name, "language": spec.language, "status": "skipped", "reason": reason}

    lsp_name, lsp_path = lsp
    cli_cmd, _cli_path = cli

    if spec.name == "self":
        repo_dir = self_root
        rc, head_out, _, _ = run_capture(["git", "-C", str(repo_dir), "rev-parse", "HEAD"])
        commit_sha = head_out.strip() if rc == 0 else "working-tree"
    else:
        assert spec.git_url is not None and spec.commit is not None
        commit_sha = spec.commit
        repo_dir = cache_dir / f"{spec.name}-{commit_sha[:12]}"
        print(f"[CLONE] {spec.name} @ {commit_sha[:12]} -> {repo_dir}", flush=True)
        shallow_clone_pinned(spec.git_url, commit_sha, repo_dir)

    check_file = pick_existing_file(repo_dir, spec.check_candidates)
    outline_file = pick_existing_file(repo_dir, spec.outline_candidates)
    impact_target = pick_impact_target(repo_dir, spec.impact_candidates)
    if not check_file or not outline_file or not impact_target:
        reason = "could not locate target benchmark source files/symbols in repository"
        print(f"[SKIP] {spec.name}: {reason}", flush=True)
        return {"repo": spec.name, "language": spec.language, "status": "skipped", "reason": reason}

    impact_file, impact_symbol = impact_target
    print(f"[BENCH] {spec.name} ({spec.language}, lsp={lsp_name}, cli={' '.join(cli_cmd)})", flush=True)

    # 1. Measure baseline CLI type-checking.
    cold_cli_ms: Optional[float] = None
    cli_samples_ms: List[float] = []

    if cli_cmd[0] == "cargo":
        # Measure one true cold `cargo check` using an isolated temp target directory.
        cold_target = Path(tempfile.mkdtemp(prefix=f"fastlsp-cold-{spec.name}-"))
        try:
            cold_cmd = list(cli_cmd) + ["--target-dir", str(cold_target)]
            rc, _, err, elapsed = run_capture(cold_cmd, cwd=repo_dir, timeout=600)
            if rc == 0:
                cold_cli_ms = elapsed
            else:
                print(
                    f"  [WARN] cold cargo check returned {rc}: {err.strip()[:160]}",
                    flush=True,
                )
        finally:
            shutil.rmtree(cold_target, ignore_errors=True)

        # Prime default target dir (if needed) and time N incremental CLI runs.
        if spec.name != "self":
            run_capture(cli_cmd, cwd=repo_dir, timeout=600)
        for _ in range(runs):
            rc, _, _, elapsed = run_capture(cli_cmd, cwd=repo_dir, timeout=600)
            if rc == 0:
                cli_samples_ms.append(elapsed)
    else:
        for idx in range(runs):
            rc, _, _, elapsed = run_capture(cli_cmd, cwd=repo_dir, timeout=600)
            if idx == 0:
                cold_cli_ms = elapsed
            cli_samples_ms.append(elapsed)

    # 2. Warm up persistent daemon & LSP indexing cleanly for this repository.
    daemon_stop(fastlsp_bin)
    warmup_info = wait_for_lsp_warmup(
        fastlsp_bin=fastlsp_bin,
        repo_dir=repo_dir,
        check_file=check_file,
        outline_file=outline_file,
        impact_file=impact_file,
        impact_symbol=impact_symbol,
        timeout_secs=warmup_timeout,
    )

    # 3. Time N warm `fastlsp check` invocations.
    check_samples_ms: List[float] = []
    for _ in range(runs):
        rc, _, err, elapsed = run_capture(
            [str(fastlsp_bin), "check", str(check_file)], cwd=repo_dir, timeout=60
        )
        if rc != 0:
            raise RuntimeError(f"fastlsp check failed on {spec.name}: {err.strip()}")
        check_samples_ms.append(elapsed)

    # 4. Time N warm `fastlsp outline` invocations + compare against raw full-file read.
    outline_samples_ms: List[float] = []
    outline_out = ""
    for _ in range(runs):
        rc, out, err, elapsed = run_capture(
            [str(fastlsp_bin), "outline", str(outline_file)], cwd=repo_dir, timeout=60
        )
        if rc != 0:
            raise RuntimeError(f"fastlsp outline failed on {spec.name}: {err.strip()}")
        outline_samples_ms.append(elapsed)
        outline_out = out

    raw_file_text = outline_file.read_text(encoding="utf-8", errors="replace")
    raw_file_bytes = len(raw_file_text.encode("utf-8"))
    raw_file_tokens = est_tokens(raw_file_text)
    outline_bytes = len(outline_out.encode("utf-8"))
    outline_tokens = est_tokens(outline_out)
    outline_reduction_pct = (
        round((1.0 - (outline_tokens / raw_file_tokens)) * 100.0, 1)
        if raw_file_tokens > 0
        else 0.0
    )

    # 5. Time N warm `fastlsp impact` invocations + compare against raw repository grep.
    impact_samples_ms: List[float] = []
    impact_out = ""
    for _ in range(runs):
        rc, out, err, elapsed = run_capture(
            [str(fastlsp_bin), "impact", str(impact_file), impact_symbol],
            cwd=repo_dir,
            timeout=60,
        )
        if rc != 0:
            raise RuntimeError(f"fastlsp impact failed on {spec.name}: {err.strip()}")
        impact_samples_ms.append(elapsed)
        impact_out = out

    grep_text = raw_grep_output(repo_dir, impact_symbol)
    grep_bytes = len(grep_text.encode("utf-8"))
    grep_tokens = est_tokens(grep_text)
    impact_bytes = len(impact_out.encode("utf-8"))
    impact_tokens = est_tokens(impact_out)
    impact_reduction_pct = (
        round((1.0 - (impact_tokens / grep_tokens)) * 100.0, 1)
        if grep_tokens > 0
        else 0.0
    )

    # 6. Capture Daemon RSS and LSP process-tree RSS while warm.
    st = daemon_status(fastlsp_bin)
    daemon_rss_mb: Optional[float] = None
    lsp_direct_rss_mb: Optional[float] = None
    lsp_tree_rss_mb: Optional[float] = None
    if st:
        d_pid = st.get("pid")
        d_rss = st.get("rss_bytes")
        if d_rss is None and isinstance(d_pid, int):
            d_rss = get_process_tree_rss_bytes(d_pid)
        if isinstance(d_rss, int) and d_rss > 0:
            daemon_rss_mb = round(d_rss / (1024 * 1024), 2)

        direct_sum = 0
        tree_sum = 0
        for ws in st.get("active_workspaces", []):
            ws_rss = ws.get("rss_bytes")
            ws_pid = ws.get("pid")
            if isinstance(ws_rss, int):
                direct_sum += ws_rss
            if isinstance(ws_pid, int):
                t_rss = get_process_tree_rss_bytes(ws_pid)
                if isinstance(t_rss, int) and t_rss > 0:
                    tree_sum += t_rss
                elif isinstance(ws_rss, int):
                    tree_sum += ws_rss
        if direct_sum > 0:
            lsp_direct_rss_mb = round(direct_sum / (1024 * 1024), 2)
        if tree_sum > 0:
            lsp_tree_rss_mb = round(tree_sum / (1024 * 1024), 2)

    daemon_stop(fastlsp_bin)

    warm_check_med = median(check_samples_ms)
    cli_med = median(cli_samples_ms) if cli_samples_ms else None
    cli_p95 = percentile(cli_samples_ms, 95.0) if cli_samples_ms else None

    speedup_vs_cold = (
        round(cold_cli_ms / warm_check_med, 1)
        if cold_cli_ms is not None and warm_check_med > 0
        else None
    )
    speedup_vs_cli_med = (
        round(cli_med / warm_check_med, 1)
        if cli_med is not None and warm_check_med > 0
        else None
    )

    return {
        "repo": spec.name,
        "language": spec.language,
        "git_url": spec.git_url or "local",
        "commit": commit_sha,
        "status": "ok",
        "lsp_server": lsp_name,
        "lsp_path": lsp_path,
        "cli_command": " ".join(cli_cmd),
        "runs": runs,
        "warmup": warmup_info,
        "targets": {
            "check_file": check_file.relative_to(repo_dir).as_posix(),
            "outline_file": outline_file.relative_to(repo_dir).as_posix(),
            "impact_file": impact_file.relative_to(repo_dir).as_posix(),
            "impact_symbol": impact_symbol,
        },
        "check": {
            "cold_cli_ms": round(cold_cli_ms, 2) if cold_cli_ms is not None else None,
            "cli_median_ms": round(cli_med, 2) if cli_med is not None else None,
            "cli_p95_ms": round(cli_p95, 2) if cli_p95 is not None else None,
            "warm_fastlsp_median_ms": round(warm_check_med, 2),
            "warm_fastlsp_p95_ms": round(percentile(check_samples_ms, 95.0), 2),
            "speedup_vs_cold_cli": speedup_vs_cold,
            "speedup_vs_cli_median": speedup_vs_cli_med,
        },
        "outline": {
            "median_ms": round(median(outline_samples_ms), 2),
            "p95_ms": round(percentile(outline_samples_ms, 95.0), 2),
            "output_bytes": outline_bytes,
            "output_tokens_est": outline_tokens,
            "symbol_lines": max(0, len(outline_out.splitlines()) - 1),
            "raw_file_bytes": raw_file_bytes,
            "raw_file_tokens_est": raw_file_tokens,
            "token_reduction_pct": outline_reduction_pct,
        },
        "impact": {
            "median_ms": round(median(impact_samples_ms), 2),
            "p95_ms": round(percentile(impact_samples_ms, 95.0), 2),
            "output_bytes": impact_bytes,
            "output_tokens_est": impact_tokens,
            "reference_lines": max(0, len(impact_out.splitlines()) - 1),
            "raw_grep_bytes": grep_bytes,
            "raw_grep_tokens_est": grep_tokens,
            "token_reduction_pct": impact_reduction_pct,
        },
        "memory": {
            "daemon_rss_mb": daemon_rss_mb,
            "lsp_direct_rss_mb": lsp_direct_rss_mb,
            "lsp_tree_rss_mb": lsp_tree_rss_mb,
        },
    }


def print_summary(report: Dict[str, Any]) -> None:
    print("\n=== fastlsp Public Benchmark Summary ===")
    env = report["environment"]
    print(f"OS:       {env['os']} ({env['machine']})")
    print(f"CPU:      {env['cpu_model']} ({env.get('logical_cpus')} logical CPUs)")
    print(f"RAM:      {env.get('ram_gb')} GB")
    print(
        f"Binary:   {report['binary']['path']} "
        f"({report['binary']['size_bytes']:,} bytes / {report['binary']['size_mib']:.2f} MiB)"
    )

    mcp = report["mcp"]
    print(
        f"MCP:      initialize median={mcp['initialize_median_ms']} ms "
        f"(p95={mcp['initialize_p95_ms']} ms), "
        f"tools/list={mcp['tools_count']} tools / "
        f"{mcp['tools_list_chars']} chars (~{mcp['tools_list_tokens_est']} tokens)"
    )

    for entry in report["repos"]:
        if entry["status"] != "ok":
            print(f"\n[{entry['repo']}] SKIPPED: {entry['reason']}")
            continue

        chk = entry["check"]
        out = entry["outline"]
        imp = entry["impact"]
        mem = entry["memory"]
        print(f"\n[{entry['repo']}] ({entry['language']}, commit {entry['commit'][:12]})")
        print(
            f"  check   : cold CLI={chk['cold_cli_ms']} ms | "
            f"CLI median={chk['cli_median_ms']} ms (p95={chk['cli_p95_ms']} ms) | "
            f"warm fastlsp={chk['warm_fastlsp_median_ms']} ms (p95={chk['warm_fastlsp_p95_ms']} ms) | "
            f"speedup={chk['speedup_vs_cold_cli']}x cold / {chk['speedup_vs_cli_median']}x CLI med"
        )
        print(
            f"  outline : median={out['median_ms']} ms (p95={out['p95_ms']} ms) | "
            f"{out['output_bytes']} B (~{out['output_tokens_est']} tok) vs raw file "
            f"{out['raw_file_bytes']} B (~{out['raw_file_tokens_est']} tok) "
            f"[{out['token_reduction_pct']}% reduction]"
        )
        print(
            f"  impact  : median={imp['median_ms']} ms (p95={imp['p95_ms']} ms) | "
            f"{imp['output_bytes']} B (~{imp['output_tokens_est']} tok) vs raw grep "
            f"{imp['raw_grep_bytes']} B (~{imp['raw_grep_tokens_est']} tok) "
            f"[{imp['token_reduction_pct']}% reduction]"
        )
        print(
            f"  memory  : daemon={mem['daemon_rss_mb']} MB | "
            f"LSP tree={mem['lsp_tree_rss_mb']} MB (direct={mem['lsp_direct_rss_mb']} MB)"
        )


def parse_args(argv: Optional[Sequence[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Reproducible public benchmark suite for fastlsp."
    )
    parser.add_argument(
        "--repo",
        choices=("ripgrep", "fastapi", "zod", "self", "all"),
        default="all",
        help="Repository target to benchmark (default: all).",
    )
    parser.add_argument(
        "--fastlsp",
        default=None,
        help="Path to fastlsp binary (auto-detects target/release/fastlsp[.exe] or PATH).",
    )
    parser.add_argument(
        "--runs",
        type=int,
        default=5,
        help="Number of timed iterations per measurement (default: 5).",
    )
    parser.add_argument(
        "--json",
        dest="json_out",
        default=None,
        help="Optional path to write full JSON benchmark report.",
    )
    parser.add_argument(
        "--cache-dir",
        default=None,
        help="Optional directory for shallow-cloned public repos (defaults to OS temp dir).",
    )
    parser.add_argument(
        "--keep-cache",
        action="store_true",
        help="Keep temporary cloned repositories when using the default OS temp dir.",
    )
    parser.add_argument(
        "--warmup-timeout",
        type=float,
        default=120.0,
        help="Max seconds to wait for LSP workspace indexing during warmup (default: 120).",
    )
    return parser.parse_args(argv)


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = parse_args(argv)
    if args.runs < 1:
        print("error: --runs must be >= 1", file=sys.stderr)
        return 2

    self_root = Path(__file__).resolve().parent.parent
    fastlsp_bin = find_fastlsp_binary(args.fastlsp, self_root)
    bin_size = fastlsp_bin.stat().st_size

    selected = (
        ["self", "ripgrep", "fastapi", "zod"] if args.repo == "all" else [args.repo]
    )

    owns_temp = args.cache_dir is None
    cache_dir = (
        Path(tempfile.mkdtemp(prefix="fastlsp-bench-"))
        if owns_temp
        else Path(args.cache_dir).expanduser().resolve()
    )
    cache_dir.mkdir(parents=True, exist_ok=True)

    try:
        tool_versions = {
            "fastlsp": get_tool_version([str(fastlsp_bin), "--version"]),
            "rustc": get_tool_version(["rustc", "--version"]),
            "cargo": get_tool_version(["cargo", "--version"]),
            "rust-analyzer": get_tool_version(["rust-analyzer", "--version"]),
            "pyright": get_tool_version(["pyright", "--version"]),
            "basedpyright": get_tool_version(["basedpyright", "--version"]),
            "tsc": get_tool_version(["tsc", "--version"]),
            "gopls": get_tool_version(["gopls", "version"]),
            "git": get_tool_version(["git", "--version"]),
        }

        mcp_stats = benchmark_mcp_stdio(fastlsp_bin, args.runs)
        repo_results: List[Dict[str, Any]] = []
        for repo_name in selected:
            spec = REPO_SPECS[repo_name]
            repo_results.append(
                benchmark_repo(
                    spec=spec,
                    fastlsp_bin=fastlsp_bin,
                    self_root=self_root,
                    cache_dir=cache_dir,
                    runs=args.runs,
                    warmup_timeout=args.warmup_timeout,
                )
            )

        report: Dict[str, Any] = {
            "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "environment": detect_hardware_info(),
            "tool_versions": {k: v for k, v in tool_versions.items() if v is not None},
            "binary": {
                "path": str(fastlsp_bin),
                "size_bytes": bin_size,
                "size_mib": round(bin_size / (1024 * 1024), 2),
                "size_mb": round(bin_size / 1_000_000, 2),
            },
            "mcp": mcp_stats,
            "repos": repo_results,
        }

        print_summary(report)

        if args.json_out:
            out_path = Path(args.json_out).expanduser().resolve()
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_text(
                json.dumps(report, indent=2) + "\n", encoding="utf-8"
            )
            print(f"\nWrote JSON report to: {out_path}")

        return 0
    finally:
        daemon_stop(fastlsp_bin)
        if owns_temp and not args.keep_cache:
            shutil.rmtree(cache_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
