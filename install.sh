#!/usr/bin/env bash
set -euo pipefail

REPO="${NEO_REPO:-owainlewis/neo}"
API_BASE="${NEO_GITHUB_API:-https://api.github.com}"
DOWNLOAD_BASE="${NEO_DOWNLOAD_BASE:-https://github.com/${REPO}/releases/download}"
VERSION=""
BIN_DIR="${NEO_BIN_DIR:-${HOME}/.local/bin}"
TMP_DIR=""

usage() {
  cat <<'EOF'
Install Neo (minimal, fast Rust coding agent).

Usage:
  install.sh [--version <tag>] [--bin-dir <dir>] [--help]

Options:
  --version <tag>  Release tag to install (defaults to latest GitHub release)
  --bin-dir <dir>  Destination directory for the `neo` binary (default: ~/.local/bin)
  -h, --help       Show this help text
EOF
}

die() {
  printf 'neo install: %s\n' "$*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || die "missing required command: $1"
}

detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Darwin:arm64|Darwin:aarch64) printf 'aarch64-apple-darwin' ;;
    Darwin:x86_64|Darwin:amd64)  printf 'x86_64-apple-darwin' ;;
    Linux:x86_64|Linux:amd64)    printf 'x86_64-unknown-linux-gnu' ;;
    Linux:aarch64|Linux:arm64)   printf 'aarch64-unknown-linux-gnu' ;;
    *) die "unsupported platform: ${os}/${arch}" ;;
  esac
}

resolve_latest_version() {
  local json tag
  json="$(curl -fsSL -H "Accept: application/vnd.github+json" "${API_BASE}/repos/${REPO}/releases/latest")" \
    || die "failed to query latest release from ${API_BASE}/repos/${REPO}/releases/latest"
  tag="$(printf '%s' "$json" | sed -nE 's/.*"tag_name"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/p' | head -n 1)"
  [ -n "$tag" ] || die "could not determine latest release tag"
  printf '%s' "$tag"
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{ print $1 }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{ print $1 }'
  else
    die "missing sha256sum or shasum for checksum verification"
  fi
}

main() {
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --version)
        [ "$#" -ge 2 ] || die "--version requires an argument"
        VERSION="$2"
        shift 2
        ;;
      --bin-dir)
        [ "$#" -ge 2 ] || die "--bin-dir requires an argument"
        BIN_DIR="$2"
        shift 2
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        die "unknown argument: $1 (try --help)"
        ;;
    esac
  done

  need_cmd curl
  need_cmd tar

  local target archive expected actual
  target="$(detect_target)"
  if [ -z "$VERSION" ]; then
    VERSION="$(resolve_latest_version)"
  fi

  archive="neo-${VERSION}-${target}.tar.gz"
  TMP_DIR="$(mktemp -d)"
  trap 'rm -rf "${TMP_DIR:-}"' EXIT

  printf 'Downloading %s (%s)...\n' "$archive" "$VERSION"
  curl -fsSL "${DOWNLOAD_BASE}/${VERSION}/${archive}" -o "${TMP_DIR}/${archive}" \
    || die "failed to download ${DOWNLOAD_BASE}/${VERSION}/${archive}"
  curl -fsSL "${DOWNLOAD_BASE}/${VERSION}/checksums.txt" -o "${TMP_DIR}/checksums.txt" \
    || die "failed to download checksums.txt"

  expected="$(awk -v f="$archive" '$2 == f || $2 == ("*" f) { print $1; exit }' "${TMP_DIR}/checksums.txt")"
  [ -n "$expected" ] || die "checksum for ${archive} not found in checksums.txt"

  actual="$(sha256_file "${TMP_DIR}/${archive}")"
  if [ "$expected" != "$actual" ]; then
    die "checksum mismatch for ${archive} (expected ${expected}, got ${actual})"
  fi

  tar -xzf "${TMP_DIR}/${archive}" -C "${TMP_DIR}"
  [ -f "${TMP_DIR}/neo" ] || die "archive did not contain neo binary"

  mkdir -p "${BIN_DIR}"
  install -m 0755 "${TMP_DIR}/neo" "${BIN_DIR}/neo"

  local installed_ver
  installed_ver="$("${BIN_DIR}/neo" version 2>/dev/null || printf 'neo %s' "$VERSION")"
  printf 'Installed %s to %s/neo\n' "${installed_ver}" "${BIN_DIR}"
  case ":${PATH}:" in
    *":${BIN_DIR}:"*) ;;
    *)
      printf 'Note: %s is not on your PATH. Add:\n  export PATH="%s:$PATH"\n' "${BIN_DIR}" "${BIN_DIR}"
      ;;
  esac
}

main ${1+"$@"}
