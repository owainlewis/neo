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

for lint_pat in 'unsafe_code = "forbid"' 'unwrap_used = "deny"' 'expect_used = "deny"' 'panic = "deny"'; do
  if ! grep -Fq "$lint_pat" Cargo.toml; then
    printf 'FAIL: Cargo.toml missing required safety lint: %s\n' "$lint_pat" >&2
    exit 1
  fi
done
printf '  cargo_lints=ok\n'

if ! grep -Fq 'tools: vec!["bash".to_string()],' src/session.rs; then
  printf 'FAIL: Config::default() must keep bash as the sole default tool (MISSION.md)\n' >&2
  exit 1
fi
printf '  default_tool=bash\n'

if grep -rnE '(sk-proj-[A-Za-z0-9_-]{20,}|ghp_[A-Za-z0-9]{30,}|AKIA[0-9A-Z]{16})' src/ docs/ scripts/ install.sh check.sh 2>/dev/null; then
  printf 'FAIL: possible hardcoded secret detected\n' >&2
  exit 1
fi
printf '  secret_scan=clean\n'

src_loc="$(wc -l src/*.rs src/providers/*.rs | tail -n 1 | awk '{ print $1 }')"
test_loc="$(wc -l tests/*.rs | tail -n 1 | awk '{ print $1 }')"

if [ "$FULL" -eq 1 ]; then
  step "Release build and performance budgets"
  cargo build --release --locked
  bytes="$(wc -c < target/release/neo | tr -d '[:space:]')"
  max=$((10 * 1024 * 1024))
  printf '  stripped_binary_bytes=%s budget=%s\n' "$bytes" "$max"
  if [ "$bytes" -gt "$max" ]; then
    printf 'FAIL: release binary exceeds 10 MB budget (%s > %s)\n' "$bytes" "$max" >&2
    exit 1
  fi
  startup_ms="$(python3 -c 'import subprocess, time; ts = []
for _ in range(20):
    t = time.perf_counter()
    subprocess.run(["target/release/neo", "version"], stdout=subprocess.DEVNULL, check=True)
    ts.append((time.perf_counter() - t) * 1000.0)
ts.sort()
m = ts[len(ts)//2]
print(f"{m:.2f}")
assert m < 10.0, f"startup too slow: {m:.2f}ms"')"
  printf '  startup_median_ms=%s budget=10.00\n' "$startup_ms"
  printf 'RSI_METRICS binary_bytes=%s startup_median_ms=%s src_loc=%s test_loc=%s prompt_words=%s\n' \
    "$bytes" "$startup_ms" "$src_loc" "$test_loc" "$prompt_words"
else
  printf 'RSI_METRICS src_loc=%s test_loc=%s prompt_words=%s\n' \
    "$src_loc" "$test_loc" "$prompt_words"
fi

printf 'check.sh passed\n'
