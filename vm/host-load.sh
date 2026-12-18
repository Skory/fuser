#!/bin/sh
# Samples the host once a second while the vm.sh container NAME runs, appending TSV rows to
# OUT: unix ms, load1, busy % of all host CPUs, and that minus the container's own CPU use
# (everything else on the host). transport-bench --host-load joins them to its runs.
#
#   vm/host-load.sh NAME OUT
set -eu
name=$1 out=$2
ncpu=$(nproc)
# The container and then its cgroup appear a moment after docker run starts
i=0
# systemd's cgroup driver puts it at system.slice/docker-<id>.scope, cgroupfs at docker/<id>
until id=$(docker inspect -f '{{.Id}}' "$name" 2>/dev/null) &&
    cg=$(for d in "/sys/fs/cgroup/system.slice/docker-$id.scope" "/sys/fs/cgroup/docker/$id"; do
      [ -r "$d/cpu.stat" ] && echo "$d/cpu.stat" && break; done) && [ -n "$cg" ]; do
  i=$((i + 1)); [ $i -lt 600 ] || { echo "host-load: no cgroup for $name" >&2; exit 1; }
  sleep 0.1
done

# busy and total jiffies of all CPUs; the container's usage in microseconds; now in ms
sample() {
  # shellcheck disable=SC2046 # the fields of the cpu line are wanted as arguments
  set -- $(head -n 1 /proc/stat)
  busy=$(($2 + $3 + $4 + $7 + $8)) total=$(($2 + $3 + $4 + $5 + $6 + $7 + $8 + $9))
  usage=$(awk '$1 == "usage_usec" { print $2 }' "$cg")
  ms=$(date +%s%3N)
}
echo "# unix_ms	load1	busy_pct	other_pct (ncpu=$ncpu)" > "$out"
sample
while [ -r "$cg" ]; do
  pbusy=$busy ptotal=$total pusage=$usage pms=$ms
  sleep 1
  sample 2>/dev/null || break
  # The cgroup can go away between the loop's test and the sample
  [ -n "$usage" ] || break
  read -r load1 _ < /proc/loadavg
  awk -v ms="$ms" -v l="$load1" -v db=$((busy - pbusy)) -v dt=$((total - ptotal)) \
      -v du=$((usage - pusage)) -v dms=$((ms - pms)) -v n="$ncpu" 'BEGIN {
    if (dt <= 0 || dms <= 0) exit
    b = 100 * db / dt; c = 100 * du / (dms * 1000 * n); o = b - c; if (o < 0) o = 0
    printf "%d\t%s\t%.1f\t%.1f\n", ms, l, b, o
  }' >> "$out" 2>/dev/null || break
done
