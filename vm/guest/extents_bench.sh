#!/bin/sh
# What a zero-copied READ answered from N extents costs against one (E16): bench_fs
# --extents N answers every read with ReplyData::read_from_extents as N consecutive extents
# of one backing file, which the ring reads one READ_FIXED after another. The backing file
# is on xfs on a loop device over guest memory (MEM=5G), opened buffered (its page cache
# warm) or O_DIRECT (--backing-direct). One mount per N, all mounted at once; fio reads the
# mount with O_DIRECT, one job, sequential, for each block size, the mounts interleaved in
# a rotating order within each of REPS (5) repetitions. Server CPU is utime + stime of
# /proc/<pid>/stat, which keeps the time of exited io-wq workers; fio's own usr + sys %
# is recorded too. Before timing, each mount's bytes are compared with the backing file and
# one 1 MiB read must arrive as one READ. Rows go to /var/out/e16/runs.tsv.
#   vm/vm.sh env MEM=5G /work/vm/guest/extents_bench.sh
set -eu
target=/work/target/vm
bench=$target/release/examples/bench_fs
reps=${REPS:-5}
runtime=${RUNTIME:-2}
counts=${COUNTS:-1 4 16 32}
sizes=${SIZES:-128k 1M}
backings=${BACKINGS:-buffered direct}
out=/var/out/e16
work=/tmp/e16
mkdir -p "$out" "$work/xfs"
tsv=$out/runs.tsv

truncate -s 1200M /dev/shm/e16.img
mkfs.xfs -q -f /dev/shm/e16.img
loop=$(losetup -f --show /dev/shm/e16.img)
mount -t xfs "$loop" "$work/xfs"
file=$work/xfs/data
dd if=/dev/urandom of="$file" bs=1M count=512 status=none
sync

ticks() { awk '{ print $14 + $15 }' "/proc/$1/stat"; }

# mount_all BACKING: one bench_fs per extent count, at $work/mN
mount_all() {
  direct=; [ "$1" = direct ] && direct=--backing-direct
  for n in $counts; do
    mkdir -p "$work/m$n"
    # shellcheck disable=SC2086
    "$bench" "$work/m$n" --io-uring --io-uring-zero-copy --n-threads 4 --backing "$file" \
      $direct --extents "$n" --max-write=1048576 > "$work/m$n.log" 2>&1 &
    eval "pid_$n=$!"
    until grep -q " $work/m$n " /proc/self/mountinfo; do sleep 0.1; done
  done
}

unmount_all() {
  for n in $counts; do
    umount "$work/m$n"
    eval "wait \$pid_$n"
  done
}

# Every mount's first 64 MiB, read at each block size, against the backing file
check_bytes() {
  for n in $counts; do
    for bs in $sizes; do
      dd if="$work/m$n/data" bs="$bs" count=$((64 << 20)) iflag=direct,count_bytes status=none |
        cmp - "$file" -n $((64 << 20)) || { echo "FAIL: mount m$n at bs $bs differs"; exit 1; }
    done
  done
}

# One 1 MiB O_DIRECT read must reach the server as one READ, at every extent count
check_one_read() {
  for backing in $backings; do
    mount_all "$backing"
    for n in $counts; do
      dd if="$work/m$n/data" of=/dev/null bs=1M count=1 iflag=direct status=none
    done
    unmount_all
    for n in $counts; do
      grep -q "^bench_fs: 2 reads, 2 zero-copied" "$work/m$n.log" ||
        grep -q "^bench_fs: 1 reads, 1 zero-copied" "$work/m$n.log" ||
        { echo "FAIL: one 1 MiB read was not one zero-copied READ at $n extents:"; cat "$work/m$n.log"; exit 1; }
    done
  done
}

check_one_read
printf 'backing\trep\tbs\textents\tKiB\tKiB_s\tlat_us\tserver_cpu_s_per_GiB\tfio_cpu_pct\n' > "$tsv"
for backing in $backings; do
  [ "$backing" = buffered ] && cat "$file" > /dev/null
  mount_all "$backing"
  check_bytes
  for rep in $(seq "$reps"); do
    for bs in $sizes; do
      # Rotate the order each repetition, so warmup and drift favor no extent count
      order=$counts
      i=1
      while [ $i -lt "$rep" ]; do
        first=${order%% *}; order="${order#* } $first"; i=$((i + 1))
      done
      for n in $order; do
        eval "pid=\$pid_$n"
        before=$(ticks "$pid")
        res=$(fio --name=e16 --filename="$work/m$n/data" --ioengine=sync --direct=1 --rw=read \
          --bs="$bs" --size=512M --runtime="$runtime" --time_based --output-format=terse \
          --terse-version=3)
        after=$(ticks "$pid")
        echo "$res" | awk -F';' -v b="$backing" -v r="$rep" -v bs="$bs" -v n="$n" \
          -v t0="$before" -v t1="$after" 'BEGIN { OFS = "\t" } {
            kib = $6; if ($5 != 0 || kib == 0) { print "fio error: " $0 > "/dev/stderr"; exit 1 }
            printf "%s\t%s\t%s\t%s\t%d\t%d\t%.1f\t%.4f\t%.1f\n", b, r, bs, n, kib, $7, $40,
              (t1 - t0) / 100 / (kib / 1048576), $88 + $89
          }' | tee -a "$tsv"
      done
    done
  done
  unmount_all
  for n in $counts; do
    grep -q "zero-copied" "$work/m$n.log" || { echo "FAIL: no counts from m$n"; exit 1; }
    sed -n 's/^bench_fs: \([0-9]*\) reads, \([0-9]*\) zero-copied.*/\1 \2/p' "$work/m$n.log" |
      { read -r reads zc; [ "$reads" = "$zc" ] && [ "$reads" -gt 0 ] ||
        { echo "FAIL: m$n: $zc of $reads reads zero-copied"; exit 1; }; }
    if grep -q ERROR "$work/m$n.log"; then echo "FAIL: errors in m$n.log"; exit 1; fi
  done
done

umount "$work/xfs"
losetup -d "$loop"
rm -f /dev/shm/e16.img
if dmesg | grep -E 'WARNING:|BUG:|Oops|Call Trace'; then echo "FAIL: dmesg"; exit 1; fi
echo "extents_bench done: $tsv"
