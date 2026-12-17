#!/bin/sh
# Builds the 7.3.9-debug guest kernel (KASAN, lockdep, DEBUG_LIST, DEBUG_ATOMIC_SLEEP) inside
# the fuser-uring-vm image, as the calling user, never on the host.
#
#   vm/kernel/build-debug.sh <linux-7.3.9.tar.xz> <build dir> [jobs]
#
# The tarball must already be checked against kernel.org's signed sha256sums (vm/README.md).
# The config is `vng --kconfig` with debug.config merged over it; the build fails if any
# option of the fragment did not survive olddefconfig. Writes bzImage, config and
# bzImage.sha256 to <build dir>/out; vm/kernel/7.3.9-debug.sha256 pins the result, which
# vm/vm.sh checks before it boots KERNEL=7.3.9-debug from $VM_CACHE/7.3.9-debug/bzImage.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
tarball=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
build=$(mkdir -p "$2" && cd "$2" && pwd)
jobs=${3:-16}
mkdir -p "$build/out"
# Fixed build stamps, so that the same tarball, fragment and image give the same bzImage
exec docker run --rm --user "$(id -u):$(id -g)" -e HOME=/tmp -e JOBS="$jobs" \
  -e KBUILD_BUILD_TIMESTAMP=2026-12-14 -e KBUILD_BUILD_USER=fuser -e KBUILD_BUILD_HOST=vm -e KBUILD_BUILD_VERSION=1 \
  -v "$tarball:/src/linux.tar.xz:ro" -v "$here:/frag:ro" -v "$build:/build" -w /build \
  "${IMAGE:-fuser-uring-vm}" sh -euc '
    [ -d linux ] || { mkdir linux && tar -xJf /src/linux.tar.xz -C linux --strip-components=1; }
    cd linux
    # The fragment goes last, over virtme'"'"'s own, which turns debug info on
    vng --kconfig >/dev/null
    scripts/kconfig/merge_config.sh -m -Q .config /frag/debug.config >/dev/null
    make -s olddefconfig
    missing=$(grep -E "^CONFIG_[A-Z0-9_]+=" /frag/debug.config | while read -r opt; do
      key=${opt%%=*}; val=${opt#*=}
      case $val in
        n) grep -q "^$key=" .config && echo "$opt (set)" ;;
        *) grep -qx "$opt" .config || echo "$opt" ;;
      esac
    done)
    if [ -n "$missing" ]; then echo "options lost by olddefconfig:" "$missing" >&2; exit 1; fi
    make -s -j "$JOBS" bzImage
    cp arch/x86/boot/bzImage ../out/bzImage
    cp .config ../out/config
    (cd ../out && sha256sum bzImage > bzImage.sha256)
    cat ../out/bzImage.sha256
  '
