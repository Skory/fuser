#!/bin/sh
# ReplyData::read_from_extents (M6): mounts examples/extents with files that each join three
# chunk files and checks every reader against the chunks (extents_check.py): buffered,
# O_DIRECT and mmap reads, and preads around every chunk boundary, for chunks of 0, 1, 4095,
# 4096, 4097 and 1 MiB + 1 bytes, plus a file whose middle chunk ends early, where a read
# must return the bytes before the gap. The same checks run in every mode the kernel offers:
# ZeroCopy (root, Linux 7.3), Bufpool (7.3), PerEntry and /dev/fuse; and as nobody, where a
# zero-copy request falls back to Bufpool. As root the script mounts with the example
# directly; as any other user (the host) only the modes a user can mount run, through
# fusermount3. Fails on any difference, a wrong mode or count, an error in the log, and a
# WARNING or BUG in dmesg (when readable). EXTENTS_RUNS limits the runs (all by default).
# As root on Linux 7.3, the midchain-* runs hold a zero-copied read with its extents in flight
# at once: the middle chunk is a FIFO with an idle writer, so its read waits while the others
# are done. midchain-late then writes the FIFO's bytes and the read must return all three
# chunks in order; midchain-kill9 kills the server and midchain-abort aborts the connection
# through fusectl (then closes the FIFO, so its read ends). After each the reader has ended,
# the mount is gone and no task is left in D state.
set -u
target=${TARGET:-/work/target/vm}
ex=$target/debug/examples/extents
here=$(dirname "$0")
work=${EXTENTS_WORK:-/tmp/extents}
chunks=$work/chunks
mnt=$work/mnt
log=$work/log
failed=

fail() { echo "FAIL: $*"; failed="$failed
  $*"; }

rm -rf "$work"
mkdir -p "$chunks" "$mnt"
for size in 0 1 4095 4096 4097 1048577 10; do
  for copy in a b c; do
    head -c "$size" /dev/urandom > "$chunks/$copy$size"
  done
done
joins="
j0=$chunks/a4095,$chunks/b1,$chunks/c4097
j1=$chunks/a4096,$chunks/b4096,$chunks/c4096
j2=$chunks/a1048577,$chunks/b0,$chunks/c4097
j3=$chunks/a1,$chunks/b1048577,$chunks/c4095
j4=$chunks/a0,$chunks/b0,$chunks/c1
j5=$chunks/a4097,$chunks/b1048577,$chunks/c1
j6=$chunks/a1048577,$chunks/b1048577,$chunks/c1048577
empty=$chunks/a0,$chunks/b0,$chunks/c0
gap=$chunks/a4097,$chunks/b10:4096,$chunks/c4096
gapbig=$chunks/a1048577,$chunks/b4095:1048577,$chunks/c1
"
chmod -R a+rX "$work"
me=$(id -u)
[ "$me" = 0 ] && chown nobody "$mnt"

as_user() {
  if [ "$1" = "$(id -un)" ]; then shift; "$@"; else shift; setpriv --reuid=65534 --regid=65534 --clear-groups "$@"; fi
}

# run NAME USER MODE ARGS...: mount, check, unmount, and match the log
run() {
  name=$1 user=$2 mode=$3; shift 3
  echo "=== $name: $user, $*"
  : > "$log"; chmod a+w "$log"
  set -- "$@" "$mnt"
  for j in $joins; do set -- --join "$j" "$@"; done
  as_user "$user" env RUST_LOG=warn "$ex" "$@" >> "$log" 2>&1 &
  pid=$!
  i=0
  until grep -q " $mnt " /proc/mounts; do
    i=$((i + 1))
    if [ $i -gt 100 ] || ! kill -0 $pid 2>/dev/null; then
      fail "$name: not mounted"; cat "$log"; return
    fi
    sleep 0.1
  done
  # shellcheck disable=SC2086
  as_user "$user" python3 "$here/extents_check.py" "$mnt" $joins || fail "$name: extents_check"
  if [ "$me" = 0 ] && [ "$user" = root ]; then umount "$mnt"; else as_user "$user" fusermount3 -u "$mnt"; fi
  wait $pid || fail "$name: extents exited $?"
  cat "$log"
  grep -q "io_uring mode $mode " "$log" || fail "$name: not in mode $mode"
  counts=$(sed -n 's/^extents: \([0-9]*\) reads, \([0-9]*\) zero-copied$/\1 \2/p' "$log")
  set -- $counts
  reads=${1:-0} zero=${2:-0}
  [ "$reads" -gt 0 ] || fail "$name: no reads counted"
  case $mode in
    ZeroCopy) [ "$zero" -eq "$reads" ] || fail "$name: $zero of $reads reads zero-copied" ;;
    *) [ "$zero" -eq 0 ] || fail "$name: $zero reads zero-copied in mode $mode" ;;
  esac
  if grep -q "ERROR" "$log"; then fail "$name: errors logged"; fi
}

want() { [ -z "${EXTENTS_RUNS:-}" ] || echo " $EXTENTS_RUNS " | grep -q " $1 "; }

d_state() {
  ps -eo pid=,ppid=,stat=,comm= | awk '$1 != 2 && $2 != 2 && $3 ~ /^D/ { print $1 "/" $4 }' \
    | tr '\n' ' '
}

# Waits up to $2 seconds for pid $1 to exit; fails when it does not
ends_within() {
  i=0
  while kill -0 "$1" 2>/dev/null; do
    i=$((i + 1))
    [ $i -gt $(($2 * 10)) ] && return 1
    sleep 0.1
  done
}

# midchain CASE: a zero-copied read whose middle extent waits on a FIFO, then CASE
midchain() {
  name=midchain-$1
  echo "=== $name"
  fifo=$work/fifo
  out=$work/midchain.out
  rm -f "$fifo" "$out"
  mkfifo "$fifo"
  exec 9<>"$fifo"
  : > "$log"
  RUST_LOG=warn "$ex" --io-uring-zero-copy --n-threads 1 \
    --join "held=$chunks/a4096,$fifo:4096,$chunks/c4096" "$mnt" >> "$log" 2>&1 9>&- &
  pid=$!
  i=0
  until grep -q " $mnt " /proc/self/mountinfo; do
    i=$((i + 1))
    if [ $i -gt 100 ] || ! kill -0 $pid 2>/dev/null; then
      fail "$name: not mounted"; cat "$log"; exec 9>&-; return
    fi
    sleep 0.1
  done
  dd if="$mnt/held" of="$out" bs=12288 count=1 iflag=direct status=none 9>&- &
  reader=$!
  sleep 1
  kill -0 $reader 2>/dev/null || fail "$name: the read did not wait for the FIFO"
  case $1 in
    late)
      head -c 4096 "$chunks/b4096" >&9
      ends_within $reader 10 || fail "$name: the read did not end after the FIFO's bytes"
      wait $reader || fail "$name: the read failed"
      cat "$chunks/a4096" "$chunks/b4096" "$chunks/c4096" | cmp - "$out" ||
        fail "$name: wrong bytes"
      umount "$mnt"
      ;;
    kill9)
      kill -9 $pid
      ends_within $reader 30 || fail "$name: the read did not end after the kill"
      timeout 30 umount "$mnt" || fail "$name: umount of the dead mount failed or hung"
      ;;
    abort)
      dev=$(awk -v m="$mnt" '$5 == m { print $3 }' /proc/self/mountinfo | tail -1)
      mountpoint -q /sys/fs/fuse/connections || mount -t fusectl none /sys/fs/fuse/connections
      echo 1 > "/sys/fs/fuse/connections/${dev#*:}/abort" || fail "$name: no fusectl abort"
      ends_within $reader 30 || fail "$name: the read did not end after the abort"
      # The FIFO's read is still in flight; its end lets the ring finish
      exec 9>&-
      timeout 30 umount "$mnt" || fail "$name: umount of the aborted mount failed or hung"
      ;;
  esac
  exec 9>&- 2>/dev/null
  ends_within $pid 30 || { fail "$name: server alive 30 s after the teardown"; kill -9 $pid; }
  wait $pid 2>/dev/null
  wait $reader 2>/dev/null
  # One list, taken once per pass, is both the check and the message
  i=0
  stuck=$(d_state)
  while [ -n "$stuck" ] && [ $i -lt 50 ]; do sleep 0.2; i=$((i + 1)); stuck=$(d_state); done
  if [ -n "$stuck" ]; then
    fail "$name: tasks in D state: $stuck"
    for task in $stuck; do
      echo "--- /proc/${task%%/*}/stack ($task)"
      cat "/proc/${task%%/*}/stack" 2>/dev/null
    done
  fi
  if grep -q " $mnt " /proc/self/mountinfo; then fail "$name: still mounted"; umount -l "$mnt"; fi
  if grep -q panicked "$log"; then fail "$name: server panicked"; cat "$log"; fi
}

# Buffer pools, and with them zero-copy, exist from Linux 7.3
pools=$(uname -r | awk -F. '{ print ($1 > 7 || ($1 == 7 && $2 >= 3)) ? 1 : 0 }')
if [ "$me" = 0 ]; then
  if [ "$pools" = 1 ]; then
    want zc4 && run zc4 root ZeroCopy --io-uring-zero-copy --n-threads 4
    want zc1 && run zc1 root ZeroCopy --io-uring-zero-copy --n-threads 1
    # The adaptive routes (Config::io_uring_zero_copy_adaptive): the chunks are on tmpfs, so
    # each read's first extent goes through the entry's pipe and the rest read direct
    want zc4-adaptive && run zc4-adaptive root ZeroCopy --io-uring-zero-copy \
      --io-uring-zero-copy-adaptive --n-threads 4
    want zc4-reg && run zc4-reg root ZeroCopy --io-uring-zero-copy --io-uring-register-bufpool \
      --n-threads 4
    want pool && run pool root Bufpool --io-uring --n-threads 4
    for c in late kill9 abort; do want "midchain-$c" && midchain "$c"; done
    if want user; then
      run user nobody Bufpool --io-uring-zero-copy --n-threads 4
      grep -q "zero-copy needs CAP_SYS_ADMIN" "$log" || fail "user: no CAP_SYS_ADMIN warning"
    fi
  fi
  want entry && run entry root PerEntry --io-uring --no-io-uring-bufpool --n-threads 4
  want dev && run dev root Off --n-threads 4
else
  [ "$pools" = 1 ] && want pool && run pool "$(id -un)" Bufpool --io-uring --n-threads 4
  want entry && run entry "$(id -un)" PerEntry --io-uring --no-io-uring-bufpool --n-threads 4
  want dev && run dev "$(id -un)" Off --n-threads 4
fi

if dmesg 2>/dev/null | grep -E 'WARNING:|BUG:|Oops|Kernel panic|Call Trace'; then
  fail "dmesg has a WARNING, BUG, Oops or panic"
fi
rm -rf "$work"
if [ -n "$failed" ]; then echo "extents FAILED:$failed"; exit 1; fi
echo "extents passed on $(uname -r)"
