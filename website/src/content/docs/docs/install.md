---
title: Install
description: Install Neo from a SHA-256 verified GitHub release or build the single Rust binary from source.
---

Neo ships as a single stripped Rust binary (`< 10 MB`, `< 10 ms` cold start, zero daemon or JS runtime) for macOS and Linux on ARM64 and x86_64.

## Release installer (macOS and Linux)

```bash
curl -fsSL https://raw.githubusercontent.com/owainlewis/neo/main/install.sh | bash
```

The installer detects your OS and CPU architecture (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`), downloads the release archive and `checksums.txt` from GitHub Releases, verifies the SHA-256 checksum, installs `neo` to `~/.local/bin/neo`, and prints the installed version.

### Installer options

```bash
# Pin a specific release tag
curl -fsSL https://raw.githubusercontent.com/owainlewis/neo/main/install.sh | bash -s -- --version v3.0.0-alpha.1

# Install into a custom directory (default: ~/.local/bin)
curl -fsSL https://raw.githubusercontent.com/owainlewis/neo/main/install.sh | bash -s -- --bin-dir /usr/local/bin
```

If `~/.local/bin` is not on your `PATH`, add it to your shell profile:

```bash
export PATH="$HOME/.local/bin:$PATH"
```

## Build from source

Requires Rust `1.89` or newer (edition `2024`).

```bash
git clone https://github.com/owainlewis/neo.git
cd neo
just install    # builds release binary and installs to ~/.local/bin/neo
```

Or install directly with Cargo:

```bash
cargo install --path .
```

## Verify the installation

```bash
neo version
neo doctor
```

`neo doctor` checks your config file, credentials, resolved system prompt, enabled tools, plugins, and OS sandbox readiness (`sandbox-exec` on macOS, `bwrap` on Linux).

## Updating

Re-run the release installer to fetch the latest GitHub release and replace the binary after SHA-256 verification.

Next: [Quick start](/docs/quick-start/).
