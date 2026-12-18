# Kernel VM harness

Runs the FUSE-over-io_uring tests and benchmarks on a kernel newer than the host's. QEMU/KVM
and virtme-ng run inside the `fuser-uring-vm` Docker image, so the host needs only Docker and
a readable and writable `/dev/kvm`: no root and no host packages. The default guest kernel is
the prebuilt Ubuntu mainline 7.3.9, the first release line with the buffer-pool and zero-copy
io_uring commands (FUSE 7.46). It boots in about 10 seconds. `KERNEL=v6.18.68`, the newest 6.x
LTS, is the pinned kernel before them: FUSE-over-io_uring with a buffer per entry only.

```sh
make vm_test                  # image, guest build, then the test suite in a 7.3.9 guest
make vm_test KERNEL=v7.2.15   # any kernel.ubuntu.com/mainline version
make vm_test KERNEL=7.3.9-debug   # 7.3.9 with KASAN and lockdep, built below
make vm_bench                 # transport-bench, the plan suite, about 15 minutes
vm/vm.sh /work/vm/guest/probe.sh   # one command in a guest, as root
```

| File | Role |
|---|---|
| `Dockerfile` | Debian trixie with QEMU, virtme-ng, virtiofsd, the Rust toolchain of `rust-toolchain`, fio, pjdfstest at the revision of `pjdfs.Dockerfile`, libfuse master (`/opt/libfuse/build`), fuse-xfstests at the revision of `xfstests.Dockerfile` (`/opt/fuse-xfstests`) and xfsprogs |
| `vm.sh` | boots a guest and runs one command in it as root |
| `build.sh` | builds the guest's binaries in the image, as the calling user, into `target/vm` |
| `host-load.sh` | samples host load once a second while a guest runs, for `transport-bench --host-load` |
| `guest/test.sh` | `make vm_test`: smoke, lib tests (and the library's with tokio), `fuser-tests linux-io-uring` and `simple`, `zc.sh` and `teardown.sh` (7.3+), `copy_range.sh`, pjdfstest over io_uring, `dmesg` check |
| `guest/zc.sh`, `guest/zc_check.py` | zero-copy reads through `zc_passthrough`: every reader's bytes against the backing files, fio crc32c random reads, as root (ZeroCopy over 1, 2 and 4 rings, `read_from` and `data()`) and as nobody (Bufpool); `ZC_RUNS` picks runs, `ZC_EXAMPLE=async_zc_passthrough` runs the same checks on the `AsyncFilesystem` example (`ReadResponse::from_file`, `ZeroCopyWriteData::write_to`) |
| `guest/teardown.sh` | abort and teardown (M8) on `zc_passthrough --hold-ms`, in every mode (PerEntry, Bufpool, registered, ZeroCopy): kill -9 while READs or WRITEs are held, a lazy unmount under load, `fusermount3 -u` (refused, busy) then `-u -z` while requests are held, a fusectl abort while they are held; each must end the clients, leave no D-state task, no mount, no server (so no ring thread), no panic and no kernel splat; `MODES`, `CASES` and `HOLD_MS` pick a subset |
| `guest/async_cost.sh` | one request through the async API against the sync one, like for like: `bench_fs`, `zc_passthrough` and `async_zc_passthrough` arms over one ext4 file (`BENCH_DISK`), each run's fio rate and latency and the server's context switches and CPU per request, `ARM@TAG` for a build of another commit, `PERF` for `perf stat` and `perf record` passes; `vm/results/e11/README.md` |
| `guest/zc_negative.sh` | the negative control: fio and `zc_check.py` must fail on one corrupted backing byte |
| `guest/zc_read_edges.sh` | zero-copied reads across the end of a file come back short with the backing bytes, and EIO from a backing file on ext4 over a dm-error device reaches the reader as EIO, buffered and O_DIRECT; `ZC_EXAMPLE` as for `zc.sh` |
| `guest/zc_write_check.py` | writes through the mount (buffered, O_DIRECT aligned and skewed, mmap, unaligned overwrites, a hole) and checks the backing files and an uncached read back; `zc.sh` runs it |
| `guest/xfstests.sh`, `guest/xfs_classify.py` | fuse-xfstests' generic quick group on `zc_passthrough` in one mode (`XFS_MODE=zc` or `pool`), with `xfstests.sh`'s exclusions; a pass/fail/notrun/excluded list per test in `/var/out/xfstests-$XFS_MODE.tsv`, and the mounts' io_uring modes and read/write counters from `/var/out/xfstests-$XFS_MODE-mounts.log` |
| `guest/zc_write_ab.sh` | zero-copy writes against plain pools on ext4 and xfs loop devices (`vm/out/ext4.img`, `MEM=5G`), with `WRITE_FIXED` punts counted; `ARMS=pool,before,after,zc` adds a write-only filesystem with and without the opt-in (`vm/results/e5/write-optin-ext4-xfs.txt`) |
| `guest/extents_bench.sh` | a zero-copied READ answered from 1, 4, 16 and 32 extents (`bench_fs --extents`), 128 KiB and 1 MiB, on xfs on a loop device with buffered and `O_DIRECT` backing: throughput and server CPU per GiB, 5 interleaved reps (`MEM=5G`); `vm/results/e16/README.md` |
| `guest/zc_backing_ab.sh` | zero-copy against plain pools on a tmpfs and an ext4 backing file (`vm/out/e4.img`, made on the host with `mke2fs -d`), CPU from `/proc/<pid>/stat`, io-wq punts counted with bpftrace |
| `results/tsv2md.py` | markdown tables from `transport-bench --raw` TSVs; `--max-host-other 5` keeps only quiet runs |
| `guest/bench.sh` | `make vm_bench`: `transport-bench` on a 1 GiB file in guest tmpfs, with `BENCH_EXT4=/var/out/ext4.img` on ext4 on a loop device (`MEM=5G`), or with `BENCH_DISK=/dev/vda BENCH_FS=ext4\|xfs` on a fresh filesystem on a virtio disk (`vm.sh DISKS`), its dirty pages kept in memory so write rows measure the transport |
| `bench-matrix.sh` | the E6 runs by name (`laptop`, `decisive`, or single runs): one guest each, output per run under `OUT/<run>/` with `meta.txt` (commit, image, layers, kernel, CPU set, command); `vm/results/e6/README.md` |
| `gcp-decisive.sh` | the decisive rows on a GCP host with nested KVM: preconditions, image and guest builds, a quiet-host wait, `bench-matrix.sh OUT decisive` pinned to `CPUSET` (2-7), a tarball |
| `kernels.sha256` | the sha256 of each prebuilt kernel's debs (Ubuntu's published checksums); `vm.sh` refuses a mismatch |
| `kernel/v7.3.9.sha256` | the sha256 of the `vmlinuz` unpacked from v7.3.9's pinned debs, which is what boots; `vm.sh` refuses a mismatch, as it does for `kernel/7.3.9-debug.sha256` |
| `libfuse/patch_passthrough_hp.py` | adds `--backing-buffered` (and, on the zero-copy draft, `--max-write`) to libfuse's `passthrough_hp` at image build |
| `guest/copy_range.sh`, `guest/copy_range_check.py` | `copy_file_range(2)` through `simple` on an xfs loop device, over `/dev/fuse`, io_uring and the async API: a 5 GiB copy is one `FUSE_COPY_FILE_RANGE_64` request answered whole, plus a copy between offsets past 4 GiB; then the kernel's fallback on `zc_passthrough`, which has no `copy_file_range`: one request of each opcode answered `ENOSYS`, then none |
| `guest/splice_check.sh` | spliced READ replies over `/dev/fuse` (`make vm_test`): every read of a bench_fs mount, direct and buffered, 4k to 1M, on tmpfs and ext4 backing files, against the backing file, with the splices counted; and the pread fallback when the pipe cannot grow |
| `guest/profile.sh` | a `transport-bench --around` hook that profiles each run's filesystem: `PROFILE_MODE=stat` (perf stat), `record` (perf record of the guest, folded for FlameGraph), `bpf` (bpftrace counts of syscalls, allocations, faults, switches, io-wq work), `lat` (exact syscall, off-CPU and user time per thread) or `uring` (fixed operations punted to io-wq, their completion times, the workers' waits); `vm/results/e6c/README.md` |
| `guest/wait-quiet.sh` | a `transport-bench --around` hook that holds each run until the host outside the VM has been quiet for a few seconds (`QUIET_OTHER`, `QUIET_SECS`, `QUIET_MAX`) |
| `guest/nowait_probe.sh`, `guest/probe/nowait_probe.c` | which fixed reads and writes io_uring completes inline or hands to io-wq, with and without `RWF_NOWAIT`, on tmpfs, ext4, xfs and a pipe (`vm/results/e6d/nowait-probe-739.txt`) |
| `guest/disk_probe.sh` | lists the guest's virtio disks and makes ext4 and xfs on each |
| `guest/libfuse_zc_probe.sh` | runs the libfuse zero-copy draft (`/opt/libfuse-zc`) once with debug output; on 7.3.9 it aborts |

The guest sees the repository read-only at `/work` and `vm/out` read-write at `/var/out`; its
root is the image's filesystem with tmpfs over `/tmp`, `/var` and `/etc`, so mounts and
scratch files go to `/tmp` or `/dev/shm`. `fuse.enable_uring=1` is on the kernel command line.
The tree is read-only in the guest, so `fuser-tests` takes its examples from `target/vm`
(`FUSER_TESTS_PREBUILT`) instead of building them.

`vm.sh` reads `KERNEL`, `CPUS` (4), `MEM` (4G), `CPUSET` (`0-7`, the P-cores of the i7-1260P
this was written on; empty for no pinning), `VM_CACHE` (`vm/.cache`, about 380 MB per kernel),
`VM_NAME`, `HOST_LOAD` and `DISKS` (images under the repository, attached as virtio-blk disks
`/dev/vda`... with `cache=none`, so a guest that drops its caches reads the host's device). It
gives the kernel cache and `vm/out` back to the caller after the guest, also when the container
is stopped. `make vm_bench BENCH_ARGS='...'` overrides the benchmark arguments;
`PJDFS=0` is not passed through `make`, run `vm/vm.sh env PJDFS=0 /work/vm/guest/test.sh`
to skip pjdfstest (about 3 minutes per io_uring mode; it runs with buffer pools where the
kernel has them and with a payload buffer per entry; about 16 minutes per mode in a nested guest
on an 8-vCPU cloud VM). Each step of `test.sh` has its own timeout, about three times its
slowest measured time (60 s for the probe, 2700 s for each pjdfstest run). A step that runs past
it is stopped and fails under its own name, so a hung test cannot hold the guest. `STEP_TIMEOUT`
replaces every step's timeout.

## The debug kernel

`KERNEL=7.3.9-debug` boots linux 7.3.9 built with KASAN (generic, inline), lockdep through
`PROVE_LOCKING`, `DEBUG_LIST`, `DEBUG_ATOMIC_SLEEP` and the hung task detector (60 s), for the
abort and teardown tests: a use-after-free, a lock-order inversion, list corruption or a sleep in
atomic context shows up in `dmesg`, which `test.sh` and `teardown.sh` check. FUSE, its io_uring
transport, CUSE, io_uring, virtio, 9p, ext4, xfs and loop devices are built in, so the guest
needs no modules. `make vm_test`
takes about 1.5 times as long on it (2771 s against 1813 s; see `vm/results/e9`).

The kernel is not downloaded but built, once, in the image, as the calling user:

```sh
curl -O https://cdn.kernel.org/pub/linux/kernel/v7.x/linux-7.3.9.tar.xz
curl -O https://cdn.kernel.org/pub/linux/kernel/v7.x/sha256sums.asc
gpg --auto-key-locate clear,wkd --locate-keys autosigner@kernel.org
gpg --verify sha256sums.asc && grep linux-7.3.9.tar.xz sha256sums.asc | sha256sum -c -
vm/kernel/build-debug.sh linux-7.3.9.tar.xz /tmp/linux-debug 16
mkdir -p vm/.cache/7.3.9-debug && cp /tmp/linux-debug/out/bzImage vm/.cache/7.3.9-debug/
```

`build-debug.sh` merges `vm/kernel/debug.config` over `vng --kconfig`, fails if an option of the
fragment did not survive `olddefconfig`, and fixes the build stamps, so the same tarball and
image give the same bzImage: `vm.sh` boots it only if its sha256 is the one in
`vm/kernel/7.3.9-debug.sha256`. `vm/kernel/7.3.9-debug.config` is the full config it was built
with. The build tree takes about 3.3 GB and 6 minutes at `-j 16`.

Two virtme-ng 1.35 quirks are handled in `vm.sh` and the image: it looks for modules under
`lib/` while the Ubuntu debs unpack them under `usr/lib/` (a symlink in the cache), and the
guest needs `udev` to load `virtio_console`.

## Benchmark noise

The guest shares the host's CPUs with everything else on it. `transport-bench` therefore
mounts all transports at once and runs each workload on every transport back to back, in the
orders of a balanced Latin square (each transport in every position, and after every other
transport, equally often), and records per run the guest's busy and steal percentages and load, and
from `host-load.sh` the host's load, busy percentage and busy percentage outside the VM's
container. The last table of its output summarizes them per repetition; `vm/out/bench.tsv`
has every run. Count a difference only where the min-max spreads are disjoint, and rerun
repetitions whose host "other" load is high.

## Known failures at the time of writing

- `session::uring_test::dropped_from_fd_session_aborts_the_connection` fails intermittently
  as root in the guest, on 7.3.9 (2 of 9 full runs) and on 7.2.15 (1 of 9): the `stat`
  after dropping the session gets `ECANCELED` instead of `ENOTCONN`/`ECONNABORTED`. The
  ring is torn down while the connection still takes requests, and a request handed to an
  entry whose command is being cancelled ends with `-ECANCELED`
  (`fuse_uring_send_in_task`, `fs/fuse/dev_uring.c`). On a host it only runs as root.
