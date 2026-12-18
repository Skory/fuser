#!/bin/sh
# Runs the E12 tests per mutant in the mutation worktree; summary in mutants.sum
cd ~/work/fuser-e12-mut || exit 1
export CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=$HOME/work/fuser-e12-mut/target
L=$HOME/work/fuser-e12-logs
: > $L/mutants.sum
names=$(grep -oE '^    "[a-z-]+":' $L/mutants.py | tr -d ' ":')
for m in baseline $names; do
  git checkout -q -- src
  [ $m = baseline ] || python3 $L/mutants.py $m >> $L/mutants.sum || { echo "$m: did not apply" >> $L/mutants.sum; continue; }
  timeout 900 taskset -c 24-47 cargo test -j16 --lib --features io-uring,tokio -- uring::ring::test::a_task \
    uring::ring::test::wakes_that uring::ring::test::tasks_left uring_test::a_method \
    uring_test::a_destroy a_method_from_dev_fuse > $L/mut-$m.log 2>&1
  rc=$?
  res=$(grep -E "^test result" $L/mut-$m.log | tail -1)
  failed=$(grep -E "^    [a-z_:]+$" $L/mut-$m.log | tr -d ' ' | tr '\n' ' ')
  echo "$m: rc=$rc $res | failed: $failed" >> $L/mutants.sum
done
git checkout -q -- src
echo done >> $L/mutants.sum
