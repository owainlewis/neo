#!/usr/bin/env bash
# Run the language-neutral conformance suite against a neo binary.
#
#   conformance/run.sh <path-to-neo-binary> [unittest args...]
#
# Examples:
#   conformance/run.sh ./neo
#   conformance/run.sh rust/target/release/neo -v
#   conformance/run.sh ./neo test_tools.EditFile
#
# Requires python3 (standard library only), openssl, bash, git and ripgrep.
set -euo pipefail

if [ $# -lt 1 ]; then
  echo "usage: conformance/run.sh <path-to-neo-binary> [unittest args...]" >&2
  exit 2
fi

bin="$1"
shift
if [ ! -x "$bin" ]; then
  echo "conformance: $bin is not an executable file" >&2
  exit 2
fi
NEO_BIN="$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")"
export NEO_BIN

for tool in python3 openssl bash git rg; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "conformance: required tool not found on PATH: $tool" >&2
    exit 2
  fi
done

cd "$(dirname "$0")"
echo "conformance: testing $NEO_BIN ($("$NEO_BIN" --version 2>/dev/null || echo 'version unknown'))"
if [ $# -eq 0 ]; then
  exec python3 -m unittest discover -p 'test_*.py'
fi
has_target=0
for arg in "$@"; do
  case "$arg" in -*) ;; *) has_target=1 ;; esac
done
if [ "$has_target" -eq 1 ]; then
  exec python3 -m unittest "$@"
fi
exec python3 -m unittest discover -p 'test_*.py' "$@"
