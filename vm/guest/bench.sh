#!/bin/sh
# Guest side of `make vm_bench`: transport-bench on a 1 GiB backing file in guest tmpfs, or on
# ext4 with BENCH_EXT4.
# Arguments are passed to transport-bench; writes /var/out/bench.{txt,tsv}.
set -eu
target=/work/target/vm
backing=/dev/shm/fuser-bench
/work/vm/guest/probe.sh
# BENCH_EXT4=<image>: serve the file from ext4 on a loop device instead of tmpfs. tmpfs has no
# FMODE_NOWAIT, so io_uring hands every fixed read or write of it to a worker thread; ext4 with a
# warm page cache completes them inline. The image (made on the host, e.g. `mke2fs -t ext4 -F
# vm/out/ext4.img 1300M`) is copied into guest memory, so give the guest MEM=5G
if [ -n "${BENCH_EXT4:-}" ]; then
  cp --sparse=always "$BENCH_EXT4" /dev/shm/bench-ext4.img
  loop=$(losetup -f --show /dev/shm/bench-ext4.img)
  mkdir -p /tmp/bench-ext4
  mount -t ext4 "$loop" /tmp/bench-ext4
  backing=/tmp/bench-ext4/fuser-bench
  echo "backing: ext4 on $loop"
fi
mkdir -p "$backing"
dd if=/dev/urandom of="$backing/data" bs=1M count=1024 status=none
# The host samples land in /var/out/host-load.tsv; their clock should match the guest's
sleep 2
if [ -s /var/out/host-load.tsv ]; then
  last=$(tail -n 1 /var/out/host-load.tsv | cut -f 1)
  echo "guest clock minus last host sample: $(( $(date +%s%3N) - last )) ms (sampled at 1 Hz)"
  set -- --host-load /var/out/host-load.tsv "$@"
fi
FUSER_TESTS_PREBUILT=$target "$target/release/fuser-tests" transport-bench \
  --backing-dir "$backing" --raw /var/out/bench.tsv "$@" > /var/out/bench.txt
cat /var/out/bench.txt
