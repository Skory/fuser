#!/bin/sh
# copy_file_range(2) through fuser (E14), as root. examples/simple keeps its files on an xfs
# loop device, where its own copy is a reflink, and copies a 5 GiB sparse file in one call
# over /dev/fuse, over io_uring, and through the async API over io_uring: each copy must be one
# FUSE_COPY_FILE_RANGE_64 request for the whole length, answered with the whole count, and
# the copy must hold the source's first and last bytes. A copy between offsets past 4 GiB
# follows. Then zc_passthrough, which has no copy_file_range, shows the kernel's fallback:
# one FUSE_COPY_FILE_RANGE_64 and one FUSE_COPY_FILE_RANGE, both answered ENOSYS, then
# none, while the copies still come out right. Needs FUSE 7.45 (the guest's 7.3.9 has 7.46).
set -u
target=${TARGET:-/work/target/vm}
work=${COPY_WORK:-/tmp/copy-range}
here=$(dirname "$0")
failed=

fail() { echo "FAIL: $*"; failed="$failed
  $*"; }

mounted() { awk -v m="$1" '$5 == m { found = 1 } END { exit !found }' /proc/self/mountinfo; }

wait_mounted() {
  for _ in $(seq 100); do mounted "$1" && return 0; sleep 0.1; done
  return 1
}

unmount() {
  umount "$1" 2>/dev/null || umount -l "$1"
  wait "$2" 2>/dev/null
}

rm -rf "$work"
mkdir -p "$work/xfs" "$work/mnt"
truncate -s 32G "$work/xfs.img"
mkfs.xfs -q -m reflink=1 "$work/xfs.img" || { echo "FAIL: mkfs.xfs"; exit 1; }
mount -o loop "$work/xfs.img" "$work/xfs" || { echo "FAIL: mount xfs"; exit 1; }

# simple NAME ARGS...: the large copies through examples/simple
simple() {
  name=$1; shift
  echo "=== simple, $name"
  slug=$(echo "$name" | tr -c 'a-z_\n' _)
  data=$work/xfs/$slug
  log=$work/simple-$slug.log
  mkdir -p "$data"
  "$target/debug/examples/simple" -vvv --data-dir "$data" --mount-point "$work/mnt" "$@" \
    > "$log" 2>&1 &
  pid=$!
  if ! wait_mounted "$work/mnt"; then
    fail "simple, $name: not mounted"; kill "$pid"; wait "$pid"; tail -20 "$log"; return
  fi
  python3 "$here/copy_range_check.py" large "$work/mnt" || fail "simple, $name: copies"
  unmount "$work/mnt" "$pid"
  # The 5 GiB copy is one request for all of it; the second one is 8 KiB between offsets past
  # 4 GiB. No 32-bit request is sent, and nothing was cut short or failed
  large=$(grep -c 'COPY_FILE_RANGE_64 src .*offset: 0 }).*offset: 0 }), len 5368709120 thread=' "$log")
  small=$(grep -c 'COPY_FILE_RANGE_64 src .*offset: 5368700928 }).*offset: 6442450944 }), len 8192 thread=' "$log")
  old=$(grep -c 'COPY_FILE_RANGE src.* thread=' "$log")
  echo "simple, $name: 64-bit copies of 5 GiB $large, of 8 KiB past 4 GiB $small, 32-bit $old"
  [ "$large" = 1 ] && [ "$small" = 1 ] && [ "$old" = 0 ] || fail "simple, $name: requests"
  grep -E ' ERROR | does not fit ' "$log" && fail "simple, $name: errors in the log"
}

simple "/dev/fuse"
simple "io_uring" --io-uring
simple "async, io_uring" --io-uring --async

echo "=== zc_passthrough, no copy_file_range"
backing=$work/xfs/backing
log=$work/zc.log
mkdir -p "$backing"
RUST_LOG=debug "$target/debug/examples/zc_passthrough" --backing "$backing" "$work/mnt" \
  > "$log" 2>&1 &
pid=$!
if wait_mounted "$work/mnt"; then
  python3 "$here/copy_range_check.py" fallback "$work/mnt" || fail "zc_passthrough: copies"
  unmount "$work/mnt" "$pid"
  new=$(grep -c 'COPY_FILE_RANGE_64 src.* thread=' "$log")
  old=$(grep -c 'COPY_FILE_RANGE src.* thread=' "$log")
  echo "zc_passthrough: 64-bit requests $new, 32-bit $old over three copies"
  [ "$new" = 1 ] && [ "$old" = 1 ] || fail "zc_passthrough: one request of each, then none"
else
  fail "zc_passthrough: not mounted"; kill "$pid"; wait "$pid"; tail -20 "$log"
fi

umount "$work/xfs"
rm -rf "$work"
if [ -n "$failed" ]; then echo "copy_range FAILED:$failed"; exit 1; fi
echo "copy_range passed on $(uname -r)"
