#!/bin/sh
# Zero-copy against plain pools on two backing filesystems: tmpfs (no FMODE_NOWAIT, so every
# READ_FIXED goes to an io-wq worker) and ext4 on a loop device with a warm page cache (reads
# complete inline). bench_fs as transport-bench runs it, REPS (3) interleaved passes of each
# read workload, without dropping caches (direct reads bypass the mount's page cache). Server
# CPU is utime + stime of /proc/<pid>/stat, which keeps the time of exited io-wq workers.
# The ext4 image comes from the host, since the image has no mkfs.ext4:
#   d=$(mktemp -d); head -c $((512 << 20)) /dev/urandom > "$d/data"
#   mke2fs -q -t ext4 -d "$d" -F vm/out/e4.img 700M; rm -r "$d"
set -eu
target=/work/target/vm
reps=${REPS:-3}
mkdir -p /dev/shm/zbab /tmp/zbab-ext4
cp /var/out/e4.img /dev/shm/zbab/e4.img
loop=$(losetup -f --show /dev/shm/zbab/e4.img)
mount -t ext4 "$loop" /tmp/zbab-ext4
dd if=/dev/urandom of=/dev/shm/zbab/data bs=1M count=512 status=none
cat /tmp/zbab-ext4/data /dev/shm/zbab/data > /dev/null
ticks() { awk '{ print $14 + $15 }' "/proc/$1/stat"; }
for backing in tmpfs ext4; do
  case $backing in tmpfs) file=/dev/shm/zbab/data ;; ext4) file=/tmp/zbab-ext4/data ;; esac
  pids=
  for m in zc pool; do
    extra=; [ $m = zc ] && extra=--io-uring-zero-copy
    mkdir -p "/tmp/zbab-$m"
    "$target/release/examples/bench_fs" "/tmp/zbab-$m" --n-threads 4 --io-uring $extra --cached \
      --backing "$file" --max-write=1048576 > "/tmp/zbab-$m.log" 2>&1 &
    eval "pid_$m=$!"
    until grep -q " /tmp/zbab-$m " /proc/mounts; do sleep 0.1; done
  done
  for rep in $(seq "$reps"); do
    for args in "--rw=randread --bs=4k --direct=1" "--rw=read --bs=4k --direct=1" \
        "--rw=read --bs=1M --direct=1" \
        "--rw=read --bs=1M --direct=1 --numjobs=4 --offset_increment=128M --size=128M"; do
      for m in zc pool; do
        eval "pid=\$pid_$m"
        before=$(ticks "$pid")
        out=$(fio --name=ab --filename="/tmp/zbab-$m/data" --ioengine=sync --thread \
          --group_reporting --size=512M --runtime=4 --time_based $args \
          --output-format=terse --terse-version=3)
        after=$(ticks "$pid")
        kib=$(echo "$out" | cut -d';' -f6); bw=$(echo "$out" | cut -d';' -f7)
        iops=$(echo "$out" | cut -d';' -f8)
        echo "$backing rep $rep $m [$args] KiB/s $bw IOPS $iops cpu_s_per_GiB $(echo "$after $before $kib" | awk '{ printf "%.3f", ($1 - $2) / 100 / ($3 / 1048576) }')"
      done
    done
  done
  echo "=== $backing: io-wq punts per READ_FIXED during 4k random reads (zc)"
  bpftrace -q -e '
    tracepoint:io_uring:io_uring_submit_req /args->opcode == 4/ { @read_fixed = count(); }
    tracepoint:io_uring:io_uring_queue_async_work /args->opcode == 4/ { @punted = count(); }
    interval:s:4 { exit(); }' &
  bt=$!; sleep 1
  fio --name=pt --filename=/tmp/zbab-zc/data --ioengine=sync --size=512M --runtime=2 \
    --time_based --rw=randread --bs=4k --direct=1 --output=/dev/null
  wait $bt || true
  for m in zc pool; do umount "/tmp/zbab-$m"; done
  sleep 1
done
umount /tmp/zbab-ext4; losetup -d "$loop"
