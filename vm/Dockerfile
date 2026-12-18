# Build and VM environment for the FUSE-over-io_uring tests on kernels newer than the host's.
# Holds QEMU, virtme-ng, the Rust toolchain of rust-toolchain, fio, pjdfstest and a libfuse
# master build for comparison runs, so nothing is installed on the host. vm/vm.sh runs it
# with --device /dev/kvm. The base image is pinned by digest; apt packages are not, so
# vm/results/e6/image.txt records the installed versions of the image a bench ran on.
FROM debian:trixie@sha256:3cda3ca472ce45507a5109c6a3907093e24d9ae67d55954c9a07a45665dafba2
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
# passthrough_hp gains --backing-buffered (libfuse/patch_passthrough_hp.py), so transport-bench
# can serve O_DIRECT clients from a buffered backing file as bench_fs does.
COPY libfuse/patch_passthrough_hp.py /opt/patch_passthrough_hp.py
ARG LIBFUSE_REV=12de0f60f9ab
RUN git clone https://github.com/libfuse/libfuse /opt/libfuse && cd /opt/libfuse \
    && git checkout "$LIBFUSE_REV" && python3 /opt/patch_passthrough_hp.py /opt/libfuse \
    && meson setup build --buildtype=release -Denable-io-uring=true -Dexamples=true \
         -Dtests=false -Dutils=false -Duseroot=false \
    && ninja -C build \
    && grep -q 'HAVE_URING' build/fuse_config.h \
    && ldd build/example/passthrough_hp | grep -q /opt/libfuse/build

# fuse-xfstests at the revision xfstests.Dockerfile uses, for the generic quick group on
# examples/zc_passthrough (vm/guest/xfstests.sh), and the two users its permission tests need.
# The guest's root is read-only, so the tree is copied to /tmp before a run; /code/logs, where
# its fuser mount helper logs, points there too.
RUN apt-get update && apt-get install -y --no-install-recommends \
      xfsprogs xfslibs-dev uuid-dev uuid-runtime libattr1-dev libacl1-dev libaio-dev attr acl \
      quota bsdextrautils dbench psmisc libcap2-bin acct libgdbm-dev libgdbm-compat-dev \
      gawk file bc util-linux \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m fsgqa && useradd -m fsgqa2 \
    && mkdir -p /code && ln -s /tmp/xfstests-logs /code/logs
ARG FUSE_XFSTESTS_REV=fleetfs-xfs-v2026.03.20
RUN git clone https://github.com/fleetfs/fuse-xfstests /opt/fuse-xfstests \
    && cd /opt/fuse-xfstests && git checkout "$FUSE_XFSTESTS_REV" && make -j4

# The zero-copy draft of libfuse's io_uring (Joanne Koong's jk/zero_copy_v7: buffer pools and
# zero-copy reads and writes for 7.46, on a 3.18 base), for transport-bench's libfuse-zc column.
# Same patch, which also gives its passthrough_hp the --max-write that master has, and
# libfuse/patch_libfuse_zc.py, without which the draft's example copies instead of zero-copying
# and aborts at unmount. Its 3.18 base enables io_uring only with libnuma.
COPY libfuse/patch_libfuse_zc.py /opt/patch_libfuse_zc.py
ARG LIBFUSE_ZC_REV=42950a86
RUN apt-get update && apt-get install -y --no-install-recommends libnuma-dev \
    && rm -rf /var/lib/apt/lists/* \
    && git clone https://github.com/joannekoong/libfuse /opt/libfuse-zc && cd /opt/libfuse-zc \
    && git checkout "$LIBFUSE_ZC_REV" && python3 /opt/patch_passthrough_hp.py /opt/libfuse-zc \
    && python3 /opt/patch_libfuse_zc.py /opt/libfuse-zc \
    && meson setup build --buildtype=release -Denable-io-uring=true -Dexamples=true \
         -Dtests=false -Dutils=false -Duseroot=false \
    && grep -q 'HAVE_URING' build/fuse_config.h \
    && ninja -C build \
    && ldd build/example/passthrough_hp | grep -q /opt/libfuse-zc/build

# mkfs.ext4 for the benchmark disks the guest formats (vm/guest/bench.sh BENCH_FS=ext4)
RUN apt-get update && apt-get install -y --no-install-recommends e2fsprogs \
    && rm -rf /var/lib/apt/lists/*

# Profilers for the E6c root-causing (vm/guest/profile.sh): perf (Debian's, which reads newer
# kernels' perf_event ABI) and FlameGraph's folding and SVG scripts at a fixed revision.
ARG FLAMEGRAPH_REV=41fee1f99f9276008b7cd112fca19dc3ea84ac32
RUN apt-get update && apt-get install -y --no-install-recommends linux-perf ltrace \
    && rm -rf /var/lib/apt/lists/* \
    && git clone https://github.com/brendangregg/FlameGraph /opt/FlameGraph \
    && cd /opt/FlameGraph && git checkout "$FLAMEGRAPH_REV"
