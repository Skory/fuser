# Build and VM environment for the FUSE-over-io_uring tests on kernels newer than the host's.
# Holds QEMU, virtme-ng, the Rust toolchain of rust-toolchain, fio, pjdfstest and a libfuse
# master build for comparison runs, so nothing is installed on the host. vm/vm.sh runs it
# with --device /dev/kvm. The first two layers match the original harness so its cache is
# reused.
FROM debian:trixie
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl xz-utils zstd git \
      qemu-system-x86 virtme-ng virtiofsd busybox-static kmod procps iproute2 \
      build-essential flex bison bc libelf-dev libssl-dev dwarves cpio python3 pkg-config \
      rustc cargo fuse3 libfuse3-dev fio strace bpftrace \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /work
# virtme-init needs udevd in the guest to load virtio_console when booting distro kernels
# that ship it as a module (the Ubuntu mainline builds do).
RUN apt-get update && apt-get install -y --no-install-recommends udev && rm -rf /var/lib/apt/lists/*

# meson, ninja and liburing for libfuse; autotools and prove for pjdfstest.
RUN apt-get update && apt-get install -y --no-install-recommends \
      meson ninja-build liburing-dev autoconf automake libtool perl \
    && rm -rf /var/lib/apt/lists/* \
    && echo user_allow_other >> /etc/fuse.conf

# The pjdfstest revision pjdfs.Dockerfile uses.
ARG PJDFSTEST_REV=d3beed6f5f15c204a8af3df2f518241931a42e94
RUN git clone https://github.com/fleetfs/pjdfstest /opt/pjdfstest && cd /opt/pjdfstest \
    && git checkout "$PJDFSTEST_REV" && autoreconf -ifs && ./configure && make pjdfstest

# libfuse master with io_uring and buffer pools (3.19.0-rc0), for the libfuse columns of
# transport-bench. Binaries stay in the build tree and find its libfuse3.so by rpath.
ARG LIBFUSE_REV=12de0f60f9ab
RUN git clone https://github.com/libfuse/libfuse /opt/libfuse && cd /opt/libfuse \
    && git checkout "$LIBFUSE_REV" \
    && meson setup build --buildtype=release -Denable-io-uring=true -Dexamples=true \
         -Dtests=false -Dutils=false -Duseroot=false \
    && ninja -C build \
    && grep -q 'HAVE_URING' build/fuse_config.h \
    && ldd build/example/passthrough_hp | grep -q /opt/libfuse/build
