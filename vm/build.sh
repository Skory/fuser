#!/bin/sh
# Builds what the guest runs, inside the fuser-uring-vm image so the binaries match its
# userspace: the examples (debug, io-uring feature; async_zc_passthrough with tokio too),
# bench_fs, zc_passthrough, async_zc_passthrough and fuser-tests (release), and the test
# binaries of `cargo test --features io-uring`, listed in target/vm/tests.list.
# Runs as the calling user; output goes to target/vm. Environment: VM_JOBS (8), BENCH_ONLY (1
# for only what transport-bench and guest/async_cost.sh run: bench_fs, zc_passthrough,
# async_zc_passthrough and fuser-tests, release).
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$root/target/vm"
exec docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp -e JOBS="${VM_JOBS:-8}" \
  -e CARGO_HOME=/work/target/vm/cargo-home -e CARGO_TARGET_DIR=/work/target/vm \
  -e RUSTFLAGS="${RUSTFLAGS:-}" -e BENCH_ONLY="${BENCH_ONLY:-}" -v "$root:/work" -w /work \
  "${IMAGE:-fuser-uring-vm}" sh -euc '
    if [ -n "$BENCH_ONLY" ]; then
      cargo build -j "$JOBS" --release --features io-uring --example bench_fs \
        --example zc_passthrough
      cargo build -j "$JOBS" --release --features io-uring,tokio --example async_zc_passthrough
      cargo build -j "$JOBS" --release -p fuser-tests
      exit
    fi
    cargo build -j "$JOBS" --features io-uring --examples
    cargo build -j "$JOBS" --features io-uring,tokio --example async_zc_passthrough
    cargo build -j "$JOBS" --release --features io-uring --example bench_fs --example hello \
      --example zc_passthrough
    cargo build -j "$JOBS" --release --features io-uring,tokio --example async_zc_passthrough
    cargo build -j "$JOBS" --release -p fuser-tests
    cargo test -j "$JOBS" --features io-uring --no-run --message-format=json \
      | python3 -c "
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get(\"reason\") == \"compiler-artifact\" and msg[\"profile\"][\"test\"] and msg[\"executable\"]:
        print(msg[\"executable\"])
" > target/vm/tests.list
    echo "test binaries:"; cat target/vm/tests.list
  '
