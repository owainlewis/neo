#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

os="$(uname -s)"
arch="$(uname -m)"
case "${os}:${arch}" in
  Darwin:arm64|Darwin:aarch64) target='aarch64-apple-darwin' ;;
  Darwin:x86_64|Darwin:amd64)  target='x86_64-apple-darwin' ;;
  Linux:x86_64|Linux:amd64)    target='x86_64-unknown-linux-gnu' ;;
  Linux:aarch64|Linux:arm64)   target='aarch64-unknown-linux-gnu' ;;
  *) echo "unsupported test host ${os}/${arch}" >&2; exit 1 ;;
esac

VER="v9.9.9-test"
ARCHIVE="neo-${VER}-${target}.tar.gz"
SERVE_DIR="${TMP}/releases/${VER}"
mkdir -p "${SERVE_DIR}" "${TMP}/pkg"

cat > "${TMP}/pkg/neo" <<'EOF'
#!/usr/bin/env bash
echo "neo 9.9.9-test"
EOF
chmod +x "${TMP}/pkg/neo"
tar -C "${TMP}/pkg" -czf "${SERVE_DIR}/${ARCHIVE}" neo

if command -v sha256sum >/dev/null 2>&1; then
  (cd "${SERVE_DIR}" && sha256sum "${ARCHIVE}" > checksums.txt)
else
  (cd "${SERVE_DIR}" && shasum -a 256 "${ARCHIVE}" > checksums.txt)
fi

BIN_DIR="${TMP}/bin"
NEO_DOWNLOAD_BASE="file://${TMP}/releases" \
  bash "${ROOT}/install.sh" --version "${VER}" --bin-dir "${BIN_DIR}"

out="$("${BIN_DIR}/neo" version)"
[ "$out" = "neo 9.9.9-test" ] || { echo "unexpected output: $out" >&2; exit 1; }

# Verify checksum mismatch fails cleanly.
printf '0000000000000000000000000000000000000000000000000000000000000000  %s\n' "${ARCHIVE}" > "${SERVE_DIR}/checksums.txt"
if NEO_DOWNLOAD_BASE="file://${TMP}/releases" \
  bash "${ROOT}/install.sh" --version "${VER}" --bin-dir "${TMP}/bin-bad" >/dev/null 2>&1; then
  echo "expected checksum mismatch to fail" >&2
  exit 1
fi

echo "test-install.sh passed"
