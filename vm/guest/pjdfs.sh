#!/bin/sh
# pjdfstest on the simple example over io_uring, as `make pjdfs_tests_uring` does in Docker
# on the host kernel. Fails if any test fails, the session fell back to /dev/fuse, or its
# io_uring mode is not PJDFS_MODE when that is set, or its pools are not registered when
# PJDFS_REGISTERED=1. PJDFS_ARGS go to the simple example.
set -u
exe=/work/target/vm/debug/examples/simple
data=$(mktemp -d)
mnt=$(mktemp -d)
log=/tmp/pjdfs-mount.log
RUST_BACKTRACE=1 "$exe" -vvv --suid --data-dir "$data" --mount-point "$mnt" --io-uring \
  ${PJDFS_ARGS:-} > "$log" 2>&1 &
pid=$!
i=0
while ! mountpoint -q "$mnt" && [ $i -lt 50 ]; do sleep 0.1; i=$((i + 1)); done
timeout 30 stat "$mnt" > /dev/null
if ! grep -q 'io_uring: ring [0-9]* registered' "$log"; then
  echo "pjdfs: the session is not on io_uring"; tail -20 "$log"; kill $pid; exit 1
fi
mode=$(grep -o 'io_uring: mode [A-Za-z]*' "$log" | head -n 1 | cut -d' ' -f3)
echo "pjdfs: io_uring mode $mode"
if [ -n "${PJDFS_MODE:-}" ] && [ "$mode" != "$PJDFS_MODE" ]; then
  echo "pjdfs: expected mode $PJDFS_MODE"; kill $pid; exit 1
fi
if [ "${PJDFS_REGISTERED:-0}" = 1 ]; then
  if ! grep -q 'io_uring: mode .*registered: true' "$log"; then
    echo "pjdfs: the pools are not registered"; kill $pid; exit 1
  fi
  echo "pjdfs: registered pools"
fi
cd "$mnt" && prove -rf /opt/pjdfstest/tests > /tmp/pjdfs.log 2>&1
status=$?
cd /
tail -5 /tmp/pjdfs.log
grep -E '^/opt/pjdfstest/tests/.*(Failed|Wstat)' /tmp/pjdfs.log | head -20
umount "$mnt"
wait $pid
exit $status
