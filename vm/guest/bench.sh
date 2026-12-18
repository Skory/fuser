#!/bin/sh
# Guest side of `make vm_bench`: transport-bench on a 1 GiB backing file in guest tmpfs, on
# ext4 in guest memory with BENCH_EXT4, or on a real disk with BENCH_DISK.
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
# BENCH_DISK=<device> BENCH_FS=ext4|xfs: make a fresh filesystem on a virtio disk (vm.sh
# DISKS, the host page cache bypassed) and serve the file from it, so a cold run reads the
# host's device
if [ -n "${BENCH_DISK:-}" ]; then
  fs=${BENCH_FS:-ext4}
  case $fs in
    # Inode tables and journal zeroed now, not by a background thread during the runs
    ext4) mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 "$BENCH_DISK" ;;
    xfs) mkfs.xfs -q -f "$BENCH_DISK" ;;
    *) echo "unknown BENCH_FS $fs"; exit 2 ;;
  esac
  mkdir -p /tmp/bench-disk
  mount -t "$fs" "$BENCH_DISK" /tmp/bench-disk
  backing=/tmp/bench-disk/fuser-bench
  # Writes rewrite the same 1 GiB, so the backing file's dirty pages stay in memory and the
  # write rows measure the transport rather than the host disk: no writeback before 2.5 GiB
  # of dirty data (of 5) and none for age. A read run after a write then finds dirty pages
  # cached, which is why the cold runs are read-only
  sysctl -q -w vm.dirty_background_ratio=50 vm.dirty_ratio=60 \
    vm.dirty_expire_centisecs=360000 vm.dirty_writeback_centisecs=0
  dev=$(basename "$BENCH_DISK")
  echo "backing: $fs on $BENCH_DISK ($(($(cat /sys/block/$dev/size) / 2048)) MiB, scheduler" \
    "$(cat /sys/block/$dev/queue/scheduler)), $(grep " /tmp/bench-disk " /proc/mounts)"
fi
mkdir -p "$backing"
dd if=/dev/urandom of="$backing/data" bs=1M count=1024 status=none conv=fsync
# The disk's own O_DIRECT sequential read rate on the written file, the ceiling a cold
# O_DIRECT row (P9) can reach: fio as the rows run it, 1 and 4 jobs, 5 s each
if [ -n "${BENCH_DISK:-}" ]; then
  for jobs in 1 4; do
    fio --name=disk --filename="$backing/data" --readonly --rw=read --bs=1M --direct=1 \
      --ioengine=sync --numjobs=$jobs --size=$((1024 / jobs))M \
      --offset_increment=$((1024 / jobs))M --time_based --runtime=5 --thread \
      --group_reporting --output-format=terse --terse-version=3 |
      awk -F';' -v j=$jobs '$1 == 3 { printf "disk O_DIRECT 1M sequential read x%d: %.0f MB/s\n", j, $7 * 1.024 / 1000 }'
  done | tee /var/out/disk-rate.txt
fi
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
