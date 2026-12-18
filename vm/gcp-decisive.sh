#!/bin/sh
# The E6 decisive rows (P1-P6, P8-P10 and fuser zc against the libfuse zero-copy draft) on a
# quieter host than the laptop: a GCP VM with nested KVM and 8 vCPUs. Self-contained: from a
# checkout of this branch it builds its own image tag (base pinned by digest), boots the pinned
# 7.3.9 kernel (vm/kernels.sha256), builds only the benchmark's binaries, waits for a quiet host
# before each run, runs `vm/bench-matrix.sh OUT decisive` with the container on CPUs that share
# no core with CPUs 0-1, samples the host's load every second, and leaves OUT and OUT.tar.gz.
#
#   git clone -b uring/e6-bench https://github.com/Skory/fuser && cd fuser
#   vm/gcp-decisive.sh [OUT]          # OUT: vm/results/e6/gcp-<date>
#
# Rerun with the same OUT after an interruption (a Spot VM's preemption): runs that finished
# (`exit: 0` in OUT/<run>/meta.txt) are kept, and only the rest run again.
#
# Environment:
#   CPUSET      host CPUs for the guest's container; by default every CPU that shares no core
#               with CPU 0 or 1 (lscpu), which stay with the host's other users; empty for all
#               CPUs; at least 4
#   REPS        7
#   JOBS        cargo jobs, 4
#   IMAGE       fuser-uring-vm-e6: built and used under its own tag, so another user's
#               fuser-uring-vm on the same host is left alone
#   QUIET_LOAD  1.0, QUIET_SECS 60, QUIET_WAIT 1800: before each run, load1 must stay under
#               QUIET_LOAD for QUIET_SECS; after QUIET_WAIT seconds the run goes ahead and is
#               flagged at the top of tables.md
#   VM_LOCK     a file to flock around every guest, if other users of the host run guests too
# Needs Docker (the user in the docker group), /dev/kvm read-write, about 20 GB of disk and 6 GB
# of free memory. Runs nothing as root on the host and stops only what it started. host.txt
# records the CPU model, topology and memory, not the host's name or paths.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
out=${1:-vm/results/e6/gcp-$(date -u +%Y%m%dT%H%M%SZ)}
export REPS="${REPS:-7}" IMAGE="${IMAGE:-fuser-uring-vm-e6}"
jobs=${JOBS:-4}
quiet_load=${QUIET_LOAD:-1.0} quiet_secs=${QUIET_SECS:-60} quiet_wait=${QUIET_WAIT:-1800}

say() { echo "gcp-decisive: $*"; }
die() { say "$*" >&2; exit 1; }

# The CPUs that share no core with CPU 0 or 1, comma-separated
cpus_off_host_cores() {
  lscpu -p=CPU,CORE,SOCKET | awk -F, '
    /^#/ { next }
    { core[$1] = $3 "/" $2; cpus[n++] = $1 }
    END {
      for (i = 0; i < n; i++) if (core[cpus[i]] == core[0] || core[cpus[i]] == core[1]) taken[core[cpus[i]]] = 1
      for (i = 0; i < n; i++) if (!taken[core[cpus[i]]]) list = list (list == "" ? "" : ",") cpus[i]
      print list
    }'
}

# Preconditions, all checked before anything is built
[ "$(uname -s)" = Linux ] || die "needs Linux"
[ -r /dev/kvm ] && [ -w /dev/kvm ] || die "/dev/kvm is not read-write for $(id -un): nested virtualization off, or not in the kvm group"
docker info > /dev/null 2>&1 || die "cannot reach Docker as $(id -un)"
ncpu=$(nproc)
[ "$ncpu" -ge 8 ] || die "needs 8 CPUs, has $ncpu"
if [ "${CPUSET+set}" = set ] && [ -z "$CPUSET" ]; then
  CPUSET=0-$((ncpu - 1))
fi
CPUSET=${CPUSET-$(cpus_off_host_cores)}
[ -n "$CPUSET" ] || die "every CPU shares a core with CPU 0 or 1; set CPUSET (empty for all CPUs)"
n_set=$(echo "$CPUSET" | awk -F, '{ n = 0; for (i = 1; i <= NF; i++) { split($i, r, "-"); n += (r[2] == "" ? 1 : r[2] - r[1] + 1) } print n }')
[ "$n_set" -ge 4 ] || die "CPUSET $CPUSET has $n_set CPUs, the 4-vCPU guest needs 4"
for c in $(echo "$CPUSET" | tr ',-' '  '); do
  [ "$c" -lt "$ncpu" ] || die "CPUSET $CPUSET names CPU $c, beyond the $ncpu CPUs"
done
export CPUSET
free_gb=$(df -P -BG "$root" | awk 'NR == 2 { sub("G", "", $4); print $4 }')
[ "$free_gb" -ge 20 ] || die "needs 20 GB free in the checkout's filesystem, has ${free_gb} GB"
mem_gb=$(awk '/MemAvailable/ { print int($2 / 1048576) }' /proc/meminfo)
# The guest takes 5 GB (bench-matrix.sh MEM)
[ "$mem_gb" -ge 6 ] || die "needs 6 GB of available memory, has $mem_gb GB"
mkdir -p "$out"
# The 3 GiB disk image lives in the checkout; it goes away however the script ends
trap 'rm -f "$root/vm/out/bench-disk.img"' EXIT
trap 'exit 130' INT TERM

{
  echo "host: $(uname -sr), $ncpu CPUs, $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | sed 's/^ //')"
  echo "commit: $(git rev-parse HEAD)$(git diff --quiet || echo ' (dirty)')"
  echo "cpuset: $CPUSET ($n_set CPUs, none sharing a core with CPUs 0-1 unless CPUSET was set), reps: $REPS"
  echo "memory: $(awk '/MemTotal/ { print int($2 / 1024) " MiB" }' /proc/meminfo)"
  echo "topology (lscpu -e):"; lscpu -e 2>/dev/null || true
} > "$out/host.txt"

say "building the image as $IMAGE"
docker build -q -t "$IMAGE" vm/ > "$out/image-build.log" 2>&1 || die "image build failed, see $out/image-build.log"
{
  echo "image $(docker image inspect -f '{{.Id}}' "$IMAGE")"
  echo "layers sha256:$(docker image inspect -f '{{json .RootFS.Layers}}' "$IMAGE" | sha256sum | cut -d' ' -f1)"
  docker run --rm "$IMAGE" sh -c 'echo "libfuse $(git -C /opt/libfuse rev-parse HEAD)"; \
    echo "libfuse-zc $(git -C /opt/libfuse-zc rev-parse HEAD)"; echo; \
    dpkg-query -W -f "\${Package} \${Version}\n"'
} > "$out/image.txt"

say "building the benchmark's binaries (-j $jobs)"
BENCH_ONLY=1 VM_JOBS=$jobs vm/build.sh > "$out/guest-build.log" 2>&1 || die "guest build failed, see $out/guest-build.log"

say "checking the kernel and the transports"
${VM_LOCK:+flock "$VM_LOCK"} vm/vm.sh /work/vm/guest/probe.sh > "$out/probe.log" 2>&1 || die "the 7.3.9 guest did not boot, see $out/probe.log"
grep -q 'enable_uring=Y' "$out/probe.log" || die "the guest has no FUSE-over-io_uring, see $out/probe.log"
${VM_LOCK:+flock "$VM_LOCK"} vm/vm.sh /work/vm/guest/libfuse_zc_probe.sh > "$out/libfuse-zc-probe.log" 2>&1 || true
# All four byte checks pass and the server exits 0 at unmount (an abort there was the draft's
# second bug); anything else, including a guest that never ran the probe, stops here
[ "$(grep -c '^ok: ' "$out/libfuse-zc-probe.log")" -eq 4 ] &&
  grep -q '^server exit status: 0$' "$out/libfuse-zc-probe.log" ||
  die "the libfuse zero-copy draft failed its probe, see $out/libfuse-zc-probe.log"

# Waits until load1 has stayed under quiet_load for quiet_secs, or quiet_wait has passed; the
# outcome goes to quiet.log, and a run that went ahead without quiet to not-quiet.txt
wait_quiet() {
  waited=0 calm=0
  while [ "$calm" -lt "$quiet_secs" ]; do
    load=$(cut -d' ' -f1 /proc/loadavg)
    if awk -v l="$load" -v q="$quiet_load" 'BEGIN { exit !(l < q) }'; then
      calm=$((calm + 5))
    else
      calm=0
    fi
    if [ "$waited" -ge "$quiet_wait" ]; then
      echo "$(date -u +%H:%M:%SZ) $1: not quiet after ${quiet_wait}s (load1 $load), ran anyway" |
        tee -a "$out/quiet.log" "$out/not-quiet.txt"
      return
    fi
    sleep 5; waited=$((waited + 5))
  done
  echo "$(date -u +%H:%M:%SZ) $1: quiet after ${waited}s, load1 $load" >> "$out/quiet.log"
}

for run in decisive-ext4-warm p9-ext4 meta; do
  # A run that finished in an earlier attempt on this OUT (a Spot VM preempted mid-way) is kept
  if grep -qx 'exit: 0' "$out/$run/meta.txt" 2>/dev/null; then
    say "run $run: done in an earlier attempt, kept"
    continue
  fi
  wait_quiet "$run"
  say "run $run"
  vm/bench-matrix.sh "$out" "$run"
done
rm -f vm/out/bench-disk.img

{
  if [ -s "$out/not-quiet.txt" ]; then
    echo "**Not quiet:** these runs went ahead on a busy host; weigh them accordingly."
    echo; sed 's/^/- /' "$out/not-quiet.txt"; echo
  else
    echo "Every run started on a quiet host (quiet.log)."; echo
  fi
  for run in decisive-ext4-warm p9-ext4; do
    [ -s "$out/$run/disk-rate.txt" ] && { echo "$run:"; sed 's/^/- /' "$out/$run/disk-rate.txt"; echo; }
  done
  python3 vm/results/e6/analyze.py runs "$out"/decisive-ext4-warm "$out"/p9-ext4 "$out"/meta
  python3 vm/results/e6/analyze.py rss "$out"/meta
} > "$out/tables.md" 2>&1 || true
tar -czf "$out.tar.gz" -C "$(dirname "$out")" "$(basename "$out")"
say "done: $out (tables in $out/tables.md), $out.tar.gz"
