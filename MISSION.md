# Neo Mission (Terminal-First Agent Control Plane)

## Purpose

Neo is a fast, keyboard-first terminal control plane for coding agents written in
Rust. It lets developers run Antigravity (`agy acp`), Codex (`codex app-server`),
and any future ACP-compliant coding agent through one unified terminal workspace,
using existing local subscriptions with zero switching cost.

## Priorities

In order:

1. Structured bidirectional protocols over stdio (`ACP`, `codex app-server`), never PTY scraping.
2. Zero switching cost across harnesses: one UI, one keymap, one approval inbox, one diff viewer.
3. Persistent local Unix-socket daemon (`neo daemon`) so closing a terminal or SSH never kills running threads.
4. Isolated git worktrees per thread with live diff stats, unified diffs, checkpoints, and cross-agent review or handoff.
5. Tiny single native Rust binary (`#![forbid(unsafe_code)]`) with sub-10 ms CLI startup and low memory.

## Non-goals

- Neo does not re-implement an LLM API harness or proxy private OAuth tokens.
- Neo does not replace headless batch CI job runners like Machinist.
- Neo does not bundle Electron, a web server, or mobile apps.
