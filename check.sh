#!/usr/bin/env bash
set -euo pipefail

# Local Code Mode verification entrypoint for Neo and RSI loops.
# Usage:
#   ./check.sh          Fast verification (fmt, clippy, tests, installer, RSI invariants)
#   ./check.sh --full   Full RSI gate (+ release build, <=10 MB binary, <10 ms startup, telemetry)

FULL=0
for arg in "$@"; do
  case "$arg" in
    --full) FULL=1 ;;
    -h|--help)
      printf 'Usage: ./check.sh [--full]\n'
      exit 0
      ;;
    *)
      printf 'check.sh: unknown argument: %s\n' "$arg" >&2
      exit 2
      ;;
  esac
done

ROOT="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT"

step() {
  printf '==> %s\n' "$1"
}

count_rs_lines() {
  local dir="$1"
  if [ ! -d "$dir" ]; then
    printf '0'
    return
  fi
  find "$dir" -type f -name '*.rs' -print0 | xargs -0 awk 'END { print NR + 0 }' 2>/dev/null || printf '0'
}

step "Rust format check (workspace + any untracked .rs files)"
cargo fmt --all --check
untracked_rs="$(git ls-files --others --exclude-standard -- 'src/*.rs' 'src/**/*.rs' 'tests/*.rs' 'tests/**/*.rs')"
if [ -n "$untracked_rs" ]; then
  while IFS= read -r f; do
    [ -n "$f" ] && rustfmt --edition 2024 --check "$f"
  done <<< "$untracked_rs"
fi

step "Clippy strict check"
cargo clippy --locked --workspace --all-targets -- -D warnings

step "Hermetic unit and integration tests"
cargo test --locked --workspace

step "Shell syntax and installer tests"
bash -n check.sh
bash -n install.sh
bash -n scripts/test-install.sh
./scripts/test-install.sh

step "Neo RSI invariant checks"
prompt_words="$(wc -w < src/prompt.md | tr -d '[:space:]')"
if [ "$prompt_words" -gt 250 ]; then
  printf 'FAIL: src/prompt.md has %s words (budget <= 250; keep default prompt descriptive and lean)\n' "$prompt_words" >&2
  exit 1
fi
printf '  prompt_words=%s budget<=250\n' "$prompt_words"

python3 - <<'PYTHON'
import tomllib

with open("Cargo.toml", "rb") as manifest:
    lints = tomllib.load(manifest).get("lints", {})
for group, key, level in [
    ("rust", "unsafe_code", "forbid"),
    ("clippy", "unwrap_used", "deny"),
    ("clippy", "expect_used", "deny"),
    ("clippy", "panic", "deny"),
]:
    value = lints.get(group, {}).get(key)
    if isinstance(value, dict):
        value = value.get("level")
    if value != level:
        raise SystemExit(f"FAIL: expected lints.{group}.{key} = {level!r} in Cargo.toml")
PYTHON
printf '  cargo_lints=ok\n'

secret_pat='(sk-proj-[A-Za-z0-9_-]{20,}|sk-ant-api03-[A-Za-z0-9_-]{20,}|sk-or-v1-[A-Za-z0-9]{40,}|AIza[0-9A-Za-z_-]{35}|ghp_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}|AKIA[0-9A-Z]{16})'
scan_rc=0
# Report filenames only. Matching lines may contain credentials.
grep -rlE "$secret_pat" src/ tests/ docs/ scripts/ .github/ README.md Cargo.toml install.sh check.sh || scan_rc=$?
if [ "$scan_rc" -eq 0 ]; then
  printf 'FAIL: possible hardcoded secret detected\n' >&2
  exit 1
elif [ "$scan_rc" -ne 1 ]; then
  printf 'FAIL: secret scan error (grep exit %s)\n' "$scan_rc" >&2
  exit 1
fi
printf '  secret_scan=clean\n'

src_loc="$(count_rs_lines src)"
test_loc="$(count_rs_lines tests)"

if [ "$FULL" -eq 1 ]; then
  step "Release build and performance budgets"
  cargo build --release --locked
  bin="${CARGO_TARGET_DIR:-target}/release/neo"
  if [ ! -x "$bin" ]; then
    printf 'FAIL: release binary not found at %s\n' "$bin" >&2
    exit 1
  fi
  bytes="$(wc -c < "$bin" | tr -d '[:space:]')"
  max=$((10 * 1024 * 1024))
  printf '  stripped_binary_bytes=%s budget=%s\n' "$bytes" "$max"
  if [ "$bytes" -gt "$max" ]; then
    printf 'FAIL: release binary exceeds 10 MB budget (%s > %s)\n' "$bytes" "$max" >&2
    exit 1
  fi
  startup_ms="$(python3 - "$bin" <<'PY'
import statistics, subprocess, sys, time
bin_path = sys.argv[1]
ts = []
for _ in range(20):
    t = time.perf_counter()
    subprocess.run([bin_path, "version"], stdout=subprocess.DEVNULL, check=True)
    ts.append((time.perf_counter() - t) * 1000.0)
m = statistics.median(ts)
print(f"{m:.2f}")
if m >= 10.0:
    raise SystemExit(f"startup too slow: {m:.2f}ms (budget < 10.00ms)")
PY
)"
  printf '  startup_median_ms=%s budget=10.00\n' "$startup_ms"
  printf 'RSI_METRICS binary_bytes=%s startup_median_ms=%s src_loc=%s test_loc=%s prompt_words=%s\n' \
    "$bytes" "$startup_ms" "$src_loc" "$test_loc" "$prompt_words"
else
  printf 'RSI_METRICS src_loc=%s test_loc=%s prompt_words=%s\n' \
    "$src_loc" "$test_loc" "$prompt_words"
fi

printf 'check.sh passed\n'
