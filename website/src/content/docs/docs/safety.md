---
title: Safety & boundaries
description: How Neo isolates execution with secret scrubbing, folder trust, plugin containment, OS write sandboxes, git worktrees, and pre_bash hooks.
---

Neo rejects per-command approval-popup fatigue in favor of explicit, fail-closed host boundaries.

## 1. Default secret environment scrubbing

Every `bash` invocation runs in a non-login `bash -c` child shell (so shell login profiles cannot silently re-export credentials). Both `bash` and `pre_bash_hook` strip environment variables matching any of these name patterns by default:

- `*KEY*`
- `*SECRET*`
- `*TOKEN*`
- `*PASSWORD*`
- `*CREDENTIAL*`
- `*PRIVATE*`
- `*AUTH*`

To pass a specific variable through when a command genuinely needs it, allowlist it explicitly in `~/.neo/config.json` (`"allow_env": ["STRIPE_TEST_KEY"]`) or per run via `--allow-env STRIPE_TEST_KEY`.

:::note
Environment scrubbing is name-pattern-based; it does not hide non-matching variable names or credential files readable on disk. Combine with `--sandbox` and `--worktree` when isolating untrusted work.
:::

## 2. Explicit folder trust

Opening Neo in an untrusted repository never executes or injects repository-supplied instructions or extensions. Project `AGENTS.md` (or `agents_file`), `.neo/skills/`, and `.neo/plugins/` stay completely inert until either:

- You trust the directory interactively (recorded as a canonical path in `~/.neo/trusted.json`), or
- You pass `--trust` for a single ephemeral headless run (without writing `~/.neo/trusted.json`).

Relative `agents_file` symlinks that resolve outside the workspace root are rejected.

## 3. OS write sandbox (`--sandbox`)

Passing `--sandbox` (or setting `"sandbox": true` in `~/.neo/config.json`, or toggling `/sandbox` in the TUI) confines `bash` filesystem writes to:

- The active workspace directory
- The session directory (`~/.neo/sessions/<id>/`)
- Linked git worktree metadata (when combined with `--worktree`)
- A session-local `TMPDIR`

Neo uses `sandbox-exec` on macOS and `bwrap` (Bubblewrap) on Linux. Reads remain allowed so compilers, package caches, and system toolchains work without friction.

## 4. Separate Git worktrees (`--worktree`)

`neo --worktree` creates a new branch from `HEAD` and starts Neo in a separate checkout under `~/.neo/worktrees/<id>/`. Your uncommitted changes stay in the original checkout.

Commands can still write to the original checkout by path. Use `neo --sandbox --worktree` to restrict shell writes to the locations listed above. The worktrees share Git metadata.

## 5. Strict plugin path containment

All relative paths inside `plugin.json` (`prompt`, `skills_dir`, `pre_bash_hook`) are canonicalized and rejected if they use `..` traversal or symlinks escaping the plugin directory.

## 6. Bounded `pre_bash_hook`

Set `pre_bash_hook` in `~/.neo/config.json` or a plugin manifest to inspect or block shell commands before execution:

- Runs `sh -c <hook>` in `workdir` with secret env vars scrubbed, stdin closed (`/dev/null`), `NEO_BASH_COMMAND` set to the proposed command, and a hard 15-second timeout.
- Exit `0` permits execution. Any non-zero exit blocks the command and returns stderr (or stdout) directly to the model.

## 7. Credential storage and memory safety

- OAuth tokens and saved API keys live in `~/.neo/auth.json` with mode `0600` permissions; corrupt `auth.json` fails closed.
- ChatGPT subscription tokens are restricted to approved OpenAI endpoints and never sent to custom `--api-base` URLs.
- The entire crate compiles with `#![forbid(unsafe_code)]` and denies `unwrap()`, `expect()`, and `panic!()` outside tests.
