#!/bin/sh
# User-space cost of the same binaries under this guest kernel
uname -r
grep -r . /sys/devices/system/cpu/vulnerabilities/ | sed 's|.*/||'
cat /proc/cmdline
cat /sys/kernel/mm/transparent_hugepage/enabled
for i in 1 2; do /work/target/e6e2-probe/release/logbench; done
t=/work/target/e6e2-probe/release/deps/fuser-a5feb5291ac31442
for i in 1 2; do $t --ignored --exact uring::ring::test::ring_path_cost --nocapture 2>&1 | grep 'ring path' | tail -n 2; done
cd /tmp
perf record -q -F 5000 -o /tmp/rpc.data $t --ignored --exact uring::ring::test::ring_path_cost --nocapture > /dev/null 2>&1
perf report -i /tmp/rpc.data --no-children --sort symbol --stdio 2>/dev/null | grep '%' | head -25
