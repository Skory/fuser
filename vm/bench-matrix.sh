#!/bin/sh
# Runs named transport-bench configurations, one 7.3.9 guest each, and keeps every run's output
# under OUT/<run>/: bench.txt (tables), bench.tsv (every repetition), host-load.tsv (host
# samples, 1 Hz), guest.log (the guest's console) and meta.txt (what ran where).
#
#   vm/bench-matrix.sh OUT RUN...
#
# RUN is one of the names below, or `laptop` for all of them in order, or `decisive` for the
# rows the GCP rerun repeats (vm/gcp-decisive.sh). Disk runs format DISK (vm/out/bench-disk.img,
# DISK_GIB GiB, created sparse and, on btrfs, NOCOW) as ext4 or xfs in the guest, which sees it
# as /dev/vda with the host page cache bypassed. Environment: REPS (5), CPUSET, MEM (5G),
# VM_CACHE, VM_LOCK (a file to flock around each guest; ../vm.lock next to the worktree if it
# exists), DISK, DISK_GIB (3), IMAGE (the image tag every guest runs; meta.txt records its layers),
# ROWS and TRANSPORTS (the e6c runs' --workloads and --transports), EXTRA_ARGS (more
# transport-bench arguments), EXTRA_ENV (more guest environment, e.g. PROFILE_MODE=record for
# vm/guest/profile.sh).
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
out=$1; shift
reps=${REPS:-5}
disk=${DISK:-vm/out/bench-disk.img}
lock=${VM_LOCK:-}
[ -z "$lock" ] && [ -e "$root/../vm.lock" ] && lock=$root/../vm.lock
mkdir -p "$out"

# libfuse-zc is the zero-copy draft with vm/libfuse/patch_libfuse_zc.py
all7=dev,uring-entry,uring,uring-reg,uring-zc,libfuse-bufpool,libfuse-zc
# The like-for-like pairs: fuser pool+reg with libfuse bufpool (which registers its pools),
# fuser zc with the libfuse draft
h2h=uring,uring-reg,uring-zc,libfuse-bufpool,libfuse-zc
common="--n-threads 4 --max-write 1048576 --reps $reps"
# Cold runs read only: a write would leave the backing file dirty, so cached (bench.sh)
cold_rows="read 1M direct x1,read 1M direct x4,read 1M buffered x1,read 128k direct x1"
cold_rows="$cold_rows,read 128k buffered x1,read 4k direct x1,randread"
p9_rows="read 1M direct x1,read 1M direct x4,read 128k direct x1,read 4k direct x1"
decisive_rows="read 1M direct,write 1M direct,read 1M buffered,randread,stat,pread 4k"
async_rows="read 1M direct,write 1M direct,read 128k direct,write 128k direct"
merge_rows="read 1M direct x1,write 1M direct x1,read 4k direct x1,randread,stat (lookup+getattr) x1,pread 4k x1"
# E6c, the copying paths against libfuse: like for like on a pre-7.3 kernel (6.18, no pools:
# /dev/fuse and per-entry io_uring) and on 7.3.9 (pools)
e6c_rows="read 1M direct x1,read 1M direct x4,read 128k direct x1,read 4k direct x1,randread"
e6c_rows="$e6c_rows,read 1M buffered x1,read 128k buffered x1,write 1M direct x1"
e6c_rows="$e6c_rows,write 4k direct x1,stat (lookup+getattr) x1"
pre73=dev,libfuse-dev,libfuse-dev-nosplice,uring-entry,libfuse-uring
e6d_arms=uring,uring-zc,uring-zc-adaptive

# spec RUN: sets fs (tmpfs, ext4 or xfs), args (transport-bench arguments) and kernel
spec() {
  kernel=${KERNEL:-v7.3.9}
  case $1 in
    plan-ext4-warm) fs=ext4 args="--suite plan --transports $all7 --backing-cache warm" ;;
    plan-xfs-warm) fs=xfs args="--suite plan --transports $all7 --backing-cache warm" ;;
    # fuser against libfuse like for like, the whole plan suite
    h2h-ext4-warm) fs=ext4 args="--suite plan --transports $h2h --backing-cache warm" ;;
    h2h-xfs-warm) fs=xfs args="--suite plan --transports $h2h --backing-cache warm" ;;
    cold-ext4) fs=ext4 args="--suite plan --transports uring-entry,uring,uring-zc,libfuse-bufpool --backing-cache cold" ;;
    cold-xfs) fs=xfs args="--suite plan --transports uring-entry,uring,uring-zc,libfuse-bufpool --backing-cache cold" ;;
    cross-ext4-warm) fs=ext4 args="--suite crossover --transports uring,uring-zc --backing-cache warm" ;;
    cross-xfs-warm) fs=xfs args="--suite crossover --transports uring,uring-zc --backing-cache warm" ;;
    cross-ext4-cold) fs=ext4 args="--suite crossover --transports uring,uring-zc --backing-cache cold" ;;
    cross-xfs-cold) fs=xfs args="--suite crossover --transports uring,uring-zc --backing-cache cold" ;;
    # After a merge of master: a few rows of every fuser arm and libfuse, to compare with the
    # runs taken before it
    merge-check-ext4-warm) fs=ext4 args="--suite plan --transports uring-entry,uring,uring-reg,uring-zc,libfuse-bufpool --backing-cache warm" ;;
    # P9: the backing file opened O_DIRECT, so every read goes to the disk; 5 s per row, and
    # bench.sh measures the disk's own O_DIRECT read rate first (disk-rate.txt)
    p9-ext4) fs=ext4 args="--suite plan --transports uring-entry,uring,uring-zc --backing-direct --backing-cache cold --time-based 5" ;;
    # P4: the servers' memory after a metadata-only run, on fresh mounts
    meta) fs=tmpfs args="--suite meta --transports uring-entry,uring,uring-reg,uring-zc,libfuse-bufpool,libfuse-zc" ;;
    # The GCP rerun's rows: P1, P2, P5, P6, P8, P10 (1M direct and buffered), P3, P4; the
    # O_DIRECT rows run 5 s each, so the 1M x4 rows move more than ~100 ms of I/O
    decisive-ext4-warm) fs=ext4 args="--suite plan --transports $all7 --backing-cache warm --time-based 5" ;;
    e6c-618-ext4-warm) fs=ext4 kernel=v6.18.68 args="--suite plan --transports ${TRANSPORTS:-$pre73} --backing-cache warm" ;;
    e6c-739-ext4-warm) fs=ext4 args="--suite plan --transports ${TRANSPORTS:-$pre73,uring,uring-reg,libfuse-bufpool} --backing-cache warm" ;;
    # E6d: zero-copy against copying and against the adaptive routes
    e6d-ext4-warm) fs=ext4 args="--suite ${SUITE:-plan} --transports ${TRANSPORTS:-$e6d_arms} --backing-cache warm" ;;
    e6d-xfs-warm) fs=xfs args="--suite ${SUITE:-plan} --transports ${TRANSPORTS:-$e6d_arms} --backing-cache warm" ;;
    e6d-tmpfs) fs=tmpfs args="--suite ${SUITE:-plan} --transports ${TRANSPORTS:-$e6d_arms}" ;;
    e6d-p9-ext4) fs=ext4 args="--suite plan --transports ${TRANSPORTS:-$e6d_arms} --backing-direct --backing-cache cold" ;;
    # E10: the async API's zero-copy against its bounce paths, sync zero-copy for reference
    async-ext4-warm) fs=ext4 args="--suite plan --transports uring-zc,async-zc,async-bounce --backing-cache warm --time-based 5" ;;
    *) echo "bench-matrix: unknown run $1" >&2; exit 2 ;;
  esac
  case $1 in
    e6d-*) if [ -n "${ROWS:-}" ]; then args="$args --workloads \"$ROWS\""; fi ;;
    e6c-*) args="$args --workloads \"${ROWS:-$e6c_rows}\"" ;;
    cold-*) args="$args --workloads \"$cold_rows\"" ;;
    p9-*) args="$args --workloads \"$p9_rows\"" ;;
    cross-*-cold) args="$args --workloads \"read \"" ;;
    decisive-*) args="$args --workloads \"$decisive_rows\"" ;;
    merge-check-*) args="$args --workloads \"$merge_rows\"" ;;
    async-*) args="$args --workloads \"$async_rows\"" ;;
  esac
}

runs=
for run in "$@"; do
  case $run in
    laptop) runs="$runs plan-ext4-warm plan-xfs-warm cold-ext4 cold-xfs cross-ext4-warm"
      runs="$runs cross-xfs-warm cross-ext4-cold cross-xfs-cold p9-ext4 meta" ;;
    decisive) runs="$runs decisive-ext4-warm p9-ext4 meta" ;;
    *) runs="$runs $run" ;;
  esac
done
for run in $runs; do spec "$run"; done

if [ ! -f "$root/$disk" ]; then
  touch "$root/$disk"
  chattr +C "$root/$disk" 2>/dev/null || true
  # Allocated, not sparse: a read of a hole never reaches the host's device
  fallocate -l "${DISK_GIB:-3}G" "$root/$disk" 2>/dev/null || truncate -s "${DISK_GIB:-3}G" "$root/$disk"
fi

for run in $runs; do
  spec "$run"
  dir=$out/$run
  mkdir -p "$dir"
  rm -f "$root/vm/out/bench.txt" "$root/vm/out/bench.tsv" "$root/vm/out/host-load.tsv" \
    "$root/vm/out/disk-rate.txt"
  guest="/work/vm/guest/bench.sh $common $args ${EXTRA_ARGS:-}"
  case $fs in
    tmpfs) env_guest="env ${EXTRA_ENV:-}" disks= ;;
    *) env_guest="env ${EXTRA_ENV:-} BENCH_DISK=/dev/vda BENCH_FS=$fs" disks=$disk ;;
  esac
  {
    echo "run: $run"
    echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "commit: $(git -C "$root" rev-parse HEAD)$(git -C "$root" diff --quiet || echo ' (dirty)')"
    echo "image: $(docker image inspect -f '{{.Id}}' "${IMAGE:-fuser-uring-vm}")"
    # The id is an index digest under the containerd store and changes with every rebuild,
    # even from cache; the layers are content-addressed
    echo "layers: sha256:$(docker image inspect -f '{{json .RootFS.Layers}}' "${IMAGE:-fuser-uring-vm}" | sha256sum | cut -d' ' -f1)"
    echo "kernel: $kernel ($(grep -c " $kernel/" "$root/vm/kernels.sha256") debs pinned)"
    echo "host: $(uname -sr), $(nproc) CPUs, $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | sed 's/^ //')"
    echo "cpuset: ${CPUSET-0-7}, guest: ${CPUS:-4} vCPUs, ${MEM:-5G}"
    echo "backing: $fs${disks:+ on $disks (virtio-blk, cache=none)}"
    echo "guest command: $env_guest $guest"
  } > "$dir/meta.txt"
  echo "=== $run ($(date -u +%H:%M:%SZ))"
  # The arguments with spaces (--workloads) reach the guest through a script, because vng
  # passes its command line as one string
  printf '#!/bin/sh\nexec %s %s\n' "$env_guest" "$guest" > "$root/vm/out/bench-run.sh"
  chmod +x "$root/vm/out/bench-run.sh"
  rc=0
  ${lock:+flock "$lock"} env KERNEL="$kernel" MEM="${MEM:-5G}" DISKS="$disks" HOST_LOAD="$root/vm/out/host-load.tsv" \
    "$root/vm/vm.sh" /var/out/bench-run.sh > "$dir/guest.log" 2>&1 || rc=$?
  for f in bench.txt bench.tsv host-load.tsv disk-rate.txt; do
    [ -f "$root/vm/out/$f" ] && mv "$root/vm/out/$f" "$dir/$f"
  done
  echo "exit: $rc" >> "$dir/meta.txt"
  echo "    exit $rc, $(grep -c . "$dir/bench.tsv" 2>/dev/null || echo 0) rows"
done
rm -f "$root/vm/out/bench-run.sh"
