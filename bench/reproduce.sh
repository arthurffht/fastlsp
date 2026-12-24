#!/usr/bin/env sh
# Reproducible local and standard-corpus benchmark runner for fastlsp.
# Usage:
#   ./bench/reproduce.sh            # Run fastlsp bench on the current workspace
#   ./bench/reproduce.sh --standard # Clone pinned repos (fastapi, zod, ripgrep) and compare
set -eu

MODE="local"
for arg in "$@"; do
  case "$arg" in
    --standard)
      MODE="standard"
      ;;
    -h|--help)
      cat <<'EOF'
Usage: bench/reproduce.sh [--standard]

Modes:
  (default)   Verify fastlsp is installed and run `fastlsp bench` on the current workspace.
  --standard  Clone fastapi, zod, and ripgrep at their exact pinned commits from
              bench/RESULTS.md into a temporary directory, run `fastlsp bench` on each
              available toolchain, and print a comparison table.
EOF
      exit 0
      ;;
    *)
      printf 'error: unknown option: %s\n' "$arg" >&2
      exit 1
      ;;
  esac
done

resolve_fastlsp() {
  if [ -n "${FASTLSP_BIN:-}" ] && [ -x "$FASTLSP_BIN" ]; then
    printf '%s' "$FASTLSP_BIN"
  elif command -v fastlsp >/dev/null 2>&1; then
    command -v fastlsp
  elif [ -x "./target/release/fastlsp" ]; then
    printf '%s' "$(pwd)/target/release/fastlsp"
  else
    printf 'error: fastlsp binary not found in PATH (install fastlsp or set FASTLSP_BIN)\n' >&2
    exit 1
  fi
}

FASTLSP="$(resolve_fastlsp)"
printf 'Using %s (%s)\n' "$FASTLSP" "$("$FASTLSP" --version)"

if [ "$MODE" = "local" ]; then
  exec "$FASTLSP" bench
fi

command -v git >/dev/null 2>&1 || {
  printf 'error: git is required for --standard mode\n' >&2
  exit 1
}

has_toolchain() {
  case "$1" in
    python)
      command -v basedpyright-langserver >/dev/null 2>&1 || command -v pyright-langserver >/dev/null 2>&1
      ;;
    typescript)
      command -v vtsls >/dev/null 2>&1 || command -v typescript-language-server >/dev/null 2>&1
      ;;
    rust)
      command -v rust-analyzer >/dev/null 2>&1 && rust-analyzer --version >/dev/null 2>&1
      ;;
    *)
      return 1
      ;;
  esac
}

clone_pinned() {
  repo_url="$1"
  commit_sha="$2"
  dest="$3"

  mkdir -p "$dest"
  git -C "$dest" init -q
  git -C "$dest" remote add origin "$repo_url"
  if git -C "$dest" fetch -q --depth 1 origin "$commit_sha" 2>/dev/null; then
    git -C "$dest" checkout -q --detach FETCH_HEAD
  else
    rm -rf "$dest"
    git clone -q "$repo_url" "$dest"
    git -C "$dest" checkout -q --detach "$commit_sha"
  fi
}

json_num() {
  json_file="$1"
  key="$2"
  val="$(sed -n "s/.*\"${key}\"[[:space:]]*:[[:space:]]*\([0-9][0-9.]*\).*/\1/p" "$json_file" | head -n 1)"
  if [ -n "$val" ]; then
    awk -v n="$val" 'BEGIN { printf "%.1f", n }'
  else
    printf 'N/A'
  fi
}

json_str() {
  json_file="$1"
  key="$2"
  val="$(sed -n "s/.*\"${key}\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p" "$json_file" | head -n 1)"
  if [ -n "$val" ]; then
    printf '%s' "$val"
  else
    printf 'N/A'
  fi
}

TMPDIR_ROOT="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_ROOT"' EXIT INT TERM
RESULTS_FILE="${TMPDIR_ROOT}/rows.tsv"
: > "$RESULTS_FILE"

run_target() {
  name="$1"
  lang="$2"
  url="$3"
  sha="$4"
  short_sha="$(printf '%s' "$sha" | cut -c1-10)"

  if ! has_toolchain "$lang"; then
    printf '==> [SKIP] %s (%s): language server not installed\n' "$name" "$lang"
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$name" "$lang" "$short_sha" "-" "SKIPPED" "SKIPPED" "SKIPPED" >> "$RESULTS_FILE"
    return
  fi

  printf '==> Cloning %s @ %s...\n' "$name" "$short_sha"
  repo_dir="${TMPDIR_ROOT}/${name}"
  clone_pinned "$url" "$sha" "$repo_dir"

  out_json="${TMPDIR_ROOT}/${name}.json"
  printf '==> Running fastlsp bench on %s...\n' "$name"
  if (cd "$repo_dir" && "$FASTLSP" bench --json > "$out_json"); then
    preset="$(json_str "$out_json" "lsp_preset")"
    cli_ms="$(json_num "$out_json" "cold_cli_ms")"
    warm_ms="$(json_num "$out_json" "warm_fastlsp_ms")"
    speedup="$(json_num "$out_json" "speedup")"
    [ "$cli_ms" != "N/A" ] && cli_ms="${cli_ms} ms"
    [ "$warm_ms" != "N/A" ] && warm_ms="${warm_ms} ms"
    [ "$speedup" != "N/A" ] && speedup="${speedup}x"
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$name" "$lang" "$short_sha" "$preset" "$cli_ms" "$warm_ms" "$speedup" >> "$RESULTS_FILE"
  else
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$name" "$lang" "$short_sha" "-" "FAILED" "FAILED" "FAILED" >> "$RESULTS_FILE"
  fi
}

# Pinned commits matching bench/RESULTS.md
run_target "fastapi" "python"     "https://github.com/fastapi/fastapi.git"    "7cc661ea2f63568045e62e654fb1f5dc7beabc71"
run_target "zod"     "typescript" "https://github.com/colinhacks/zod.git"     "43ef1883df72bf73116cd49c5f9e5be057a6ced1"
run_target "ripgrep" "rust"       "https://github.com/BurntSushi/ripgrep.git" "496a9db8afade4e21334133af92fabff15f7cf4e"

printf '\nStandard Benchmark Comparison\n'
printf '%-10s %-11s %-11s %-26s %12s %14s %10s\n' "Target" "Language" "Commit" "LSP" "CLI Check" "Warm fastlsp" "Speedup"
printf '%-10s %-11s %-11s %-26s %12s %14s %10s\n' "----------" "-----------" "-----------" "--------------------------" "------------" "--------------" "----------"
while IFS="$(printf '\t')" read -r name lang sha preset cli_ms warm_ms speedup; do
  printf '%-10s %-11s %-11s %-26s %12s %14s %10s\n' "$name" "$lang" "$sha" "$preset" "$cli_ms" "$warm_ms" "$speedup"
done < "$RESULTS_FILE"
