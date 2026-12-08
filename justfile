set shell := ["bash", "-euo", "pipefail", "-c"]

default: check

fmt:
    cargo fmt --all

check:
    cargo fmt --all --check
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo test --locked --workspace
    bash -n install.sh
    bash -n scripts/test-install.sh

build:
    cargo build --release --locked

install: build
    @bin_dir="${NEO_BIN_DIR:-$HOME/.local/bin}"; \
    mkdir -p "$bin_dir"; \
    install -m 0755 target/release/neo "$bin_dir/neo"; \
    echo "installed $bin_dir/neo ($("$bin_dir/neo" version))"

package: build
    @version=$(grep -m1 '^version' Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/'); \
    host=$(rustc -vV | awk '/^host:/ { print $2 }'); \
    rm -rf dist && mkdir -p dist; \
    cp target/release/neo dist/neo; \
    strip dist/neo; \
    if [ "$(uname -s)" = "Darwin" ]; then codesign --force --sign - dist/neo; fi; \
    ./dist/neo version >/dev/null; \
    bytes=$(wc -c < dist/neo | tr -d '[:space:]'); \
    max=$((10 * 1024 * 1024)); \
    test "$bytes" -le "$max"; \
    archive="neo-v${version}-${host}.tar.gz"; \
    tar -C dist -czf "dist/${archive}" neo; \
    rm -f dist/neo; \
    if command -v sha256sum >/dev/null 2>&1; then \
      (cd dist && sha256sum "${archive}" > checksums.txt); \
    else \
      (cd dist && shasum -a 256 "${archive}" > checksums.txt); \
    fi; \
    echo "packaged dist/${archive} ($bytes bytes stripped)"

test-install:
    ./scripts/test-install.sh

budgets: build
    @bytes=$(wc -c < target/release/neo | tr -d '[:space:]'); \
    max=$((10 * 1024 * 1024)); \
    echo "stripped_binary_bytes=$bytes budget=$max"; \
    test "$bytes" -le "$max"
    @python3 -c 'import subprocess, time; ts = []; \
    [ts.append((lambda t: (subprocess.run(["target/release/neo", "version"], stdout=subprocess.DEVNULL, check=True), (time.perf_counter()-t)*1000)[1])(time.perf_counter())) for _ in range(20)]; \
    ts.sort(); m = ts[len(ts)//2]; print(f"startup_median_ms={m:.2f} budget=10.00"); assert m < 10.0, f"startup too slow: {m:.2f}ms"'
