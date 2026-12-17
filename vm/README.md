# Kernel VM harness

Runs the FUSE-over-io_uring tests and benchmarks on a kernel newer than the host's. QEMU/KVM
and virtme-ng run inside the `fuser-uring-vm` Docker image, so the host needs only Docker and
a readable and writable `/dev/kvm`: no root and no host packages. The default guest kernel is
the prebuilt Ubuntu mainline 7.3.9, the first release line with the buffer-pool and zero-copy
io_uring commands (FUSE 7.46). It boots in about 10 seconds.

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
| `guest/test.sh` | `make vm_test`: smoke, lib tests, `fuser-tests linux-io-uring` and `simple`, `zc.sh` and `teardown.sh` (7.3+), pjdfstest over io_uring, `dmesg` check |
| `guest/zc.sh`, `guest/zc_check.py` | zero-copy reads through `zc_passthrough`: every reader's bytes against the backing files, fio crc32c random reads, as root (ZeroCopy over 1, 2 and 4 rings, `read_from` and `data()`) and as nobody (Bufpool); `ZC_RUNS` picks runs |
| `guest/teardown.sh` | abort and teardown (M8) on `zc_passthrough --hold-ms`, in every mode (PerEntry, Bufpool, registered, ZeroCopy): kill -9 while READs or WRITEs are held, a lazy unmount under load, `fusermount3 -u` (refused, busy) then `-u -z` while requests are held, a fusectl abort while they are held; each must end the clients, leave no D-state task, no mount, no server (so no ring thread), no panic and no kernel splat; `MODES`, `CASES` and `HOLD_MS` pick a subset |
| `guest/zc_negative.sh` | the negative control: fio and `zc_check.py` must fail on one corrupted backing byte |
| `guest/zc_write_check.py` | writes through the mount (buffered, O_DIRECT aligned and skewed, mmap, unaligned overwrites, a hole) and checks the backing files and an uncached read back; `zc.sh` runs it |
| `guest/xfstests.sh`, `guest/xfs_classify.py` | fuse-xfstests' generic quick group on `zc_passthrough` in one mode (`XFS_MODE=zc` or `pool`), with `xfstests.sh`'s exclusions; a pass/fail/notrun/excluded list per test in `/var/out/xfstests-$XFS_MODE.tsv`, and the mounts' io_uring modes and read/write counters from `/var/out/xfstests-$XFS_MODE-mounts.log` |
| `guest/zc_write_ab.sh` | zero-copy writes against plain pools on ext4 and xfs loop devices (`vm/out/ext4.img`, `MEM=5G`), with `WRITE_FIXED` punts counted; `ARMS=pool,before,after,zc` adds a write-only filesystem with and without the opt-in (`vm/results/e5/write-optin-ext4-xfs.txt`) |
| `guest/zc_backing_ab.sh` | zero-copy against plain pools on a tmpfs and an ext4 backing file (`vm/out/e4.img`, made on the host with `mke2fs -d`), CPU from `/proc/<pid>/stat`, io-wq punts counted with bpftrace |
| `results/tsv2md.py` | markdown tables from `transport-bench --raw` TSVs; `--max-host-other 5` keeps only quiet runs |
| `guest/bench.sh` | `make vm_bench`: `transport-bench` on a 1 GiB file in guest tmpfs, or with `BENCH_EXT4=/var/out/ext4.img` on ext4 on a loop device (`MEM=5G`) |

The guest sees the repository read-only at `/work` and `vm/out` read-write at `/var/out`; its
root is the image's filesystem with tmpfs over `/tmp`, `/var` and `/etc`, so mounts and
scratch files go to `/tmp` or `/dev/shm`. `fuse.enable_uring=1` is on the kernel command line.
The tree is read-only in the guest, so `fuser-tests` takes its examples from `target/vm`
(`FUSER_TESTS_PREBUILT`) instead of building them.

`vm.sh` reads `KERNEL`, `CPUS` (4), `MEM` (4G), `CPUSET` (`0-7`, the P-cores of the i7-1260P
this was written on; empty for no pinning), `VM_CACHE` (`vm/.cache`, about 380 MB per kernel),
`VM_NAME` and `HOST_LOAD`. `make vm_bench BENCH_ARGS='...'` overrides the benchmark arguments;
`PJDFS=0` is not passed through `make`, run `vm/vm.sh env PJDFS=0 /work/vm/guest/test.sh`
to skip pjdfstest (about 3 minutes per io_uring mode; it runs with buffer pools where the
kernel has them and with a payload buffer per entry). Each step of `test.sh` is stopped after
`STEP_TIMEOUT` seconds (900) and counted as failed, so a hung test cannot hold the guest.

## The debug kernel

`KERNEL=7.3.9-debug` boots linux 7.3.9 built with KASAN (generic, inline), lockdep through
`PROVE_LOCKING`, `DEBUG_LIST`, `DEBUG_ATOMIC_SLEEP` and the hung task detector (60 s), for the
abort and teardown tests: a use-after-free, a lock-order inversion, list corruption or a sleep in
atomic context shows up in `dmesg`, which `test.sh` and `teardown.sh` check. FUSE, its io_uring
transport, CUSE, io_uring, virtio and 9p are built in, so the guest needs no modules. It boots in
about 25 seconds and runs the suite about twice as slowly as the release kernel.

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
mounts all transports at once and runs each workload on every transport back to back in a
rotating order, and records per run the guest's busy and steal percentages and load, and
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
