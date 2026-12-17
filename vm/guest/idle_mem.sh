#!/bin/sh
# E10 part B: a server's memory after a data burst and through the idle time that follows,
# and what the next burst pays for buffers that were given back.
#
# Each arm mounts bench_fs (release, 4 threads, max_write 1 MiB, a 256 MiB backing file in
# tmpfs), runs a burst of 1 MiB O_DIRECT reads then writes with 4 jobs, samples the server's
# VmRSS, RssAnon and LazyFree every 0.5 s for IDLE_SECS, then times the next burst: the first
# 32 O_DIRECT 1 MiB reads of one reader (each one's latency) and 4 readers of 16 MiB each
# (wall time), with the server's minor faults counted across it. Arms rotate their order by
# repetition. Writes /var/out/idle-mem.tsv (one row per sample) and idle-next.tsv (one row per
# next burst). IDLE_REPS (5), IDLE_SECS (6), IDLE_ARMS (all), IDLE_AFTER_MS (the session's
# 10 s if unset: raise IDLE_SECS past it), IDLE_BS (1M), IDLE_MAX_WRITE (1048576, or default).
set -u
bin=/work/target/vm/release/examples/bench_fs
work=/tmp/idle
mnt=$work/mnt
backing=/dev/shm/idle-backing
out=/var/out
reps=${IDLE_REPS:-5}
idle_secs=${IDLE_SECS:-6}
bs=${IDLE_BS:-1M}
# IDLE_MAX_WRITE=default leaves max_write at the session's 16 MiB
case ${IDLE_MAX_WRITE:-1048576} in
  default) max_write= ;;
  *) max_write="--max-write ${IDLE_MAX_WRITE:-1048576}" ;;
esac
here=$(dirname "$0")

/work/vm/guest/probe.sh
mkdir -p "$mnt" "$backing"
dd if=/dev/urandom of="$backing/data" bs=1M count=256 status=none

# name|bench_fs arguments. The `-keep` arms never release; the others release at the
# session's default (Config::io_uring_idle_release), or after IDLE_AFTER_MS when set
release=${IDLE_AFTER_MS:+--io-uring-idle-release-ms $IDLE_AFTER_MS}
arms="uring-keep|--io-uring --no-io-uring-bufpool --io-uring-idle-release-ms 0
uring|--io-uring --no-io-uring-bufpool $release
pool-keep|--io-uring --io-uring-idle-release-ms 0
pool|--io-uring $release
pool-nr2|--io-uring --io-uring-bufpool-buffers 2 --io-uring-idle-release-ms 0
pool-reg|--io-uring --io-uring-register-bufpool $release
zc|--io-uring --io-uring-zero-copy $release"
if [ -n "${IDLE_ARMS:-}" ]; then
  arms=$(echo "$arms" | while IFS='|' read -r n a; do
    echo " $IDLE_ARMS " | grep -q " $n " && echo "$n|$a"; done)
fi
narms=$(echo "$arms" | wc -l)

printf 'rep\tarm\tphase\tt_ms\trss_kb\tanon_kb\tlazyfree_kb\n' > "$out/idle-mem.tsv"
printf 'rep\tarm\tfirst_us\tmedian8_us\tsum32_ms\twall4_ms\tminflt\tburst_read_mbs\tburst_write_mbs\n' \
  > "$out/idle-next.tsv"

mem() { # pid: rss anon lazyfree, in kB
  awk '/^Rss:/{r=$2} /^Anonymous:/{a=$2} /^LazyFree:/{l=$2} END{print r"\t"a"\t"l}' \
    "/proc/$1/smaps_rollup"
}
minflt() { awk '{print $10}' "/proc/$1/stat"; }
burst() { # rw: MB/s of 4 jobs of IDLE_BS O_DIRECT for 2 s
  fio --name=b --filename="$mnt/data" --rw="$1" --bs="$bs" --direct=1 --numjobs=4 --size=64M \
    --offset_increment=64M --ioengine=psync --time_based --runtime=2 --group_reporting \
    --output-format=terse --terse-version=3 2>/dev/null |
    awk -F';' -v rw="$1" '{print (rw == "read" ? $7 : $48) / 1024}'
}

run_arm() {
  rep=$1 name=$2; shift 2
  env RUST_LOG=warn "$bin" --backing "$backing/data" --n-threads 4 --cached $max_write "$@" \
    "$mnt" > "$work/log" 2>&1 &
  pid=$!
  i=0
  until grep -q " $mnt " /proc/mounts; do
    i=$((i + 1)); [ $i -gt 100 ] && { echo "FAIL $name: not mounted"; cat "$work/log"; return; }
    sleep 0.1
  done
  printf '%s\t%s\tmounted\t0\t%s\n' "$rep" "$name" "$(mem $pid)" >> "$out/idle-mem.tsv"
  r=$(burst read); w=$(burst write)
  t0=$(date +%s%3N)
  n=0
  while [ $n -le $((idle_secs * 2)) ]; do
    printf '%s\t%s\tidle\t%s\t%s\n' "$rep" "$name" "$(( $(date +%s%3N) - t0 ))" "$(mem $pid)" \
      >> "$out/idle-mem.tsv"
    sleep 0.5; n=$((n + 1))
  done
  f0=$(minflt $pid)
  next=$(python3 "$here/idle_next.py" "$mnt/data")
  f1=$(minflt $pid)
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$rep" "$name" "$next" "$((f1 - f0))" "$r" "$w" \
    >> "$out/idle-next.tsv"
  printf '%s\t%s\tafter-next\t0\t%s\n' "$rep" "$name" "$(mem $pid)" >> "$out/idle-mem.tsv"
  umount "$mnt"; wait $pid
  grep -E "ERROR|panicked" "$work/log" && echo "FAIL $name: errors logged"
  echo "rep $rep $name: next $next faults $((f1 - f0)) burst r $r w $w MB/s"
}

rep=1
while [ $rep -le "$reps" ]; do
  # Rotate the order so no arm always follows the same one
  echo "$arms" | awk -v k=$(( (rep - 1) % narms )) -v n="$narms" \
    '{ line[NR - 1] = $0 } END { for (i = 0; i < n; i++) print line[(i + k) % n] }' |
    while IFS='|' read -r name args; do
      # shellcheck disable=SC2086
      run_arm "$rep" "$name" $args
    done
  rep=$((rep + 1))
done
if dmesg | grep -E 'WARNING:|BUG:|Oops|Kernel panic|Call Trace'; then echo "FAIL: dmesg"; fi
echo "idle_mem done"
