# E6c: why libfuse beat fuser on the copying paths, and the fixes

E6 found libfuse master's `passthrough_hp` ahead of fuser where neither side has zero-copy:
1M direct reads at 0.81x / 0.77x (fuser `pool` over libfuse bufpool) with libfuse using about
28% less CPU per GiB, 4k direct reads at 1.07x, random 4k reads at 1.10-1.13x. Zero-copy needs
FUSE 7.46 (Linux 7.3), so on every older kernel the copying paths are what users get. E6c
compares them like for like on a pre-7.3 kernel and on 7.3.9, finds the causes, and fixes the
ones in fuser.

Everything here ran on beast, a shared 48-CPU cloud VM with other agents' load on it. Its
numbers are **relative only**. The absolute numbers are for a quiet host (`vm/gcp-decisive.sh`).

## What exists on which kernel

| path | kernel | fuser (bench_fs) | libfuse (`passthrough_hp`) |
|---|---|---|---|
| `/dev/fuse` | every | `dev`: `read(2)` per request, `writev(2)` per reply; after E6c, READs served with `read_from` splice from two pages on | `libfuse-dev`: splice by default for request reads, READ replies and writes; `libfuse-dev-nosplice`: `read`/`writev` with a `posix_memalign` buffer per READ |
| FUSE-over-io_uring, a buffer per entry | 6.14+ (FUSE 7.42), `fuse.enable_uring=1` | `uring-entry`; `uring` and `uring-reg` fall back to it before 7.3 | `-o io_uring` (`libfuse-uring`) |
| kernel buffer pools | 7.3+ (FUSE 7.46) | `uring` | none: libfuse registers its pools |
| registered pools | 7.3+ | `uring-reg` | `-o io_uring -o io_uring_bufpool` (`libfuse-bufpool`) |
| zero-copy | 7.3+, as root | `uring-zc` | Joanne Koong's draft only (E6) |

So the like-for-like pairs are: `dev` and `libfuse-dev` (and `libfuse-dev-nosplice`) on every
kernel; `uring-entry` and `libfuse-uring` from 6.14; `uring-reg` and `libfuse-bufpool` on 7.3.
The pre-7.3 guest is Ubuntu mainline **6.18.68**, the newest 6.x LTS, pinned by checksum in
`vm/kernels.sha256` like 7.3.9. Every pair runs with the same threads (4 readers on
`/dev/fuse`, each on a cloned fd: bench_fs `--n-threads 4 --clone-fd`, passthrough_hp
`--num-threads=4 --clone-fd`; 4 rings or queues, one per vCPU, each pinned), queue depth 8,
`max_write` 1 MiB, the same warm backing file on ext4 on a virtio disk, the passthrough_hp
`--backing-buffered` patch from E6, and the guest on its own pinned host CPUs.

## Gaps, causes, fixes

| gap (E6, or E6c's first runs) | cause, with the evidence | fix | before -> after, on beast (5 reps, paired, k/5) |
|---|---|---|---|
| 1M direct reads: fuser `pool` 0.81x / 0.77x libfuse bufpool, libfuse 28% less CPU per GiB; like for like (`uring-reg`, verify-E6) 0.86x | `ReplyData::read_from` went through `fill()`, which zeroes the reply buffer before the closure runs (`ptr::write_bytes` over the ring entry's payload; `vec![0; len]`, a calloc, on `/dev/fuse`). Exact server timing (`profiles/*-lat-zeroing`): user time between syscalls 30.5/42.9/38.1 us per 1M READ on 6.18 per-entry, libfuse 13.2/8.8/15.1; 20.6-26.7 us on 7.3.9 pools, libfuse 4.3-7.9. The pread and the commit's kernel copy take the same time in both | `read_from` reads into the buffer without zeroing it (`RingCommit::fill_stale`; on `/dev/fuse` a `pread` into a `Vec`'s spare capacity). `fill()` keeps its zeroed buffer | 7.3.9 `uring-reg` / libfuse bufpool, 1M direct: **0.91 (0/5) -> 1.01 (3/5)**; x4 0.93 -> 1.04 (5/5). `uring-reg` after/before: 1.13 (5/5), x4 1.14 (5/5, disjoint); server CPU 0.87x (5/5). User time after: 9.9/12.4/13.4 us (6.18), 5.5-8.9 us (7.3.9) |
| `/dev/fuse` 1M direct reads, libfuse ahead on 6.18 (smoke: 3992 vs 3254 MB/s) | libfuse's passthrough_hp splices READ replies (file -> pipe -> `/dev/fuse`: one copy, by the kernel); fuser `pread`s into a buffer and `writev`s it (two). Syscall counts (`profiles/618-counts`): libfuse 3 splices + 1 vmsplice per READ, fuser 1 pread + 1 writev; profiled pread 74-91 us of 250-460 us on-CPU per 1M READ. libfuse `--nosplice` falls far behind: 263195 page faults per GiB, a fresh `posix_memalign` mapping per READ | `read_from` over `/dev/fuse` splices from two pages on: header written into a per-thread pipe, the file's pages spliced after it, the whole message spliced to the device, no `SPLICE_F_MOVE`; pread fallback when the pipe cannot grow or the file cannot be spliced | 6.18 `/dev/fuse` / libfuse `/dev/fuse`, 1M direct: **0.85 (2/5) -> 1.01 (3/5)**; x4 1.04 -> 1.35; 128k 1.03 -> 1.30 (5/5). fuser after/before: 1M 1.26 (3/5), x4 1.36 (4/5), 128k 1.18 (4/5); server CPU 0.76x, 0.64x, 0.58x |
| 6.18 per-entry io_uring vs libfuse io_uring: 0.86 at 1M | the same zeroing | the same fix | **0.86 (0/5) -> 0.92 (1/5)**; fuser after/before 1.09 (5/5), server CPU 0.89x (5/5) |
| 4k direct and random reads, 1.07x and 1.10-1.13x libfuse (E6, laptop) | left: about 0.5-2 us more user time per request than libfuse (7.3.9: 1.5-2.2 vs 1.1-1.5 us at 4k; 6.18: 6.3-6.7 vs 4.1-4.5 us at 128k). Per READ on the ring path fuser takes about 12 uncontended lock pairs, a `Vec` reallocation for `pending` (one malloc and free per request: 1045 per 1024 requests, 16.7 bytes each), an `Arc` clone, `thread::current()`, and a `debug!` that the bench's `RUST_LOG=...,fuser::session=debug` sends into env_logger's filter. A 4k request is about 5 us on the laptop and 35 us in the nested guest on beast, so this matters there and not here | not fixed: under 2% of a 4k request's time here, below beast's noise | 7.3.9 4k: 0.94 -> 0.97; randread 0.95 -> 0.95 (within noise) |

Rejected, each measured:

- **`SINGLE_ISSUER | DEFER_TASKRUN`.** libfuse leaves them off ("make it a bit slower"). Removed from fuser's ring: 1.01x (3/5) at 1M, 0.98x at 128k, 0.95x (0/5) at 4k. They stay (`runs/618-nodefer`).
- **Pre-faulting the ring memory as libfuse does (`MADV_POPULATE_WRITE`).** No difference in the pread or commit time per request over 5 reps (`profiles/739-lat-populate`). An apparent 10-25% kernel-side edge for libfuse in a 3-rep run did not hold over 5.

## Results

`runs/final-618` (Linux 6.18.68) and `runs/final-739` (7.3.9): every transport mounted at once,
5 repetitions in Williams order, each workload going through every order (the fixed rotation,
`order_row`). "(B)" is the E6 build of bench_fs (1bae0ed), mounted beside the E6c build
(9344f6f, whose io-uring build is the code of d9da331) through `--alt-bench-fs`. Paired ratio:
median over repetitions of the two columns' rates within one repetition, k/5 the
repetitions the first column won. A wait-quiet gate held each run up to 15 s for the host
outside the VM to drop under 45% busy; it was a median 25% busy, 90th percentile 52%,
max 98%. Generated with `analyze.py table`.

### 6.18.68 (MB/s, ops/s)

| workload | /dev/fuse | libfuse /dev/fuse | io_uring entry (B) | libfuse nosplice | /dev/fuse (B) | io_uring entry | libfuse io_uring | /dev/fuse / libfuse /dev/fuse | /dev/fuse (B) / libfuse /dev/fuse | /dev/fuse / /dev/fuse (B) | /dev/fuse / libfuse nosplice | io_uring entry / libfuse io_uring | io_uring entry (B) / libfuse io_uring | io_uring entry / io_uring entry (B) |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 35.7 | 29.2 | 120.3 | 30.3 | 34.9 | 122.2 | 128.4 | 1.22 (4/5) | 1.25 (4/5) | 0.96 (2/5) | 1.17 (4/5) | 0.92 (0/5) | 0.90 (0/5) | 1.01 (3/5) |
| write 4k direct x1 (MB/s) | 34.9 | 27.4 | 105 | 27.3 | 33.3 | 101.1 | 113.3 | 1.23 (4/5) | 1.20 (5/5, disjoint) | 1.04 (3/5) | 1.21 (5/5) | 0.92 (0/5) | 0.92 (1/5) | 0.99 (2/5) |
| read 128k direct x1 (MB/s) | 981.5 | 779.8 | 2246 | 826 | 803.7 | 2152 | 2251 | 1.30 (5/5) | 1.03 (3/5) | 1.18 (4/5) | 1.26 (5/5) | 0.95 (0/5) | 0.97 (1/5) | 0.98 (1/5) |
| read 128k buffered x1 (MB/s) | 2057 | 2069 | 2645 | 2000 | 2299 | 2811 | 2556 | 1.14 (3/5) | 1.02 (3/5) | 1.08 (4/5) | 1.18 (4/5) | 0.96 (2/5) | 0.99 (2/5) | 1.05 (3/5) |
| read 1M direct x1 (MB/s) | 3890 | 3794 | 4067 | 1670 | 3094 | 4751 | 5089 | 1.01 (3/5) | 0.85 (2/5) | 1.26 (3/5) | 2.47 (4/5) | 0.92 (1/5) | 0.86 (0/5) | 1.09 (5/5) |
| read 1M direct x4 (MB/s) | 1.234e+04 | 1.342e+04 | 1.471e+04 | 2753 | 1.22e+04 | 1.377e+04 | 1.704e+04 | 1.35 (3/5) | 1.04 (3/5) | 1.36 (4/5) | 6.26 (5/5, disjoint) | 0.90 (1/5) | 0.89 (0/5) | 1.04 (3/5) |
| read 1M buffered x1 (MB/s) | 2497 | 1775 | 2077 | 2156 | 2319 | 2550 | 2698 | 1.27 (5/5) | 1.30 (4/5) | 1.10 (3/5) | 1.27 (5/5) | 0.97 (1/5) | 0.90 (2/5) | 0.99 (2/5) |
| write 1M direct x1 (MB/s) | 2594 | 2237 | 3904 | 3254 | 2275 | 3640 | 4146 | 1.13 (4/5) | 0.91 (2/5) | 1.21 (4/5) | 1.00 (3/5) | 0.94 (2/5) | 0.91 (2/5) | 0.94 (2/5) |
| randread 4k direct QD1 (ops/s) | 8617 | 6625 | 2.547e+04 | 7383 | 8152 | 2.793e+04 | 3.039e+04 | 1.25 (5/5, disjoint) | 1.23 (5/5, disjoint) | 1.01 (3/5) | 1.14 (5/5) | 0.91 (0/5) | 0.92 (0/5) | 1.02 (3/5) |
| stat (lookup+getattr) x1 (ops/s) | 4068 | 2255 | 1.576e+04 | 2342 | 4134 | 1.521e+04 | 1.31e+04 | 1.81 (5/5) | 2.02 (5/5, disjoint) | 1.14 (3/5) | 1.90 (5/5) | 1.21 (5/5, disjoint) | 1.19 (5/5, disjoint) | 1.02 (3/5) |

### 7.3.9

| workload | io_uring entry | libfuse io_uring | io_uring reg (B) | io_uring | io_uring (B) | io_uring reg | libfuse bufpool | io_uring reg / libfuse bufpool | io_uring reg (B) / libfuse bufpool | io_uring reg / io_uring reg (B) | io_uring / libfuse bufpool | io_uring / io_uring (B) | io_uring entry / libfuse io_uring |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 638.8 | 671.1 | 637.2 | 654.7 | 588.4 | 662 | 669 | 0.97 (2/5) | 0.94 (2/5) | 1.04 (4/5) | 0.93 (1/5) | 1.04 (4/5) | 0.95 (0/5) |
| read 128k direct x1 (MB/s) | 5867 | 5651 | 5773 | 5263 | 5113 | 5212 | 5867 | 1.09 (3/5) | 0.92 (1/5) | 1.05 (4/5) | 0.92 (1/5) | 1.03 (3/5) | 1.01 (3/5) |
| read 1M direct x1 (MB/s) | 6628 | 6430 | 6508 | 6101 | 6032 | 7255 | 7158 | 1.01 (3/5) | 0.91 (0/5) | 1.13 (5/5) | 0.90 (0/5) | 1.03 (4/5) | 1.09 (3/5) |
| read 1M direct x4 (MB/s) | 1.704e+04 | 1.988e+04 | 1.884e+04 | 1.851e+04 | 1.652e+04 | 2.147e+04 | 2.065e+04 | 1.04 (5/5) | 0.93 (0/5) | 1.14 (5/5, disjoint) | 0.91 (1/5) | 1.12 (4/5) | 0.95 (1/5) |
| read 1M buffered x1 (MB/s) | 2739 | 3033 | 2698 | 2789 | 2061 | 2753 | 3121 | 0.90 (2/5) | 0.89 (0/5) | 1.04 (3/5) | 0.90 (2/5) | 1.37 (4/5) | 0.93 (0/5) |
| write 1M direct x1 (MB/s) | 6669 | 6927 | 6839 | 6587 | 5289 | 7725 | 7456 | 0.97 (2/5) | 0.92 (0/5) | 1.07 (5/5) | 0.86 (1/5) | 1.23 (4/5) | 0.96 (2/5) |
| randread 4k direct QD1 (ops/s) | 1.391e+05 | 1.38e+05 | 1.442e+05 | 1.466e+05 | 1.351e+05 | 1.499e+05 | 1.556e+05 | 0.95 (1/5) | 0.95 (1/5) | 1.03 (3/5) | 0.95 (0/5) | 1.07 (4/5) | 0.92 (1/5) |
| stat (lookup+getattr) x1 (ops/s) | 1.016e+05 | 6.567e+04 | 1.017e+05 | 1.029e+05 | 9.607e+04 | 9.809e+04 | 6.6e+04 | 1.34 (5/5, disjoint) | 1.43 (5/5, disjoint) | 0.98 (1/5) | 1.44 (5/5, disjoint) | 1.08 (4/5) | 1.52 (5/5, disjoint) |

## On the merged tree (origin/master de182a5, upstream 0.20.0)

After the merge (`04d704f`), `vm_test` passes on 7.3.9, all 16 steps, `splice_check` and the
zero-copy checks included (`vm-test-merged-739.log`). `runs/merged-739` measures the merged
bench_fs against origin/master's (B), 5 repetitions, 7.3.9:

| row | `/dev/fuse` / (B) | server CPU | `uring-reg` / (B) | server CPU |
|---|---|---|---|---|
| read 128k direct x1 | 1.00 (3/5) | 0.86 (3/5) | 0.96 (1/5) | 1.03 |
| read 1M direct x1 | 1.32 (4/5) | 0.75 (4/5) | 1.01 (3/5) | 0.95 |
| read 1M direct x4 | 1.25 (5/5) | 0.62 (5/5) | 1.11 (4/5) | 0.97 |

The splice gain holds as before. The `uring-reg` rate gain is within this run's noise, so
`profiles/739-lat-merged` times the mechanism instead. User time per 1M READ is 8.5/8.8/7.8 us
merged, against 33.8/33.4/20.8 us for master's build and 13.7/7.2/6.7 us for libfuse. The
pread and commit times are in the same range for all three and swing 60-149 us with the
host's load.

## Method

- **No hardware counters.** beast is a cloud VM without a PMU (`perf stat -e cycles`: no
  supported events), so cycles, instructions and cache misses are not available.
- **Sampling is biased in the nested guest.** `perf record` with cpu-clock credits the
  servers 4-15x less CPU than `/proc/<pid>/stat` (fuser per-entry about 40 ms sampled against
  0.66 s accounted), and 85-92% of samples land in idle. The flame-graph data is in
  `profiles/618-perf-record` (FlameGraph folded) but no conclusion rests on it.
- **The evidence is exact timing instead.** `vm/guest/profile.sh` lat mode times every
  syscall of the server with bpftrace (count, total, off-CPU), plus its user time between
  syscalls (`lat.py`). bpf mode counts syscalls, allocations, page faults and context
  switches per run (`profiles/618-counts`). Allocations: `/dev/fuse` 1 calloc of the READ's
  size per READ; per-entry ring 1 malloc of 16 bytes per request; libfuse none.
- **Every number is beast, relative only.** Other agents kept the host at load 15-120. The
  guest is pinned to the idlest SMT pairs at boot (`mpstat`), starts only under load1 30,
  holds each run for a quiet host (`vm/guest/wait-quiet.sh`), and its arms are interleaved.
  Absolute rates vary 2x between runs. The decisive rerun belongs on a quiet host.

## What is left

- The fixed per-request user-space cost on the ring path (above), which E6's 4k and randread
  rows show on the laptop. A host-side microbenchmark of handle_fetch -> dispatch -> fill ->
  flush on a fake ring would measure it without a guest.
- Buffered 1M reads on 7.3.9 (0.90 of libfuse bufpool, unchanged by these fixes) and 6.18
  per-entry reads at 0.90-0.97: untraced.
- `/dev/fuse` writes: libfuse splices WRITE requests from the device to the backing file (one
  copy); fuser `read`s them into its buffer and the filesystem `pwrite`s (two). Closing that
  needs an API that hands the filesystem a spliceable request, as `write_zero_copy` does on a
  zero-copy ring. On 6.18 fuser is still ahead on 1M direct writes (1.13), so it is not a
  measured gap here.
- The `/dev/fuse` vs io_uring gap on buffered single-reader reads (E6) was not looked at.

## Reproduce

```sh
docker build -t fuser-uring-vm vm/ && vm/build.sh
cp target/vm/release/examples/bench_fs target/vm-alt/bench_fs-base   # from the E6 commit
EXTRA_ARGS="--around /work/vm/guest/wait-quiet.sh --alt-bench-fs /work/target/vm-alt/bench_fs-base --alt-transports dev,uring-entry" \
  vm/bench-matrix.sh OUT e6c-618-ext4-warm
TRANSPORTS=uring-entry,libfuse-uring,uring,uring-reg,libfuse-bufpool \
  EXTRA_ARGS="... --alt-transports uring,uring-reg" vm/bench-matrix.sh OUT e6c-739-ext4-warm
EXTRA_ENV="PROFILE_MODE=lat PROFILE_OUT=/var/out/profile" \
  EXTRA_ARGS="--around /work/vm/guest/profile.sh" ROWS="read 1M direct x1" vm/bench-matrix.sh OUT e6c-618-ext4-warm
python3 vm/results/e6c/lat.py 1024 vm/out/profile/read_1M*.lat
python3 vm/results/e6c/analyze.py table OUT/e6c-618-ext4-warm "/dev/fuse|libfuse /dev/fuse"
```

`runs/` holds every run named above with its `meta.txt`. `runs/618-zeroing-noisy` was a
throughput A/B that host load drowned (host other up to 97%), kept as the reason for the
timing method and the quiet gate.
