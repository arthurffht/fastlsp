#!/usr/bin/env sh
# fastlsp installer for macOS and Linux (x86_64 & arm64)
# Usage: curl -fsSL https://raw.githubusercontent.com/arthurffht/fastlsp/main/install.sh | sh
set -eu

REPO="arthurffht/fastlsp"
INSTALL_DIR="${FASTLSP_INSTALL_DIR:-$HOME/.local/bin}"

say() {
  printf '%s\n' "$*"
}

err() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || err "required command '$1' not found"
}

download() {
  url="$1"
  dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL -H "User-Agent: fastlsp-installer" "$url" -o "$dest"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -U "fastlsp-installer" -O "$dest" "$url"
  else
    err "either 'curl' or 'wget' is required to download fastlsp"
  fi
}

fetch_text() {
  url="$1"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL -H "User-Agent: fastlsp-installer" "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -U "fastlsp-installer" -O - "$url"
  else
    err "either 'curl' or 'wget' is required to query GitHub Releases"
  fi
}

detect_target() {
  os="$(uname -s)"
  arch="$(uname -m)"

  case "$os" in
    Linux)
      case "$arch" in
        x86_64|amd64) printf '%s' "x86_64-unknown-linux-musl" ;;
        aarch64|arm64) printf '%s' "aarch64-unknown-linux-musl" ;;
        *) err "unsupported Linux architecture: $arch" ;;
      esac
      ;;
    Darwin)
      case "$arch" in
        x86_64|amd64) printf '%s' "x86_64-apple-darwin" ;;
        aarch64|arm64) printf '%s' "aarch64-apple-darwin" ;;
        *) err "unsupported macOS architecture: $arch" ;;
      esac
      ;;
    *)
      err "unsupported operating system: $os (for Windows, use install.ps1)"
      ;;
  esac
}

resolve_version() {
  if [ -n "${FASTLSP_VERSION:-}" ]; then
    ver="$FASTLSP_VERSION"
    case "$ver" in
      v*) printf '%s' "$ver" ;;
      *) printf 'v%s' "$ver" ;;
    esac
    return
  fi

  api_url="https://api.github.com/repos/${REPO}/releases/latest"
  tag="$(fetch_text "$api_url" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  [ -n "$tag" ] || err "failed to determine latest fastlsp release tag from $api_url"
  printf '%s' "$tag"
}

compute_sha256() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  else
    err "either 'sha256sum' or 'shasum' is required to verify release checksums"
  fi
}

main() {
  need_cmd tar
  need_cmd mktemp

  target="$(detect_target)"
  version="$(resolve_version)"
  stage="fastlsp-${version}-${target}"
  archive="${stage}.tar.gz"
  base_url="https://github.com/${REPO}/releases/download/${version}"

  tmpdir="$(mktemp -d)"
  trap 'rm -rf "$tmpdir"' EXIT INT TERM

  say "Downloading fastlsp ${version} (${target})..."
  download "${base_url}/${archive}" "${tmpdir}/${archive}"
  download "${base_url}/SHA256SUMS.txt" "${tmpdir}/SHA256SUMS.txt"

  expected_hash="$(awk -v name="$archive" '$2 == name || $2 == "*" name { print $1; exit }' "${tmpdir}/SHA256SUMS.txt")"
  [ -n "$expected_hash" ] || err "checksum entry for ${archive} not found in SHA256SUMS.txt"

  actual_hash="$(compute_sha256 "${tmpdir}/${archive}")"
  if [ "$actual_hash" != "$expected_hash" ]; then
    err "SHA256 mismatch for ${archive}: expected ${expected_hash}, got ${actual_hash}"
  fi
  say "Verified SHA256 checksum (${actual_hash})."

  tar -xzf "${tmpdir}/${archive}" -C "$tmpdir"
  bin_src="${tmpdir}/${stage}/fastlsp"
  if [ ! -f "$bin_src" ]; then
    bin_src="$(find "$tmpdir" -type f -name fastlsp | head -n 1)"
  fi
  [ -n "$bin_src" ] && [ -f "$bin_src" ] || err "extracted archive did not contain 'fastlsp' binary"

  mkdir -p "$INSTALL_DIR"
  dest="${INSTALL_DIR}/fastlsp"
  cp "$bin_src" "$dest"
  chmod +x "$dest"

  say ""
  say "Installed fastlsp ${version} to ${dest}"

  case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      say ""
      say "WARNING: ${INSTALL_DIR} is not currently in your PATH."
      say "Add it to your shell profile, for example:"
      say "  export PATH=\"${INSTALL_DIR}:\$PATH\""
      ;;
  esac

  say ""
  say "Next steps:"
  say "  fastlsp doctor"
  say "  fastlsp install --dry-run"
}

main "$@"
