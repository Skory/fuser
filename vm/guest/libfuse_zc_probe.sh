#!/bin/sh
# Runs the libfuse zero-copy draft (jk/zero_copy_v7, /opt/libfuse-zc) with libfuse debug output
# and one read, to show whether it serves on this kernel. On 7.3.9 it answers three requests,
# then gets "Received invalid commit_id=0" CQEs and aborts (SIGABRT).
mkdir -p /tmp/src /tmp/mnt; head -c 3000 /dev/urandom > /tmp/src/f
P=/opt/libfuse-zc/build/example/passthrough_hp
timeout 10 $P --foreground --debug-fuse --nocache --nopassthrough -o io_uring -o io_uring_zero_copy -o io_uring_q_depth=8 /tmp/src /tmp/mnt > /tmp/log 2>&1 &
sleep 2; cat /tmp/mnt/f > /dev/null; umount /tmp/mnt; wait
grep -v "^ *$" /tmp/log | head -60
