# Neo Engineering & Product Principles

This document sets the quality bar for every change to Neo, whether authored by a human or an autonomous Recursive Self-Improvement (RSI) loop.

It complements [MISSION.md](MISSION.md) (product boundaries) and [AGENTS.md](AGENTS.md) (workspace rules). When a proposed change conflicts with `MISSION.md` or this document, reject the change.

## 1. Core Principles

Inspired by Google engineering and product discipline, adapted for a minimal Rust coding agent:

1. **Focus on the developer, and all else will follow.**
   Every change must improve a real user outcome: lower latency, fewer bugs, clearer failure recovery, smoother first-minute onboarding, sharper TUI/CLI ergonomics, or stronger host safety. Never optimize for vanity metrics or internal aesthetics alone.

2. **Fast is better than slow.**
   Speed is a core feature. Protect sub-10 ms startup and sub-10 MB stripped release binaries (`just budgets`). Measure before optimizing, eliminate wasted allocations and redraws on hot paths (startup, SSE streaming, TUI rendering, transcript I/O), and never trade away clarity for unmeasured micro-optimizations.

3. **Do one thing extraordinarily well.**
   Respect the minimalist surface defined in `MISSION.md`: `bash` is the sole default tool, `src/prompt.md` stays short and descriptive, plugins stay out-of-process and zero-VM, and context stays model-owned in `transcript.json`. Never add specialized file-edit/read/grep/todo/plan tools, auto-compaction, approval popups, background daemons, or speculative feature flags.

4. **Simplicity beats cleverness.**
   Complexity compounds faster than features. Prefer deleting dead code, collapsing duplication, and tightening data invariants over adding traits with one implementation, indirection layers, or new dependencies. Adding a crate to `Cargo.toml` requires a clear, non-trivial justification; prefer `std` and existing dependencies.

5. **Fail closed, recover cleanly, explain clearly.**
   Security and config boundaries must never fail open. Untrusted workspaces stay untrusted, secret env scrubbing holds in real child shells, ChatGPT subscription tokens never leave approved endpoints, plugin paths stay strictly contained, and `auth.json` remains `0600`. Every user-facing error must state what failed, why, and the exact next command or fix.

6. **Test behavior hermetically, not trivia.**
   Every bug fix ships with a regression test that fails without the fix. Tests must be deterministic, fast, cross-platform (macOS and Linux), and completely hermetic (local mock HTTP/SSE servers and temp dirs; zero live LLM API calls). Prioritize high-risk invariants: stream truncation, cancellation, transcript edit/rollback, auth refresh, sandbox/worktree boundaries, ACP concurrency, HTTP/stdio MCP, and TUI state transitions.

7. **Small, atomic, high-readability changes.**
   Follow strict CL/PR discipline: one cohesive problem per PR, small reviewable diff, zero unrelated edits, zero `unsafe`, zero `unwrap`/`expect`/`panic!` outside tests, and zero Clippy warnings. Split oversized files only when clear domain boundaries reduce cognitive load; never fragment code into shallow pass-through wrappers.

8. **Onboarding and docs are part of the product.**
   A developer should go from zero to a working turn in under 60 seconds (`install.sh` -> `neo login` -> `neo doctor` -> `neo`). Help text, CLI examples, error guidance, `README.md`, and `docs/` must stay accurate, concise, and synchronized with actual behavior in the same PR.

9. **Measure, verify, and leave receipts.**
   Prove every claim. Performance work reports before/after numbers. Bug fixes include reproduction tests. UX changes verify real rendering or CLI output. Never guess, fabricate metrics, or weaken an assertion or lint to make CI pass.

## 2. Hard Invariants

No PR may violate these non-negotiable constraints:

- `#![forbid(unsafe_code)]` across the workspace.
- No `unwrap()`, `expect()`, or `panic!()` outside test code (`clippy` denies them).
- `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, and `cargo test --locked --workspace` pass cleanly.
- `bash -n install.sh`, `bash -n scripts/test-install.sh`, and `./scripts/test-install.sh` pass cleanly.
- `just budgets` passes: stripped release binary `<= 10 MB` and median `neo version` startup `< 10 ms`.
- GitHub Actions CI passes on both `macos-latest` and `ubuntu-latest` before merge.
- No secrets, tokens, or personal paths in code, tests, fixtures, logs, or commits.
- No `MISSION.md` non-goal is introduced.

## 3. Anti-Fluff & Complexity Gate

Autonomous improvement loops degrade when they run out of obvious wins and start churning code for activity's sake. Every PR must pass this gate before it is opened:

### Required (all 5 must be true)
1. **Concrete problem:** You can name a specific defect, bottleneck, UX paper cut, onboarding gap, missing behavioral test, security edge case, or measurable complexity hotspot.
2. **Proportional diff:** The change is the smallest clean solution; no drive-by reformatting or speculative scaffolding.
3. **Net improvement:** The codebase is measurably faster, safer, clearer, better tested, or smaller after the PR than before.
4. **Verified proof:** Local checks, budgets, and targeted tests prove the change works on both happy and failure paths.
5. **Independent revertability:** The PR is self-contained and safe to revert without breaking unrelated subsystems.

### Automatic Rejections (never open a PR for these)
- Cosmetic-only renames, comment rewording, or import reshuffling with no behavioral or clarity payoff.
- Splitting a function or file into tiny wrappers that obscure control flow without reducing complexity.
- Adding generic abstractions, plugin hooks, or config knobs for hypothetical future needs.
- Tautological or coverage-padding tests that assert trivial getters or mirror implementation lines instead of user-visible contracts.
- Adding dependencies to `Cargo.toml` for logic easily written in a few dozen lines of standard Rust.
- Bundling unrelated fixes, refactors, and doc rewrites into a single megadiff.
- Rewriting working code just to match a different stylistic preference.
- Weakening clippy lints, timeouts, sandboxes, or test assertions to make a check green.

### Stop Rule (Diminishing Returns)
If an audit finds no remaining change that clearly passes the 5-part Required gate above, **stop the loop and report the audit summary**. Shipping zero PRs is better than shipping one fluff PR.

## 4. Product & Engineering Improvement Pillars

Use these pillars to prioritize high-leverage work in descending impact order:

1. **Correctness & Reliability:** Stream EOF/retry edge cases, cancellation and process-group cleanup, transcript edit/rollback edge cases, session resume fidelity, ACP concurrency, MCP stdio/HTTP lifecycle, cross-platform Linux/macOS parity.
2. **Security & Trust Boundaries:** Env scrubbing, folder trust, symlink/path traversal containment, OAuth token destination guards, `0600` file permissions, `--sandbox` + `--worktree` ergonomics.
3. **Speed & Resource Efficiency:** Cold-start path, binary size, SSE parser allocations, TUI render/wrap throughput, session startup I/O, test suite runtime.
4. **UX & Craft (TUI + CLI):** First-impression clarity, `neo doctor` diagnostics, crisp `--help` and error messages, keyboard navigation, scroll/resize behavior, paste/composer edge cases, `--json` NDJSON contract, exit codes.
5. **Onboarding & Documentation:** `install.sh`, `README.md`, `docs/customization.md`, `docs/architecture.md`, troubleshooting guides, runnable examples verified against the binary.
6. **Test Coverage Depth:** Closing real gaps in `src/repl.rs`, `src/acp.rs`, `src/auth.rs`, `src/mcp.rs`, `src/main.rs`, and `src/providers/` with fast, hermetic tests.
7. **Structural Simplicity:** Paying down hotspots (such as large monolith functions in `src/repl.rs` and `src/main.rs`), removing dead code, and tightening types so invalid states become unrepresentable.

## 5. RSI Pull Request Protocol

Every PR created by an autonomous RSI loop follows [WORKFLOW.md](WORKFLOW.md) and must:

1. Branch from up-to-date `origin/main` using `rsi/<short-kebab-slug>`.
2. Carry the GitHub label `RSI` (create it once if missing).
3. Include a concise PR description with:
   - **Problem:** concrete user or engineering issue observed.
   - **Changes:** minimal summary of what changed and why.
   - **Verification:** exact commands run (`./check.sh --full`), new/updated tests, and `RSI_METRICS` (with before/after measurements when relevant).
   - **Risks:** edge cases, trade-offs, or rollback notes.
   - **Principles check:** confirmation that no `MISSION.md` non-goal or Anti-Fluff rule was violated.
4. Pass a fresh read-only subagent review of `git diff origin/main...HEAD` against Section 3 and `WORKFLOW.md` before pushing.
5. Wait for all GitHub Actions checks (`macos-latest` and `ubuntu-latest`) to pass, then squash-merge cleanly and delete the branch.
6. Never push directly to `main`, never force-push shared history, and never merge a PR with failing or pending required checks.
