#!/bin/sh
# E11: what one request costs through the async API against the sync one, like for like.
# Mounts the arms below at once over one ext4 backing file on a virtio disk (BENCH_DISK) and
# runs every row on every arm in turn, the arms' order rotated per repetition. Per run it
# records fio's rate, its completion latency and its context switches, and the server's
# context switches and CPU time across the run, per request. Writes /var/out/async-cost.tsv.
#
# Arms (ARMS, space-separated):
#   bench      bench_fs --cached --backing (sync; what transport-bench's "io_uring zc" runs)
#   sync       zc_passthrough --zero-copy (sync Filesystem, the async example's twin)
#   async      async_zc_passthrough --zero-copy (AsyncFilesystem on tokio)
#   async-dio  async_zc_passthrough --zero-copy --direct-io (FOPEN_DIRECT_IO and parallel
#              direct writes on O_DIRECT opens, as bench_fs --cached)
#   sync-dio   zc_passthrough --zero-copy --direct-io
# An async arm takes options after a +, each its own: +yield, +sleep, +blocking or +task make
# reads and writes wait first (--wait: a wake that comes at once, a tokio timer of WAIT_US
# (50), an empty job on tokio's blocking pool, an answer from a runtime task over a channel),
# so they answer once woken, as a filesystem whose data arrives later does; +wN runs on a
# runtime of N worker threads (--runtime-workers N); +ring polls a method that waits on its
# ring thread (--resume ring, AsyncAdapter::resume_on). E.g. async-dio+sleep+ring.
# ARM@TAG runs the arm on the binary EXAMPLE-TAG beside the example (a build of another commit).
# Rows (ROWS): rw:bs:jobs, e.g. read:128k:1. REPS (5), SECS (5 s per run), PERF (a directory
# under /var/out: after the measured runs, per arm and row one run under perf stat of the
# server's context switches, wakeups and system calls, and one under a system-wide perf record).
set -eu
ex=/work/target/vm/release/examples
reps=${REPS:-5}
secs=${SECS:-5}
arms=${ARMS:-bench sync async}
rows=${ROWS:-read:128k:1 write:128k:1 write:128k:4}
out=/var/out/async-cost.tsv
disk=${BENCH_DISK:-/dev/vda}

/work/vm/guest/probe.sh
mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 "$disk"
mkdir -p /tmp/b
mount -t ext4 "$disk" /tmp/b
mkdir -p /tmp/b/d
dd if=/dev/urandom of=/tmp/b/d/data bs=1M count=1024 status=none conv=fsync
# As bench.sh: the write rows keep their dirty pages in memory
sysctl -q -w vm.dirty_background_ratio=50 vm.dirty_ratio=60 \
  vm.dirty_expire_centisecs=360000 vm.dirty_writeback_centisecs=0

common="--n-threads 4 --max-write 1048576"
pids=
for arm in $arms; do
  mnt=/tmp/m-$arm
  mkdir -p "$mnt"
  # ARM@TAG runs the binary EXAMPLE-TAG beside the example, such as a build of another commit
  tag=
  case $arm in *@*) tag=-${arm#*@} ;; esac
  name=${arm%@*}
  # The options after the arm's name, as arguments
  opts=
  for opt in $(echo "$name" | tr + ' ' | cut -d' ' -f2- -s); do
    case $opt in
      yield|sleep|blocking|task) opts="$opts --wait $opt --wait-us ${WAIT_US:-50}" ;;
      w[0-9]*) opts="$opts --runtime-workers ${opt#w}" ;;
      ring) opts="$opts --resume ring" ;;
      *) echo "unknown option $opt of $arm"; exit 2 ;;
    esac
  done
  case ${name%%+*} in
    bench) set -- "$ex/bench_fs$tag" "$mnt" $common --io-uring --io-uring-zero-copy --cached \
             --backing /tmp/b/d/data ;;
    sync) set -- "$ex/zc_passthrough$tag" "$mnt" $common --zero-copy --backing /tmp/b/d ;;
    sync-dio) set -- "$ex/zc_passthrough$tag" "$mnt" $common --zero-copy --direct-io \
                --backing /tmp/b/d ;;
    async) set -- "$ex/async_zc_passthrough$tag" "$mnt" $common --zero-copy $opts \
             --backing /tmp/b/d ;;
    async-dio) set -- "$ex/async_zc_passthrough$tag" "$mnt" $common --zero-copy --direct-io \
                 $opts --backing /tmp/b/d ;;
    *) echo "unknown arm $arm"; exit 2 ;;
  esac
  RUST_LOG=warn,fuser::session=debug "$@" > "/tmp/log-$arm" 2>&1 &
  eval "pid_$(echo "$arm" | tr -- -@+ ___)=$!"
  pids="$pids $!"
  n=0
  until grep -q " $mnt " /proc/mounts; do
    n=$((n + 1))
    [ $n -gt 100 ] && { echo "$arm did not mount"; cat "/tmp/log-$arm"; exit 1; }
    sleep 0.1
  done
  grep -m1 'mode' "/tmp/log-$arm" || true
done

pid_of() { eval "echo \$pid_$(echo "$1" | tr -- -@+ ___)"; }

# Context switches (voluntary + involuntary) of every thread of $1, and its CPU ticks
csw() { cat /proc/"$1"/task/*/status | awk '/ctxt_switches/ { n += $2 } END { print n }'; }
ticks() { awk '{ print $14 + $15 }' /proc/"$1"/stat; }
hz=$(getconf CLK_TCK)

# run ARM ROW: prints arm, row, MB/s, requests, fio clat mean us, client csw/request,
# server csw/request, server CPU us/request
run() {
  arm=$1 row=$2
  rw=${row%%:*} rest=${row#*:} bs=${rest%%:*} jobs=${rest#*:}
  pid=$(pid_of "$arm")
  per_job=$((1024 / jobs))M
  c0=$(csw "$pid") t0=$(ticks "$pid")
  json=$(fio --name=e11 --filename=/tmp/m-"$arm"/data --ioengine=sync --thread --group_reporting \
    --rw="$rw" --bs="$bs" --direct=1 --numjobs="$jobs" --size="$per_job" \
    --offset_increment="$per_job" --time_based --runtime="$secs" --output-format=json)
  c1=$(csw "$pid") t1=$(ticks "$pid")
  echo "$json" | python3 -c "
import json, sys
j = json.load(sys.stdin)['jobs'][0]
side = j['$rw']
reqs = side['total_ios']
csw = j['ctx']
print('\t'.join(str(v) for v in ['$arm', '$row', round(side['bw_bytes'] / 1e6), reqs,
      round(side['clat_ns']['mean'] / 1e3, 1), round(csw / reqs, 2),
      round(($c1 - $c0) / reqs, 2), round(($t1 - $t0) * 1e6 / $hz / reqs, 1),
      side.get('short_ios', 0) + j['error']]))
"
}

printf 'rep\tarm\trow\tMBps\treqs\tclat_us\tclient_csw_per_req\tserver_csw_per_req\tserver_cpu_us_per_req\terrors\n' > "$out"
narms=$(echo $arms | wc -w)
for rep in $(seq 1 "$reps"); do
  # Rotate the arms by one per repetition
  shift_by=$(( (rep - 1) % narms ))
  order=$(echo $arms | tr ' ' '\n' | awk -v s="$shift_by" -v n="$narms" \
    '{ a[NR - 1] = $0 } END { for (i = 0; i < n; i++) print a[(i + s) % n] }')
  for row in $rows; do
    for arm in $order; do
      line=$(run "$arm" "$row")
      printf '%s\t%s\n' "$rep" "$line" | tee -a "$out"
    done
  done
done

if [ -n "${PERF:-}" ]; then
  dir=/var/out/$PERF
  mkdir -p "$dir"
  mount -t tracefs nodev /sys/kernel/tracing 2>/dev/null || true
  events=context-switches,cpu-migrations,sched:sched_wakeup,syscalls:sys_enter_futex
  events=$events,syscalls:sys_enter_io_uring_enter,syscalls:sys_enter_write
  events=$events,syscalls:sys_enter_read,syscalls:sys_enter_pread64,syscalls:sys_enter_epoll_wait
  for row in $rows; do
    for arm in $arms; do
      pid=$(pid_of "$arm")
      tag=$(echo "$arm" | tr @+ --)-$(echo "$row" | tr : -)
      # Counts of the server's threads alone, then a system-wide profile of another run
      perf stat -e "$events" -p "$pid" -o "$dir/$tag.stat.txt" -- sleep "$secs" &
      rec=$!
      sleep 0.2
      run "$arm" "$row" > "$dir/$tag.stat.row"
      wait "$rec" || true
      perf record -q -a -g -F 4000 -e cpu-clock -o /tmp/perf.data -- sleep "$secs" &
      rec=$!
      sleep 0.2
      run "$arm" "$row" > "$dir/$tag.row"
      wait "$rec" || true
      perf report -i /tmp/perf.data --no-children --stdio --sort comm,dso,sym -g none \
        --percent-limit 0.3 > "$dir/$tag.report.txt" 2>&1 || true
      perf report -i /tmp/perf.data --no-children --stdio --sort comm -g none \
        > "$dir/$tag.comm.txt" 2>&1 || true
    done
  done
fi

for arm in $arms; do umount /tmp/m-"$arm"; done
for arm in $arms; do grep -E 'reads|writes' "/tmp/log-$arm" | tail -1 || true; done
dmesg | grep -E 'WARNING|BUG' && echo "dmesg: WARNING or BUG" || echo "dmesg clean"
