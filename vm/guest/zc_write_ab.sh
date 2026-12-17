#!/bin/sh
# Zero-copy writes against plain pools on ext4 (no FOP_BUFFER_WASYNC: io_uring hands every
# buffered WRITE_FIXED to an io-wq worker) and xfs (has it: inline), each on a loop device in
# guest memory. bench_fs as transport-bench runs it, REPS (3) interleaved passes of each write
# workload; CPU from /proc/<pid>/stat; WRITE_FIXED punts counted with bpftrace. Needs
# /var/out/ext4.img (mke2fs on the host) and MEM=5G. ARMS, comma-separated, picks the mounts
# (default zc,pool):
#   zc      zero-copy queues, writes with write_to
#   pool    plain pools (Bufpool)
#   before  zero-copy queues, a filesystem with only `write` as E5 round 1 served it: writable
#           opens keep the flag and the default write_zero_copy bounces every write
#   after   the same filesystem now: zero_copy_writes is false, so writes are copied
set -eu
target=/work/target/vm
reps=${REPS:-3}
arms=$(echo "${ARMS:-zc,pool}" | tr , ' ')
arm_flags() {
  case $1 in
    zc) echo --io-uring-zero-copy ;;
    pool) echo ;;
    before) echo --io-uring-zero-copy --bounce-writes ;;
    after) echo --io-uring-zero-copy --bounce-writes --no-zero-copy-writes ;;
    *) echo "unknown arm $1" >&2; exit 2 ;;
  esac
}
mkdir -p /dev/shm/zw /tmp/zw-ext4 /tmp/zw-xfs
cp --sparse=always /var/out/ext4.img /dev/shm/zw/ext4.img
truncate -s 800M /dev/shm/zw/xfs.img
mkfs.xfs -q /dev/shm/zw/xfs.img
mount -t ext4 "$(losetup -f --show /dev/shm/zw/ext4.img)" /tmp/zw-ext4
mount -t xfs "$(losetup -f --show /dev/shm/zw/xfs.img)" /tmp/zw-xfs
ticks() { awk '{ print $14 + $15 }' "/proc/$1/stat"; }
for fs in ext4 xfs; do
  file=/tmp/zw-$fs/data
  dd if=/dev/zero of="$file" bs=1M count=512 status=none
  for m in $arms; do
    extra=$(arm_flags "$m")
    mkdir -p "/tmp/zw-$m"
    "$target/release/examples/bench_fs" "/tmp/zw-$m" --n-threads 4 --io-uring $extra --cached \
      --backing "$file" --max-write=1048576 > "/tmp/zw-$m.log" 2>&1 &
    eval "pid_$m=$!"
    until grep -q " /tmp/zw-$m " /proc/mounts; do sleep 0.1; done
  done
  for rep in $(seq "$reps"); do
    for args in "--rw=randwrite --bs=4k --direct=1" "--rw=write --bs=4k --direct=0" \
        "--rw=write --bs=1M --direct=1" "--rw=write --bs=1M --direct=0"; do
      for m in $arms; do
        eval "pid=\$pid_$m"
        before=$(ticks "$pid")
        out=$(fio --name=ab --filename="/tmp/zw-$m/data" --ioengine=sync --thread \
          --group_reporting --size=512M --runtime=4 --time_based $args \
          --output-format=terse --terse-version=3)
        after=$(ticks "$pid")
        kib=$(echo "$out" | cut -d';' -f47); bw=$(echo "$out" | cut -d';' -f48)
        echo "$fs rep $rep $m [$args] write KiB/s $bw cpu_s_per_GiB $(echo "$after $before $kib" | awk '{ printf "%.3f", ($1 - $2) / 100 / ($3 / 1048576) }')"
      done
    done
  done
  for m in $arms; do
    echo "=== $fs $m: io-wq punts per WRITE_FIXED during 4k direct random writes"
    bpftrace -q -e '
      tracepoint:io_uring:io_uring_submit_req /args->opcode == 5/ { @write_fixed = count(); }
      tracepoint:io_uring:io_uring_queue_async_work /args->opcode == 5/ { @punted = count(); }
      interval:s:4 { exit(); }' &
    bt=$!; sleep 1
    fio --name=pt --filename="/tmp/zw-$m/data" --ioengine=sync --size=512M --runtime=2 \
      --time_based --rw=randwrite --bs=4k --direct=1 --output=/dev/null
    wait $bt || true
  done
  for m in $arms; do umount "/tmp/zw-$m"; done
  sleep 1
  for m in $arms; do echo "$fs $m: $(grep "bench_fs:" "/tmp/zw-$m.log" || true)"; done
done
umount /tmp/zw-ext4 /tmp/zw-xfs
