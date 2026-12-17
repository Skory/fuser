#!/bin/sh
# Builds what the guest runs, inside the fuser-uring-vm image so the binaries match its
# userspace: the examples (debug, io-uring feature), bench_fs and fuser-tests (release), and
# the test binaries of `cargo test --features io-uring`, listed in target/vm/tests.list, and
# bench_fs-zc-link, bench_fs with `--cfg fuser_uring_linked_commit` (built in target/vm-link)
# for transport-bench's uring-zc-link. Runs as the calling user; output goes to target/vm.
# Environment: VM_JOBS (8), BENCH_ONLY (1 for only what transport-bench runs: bench_fs,
# bench_fs-zc-link and fuser-tests, release), RUSTFLAGS (for every build).
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$root/target/vm"
exec docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp -e JOBS="${VM_JOBS:-8}" \
  -e CARGO_HOME=/work/target/vm/cargo-home -e CARGO_TARGET_DIR=/work/target/vm \
  -e RUSTFLAGS="${RUSTFLAGS:-}" -e BENCH_ONLY="${BENCH_ONLY:-}" -v "$root:/work" -w /work \
  "${IMAGE:-fuser-uring-vm}" sh -euc '
    linked() {
      RUSTFLAGS="$RUSTFLAGS --cfg fuser_uring_linked_commit" CARGO_TARGET_DIR=/work/target/vm-link \
        cargo build -j "$JOBS" --release --features io-uring --example bench_fs
      cp target/vm-link/release/examples/bench_fs target/vm/release/examples/bench_fs-zc-link
    }
    if [ -n "$BENCH_ONLY" ]; then
      cargo build -j "$JOBS" --release --features io-uring --example bench_fs
      cargo build -j "$JOBS" --release -p fuser-tests
      linked
      exit
    fi
    cargo build -j "$JOBS" --features io-uring --examples
    cargo build -j "$JOBS" --release --features io-uring --example bench_fs --example hello
    cargo build -j "$JOBS" --release -p fuser-tests
    linked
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
