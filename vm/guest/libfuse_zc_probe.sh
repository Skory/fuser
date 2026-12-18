#!/bin/sh
# Checks that the libfuse zero-copy draft (/opt/libfuse-zc, jk/zero_copy_v7 with
# vm/libfuse/patch_libfuse_zc.py) serves zero-copied reads and writes with the right bytes and
# exits cleanly at unmount. Its source is on tmpfs (/dev/shm), not the guest's overlayfs /tmp:
# passthrough_hp hides files whose st_dev differs from the source root's ("Mountpoints in the
# source directory tree will be hidden") and answers ENOTSUP, and overlayfs gives files and
# directories different st_dev.
set -u
P=${1:-/opt/libfuse-zc/build/example/passthrough_hp}
src=/dev/shm/lzc-src mnt=/tmp/lzc-mnt
mkdir -p "$src" "$mnt"
head -c 3000 /dev/urandom > "$src/small"
dd if=/dev/urandom of="$src/big" bs=1M count=64 status=none
# timeout: a hung server must not hold the guest (and a caller's VM_LOCK)
timeout 120 $P --foreground --nocache --nopassthrough --backing-buffered --max-write=1048576 \
  -o io_uring -o io_uring_zero_copy -o io_uring_q_depth=8 "$src" "$mnt" > /tmp/lzc.log 2>&1 &
pid=$!
i=0
until grep -q " $mnt " /proc/mounts; do
  i=$((i + 1))
  if [ $i -gt 100 ] || ! kill -0 $pid 2>/dev/null; then
    echo "FAIL: not mounted"; cat /tmp/lzc.log; exit 1
  fi
  sleep 0.1
done
sleep 0.5
echo "registered buffers: $(cat /proc/$pid/fdinfo/* 2>/dev/null | awk '/^UserBufs:/ { n += $2 } END { print n + 0 }')"
ok() { if "$@" > /dev/null 2>&1; then echo "ok: $label"; else echo "FAIL: $label"; fi; }
label="small buffered read" ok cmp "$mnt/small" "$src/small"
label="64M buffered read" ok cmp "$mnt/big" "$src/big"
check_direct() { dd if="$mnt/big" bs=1M iflag=direct status=none | cmp - "$src/big"; }
label="64M O_DIRECT read" ok check_direct
dd if=/dev/urandom of=/tmp/lzc-w bs=1M count=16 status=none
write_direct() {
  dd if=/tmp/lzc-w of="$mnt/big" bs=1M oflag=direct conv=notrunc status=none &&
    cmp -n 16777216 /tmp/lzc-w "$src/big"
}
label="16M O_DIRECT write" ok write_direct
echo "server alive before unmount: $(kill -0 $pid 2>/dev/null && echo yes || echo no)"
umount "$mnt"
wait $pid
echo "server exit status: $?"
grep -v '^ *$' /tmp/lzc.log | sort | uniq -c | head -10
dmesg | grep -E 'BUG:|WARNING:' | tail -5
rm -rf "$src"
