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
#   DISKS     disk images under the repository, space-separated, attached in order as virtio-blk
#             disks /dev/vda, /dev/vdb, ... with the host page cache bypassed (cache=none), so
#             a guest that drops its caches reads them from the host's device
#   IMAGE     fuser-uring-vm
# A prebuilt kernel's debs must match vm/kernels.sha256 (Ubuntu's published checksums); one
# not listed there runs with a warning. The kernel unpacked from them must also match
# vm/kernel/$KERNEL.sha256 where that file exists (v7.3.9).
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

disks=
for disk in ${DISKS:-}; do
  [ -f "$root/$disk" ] || { echo "vm.sh: no disk image $disk under $root" >&2; exit 2; }
  disks="$disks $disk"
done

rc=0
docker run --rm --name "$name" -e CPUS="${CPUS:-4}" -e MEM="${MEM:-4G}" -e DISKS="$disks" \
  -e HOST_IDS="$(id -u):$(id -g)" --device /dev/kvm ${cpuset:+--cpuset-cpus "$cpuset"} \
  -v "$cache:/root/.cache/virtme-ng" -v "$root:/work" "${IMAGE:-fuser-uring-vm}" sh -c '
    kernel=$1; shift
    # Everything the guest or the boot wrote as root goes back to the caller, also when the
    # container is stopped: docker stop signals this shell, which runs vng in the background
    # so the trap can run at once
    give_back() {
      chown -R "$HOST_IDS" /root/.cache/virtme-ng /work/vm/out 2>/dev/null || true
    }
    trap "give_back; [ -n \"\${vng:-}\" ] && kill \$vng 2>/dev/null; exit 143" TERM INT
    case $kernel in
      v*) # vng 1.35 looks for modules under lib/, the Ubuntu debs unpack them under usr/lib/
          d=/root/.cache/virtme-ng/$kernel/amd64
          if [ ! -d "$d" ]; then
            echo "downloading kernel $kernel" >&2
            vng -r "$kernel" -- true >/dev/null 2>&1 || true
          fi
          sums=$(grep " $kernel/" /work/vm/kernels.sha256 || true)
          if [ -z "$sums" ]; then
            echo "vm.sh: kernel $kernel is not pinned in vm/kernels.sha256" >&2
          elif ! (cd /root/.cache/virtme-ng && echo "$sums" | sha256sum -c --quiet); then
            echo "vm.sh: kernel $kernel does not match vm/kernels.sha256" >&2
            give_back; exit 3
          fi
          # The kernel unpacked from the debs, which vng boots, is checked too where it is pinned
          if [ -f "/work/vm/kernel/$kernel.sha256" ] \
            && ! (cd "$d/boot" && sha256sum -c --quiet "/work/vm/kernel/$kernel.sha256"); then
            echo "vm.sh: $d/boot does not match vm/kernel/$kernel.sha256" >&2
            give_back; exit 3
          fi
          [ -e "$d/lib" ] || ln -s usr/lib "$d/lib" ;;
    esac
    qemu=
    for disk in $DISKS; do
      n=$((${n:-0} + 1))
      qemu="$qemu -drive file=/work/$disk,if=none,id=d$n,format=raw,cache=none,aio=native"
      qemu="$qemu -device virtio-blk-pci,drive=d$n,serial=bench$n"
    done
    vng -r "$kernel" --cpus "$CPUS" --memory "$MEM" --user root \
      --rwdir=/var/out=/work/vm/out --append fuse.enable_uring=1 \
      ${qemu:+--qemu-opts "$qemu"} -- "$@" &
    vng=$!
    wait $vng
    rc=$?
    give_back
    exit $rc
  ' sh "$kernel" "$@" || rc=$?

if [ -n "$sampler" ]; then
  kill "$sampler" 2>/dev/null || true
  wait "$sampler" 2>/dev/null || true
fi
exit $rc
