#!/bin/sh
# The edges of zero-copied reads through examples/zc_passthrough in ZeroCopy, as root: reads
# that straddle the end of a file come back short with the backing bytes, and a backing read
# that fails with EIO reaches the reader as EIO, buffered and O_DIRECT.
# ZC_EXAMPLE=async_zc_passthrough runs the same checks on the AsyncFilesystem example. Fails on
# any difference.
set -u
target=${TARGET:-/work/target/vm}
example=${ZC_EXAMPLE:-zc_passthrough}
zc=$target/debug/examples/$example
work=/tmp/zc-edges
log=$work/log
failed=

fail() { echo "FAIL: $*"; failed="$failed
  $*"; }

# serve NAME BACKING: mounts the example over BACKING at $work/mnt
serve() {
  RUST_LOG=warn "$zc" --backing "$2" --zero-copy --n-threads 2 \
    "$work/mnt" > "$log.$1" 2>&1 &
  pid=$!
  i=0
  until grep -q " $work/mnt " /proc/mounts; do
    i=$((i + 1))
    if [ $i -gt 100 ] || ! kill -0 $pid 2>/dev/null; then
      fail "$1: not mounted"; cat "$log.$1"; return 1
    fi
    sleep 0.1
  done
}

# unserve NAME: unmounts, then checks the mode and that no error was logged
unserve() {
  umount "$work/mnt"
  wait $pid || fail "$1: $example exited $?"
  grep -q "io_uring mode ZeroCopy " "$log.$1" || fail "$1: not in mode ZeroCopy"
  if grep "ERROR" "$log.$1"; then fail "$1: errors logged"; fi
}

rm -rf "$work"
mkdir -p "$work/backing" "$work/mnt"

# Across the end of the file: every read of 2 pages or 1 MiB from just before the end
for size in 1 4095 4097 1048577; do
  head -c "$size" /dev/urandom > "$work/backing/f$size"
done
if serve eof "$work/backing"; then
  python3 - "$work/backing" "$work/mnt" <<'EOF' || fail "eof: reads across the end"
import mmap, os, sys
backing, mnt = sys.argv[1:]
for name in sorted(os.listdir(backing)):
    want = open(os.path.join(backing, name), "rb").read()
    for flags, label in ((0, "buffered"), (os.O_DIRECT, "O_DIRECT")):
        for length in (8192, 1 << 20):
            # O_DIRECT needs page-aligned offsets; the buffered reads start 1 byte in
            start = max(0, (len(want) - 1) // 4096 * 4096 - 4096) if flags else max(0, len(want) - 100)
            buf = mmap.mmap(-1, length)
            fd = os.open(os.path.join(mnt, name), os.O_RDONLY | flags)
            try:
                n = os.preadv(fd, [buf], start)
            finally:
                os.close(fd)
            if n != len(want) - start or buf[:n] != want[start:]:
                print(f"FAIL: {name} {label} pread({length}, {start}): {n} bytes, wanted {len(want) - start}")
                sys.exit(1)
            print(f"ok {name} {label} pread({length}, {start}) = {n}")
EOF
  unserve eof
fi

# EIO from the backing file: ext4 on a device-mapper device whose table is swapped for the
# error target once the file is written and its pages dropped, so its next read fails. Only
# the file's own pages are dropped: the inode stays cached, so lookup and open still work
modprobe dm-mod 2>/dev/null
truncate -s 64M /dev/shm/zc-edges.img
loop=$(losetup -f --show /dev/shm/zc-edges.img)
sectors=$((64 * 2048))
dmsetup create zc-edges --table "0 $sectors linear $loop 0" || fail "eio: dmsetup create"
mkfs.ext4 -q -F /dev/mapper/zc-edges
mkdir -p "$work/eio"
mount -t ext4 /dev/mapper/zc-edges "$work/eio"
head -c 1048576 /dev/urandom > "$work/eio/bad"
sync
mount -o remount,ro "$work/eio"
python3 -c 'import os, sys; fd = os.open(sys.argv[1], os.O_RDONLY); os.fsync(fd)
os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)' "$work/eio/bad"
dmsetup suspend zc-edges && dmsetup reload zc-edges --table "0 $sectors error" && dmsetup resume zc-edges ||
  fail "eio: swapping in the error table"
if serve eio "$work/eio"; then
  python3 - "$work/mnt/bad" <<'EOF' || fail "eio: the reader did not get EIO"
import errno, mmap, os, sys
path = sys.argv[1]
for flags, label in ((0, "buffered"), (os.O_DIRECT, "O_DIRECT")):
    buf = mmap.mmap(-1, 131072)
    fd = os.open(path, os.O_RDONLY | flags)
    try:
        n = os.preadv(fd, [buf], 0)
        print(f"FAIL: {label} read of a failing backing file returned {n} bytes")
        sys.exit(1)
    except OSError as e:
        if e.errno != errno.EIO:
            print(f"FAIL: {label} read got {errno.errorcode.get(e.errno, e.errno)}, not EIO")
            sys.exit(1)
        print(f"ok {label} read: EIO")
    finally:
        os.close(fd)
EOF
  unserve eio
fi
umount "$work/eio"
dmsetup remove zc-edges
losetup -d "$loop"
rm -f /dev/shm/zc-edges.img

if dmesg | grep -E 'WARNING:|BUG:|Oops|Kernel panic|Call Trace'; then
  fail "dmesg has a WARNING, BUG, Oops or panic"
fi
if [ -n "$failed" ]; then echo "zc_read_edges FAILED:$failed"; exit 1; fi
echo "zc_read_edges passed on $(uname -r)"
