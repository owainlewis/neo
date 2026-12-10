# Neo Engineering & RSI Delivery Workflow

Read and follow this file before pushing any branch or opening a pull request. It works alongside [principles.md](principles.md), [MISSION.md](MISSION.md), and [AGENTS.md](AGENTS.md).

## 1. Branching and Scope
1. Start from up-to-date `origin/main` (`git checkout main && git pull --ff-only`). Never commit or push directly to `main`.
2. Use `rsi/<short-kebab-slug>` for autonomous RSI loop PRs and `<type>/<short-kebab-slug>` for manual work.
3. Keep each PR focused on one coherent problem that clears all 5 Value Bar gates in [principles.md](principles.md). Reject fluff, churn, speculative abstractions, and `MISSION.md` non-goals.

## 2. Local Verification (Code Mode)
1. Run `./check.sh` (or `just check`) during iteration until it exits `0`. It runs:
   - `cargo fmt --all --check` plus formatting checks on any untracked `.rs` files
   - `cargo clippy --locked --workspace --all-targets -- -D warnings`
   - `cargo test --locked --workspace` (hermetic mock HTTP/SSE tests only; zero live LLM API calls)
   - `bash -n` on shell scripts and `./scripts/test-install.sh` (including temp-dir leak checks)
   - Neo RSI invariant guards (`src/prompt.md <= 250` words, active safety lints in `Cargo.toml`, `bash`-only default tool unit test, and secret pattern scan across source, tests, docs, scripts, and CI)
2. Before pushing or opening a PR, run `./check.sh --full` (or `just rsi-check`) to also verify the stripped release binary (`<= 10 MB`), median cold startup (`< 10 ms`), and emit `RSI_METRICS`.
3. For any change claiming a latency, binary-size, or memory improvement, record before-and-after `RSI_METRICS` and revert changes that do not measurably improve the baseline.

## 3. Fresh-Subagent Review
1. Launch a fresh read-only subagent with ONLY `git diff origin/main...HEAD`, `AGENTS.md`, `MISSION.md`, and `principles.md` (do not pass your implementation reasoning).
2. Audit specifically for:
   - Boundary and malformed inputs, UTF-8/wide-char slicing, and fail-closed config/auth parsing
   - Transcript/session compatibility, rollback safety, and crash-resume recovery
   - Hermetic macOS and Linux parity (zero flaky sleeps, zero live API calls)
   - Concurrency, timeouts, process-group cleanup, terminal restoration, and atomic file writes
   - Anti-Fluff and complexity violations from `principles.md` Section 3
3. Fix every real issue found with a regression test, then re-run `./check.sh --full`.

## 4. Pull Request
1. Confirm `git status` contains no scratch files, secrets, or unrelated untracked artifacts.
2. Push the branch and open a ready-for-review PR (add `--label RSI` for RSI loop PRs; ensure the `RSI` label exists if missing).
3. Include these sections in the PR body:
   - `## Problem`
   - `## Changes`
   - `## Verification` (exact commands run and `RSI_METRICS` output)
   - `## Risks`
   - `## Principles check` (confirming no `MISSION.md` non-goal or Anti-Fluff rule was violated)

## 5. CI and Merge Gate
1. Watch all required GitHub Actions checks (`macos-latest` and `ubuntu-latest`) via `gh pr checks --watch`.
2. Diagnose and fix any CI failure or valid review feedback on the branch without weakening lints, budgets, or assertions.
3. Merge only when explicitly authorized (an active `/goal` RSI campaign authorizes squash-merging green `RSI`-labeled PRs with `--squash --delete-branch`). Never force-push shared history or merge with red or pending checks.
4. Obey the Stop Rule in [principles.md](principles.md): when no remaining candidate clears the 5-part Value Bar, stop cleanly rather than inventing fluff PRs.
