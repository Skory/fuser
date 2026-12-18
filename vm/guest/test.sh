#!/bin/sh
# Guest side of `make vm_test`: the io_uring smoke test, the library tests of
# `cargo test --features io-uring` and of the library with tokio too, `fuser-tests
# linux-io-uring` and `simple`, spliced reads over /dev/fuse (splice_check.sh), the zero-copy
# read checks (zc.sh, zc_read_edges.sh), the read_from_extents checks (extents.sh), abort and
# teardown (teardown.sh), copy_file_range(2) (copy_range.sh), and pjdfstest over io_uring, all
# as root. Prints a PASS/FAIL line per step and fails if any step did.
set -u
target=/work/target/vm
export FUSER_TESTS_IN_DOCKER=true FUSER_TESTS_PREBUILT=$target
cd /work || exit 1
failed=
# step NAME SECONDS COMMAND...: each step has its own budget, about 3x its time in a nested
# guest on a cloud VM (the slowest host measured; pjdfstest took 942 s there, 3 minutes on a
# laptop). Past it the step gets SIGTERM, 30 s later SIGKILL, and fails under its name instead
# of holding the guest, and vm.lock, forever. STEP_TIMEOUT, if set, replaces every budget.
step() {
  name=$1
  case ${2-} in ''|*[!0-9]*) echo "test.sh: step '$name' has no timeout in seconds" >&2; exit 2 ;; esac
  secs=${STEP_TIMEOUT:-$2}; shift 2
  echo "=== $name"
  start=$(date +%s)
  timeout -k 30 "$secs" "$@"
  rc=$?
  case $rc in
    0) result=PASS ;;
    124|137) result="FAIL (timed out after $secs s)"; failed="$failed
  $name (timed out)" ;;
    *) result=FAIL; failed="$failed
  $name" ;;
  esac
  echo "--- $result $name ($(( $(date +%s) - start )) s)"
}
step "probe" 60 /work/vm/guest/probe.sh
step "io_uring smoke" 120 /work/vm/guest/smoke.sh
while read -r exe; do
  step "cargo test $(basename "$exe")" 300 "$exe" -q
done < "$target/tests.list"
# The library's tests with the tokio feature, where an async method starts on the ring thread
while read -r exe; do
  step "cargo test $(basename "$exe") (tokio)" 300 "$exe" -q
done < "$target/tests-tokio.list"
step "fuser-tests linux-io-uring" 600 "$target/release/fuser-tests" linux-io-uring
step "fuser-tests simple" 120 "$target/release/fuser-tests" simple
step "spliced reads over /dev/fuse" 180 /work/vm/guest/splice_check.sh
# Buffer pools exist from Linux 7.3 (FUSE 7.46); the session uses them by default
pools=$(uname -r | awk -F. '{ print ($1 > 7 || ($1 == 7 && $2 >= 3)) ? "Bufpool" : "PerEntry" }')
# The library's session tests again, with every session's pools registered as fixed buffers
if [ "$pools" = Bufpool ]; then
  while read -r exe; do
    step "cargo test $(basename "$exe") (registered pools)" 300 \
      env FUSER_TEST_REGISTER_BUFPOOL=1 "$exe" -q
  done < "$target/tests.list"
fi
# Zero-copy reads and writes need the same kernel
if [ "$pools" = Bufpool ]; then
  step "zero-copy reads and writes (zc_passthrough)" 900 /work/vm/guest/zc.sh
  step "zero-copy reads and writes (async_zc_passthrough)" 900 \
    env ZC_EXAMPLE=async_zc_passthrough /work/vm/guest/zc.sh
  step "zero-copy reads across the end of a file and from a failing one (zc_passthrough)" 300 \
    /work/vm/guest/zc_read_edges.sh
  step "zero-copy reads across the end of a file and from a failing one (async_zc_passthrough)" \
    300 env ZC_EXAMPLE=async_zc_passthrough /work/vm/guest/zc_read_edges.sh
fi
# One reply read from several files, in every mode the kernel has
step "read_from_extents (extents)" 120 /work/vm/guest/extents.sh
# Abort and teardown in every mode, which needs pools and zero-copy too
if [ "$pools" = Bufpool ]; then
  step "abort and teardown (teardown.sh)" 1800 /work/vm/guest/teardown.sh
fi
# copy_file_range(2) of more than 4 GiB in one request, and the fallback without the method
step "copy_file_range (simple, zc_passthrough)" 300 /work/vm/guest/copy_range.sh
if [ "${PJDFS:-1}" != 0 ]; then
  step "pjdfstest over io_uring ($pools)" 2700 env PJDFS_MODE="$pools" /work/vm/guest/pjdfs.sh
  step "pjdfstest over io_uring (PerEntry)" 2700 env PJDFS_MODE=PerEntry \
    PJDFS_ARGS=--no-io-uring-bufpool /work/vm/guest/pjdfs.sh
  if [ "$pools" = Bufpool ]; then
    step "pjdfstest over io_uring (Bufpool, registered)" 2700 env PJDFS_MODE=Bufpool \
      PJDFS_REGISTERED=1 PJDFS_ARGS=--io-uring-register-bufpool /work/vm/guest/pjdfs.sh
  fi
fi
dmesg | grep -E 'WARNING:|BUG:|Oops|Kernel panic|Call Trace|INFO: task .* blocked|corruption' && failed="$failed
  dmesg has a WARNING, BUG, Oops, panic, hung task or corruption"
if [ -n "$failed" ]; then echo "vm_test FAILED:$failed"; exit 1; fi
echo "vm_test passed on $(uname -r)"
