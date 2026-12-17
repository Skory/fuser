#!/bin/sh
# The E6 decisive rows (P1-P6, P8-P10) on a quieter host than the laptop: a GCP VM with nested
# KVM such as dev-firecracker (8 vCPUs). Self-contained: from a checkout of this branch it
# builds the fuser-uring-vm image (base pinned by digest), boots the pinned 7.3.9 kernel
# (vm/kernels.sha256), builds the guest binaries, waits for a quiet host, runs
# `vm/bench-matrix.sh OUT decisive` with the container pinned to CPUSET and the host's load
# sampled every second, and leaves OUT and OUT.tar.gz.
#
#   git clone -b uring/e6-bench https://github.com/Skory/fuser && cd fuser
#   vm/gcp-decisive.sh [OUT]          # OUT: vm/results/e6/gcp-<date>
#
# Environment: CPUSET (2-7: four vCPU threads and QEMU's own, leaving CPUs 0-1 to the host
# and its other users), REPS (7), JOBS (4, cargo jobs), QUIET_LOAD (1.0: the host's load1, minus
# nothing, must stay under this for QUIET_SECS before each run), QUIET_SECS (60), QUIET_WAIT
# (1800, seconds to wait for quiet before running anyway, logged). Needs Docker (the user in
# the docker group), /dev/kvm read-write, about 20 GB of disk and 6 GB of free memory. VM_LOCK, if
# set, is a file to flock around every guest, as other users of the host may run guests too.
# Runs nothing
# as root on the host, and stops only what it started.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
out=${1:-vm/results/e6/gcp-$(date -u +%Y%m%dT%H%M%SZ)}
export CPUSET="${CPUSET-2-7}" REPS="${REPS:-7}"
jobs=${JOBS:-4}
quiet_load=${QUIET_LOAD:-1.0} quiet_secs=${QUIET_SECS:-60} quiet_wait=${QUIET_WAIT:-1800}

say() { echo "gcp-decisive: $*"; }
die() { say "$*" >&2; exit 1; }

# Preconditions, all checked before anything is built
[ "$(uname -s)" = Linux ] || die "needs Linux"
[ -r /dev/kvm ] && [ -w /dev/kvm ] || die "/dev/kvm is not read-write for $(id -un): nested virtualization off, or not in the kvm group"
docker info > /dev/null 2>&1 || die "cannot reach Docker as $(id -un)"
ncpu=$(nproc)
[ "$ncpu" -ge 8 ] || die "needs 8 CPUs, has $ncpu"
last=${CPUSET##*[-,]}
[ "$last" -lt "$ncpu" ] || die "CPUSET $CPUSET is beyond the $ncpu CPUs"
free_gb=$(df -P -BG "$root" | awk 'NR == 2 { sub("G", "", $4); print $4 }')
[ "$free_gb" -ge 20 ] || die "needs 20 GB free under $root, has ${free_gb} GB"
mem_gb=$(awk '/MemAvailable/ { print int($2 / 1048576) }' /proc/meminfo)
# The guest takes 5 GB (bench-matrix.sh MEM)
[ "$mem_gb" -ge 6 ] || die "needs 6 GB of available memory, has $mem_gb GB"
mkdir -p "$out"

{
  echo "host: $(hostname), $(uname -sr), $ncpu CPUs, $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | sed 's/^ //')"
  echo "commit: $(git rev-parse HEAD)$(git diff --quiet || echo ' (dirty)')"
  echo "cpuset: $CPUSET, reps: $REPS"
  echo "memory: $(awk '/MemTotal/ { print int($2 / 1024) " MiB" }' /proc/meminfo)"
  echo "disk under $root: $(df -P "$root" | awk 'NR == 2 { print $1 }')"
  echo "topology (lscpu -e):"; lscpu -e 2>/dev/null || true
} > "$out/host.txt"

say "building the image"
docker build -q -t fuser-uring-vm vm/ > "$out/image-build.log" 2>&1 || die "image build failed, see $out/image-build.log"
docker image inspect -f '{{.Id}}' fuser-uring-vm > "$out/image.txt"
docker run --rm fuser-uring-vm sh -c 'dpkg-query -W -f "\${Package} \${Version}\n"; \
  git -C /opt/libfuse rev-parse HEAD; git -C /opt/libfuse-zc rev-parse HEAD' >> "$out/image.txt"

say "building the guest binaries (-j $jobs)"
VM_JOBS=$jobs vm/build.sh > "$out/guest-build.log" 2>&1 || die "guest build failed, see $out/guest-build.log"

say "checking the kernel and the transports"
${VM_LOCK:+flock "$VM_LOCK"} vm/vm.sh /work/vm/guest/probe.sh > "$out/probe.log" 2>&1 || die "the 7.3.9 guest did not boot, see $out/probe.log"
grep -q 'enable_uring=Y' "$out/probe.log" || die "the guest has no FUSE-over-io_uring, see $out/probe.log"

# Waits until load1 has stayed under quiet_load for quiet_secs, or quiet_wait has passed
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
      say "host not quiet after ${quiet_wait}s (load1 $load), running anyway" | tee -a "$out/quiet.log"
      return
    fi
    sleep 5; waited=$((waited + 5))
  done
  echo "$(date -u +%H:%M:%SZ) quiet after ${waited}s, load1 $load" >> "$out/quiet.log"
}

for run in decisive-ext4-warm p9-ext4 meta; do
  wait_quiet
  say "run $run"
  vm/bench-matrix.sh "$out" "$run"
done
rm -f vm/out/bench-disk.img

python3 vm/results/e6/analyze.py runs "$out"/decisive-ext4-warm "$out"/p9-ext4 "$out"/meta \
  > "$out/tables.md" 2>&1 || true
tar -czf "$out.tar.gz" -C "$(dirname "$out")" "$(basename "$out")"
say "done: $out (tables in $out/tables.md), $out.tar.gz"
