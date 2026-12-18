#!/bin/sh
# Abort and teardown (M8): examples/zc_passthrough torn down while it serves, in every io_uring
# mode (PerEntry, Bufpool, registered pools, ZeroCopy), as root:
#   kill9-read    kill -9 of the server while it holds READs (zero-copied in ZeroCopy)
#   kill9-write   kill -9 of the server while it holds WRITEs (zero-copied in ZeroCopy)
#   umount-load   lazy unmount while readers and writers run
#   fusermount    fusermount3 -u while READs and WRITEs are held: refused as busy, at once;
#                 then -u -z, after which the held requests are answered and the server ends
#   abort-held    the connection aborted through fusectl while READs and WRITEs are held
# After each: the clients ended, no task is left in D state, the mount is gone, the server
# exited (with 0 where it was not killed) and so no ring thread is left, its log has no panic,
# and the kernel logged no splat (KASAN, lockdep, list corruption, sleeping in atomic context,
# hung task, WARNING, BUG). Prints one PASS or FAIL line per mode and case. MODES and CASES
# pick a subset; HOLD_MS (2000) is how long the server holds a request.
set -u
target=${TARGET:-/work/target/vm}
zc=$target/debug/examples/zc_passthrough
work=/tmp/teardown
backing=$work/backing
mnt=$work/mnt
hold=${HOLD_MS:-2000}
modes=${MODES:-PerEntry Bufpool Registered ZeroCopy}
cases=${CASES:-kill9-read kill9-write umount-load fusermount abort-held}
splat='BUG:|WARNING:|Oops|Kernel panic|Call Trace|KASAN|UBSAN|INFO: task .* blocked|possible circular locking|possible recursive locking|inconsistent lock state|list_add corruption|list_del corruption|sleeping function called from invalid context|scheduling while atomic|hung_task'
failed=
results=

rm -rf "$work"
mkdir -p "$backing" "$mnt"
head -c 67108864 /dev/urandom > "$backing/big"
mountpoint -q /sys/fs/fuse/connections || mount -t fusectl none /sys/fs/fuse/connections

flags() {
  case $1 in
    PerEntry) echo --io-uring --no-io-uring-bufpool ;;
    Bufpool) echo --io-uring ;;
    Registered) echo --io-uring --io-uring-register-bufpool ;;
    ZeroCopy) echo --zero-copy ;;
  esac
}

# The mode the session must report: registered pools are Bufpool
want_mode() { [ "$1" = Registered ] && echo Bufpool || echo "$1"; }

mounted() { grep -q " $mnt " /proc/mounts; }

# Waits up to $2 seconds for every pid in $1 to exit; echoes those still alive
wait_pids() {
  left=$1 deadline=$(( $(date +%s) + $2 ))
  while [ -n "$left" ] && [ "$(date +%s)" -lt "$deadline" ]; do
    still=
    for p in $left; do kill -0 "$p" 2>/dev/null && still="$still $p"; done
    left=$still
    [ -n "$left" ] && sleep 0.2
  done
  echo $left
}

readers() {
  pids=
  for i in 1 2; do
    dd if="$mnt/big" of=/dev/null bs=1M 2>/dev/null & pids="$pids $!"
    dd if="$mnt/big" of=/dev/null bs=1M iflag=direct 2>/dev/null & pids="$pids $!"
  done
  echo $pids
}

writers() {
  pids=
  for i in 1 2; do
    dd if=/dev/zero of="$mnt/w$i" bs=1M count=32 oflag=direct 2>/dev/null & pids="$pids $!"
    dd if=/dev/zero of="$mnt/b$i" bs=1M count=32 conv=fsync 2>/dev/null & pids="$pids $!"
  done
  echo $pids
}

# Tasks in D state, other than kernel threads (kthreadd, pid 2, and its children), whose
# writeback of other filesystems may sleep in D at any time
d_state() {
  ps -eo pid=,ppid=,stat=,comm= | awk '$1 != 2 && $2 != 2 && $3 ~ /^D/ { print $1 "/" $4 }' \
    | tr '\n' ' '
}

fusectl_abort() {
  dev=$(awk -v m="$mnt" '$5 == m { print $3 }' /proc/self/mountinfo | tail -1)
  minor=${dev#*:}
  echo 1 > "/sys/fs/fuse/connections/$minor/abort"
}

run_case() {
  mode=$1 case=$2 name="$1 $2"
  log=$work/log-$mode-$case
  why=
  rm -f "$backing"/w* "$backing"/b*
  before=$(dmesg | wc -l)
  case $case in umount-load) h= ;; *) h="--hold-ms $hold" ;; esac
  # shellcheck disable=SC2046 # the flags are words
  RUST_LOG=warn "$zc" --backing "$backing" --max-write 1048576 $(flags "$mode") $h "$mnt" \
    > "$log" 2>&1 &
  server=$!
  i=0
  until mounted; do
    i=$((i + 1))
    if [ $i -gt 100 ] || ! kill -0 $server 2>/dev/null; then
      results="$results
FAIL $name: not mounted"; failed=1; cat "$log"; kill -9 $server 2>/dev/null; return
    fi
    sleep 0.1
  done
  got=$(sed -n 's/^zc_passthrough: io_uring mode \([A-Za-z]*\) .*/\1/p' "$log")
  if [ "$got" != "$(want_mode "$mode")" ]; then
    why="$why mode $got;"
  fi
  killed=
  case $case in
    kill9-read|kill9-write)
      if [ "$case" = kill9-read ]; then clients=$(readers); else clients=$(writers); fi
      sleep 1
      kill -9 $server
      killed=1
      left=$(wait_pids "$clients" 30)
      [ -n "$left" ] && why="$why clients alive 30 s after the kill ($left);"
      timeout 30 umount "$mnt" || why="$why umount of the dead mount failed or hung;"
      ;;
    umount-load)
      clients="$(readers) $(writers)"
      sleep 2
      timeout 30 umount -l "$mnt" || why="$why umount -l failed or hung;"
      left=$(wait_pids "$clients" 120)
      [ -n "$left" ] && why="$why clients alive 120 s after the unmount ($left);"
      ;;
    fusermount)
      clients="$(readers) $(writers)"
      sleep 1
      if timeout 10 fusermount3 -u "$mnt" 2>/dev/null; then
        why="$why fusermount3 -u unmounted a busy mount;"
      elif [ $? = 124 ]; then
        why="$why fusermount3 -u hung;"
      fi
      timeout 10 fusermount3 -u -z "$mnt" || why="$why fusermount3 -u -z failed or hung;"
      left=$(wait_pids "$clients" 120)
      [ -n "$left" ] && why="$why clients alive 120 s after the unmount ($left);"
      ;;
    abort-held)
      clients="$(readers) $(writers)"
      sleep 1
      fusectl_abort || why="$why no fusectl abort file;"
      left=$(wait_pids "$clients" 30)
      [ -n "$left" ] && why="$why clients alive 30 s after the abort ($left);"
      timeout 30 umount "$mnt" || why="$why umount of the aborted mount failed or hung;"
      ;;
  esac
  left=$(wait_pids $server 30)
  if [ -n "$left" ]; then
    threads=$(cat /proc/$server/task/*/comm 2>/dev/null | sort | uniq -c | tr -s ' \n' ' ')
    why="$why server alive 30 s after the teardown, threads:$threads;"
    cat /proc/$server/task/*/stack 2>/dev/null | head -40
    kill -9 $server
  fi
  wait $server 2>/dev/null
  rc=$?
  if [ -z "$killed" ] && [ $rc != 0 ]; then why="$why server exited $rc;"; fi
  for c in $clients; do wait "$c" 2>/dev/null; done
  i=0
  stuck=$(d_state)
  while [ -n "$stuck" ] && [ $i -lt 50 ]; do sleep 0.2; i=$((i + 1)); stuck=$(d_state); done
  [ -n "$stuck" ] && why="$why tasks in D state: $stuck;"
  if mounted; then why="$why still mounted;"; umount -l "$mnt"; fi
  grep -q panicked "$log" && why="$why server panicked;"
  new=$(dmesg | tail -n +$((before + 1)))
  if echo "$new" | grep -qE "$splat"; then
    why="$why kernel splat;"
    echo "$new" | grep -E -A20 "$splat" | head -60
  fi
  if [ -n "$why" ]; then
    results="$results
FAIL $name:$why"
    failed=1
    echo "--- $name server log"; tail -20 "$log"
  else
    results="$results
PASS $name"
  fi
}

for mode in $modes; do
  for case in $cases; do
    echo "=== $mode $case"
    run_case "$mode" "$case"
  done
done
echo "$results"
[ -z "$failed" ]
