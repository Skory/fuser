#!/bin/sh
# Guest side of `make vm_test`: the io_uring smoke test, the library tests of
# `cargo test --features io-uring`, `fuser-tests linux-io-uring` and `simple`, and pjdfstest
# over io_uring, all as root. Prints a PASS/FAIL line per step and fails if any step did.
set -u
target=/work/target/vm
export FUSER_TESTS_IN_DOCKER=true FUSER_TESTS_PREBUILT=$target
cd /work || exit 1
failed=
step() {
  name=$1; shift
  echo "=== $name"
  start=$(date +%s)
  if "$@"; then result=PASS; else result=FAIL; failed="$failed
  $name"; fi
  echo "--- $result $name ($(( $(date +%s) - start )) s)"
}
/work/vm/guest/probe.sh
step "io_uring smoke" /work/vm/guest/smoke.sh
while read -r exe; do
  step "cargo test $(basename "$exe")" "$exe" -q
done < "$target/tests.list"
step "fuser-tests linux-io-uring" "$target/release/fuser-tests" linux-io-uring
step "fuser-tests simple" "$target/release/fuser-tests" simple
[ "${PJDFS:-1}" = 0 ] || step "pjdfstest over io_uring" /work/vm/guest/pjdfs.sh
dmesg | grep -E 'WARNING:|BUG:|Oops|Kernel panic|Call Trace' && failed="$failed
  dmesg has a WARNING, BUG, Oops or panic"
if [ -n "$failed" ]; then echo "vm_test FAILED:$failed"; exit 1; fi
echo "vm_test passed on $(uname -r)"
