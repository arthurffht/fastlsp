#!/usr/bin/env bash
# Reproducible Whole-Task Agent Loop Benchmark (10 cycles)
# Measures real wall-clock time and context tokens across 10 realistic agent
# edit/inspect cycles: (1) diagnostics check, (2) file structure outline vs
# full file read, and (3) symbol reference lookup vs git grep.
#
# Usage:
#   ./bench/whole_task.sh --repo /path/to/repo --lang python \
#       --file fastapi/applications.py --impact-file fastapi/routing.py \
#       --symbol APIRouter --cycles 10 [--json out.json]
set -euo pipefail

REPO=""
LANG_MODE=""
TARGET_FILE=""
IMPACT_FILE=""
SYMBOL=""
CYCLES=10
JSON_OUT=""
FASTLSP_BIN="${FASTLSP_BIN:-fastlsp}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --repo) REPO="$2"; shift 2 ;;
    --lang) LANG_MODE="$2"; shift 2 ;;
    --file) TARGET_FILE="$2"; shift 2 ;;
    --impact-file) IMPACT_FILE="$2"; shift 2 ;;
    --symbol) SYMBOL="$2"; shift 2 ;;
    --cycles) CYCLES="$2"; shift 2 ;;
    --json) JSON_OUT="$2"; shift 2 ;;
    --fastlsp) FASTLSP_BIN="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,11p' "$0"
      exit 0
      ;;
    *) echo "Unknown arg: $1" >&2; exit 2 ;;
  esac
done

if [[ -z "$REPO" || -z "$LANG_MODE" || -z "$TARGET_FILE" || -z "$SYMBOL" ]]; then
  echo "Required: --repo, --lang (python|typescript|rust|go), --file, --symbol" >&2
  exit 2
fi
IMPACT_FILE="${IMPACT_FILE:-$TARGET_FILE}"

case "$LANG_MODE" in
  python)     BASELINE_CMD=(pyright) ;;
  typescript) BASELINE_CMD=(tsc --noEmit) ;;
  rust)       BASELINE_CMD=(cargo check --quiet) ;;
  go)         BASELINE_CMD=(go vet ./...) ;;
  *) echo "Unsupported --lang: $LANG_MODE" >&2; exit 2 ;;
esac

now_ms() {
  python3 -c 'import time; print(int(time.perf_counter() * 1000))'
}

cd "$REPO"
COMMIT_SHA="$(git rev-parse --short HEAD 2>/dev/null || echo 'unknown')"
FASTLSP_VER="$("$FASTLSP_BIN" --version 2>/dev/null || echo 'unknown')"

echo "================================================================"
echo "fastlsp Whole-Task Benchmark ($CYCLES-Cycle Agent Coding Loop)"
echo "================================================================"
echo "Repo:        $REPO ($COMMIT_SHA)"
echo "Language:    $LANG_MODE (baseline: ${BASELINE_CMD[*]})"
echo "Target file: $TARGET_FILE"
echo "Impact sym:  $SYMBOL ($IMPACT_FILE)"
echo "Binary:      $FASTLSP_VER"
echo "----------------------------------------------------------------"

# 1. Baseline 10-cycle loop (CLI checker + full file read + git grep)
BASE_CHECK_MS=0
BASE_READ_MS=0
BASE_GREP_MS=0
BASE_CHECK_BYTES=0
BASE_READ_BYTES=0
BASE_GREP_BYTES=0

echo "[1/3] Running $CYCLES baseline cycles (${BASELINE_CMD[*]} + cat + git grep)..."
BASE_START=$(now_ms)
for i in $(seq 1 "$CYCLES"); do
  t0=$(now_ms)
  out_c="$("${BASELINE_CMD[@]}" 2>&1 || true)"
  t1=$(now_ms)
  BASE_CHECK_MS=$((BASE_CHECK_MS + t1 - t0))
  BASE_CHECK_BYTES=$((BASE_CHECK_BYTES + ${#out_c}))

  t0=$(now_ms)
  bytes_r=$(wc -c < "$TARGET_FILE")
  t1=$(now_ms)
  BASE_READ_MS=$((BASE_READ_MS + t1 - t0))
  BASE_READ_BYTES=$((BASE_READ_BYTES + bytes_r))

  t0=$(now_ms)
  bytes_g=$(git grep -n -w "$SYMBOL" 2>/dev/null | wc -c || true)
  t1=$(now_ms)
  BASE_GREP_MS=$((BASE_GREP_MS + t1 - t0))
  BASE_GREP_BYTES=$((BASE_GREP_BYTES + bytes_g))

  printf "  baseline cycle %2d/%d complete\n" "$i" "$CYCLES"
done
BASE_END=$(now_ms)
BASE_TOTAL_MS=$((BASE_END - BASE_START))
BASE_TOTAL_BYTES=$((BASE_CHECK_BYTES + BASE_READ_BYTES + BASE_GREP_BYTES))

# 2. One-time fastlsp daemon warmup (cold start paid once per workspace)
echo "[2/3] Warming up fastlsp daemon (one-time LSP cold start)..."
"$FASTLSP_BIN" daemon --stop >/dev/null 2>&1 || true
WARMUP_START=$(now_ms)
"$FASTLSP_BIN" check "$TARGET_FILE" >/dev/null 2>&1 || true
"$FASTLSP_BIN" outline "$TARGET_FILE" >/dev/null 2>&1 || true
"$FASTLSP_BIN" impact "$IMPACT_FILE" "$SYMBOL" >/dev/null 2>&1 || true
WARMUP_END=$(now_ms)
WARMUP_MS=$((WARMUP_END - WARMUP_START))
echo "  one-time cold warmup: ${WARMUP_MS} ms"

# 3. Warm fastlsp 10-cycle loop (check + outline + impact)
FAST_CHECK_MS=0
FAST_OUTLINE_MS=0
FAST_IMPACT_MS=0
FAST_CHECK_BYTES=0
FAST_OUTLINE_BYTES=0
FAST_IMPACT_BYTES=0

echo "[3/3] Running $CYCLES warm fastlsp cycles (check + outline + impact)..."
FAST_START=$(now_ms)
for i in $(seq 1 "$CYCLES"); do
  t0=$(now_ms)
  bytes_fc=$("$FASTLSP_BIN" check "$TARGET_FILE" 2>&1 | wc -c)
  t1=$(now_ms)
  FAST_CHECK_MS=$((FAST_CHECK_MS + t1 - t0))
  FAST_CHECK_BYTES=$((FAST_CHECK_BYTES + bytes_fc))

  t0=$(now_ms)
  bytes_fo=$("$FASTLSP_BIN" outline "$TARGET_FILE" 2>&1 | wc -c)
  t1=$(now_ms)
  FAST_OUTLINE_MS=$((FAST_OUTLINE_MS + t1 - t0))
  FAST_OUTLINE_BYTES=$((FAST_OUTLINE_BYTES + bytes_fo))

  t0=$(now_ms)
  bytes_fi=$("$FASTLSP_BIN" impact "$IMPACT_FILE" "$SYMBOL" 2>&1 | wc -c)
  t1=$(now_ms)
  FAST_IMPACT_MS=$((FAST_IMPACT_MS + t1 - t0))
  FAST_IMPACT_BYTES=$((FAST_IMPACT_BYTES + bytes_fi))
done
FAST_END=$(now_ms)
FAST_TOTAL_MS=$((FAST_END - FAST_START))
FAST_TOTAL_BYTES=$((FAST_CHECK_BYTES + FAST_OUTLINE_BYTES + FAST_IMPACT_BYTES))
FAST_WITH_WARMUP_MS=$((FAST_TOTAL_MS + WARMUP_MS))

python3 - "$REPO" "$COMMIT_SHA" "$LANG_MODE" "$TARGET_FILE" "$IMPACT_FILE" "$SYMBOL" "$CYCLES" \
  "$BASE_TOTAL_MS" "$BASE_CHECK_MS" "$BASE_READ_MS" "$BASE_GREP_MS" \
  "$BASE_TOTAL_BYTES" "$BASE_CHECK_BYTES" "$BASE_READ_BYTES" "$BASE_GREP_BYTES" \
  "$WARMUP_MS" "$FAST_TOTAL_MS" "$FAST_CHECK_MS" "$FAST_OUTLINE_MS" "$FAST_IMPACT_MS" \
  "$FAST_TOTAL_BYTES" "$FAST_CHECK_BYTES" "$FAST_OUTLINE_BYTES" "$FAST_IMPACT_BYTES" \
  "$JSON_OUT" <<'PY'
import json, math, sys

(
  repo, commit, lang, target, impact_file, symbol, cycles,
  base_ms, base_check_ms, base_read_ms, base_grep_ms,
  base_bytes, base_check_b, base_read_b, base_grep_b,
  warmup_ms, fast_ms, fast_check_ms, fast_outline_ms, fast_impact_ms,
  fast_bytes, fast_check_b, fast_outline_b, fast_impact_b,
  json_out
) = sys.argv[1:]

cycles = int(cycles)
base_ms = int(base_ms); base_bytes = int(base_bytes)
warmup_ms = int(warmup_ms); fast_ms = int(fast_ms); fast_bytes = int(fast_bytes)
fast_with_warmup_ms = fast_ms + warmup_ms

base_tok = math.ceil(base_bytes / 4)
fast_tok = math.ceil(fast_bytes / 4)
speedup_warm = base_ms / max(fast_ms, 1)
speedup_incl = base_ms / max(fast_with_warmup_ms, 1)
tok_reduction = (1.0 - (fast_tok / max(base_tok, 1))) * 100.0
time_saved_s = (base_ms - fast_ms) / 1000.0

print("================================================================")
print(f"RESULTS ({cycles} cycles on {repo} @ {commit})")
print("----------------------------------------------------------------")
print(f"Baseline total time:             {base_ms/1000:7.2f} s  ({base_ms} ms)")
print(f"Warm fastlsp total time:         {fast_ms/1000:7.2f} s  ({fast_ms} ms)")
print(f"One-time cold warmup:            {warmup_ms/1000:7.2f} s  ({warmup_ms} ms)")
print(f"fastlsp incl. cold warmup:       {fast_with_warmup_ms/1000:7.2f} s  ({fast_with_warmup_ms} ms)")
print(f"Whole-task speedup (warm):       {speedup_warm:7.1f}x  (saved {time_saved_s:.2f} s)")
print(f"Whole-task speedup (incl. cold): {speedup_incl:7.1f}x")
print("----------------------------------------------------------------")
print(f"Baseline context output:         {base_bytes:>10,d} B  (~{base_tok:>9,d} tokens)")
print(f"fastlsp context output:          {fast_bytes:>10,d} B  (~{fast_tok:>9,d} tokens)")
print(f"Whole-task token reduction:      {tok_reduction:6.1f}%")
print("================================================================")

if json_out:
  data = {
    "repo": repo, "commit": commit, "lang": lang,
    "target_file": target, "impact_file": impact_file, "symbol": symbol,
    "cycles": cycles,
    "baseline": {
      "total_ms": base_ms, "check_ms": int(base_check_ms),
      "read_ms": int(base_read_ms), "grep_ms": int(base_grep_ms),
      "total_bytes": base_bytes, "check_bytes": int(base_check_b),
      "read_bytes": int(base_read_b), "grep_bytes": int(base_grep_b),
      "est_tokens": base_tok,
    },
    "fastlsp": {
      "warmup_ms": warmup_ms, "warm_total_ms": fast_ms,
      "total_incl_warmup_ms": fast_with_warmup_ms,
      "check_ms": int(fast_check_ms), "outline_ms": int(fast_outline_ms),
      "impact_ms": int(fast_impact_ms),
      "total_bytes": fast_bytes, "check_bytes": int(fast_check_b),
      "outline_bytes": int(fast_outline_b), "impact_bytes": int(fast_impact_b),
      "est_tokens": fast_tok,
    },
    "summary": {
      "speedup_warm": round(speedup_warm, 2),
      "speedup_incl_warmup": round(speedup_incl, 2),
      "time_saved_warm_s": round(time_saved_s, 2),
      "token_reduction_pct": round(tok_reduction, 2),
    }
  }
  with open(json_out, "w", encoding="utf-8") as f:
    json.dump(data, f, indent=2)
PY
