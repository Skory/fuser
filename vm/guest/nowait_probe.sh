#!/bin/sh
# Runs probe/nowait_probe.c (built here) on a file on tmpfs, ext4 and xfs, counting with
# bpftrace the operations io_uring hands to io-wq, by opcode (4 READ_FIXED, 5 WRITE_FIXED).
set -eu
cc -O2 -o /tmp/nowait_probe /work/vm/guest/probe/nowait_probe.c -luring
for fs in ext4 xfs; do
  dd if=/dev/zero of=/dev/shm/$fs.img bs=1M count=300 status=none
  mkfs.$fs -q /dev/shm/$fs.img
  mkdir -p /tmp/$fs && mount -o loop /dev/shm/$fs.img /tmp/$fs
done
bpftrace -q -e 'tracepoint:io_uring:io_uring_queue_async_work /comm == "nowait_probe"/ { printf("  punted opcode %d\n", args.opcode); }' &
bt=$!; sleep 3
for dir in /dev/shm /tmp/ext4 /tmp/xfs; do
  for size in 4096 1048576; do
    echo "== $dir size $size"; /tmp/nowait_probe $dir/probe $size; sleep 0.2
  done
done
sleep 1; kill -INT $bt; wait $bt || true
