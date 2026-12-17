#!/bin/sh
# Boots a guest kernel with QEMU/KVM inside the fuser-uring-vm image and runs one command in
# it as root, so FUSE-over-io_uring can be tested on a newer kernel than the host's.
#
#   vm/vm.sh [guest command...]        e.g.  vm/vm.sh /work/vm/guest/probe.sh
#
# The guest sees the repository at /work (read-only) and vm/out read-write at /var/out; its
# root is the image's filesystem with tmpfs over /tmp, /var and /etc. Environment:
#   KERNEL    v7.3.9 (default): a prebuilt Ubuntu mainline kernel, downloaded once;
#             7.3.9-debug: the KASAN and lockdep build of vm/kernel/build-debug.sh, at
#             $VM_CACHE/7.3.9-debug/bzImage, booted only if its sha256 is the one pinned in
#             vm/kernel/7.3.9-debug.sha256; or the path of a built kernel tree under /work
#   CPUS (4), MEM (4G)
#   CPUSET    host CPUs of the container (0-7, the P-cores of an i7-1260P; "" for all)
#   VM_CACHE  host directory caching the downloaded kernels (vm/.cache)
#   VM_NAME   container name (fuser-vm-<pid>)
#   HOST_LOAD host file to sample the host's load into while the guest runs (vm/host-load.sh)
#   IMAGE     fuser-uring-vm
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
kernel=${KERNEL:-v7.3.9}
cache=${VM_CACHE:-$root/vm/.cache}
name=${VM_NAME:-fuser-vm-$$}
cpuset=${CPUSET-0-7}
mkdir -p "$cache" "$root/vm/out"
case $kernel in
  7.3.9-debug)
    if ! (cd "$cache/$kernel" 2>/dev/null && sha256sum -c --quiet "$root/vm/kernel/$kernel.sha256"); then
      echo "vm.sh: $cache/$kernel/bzImage is missing or not the build pinned in" \
        "vm/kernel/$kernel.sha256; build it with vm/kernel/build-debug.sh (vm/README.md)" >&2
      exit 1
    fi
    kernel=/root/.cache/virtme-ng/$kernel/bzImage ;;
esac

sampler=
if [ -n "${HOST_LOAD:-}" ]; then
  "$root/vm/host-load.sh" "$name" "$HOST_LOAD" &
  sampler=$!
fi

rc=0
docker run --rm --name "$name" -e CPUS="${CPUS:-4}" -e MEM="${MEM:-4G}" \
  -e HOST_IDS="$(id -u):$(id -g)" --device /dev/kvm ${cpuset:+--cpuset-cpus "$cpuset"} \
  -v "$cache:/root/.cache/virtme-ng" -v "$root:/work" "${IMAGE:-fuser-uring-vm}" sh -c '
    kernel=$1; shift
    case $kernel in
      v*) # vng 1.35 looks for modules under lib/, the Ubuntu debs unpack them under usr/lib/
          d=/root/.cache/virtme-ng/$kernel/amd64
          if [ ! -d "$d" ]; then
            echo "downloading kernel $kernel" >&2
            vng -r "$kernel" -- true >/dev/null 2>&1 || true
          fi
          [ -e "$d/lib" ] || ln -s usr/lib "$d/lib"
          chown -R "$HOST_IDS" /root/.cache/virtme-ng ;;
    esac
    vng -r "$kernel" --cpus "$CPUS" --memory "$MEM" --user root \
      --rwdir=/var/out=/work/vm/out --append fuse.enable_uring=1 -- "$@"
    rc=$?
    chown -R "$HOST_IDS" /work/vm/out
    exit $rc
  ' sh "$kernel" "$@" || rc=$?

if [ -n "$sampler" ]; then
  kill "$sampler" 2>/dev/null || true
  wait "$sampler" 2>/dev/null || true
fi
exit $rc
