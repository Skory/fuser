# E6c: why libfuse beat fuser on the copying paths, and the fixes

E6 found libfuse master's `passthrough_hp` ahead of fuser where neither side has zero-copy:
1M direct reads at 0.81x / 0.77x (fuser `pool` over libfuse bufpool) with libfuse using about
28% less CPU per GiB, 4k direct reads at 1.07x, random 4k reads at 1.10-1.13x. Zero-copy needs
FUSE 7.46 (Linux 7.3), so on every older kernel the copying paths are what users get. E6c
compares them like for like on a pre-7.3 kernel and on 7.3.9, finds the causes, and fixes the
ones in fuser.

Everything here ran on beast, a shared 48-CPU cloud VM with other agents' load on it. Its
numbers are **relative only**. The absolute numbers are for a quiet host (`vm/gcp-decisive.sh`).
Every server ran as root in the guest, so its splice pipe could grow past
`/proc/sys/fs/pipe-max-size`. Without `CAP_SYS_RESOURCE` a 1 MiB reply, which needs 257 or 258
pipe pages against the default limit of 256, takes the pread path, and the `/dev/fuse` 1M rows
below do not apply.

verify-E6c reran the decisive rows on a quieter host (`runs/verify-618`, `runs/verify-739`:
host busy outside the VM at a median of 8%, max 18%). Where its numbers and this run's differ,
the tables below give both, and the verdicts follow verify's.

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
| 1M direct reads: fuser `pool` 0.81x / 0.77x libfuse bufpool, libfuse 28% less CPU per GiB; like for like (`uring-reg`, verify-E6) 0.86x | `ReplyData::read_from` went through `fill()`, which zeroes the reply buffer before the closure runs (`ptr::write_bytes` over the ring entry's payload; `vec![0; len]`, a calloc, on `/dev/fuse`). Exact server timing from committed trees ("Causes from committed trees", below): user time between syscalls per 1M READ 20-51 µs before, 6-16 µs after, libfuse 7-21 µs. The pread and the commit's kernel copy take the same time with and without the fix | `read_from` reads into the buffer without zeroing it (`RingCommit::fill_stale`; on `/dev/fuse` a `pread` into a `Vec`'s spare capacity). `fill()` keeps its zeroed buffer | **Mainly a CPU saving.** 7.3.9 `uring-reg` after/before, 1M direct: server CPU **0.93x (5/5)**, x4 0.94x (5/5, disjoint), rate 1.04 (4/5) and 1.02 (4/5), near noise (verify). This run had 0.87x CPU and rate 1.13/1.14 on a busier host. Against libfuse bufpool, E6's headline arm `pool` stays at **0.91 (0/5) / 0.94 (0/5)** (verify), so that gap is open (What is left); `uring-reg` is at 0.97 / 1.02 |
| `/dev/fuse` 1M direct reads, libfuse ahead on 6.18 (smoke: 3992 vs 3254 MB/s) | libfuse's passthrough_hp splices READ replies (file -> pipe -> `/dev/fuse`: one copy, by the kernel); fuser `pread`s into a buffer and `writev`s it (two). Syscall counts (`profiles/618-counts`): libfuse 3 splices + 1 vmsplice per READ, fuser 1 pread + 1 writev; profiled pread 74-91 us of 250-460 us on-CPU per 1M READ. libfuse `--nosplice` falls far behind: 263195 page faults per GiB, a fresh `posix_memalign` mapping per READ | `read_from` over `/dev/fuse` splices from two pages on: header written into a per-thread pipe, the file's pages spliced after it with `SPLICE_F_NONBLOCK`, the whole message spliced to the device, no `SPLICE_F_MOVE`; a pipe that fills first (short chunks) has the rest pread; pread fallback when the pipe cannot grow (1 MiB unprivileged, above) or the file cannot be spliced | 6.18 fuser after/before, 1M direct: **1.53 (5/5)**, server CPU 0.66x (5/5, disjoint); x4 1.14 (3/5), CPU 0.76x; 128k **1.03** (4/5), CPU 0.94x (verify). This run had 1.26 / 1.36 / 1.18 on a busier host; 128k's 1.18 does not hold. Against libfuse `/dev/fuse`: 1M 0.98 (2/5), x4 1.37 (4/5), 128k 1.08 (verify); 1.01 / 1.35 / 1.30 here |
| 6.18 per-entry io_uring vs libfuse io_uring: 0.86 at 1M | the same zeroing | the same fix | 0.86 (0/5) -> 0.92 (1/5); fuser after/before 1.09 (5/5), server CPU 0.89x (5/5); still behind libfuse (What is left) |
| 4k direct and random reads, 1.07x and 1.10-1.13x libfuse (E6, laptop) | left: about 0.5-2 us more user time per request than libfuse (7.3.9: 1.5-2.2 vs 1.1-1.5 us at 4k; 6.18: 6.3-6.7 vs 4.1-4.5 us at 128k). Per READ on the ring path fuser takes about 12 uncontended lock pairs, a `Vec` reallocation for `pending` (one malloc and free per request: 1045 per 1024 requests, 16.7 bytes each), an `Arc` clone, `thread::current()`, and a `debug!` that the bench's `RUST_LOG=...,fuser::session=debug` sends into env_logger's filter. A 4k request is about 5 us on the laptop and 35 us in the nested guest on beast, so this matters there and not here | not fixed: under 2% of a 4k request's time here, below beast's noise | 7.3.9 4k: 0.94 -> 0.97; randread 0.95 -> 0.95 (within noise) |

Rejected, each measured:

- **`SINGLE_ISSUER | DEFER_TASKRUN`.** libfuse leaves them off ("make it a bit slower"). Removed from fuser's ring: 1.01x (3/5) at 1M, 0.98x at 128k, 0.95x (0/5) at 4k. They stay (`runs/618-nodefer`).
- **Pre-faulting the ring memory as libfuse does (`MADV_POPULATE_WRITE`).** No difference in the pread or commit time per request over 5 reps (`profiles/739-lat-populate`). An apparent 10-25% kernel-side edge for libfuse in a 3-rep run did not hold over 5.

## Results

`runs/final-618` (Linux 6.18.68) and `runs/final-739` (7.3.9): every transport mounted at once,
5 repetitions in Williams order, each workload going through every order (the fixed rotation,
now e6-bench's `run_order`). "(B)" is the E6 build of bench_fs (1bae0ed), mounted beside the E6c build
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

## Causes from committed trees

verify-E6c found the cause profiles above recorded from trees that were dirty or that left
the branch when it was rewritten (427fc04, 7c9e378, 759e868, 9344f6f). The two causes were
therefore profiled once more from committed trees: "before" is bench_fs built from
origin/master **de182a5**, which has neither fix, and "after" is **55c6efb**, this branch's
head then, a clean tree. `committed-binaries.sha256` holds both builds' hashes. The runs'
`meta.txt` says "(dirty)" only because this README was being edited; the binaries were built
first, from the clean tree. These guests ran unpinned, without the load gate, so only the
per-request user times and syscall counts are meant to compare. Exact bpftrace timing, 3
repetitions each, µs per 1 MiB READ (`profiles/committed-618`, `profiles/committed-739`,
`runs/committed-*`):

| kernel, transport | user time, before | user time, after | libfuse | syscalls per READ, after |
|---|---|---|---|---|
| 6.18 `/dev/fuse` | 35.8 / 40.2 / 51.4 | 13.5 / 15.2 / 15.5 | 16.5-20.9 (splice) | 2 splices, 1 read, 1 write: no pread, no writev |
| 6.18 per-entry io_uring | 28.2 / 29.9 / 42.4 | 10.1 / 10.4 / 10.6 | 7.3-9.5 | 1 pread, 1 io_uring_enter |
| 7.3.9 `pool` | 21.7 / 23.1 / 24.8 | 6.7 / 6.7 / 9.0 | 7.2-8.0 (bufpool) | 1 pread, 1 io_uring_enter |
| 7.3.9 `uring-reg` | 20.3 / 21.1 / 29.8 | 5.8 / 8.6 / 10.9 | 7.2-8.0 (bufpool) | 1 pread, 1 io_uring_enter |

The `/dev/fuse` server's on-CPU time per 1M READ went from 249-287 to 152-186 µs (the pread,
63-69 µs, is gone). At 128k it hardly moves (80-125 against 90-134 µs), which fits verify's
1.03 there.

What the earlier runs used, from their `meta.txt` and the branch's history:

| runs or profiles | "after" | "(B)" / "before" |
|---|---|---|
| `profiles/618-counts`, `618-perf-stat`, `618-perf-record`, `618-lat-with-fio`, `runs/618-nodefer`, `618-zeroing-noisy`, `618-lat-zeroing` | 1bae0ed plus the harness, uncommitted until 759e868 (`meta.txt`: 759e868, dirty); in `618-zeroing-noisy` and `618-lat-zeroing` also the zeroing fix, uncommitted, that became a0857b9 | `bench_fs-base`: the library at 1bae0ed, with 759e868's harness |
| `runs/739-lat-zeroing`, `618-lat-splice` | 7c9e378, the zeroing fix before the rewrite (a0857b9's code for io-uring builds) | `bench_fs-base`; for `618-lat-splice`, `bench_fs-zerofix`, built at 7c9e378 |
| `runs/739-lat-populate` | 427fc04, splice before its EMFILE fallback | `bench_fs-populate`: 427fc04 plus an uncommitted `MADV_POPULATE_WRITE` (rejected) |
| `runs/618-nodefer` (B) | | `bench_fs-nodefer`: 759e868 plus an uncommitted removal of the two setup flags (rejected) |
| `runs/final-618`, `final-739` | 9344f6f (d9da331's code for io-uring builds) | `bench_fs-base` |
| `runs/merged-739` | a9d0a26 | origin/master de182a5 |
| `runs/verify-618`, `verify-739` (verify-E6c's) | 68bf999 | `bench_fs-base` |
| `profiles/committed-*`, `runs/committed-*` | 55c6efb, clean | de182a5 |

"(B)" columns named `bench_fs-base` are the E6 library (1bae0ed): no zeroing fix, no splice.

## A hang found by verify-E6c, fixed

`splice::send` (d9da331) sized its pipe at one slot per page and spliced file -> pipe
blocking until it had the whole read. A file that splices in short chunks before its end used
the slots up first, and the splice waited forever on the full pipe. /proc/cpuinfo comes in
about 2.9 KB per call, so a 61440-byte `read_from` over `/dev/fuse` hung its thread. Fixed in
8ccc45d: file -> pipe is `SPLICE_F_NONBLOCK`, as libfuse's `fuse_buf_copy` does. When the pipe
fills first, the bytes are read back and the rest is pread, and the reply goes out whole
through `ChannelSender::send`.

Regression tests: the reviewer's reproducer, through `send_spliced` and `read_from`. Mutant
checks against the new tests, each run:

| mutant | killed by |
|---|---|
| M5, slot count without the offset | `an_unaligned_range_gets_its_extra_slot` |
| M10, pipe reused after a failed final splice | `a_failed_reply_leaves_nothing_for_the_next` |
| MD3, pipe kept after a file declined with the header already in it (found by recheck-E6c) | `a_declined_splice_leaves_no_header_behind` |
| M6, `SPLICE_F_MOVE` to the device | `splice_check.sh`'s page-cache check: after a buffered read through a cached ext4 mount every page of the backing file is still resident (mincore). The mutant leaves 66076672 of 67121209 bytes; tmpfs pages cannot be moved, so only ext4 shows it |
| the old blocking splice | `short_chunks_neither_hang_nor_shorten_the_reply`, after its 10 s timeout |

## What is left

- **E6's headline arm, `pool` (unregistered pools), at 1M direct reads:** 0.91 / 0.94 of
  libfuse bufpool (verify, 0/5), after the zeroing fix. Untraced. The likeliest difference,
  inferred and not measured, is that libfuse's bufpool registers its pools while fuser's
  `pool` does not: the commit then pins the buffer's pages per request, which `uring-reg`
  avoids, and `uring-reg` is level with libfuse (0.97 / 1.02).
- **4k reads:** the fixed per-request user-space cost on the ring path, 0.92-0.97 of libfuse
  here and 1.07 / 1.10-1.13 on the laptop (E6). Per READ: about 12 uncontended lock pairs, a
  malloc and free of `pending`'s `Vec`, an `Arc` clone, `thread::current()`, and a `debug!`
  that the bench's `RUST_LOG` sends into env_logger. A host-side microbenchmark of
  handle_fetch -> dispatch -> fill -> flush on a fake ring would measure it without a guest.
- **6.18 per-entry io_uring reads:** 0.90-0.97 of libfuse io_uring after the fix; untraced
  beyond the zeroing.
- **Buffered 1M reads on 7.3.9:** 0.90 of libfuse bufpool, unchanged by these fixes, untraced.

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
