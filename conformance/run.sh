#!/usr/bin/env bash
# Run the language-neutral conformance suite against a neo binary.
#
#   conformance/run.sh <path-to-neo-binary> [--tier headless|interactive|all] [-k substring] [-v]
#
# Needs python3 (standard library only), openssl, bash, git and ripgrep.
set -euo pipefail

if [ $# -lt 1 ]; then
  echo "usage: conformance/run.sh <path-to-neo-binary> [--tier headless|interactive|all] [-k substring] [-v]" >&2
  exit 2
fi

bin="$1"
shift
case "$bin" in
  /*) ;;
  *) bin="$PWD/$bin" ;;
esac

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
for tool in python3 openssl git rg; do
  command -v "$tool" >/dev/null 2>&1 || { echo "conformance: $tool is required but not installed" >&2; exit 2; }
done

cd "$here"
exec python3 -m neoconf.runner --bin "$bin" "$@"
