#!/bin/sh
# Mounts the hello example over io_uring, reads its file and unmounts; fails unless the rings
# served the read. Prints the INIT flags the kernel offered (bit 43 is
# FUSE_HAS_IO_URING_BUFPOOL, new in 7.3).
set -u
exe=/work/target/vm/debug/examples/hello
mnt=$(mktemp -d)
log=$(mktemp)
RUST_LOG=debug "$exe" "$mnt" --io-uring > "$log" 2>&1 &
pid=$!
i=0
while ! mountpoint -q "$mnt" && [ $i -lt 50 ]; do sleep 0.1; i=$((i + 1)); done
content=$(timeout 10 cat "$mnt/hello.txt")
umount "$mnt"
wait $pid
status=$?
grep -m 3 -E 'INIT|io_uring: ring' "$log"
ok=1
[ "$content" = "Hello World!" ] || { echo "smoke: read '$content'"; ok=0; }
[ $status -eq 0 ] || { echo "smoke: server exit $status"; ok=0; }
grep -q 'io_uring: ring [0-9]* registered' "$log" || { echo "smoke: no ring registered"; ok=0; }
grep -q ' READ .*thread=fuser-ring-' "$log" || { echo "smoke: read not served by a ring"; ok=0; }
if [ $ok -eq 0 ]; then cat "$log"; exit 1; fi
echo "smoke: hello.txt read over io_uring"
