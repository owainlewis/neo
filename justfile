set shell := ["bash", "-euo", "pipefail", "-c"]

default: check

fmt:
    cargo fmt --all

check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace

build:
    cargo build --release -p neo-cli

budgets: build
    @bytes=$$(wc -c < target/release/neo | tr -d '[:space:]'); \
    max=$$((10 * 1024 * 1024)); \
    echo "stripped_binary_bytes=$$bytes budget=$$max"; \
    test "$$bytes" -le "$$max"
    @python3 -c 'import subprocess, time; ts = []; \
    [ts.append((lambda t: (subprocess.run(["target/release/neo", "version"], stdout=subprocess.DEVNULL, check=True), (time.perf_counter()-t)*1000)[1])(time.perf_counter())) for _ in range(20)]; \
    ts.sort(); m = ts[len(ts)//2]; print(f"startup_median_ms={m:.2f} budget=10.00"); assert m < 10.0, f"startup too slow: {m:.2f}ms"'
