#!/bin/sh
# Guest side of `make vm_test`: the io_uring smoke test, the library tests of
# `cargo test --features io-uring` and of the library with tokio too, `fuser-tests
# linux-io-uring` and `simple`, the zero-copy read checks (zc.sh), and pjdfstest over io_uring,
# all as root. Prints a PASS/FAIL line per step and fails if any step did.
set -u
target=/work/target/vm
export FUSER_TESTS_IN_DOCKER=true FUSER_TESTS_PREBUILT=$target
cd /work || exit 1
failed=
# Each step gets STEP_TIMEOUT seconds (900), then SIGTERM and 30 s later SIGKILL, so a hung
# test fails its step instead of holding the guest, and vm.lock, forever
step() {
  name=$1; shift
  echo "=== $name"
  start=$(date +%s)
  timeout -k 30 "${STEP_TIMEOUT:-900}" "$@"
  rc=$?
  case $rc in
    0) result=PASS ;;
    124|137) result="FAIL (timed out after ${STEP_TIMEOUT:-900} s)"; failed="$failed
  $name (timed out)" ;;
    *) result=FAIL; failed="$failed
  $name" ;;
  esac
  echo "--- $result $name ($(( $(date +%s) - start )) s)"
}
/work/vm/guest/probe.sh
step "io_uring smoke" /work/vm/guest/smoke.sh
while read -r exe; do
  step "cargo test $(basename "$exe")" "$exe" -q
done < "$target/tests.list"
# The library's tests with the tokio feature, where an async method starts on the ring thread
while read -r exe; do
  step "cargo test $(basename "$exe") (tokio)" "$exe" -q
done < "$target/tests-tokio.list"
step "fuser-tests linux-io-uring" "$target/release/fuser-tests" linux-io-uring
step "fuser-tests simple" "$target/release/fuser-tests" simple
# Buffer pools exist from Linux 7.3 (FUSE 7.46); the session uses them by default
pools=$(uname -r | awk -F. '{ print ($1 > 7 || ($1 == 7 && $2 >= 3)) ? "Bufpool" : "PerEntry" }')
# The library's session tests again, with every session's pools registered as fixed buffers
if [ "$pools" = Bufpool ]; then
  while read -r exe; do
    step "cargo test $(basename "$exe") (registered pools)" \
      env FUSER_TEST_REGISTER_BUFPOOL=1 "$exe" -q
  done < "$target/tests.list"
fi
# Zero-copy reads and writes need the same kernel
if [ "$pools" = Bufpool ]; then
  step "zero-copy reads and writes (zc_passthrough)" /work/vm/guest/zc.sh
  step "zero-copy reads and writes (async_zc_passthrough)" \
    env ZC_EXAMPLE=async_zc_passthrough /work/vm/guest/zc.sh
fi
if [ "${PJDFS:-1}" != 0 ]; then
  step "pjdfstest over io_uring ($pools)" env PJDFS_MODE="$pools" /work/vm/guest/pjdfs.sh
  step "pjdfstest over io_uring (PerEntry)" env PJDFS_MODE=PerEntry \
    PJDFS_ARGS=--no-io-uring-bufpool /work/vm/guest/pjdfs.sh
  if [ "$pools" = Bufpool ]; then
    step "pjdfstest over io_uring (Bufpool, registered)" env PJDFS_MODE=Bufpool \
      PJDFS_REGISTERED=1 PJDFS_ARGS=--io-uring-register-bufpool /work/vm/guest/pjdfs.sh
  fi
fi
dmesg | grep -E 'WARNING:|BUG:|Oops|Kernel panic|Call Trace' && failed="$failed
  dmesg has a WARNING, BUG, Oops or panic"
if [ -n "$failed" ]; then echo "vm_test FAILED:$failed"; exit 1; fi
echo "vm_test passed on $(uname -r)"
