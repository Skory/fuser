# E6d: zero-copy that does not lose to the copy path

E6 found zero-copy (`zc`) losing to copied requests (`pool`) in four places:

- (a) small buffered writes on ext4: 0.43-0.52x at 4 KiB, break-even at 512 KiB (xfs: 32 KiB);
- (b) 1 MiB writes with 4 writers on one file: 0.85x;
- (c) small reads: 4 KiB at 0.96-0.97x warm, and tmpfs behind at every size up to 256 KiB;
- (d) an O_DIRECT backing file with 4 jobs: 0.85x (P9), untraced.

E6d traces each one, adds `Config::io_uring_zero_copy_adaptive`, and measures it on beast
(Linux 7.3.9 guest, ext4/xfs on a virtio disk with a warm backing file, tmpfs, an O_DIRECT
backing file on ext4; 4 rings, depth 8, `max_write` 1 MiB). beast is a shared cloud VM, so
read every number as relative, and look to a quiet host for the absolute ones.

**Verdict.** Adaptive is far ahead of zc wherever io_uring would punt (ext4 and tmpfs small
writes 4-10x, tmpfs reads 1.5-10x), and level with zc elsewhere within the noise. It is
**not** at least the copy path everywhere. Small requests stay 5-25% behind copy, and large
writes on punting filesystems 30-60% behind. On Linux 7.3's ABI the kernel zero-copies a whole
handle, so the server cannot give a request back to the copy path (below).

## What the traces show (step 1)

`profile.sh` uring mode (`traces/`), one repetition per row, `uring.py` summaries. A punt is
`io_uring_queue_async_work` for the fixed operation. Worker waits are io-wq off-CPU time,
idle excluded.

| loss | trace | cause |
|---|---|---|
| (a) ext4 small writes | WRITE_FIXED 100% punted at every size; 28 us per 4 KiB write against 1 us inline on xfs; workers wait on `bit_wait_io` | ext4 has no `FOP_BUFFER_WASYNC`, so io_uring never does a buffered write inline (`nowait-probe-739.txt`: ext4 refuses an `RWF_NOWAIT` WRITE_FIXED with EAGAIN) |
| (b) 4 writers, 1 MiB | WRITE_FIXED 97-100% punted on ext4 and xfs (xfs: 11-15% with one writer); workers wait on `rwsem_down_write_slowpath` (the inode lock) | the writes serialize on the inode lock; each one that cannot get it without waiting goes to a worker, which then waits for it |
| (c) tmpfs reads | READ_FIXED 100% punted at every size (16 us per 4 KiB) | shmem has no `FMODE_NOWAIT` (EOPNOTSUPP for `RWF_NOWAIT`) |
| (c) ext4/xfs 4 KiB reads | 0% punted, about 1 us per READ_FIXED | not a punt: the per-request zero-copy cost itself, the kernel's buffer registration and the extra fixed operation before the commit |
| (d) O_DIRECT backing, 4 jobs | 0% punted; READ_FIXED times are the device's (1.9 ms at 1 MiB, 4.9 ms with 4 jobs); every transport ties on beast (813 / 806 / 812 MB/s) | no loss on beast's disk; the laptop's 0.85x is device-bound and did not reproduce here |

Two more facts the traces turned up:

- **`fstat` makes xfs punt.** The first policy called `fstat` per request. With multigrain
  timestamps (6.13+), querying a file's ctime makes its next write update it, which xfs cannot
  do without blocking. xfs direct writes went from 1-2% punted to 100%. The policy now uses
  `statx(STATX_TYPE | STATX_INO)` and caches it per descriptor (`traces/profile-xfs` and
  `profile-xfs2`).
- **xfs refuses user `RWF_NOWAIT` for writes it would do inline.** `nowait-probe-739.txt`:
  EAGAIN for a 4 KiB overwrite that the same WRITE_FIXED without the flag does inline. So
  trying NOWAIT first cannot decide writes. It decides reads, where it is exact.

## The adaptive routes (step 2)

`uring::policy`, per zero-copied request. The kernel decides zero-copy per handle
(`can_zero_copy_req`: the handle's `FOPEN_IO_URING_ZERO_COPY`, no size threshold), so the
choice is between two ways to move pages the session already holds. Both move the same bytes.

- **direct**: READ_FIXED or WRITE_FIXED between the pages and the file, as zc does;
- **pipe**: the same fixed operation between the pages and a per-entry pipe, which io_uring
  always completes inline, and a `splice` between the pipe and the file. A read's splice runs
  in the thread that replies with `read_from` (after a refused probe, on the ring's thread); a
  write's runs on the ring's thread, in `op_done`, once its fixed write into the pipe is done.
  So a write whose splice blocks (ext4 throttling dirty pages, say) holds the ring's other
  queues meanwhile. That is inferred from the code, not measured.

| request | route |
|---|---|
| READ, first of a descriptor and every 64th | direct with `RWF_NOWAIT`: EOPNOTSUPP -> the rest through the pipe, and the descriptor reads through the pipe; EAGAIN (not cached) -> plain direct |
| READ, other | the descriptor's last verdict, as a plain fixed read |
| buffered WRITE, another direct one to the file in flight | pipe |
| buffered WRITE where io_uring punts (ext4, tmpfs), below 256 KiB | pipe |
| the same, 256 KiB and over | learned per filesystem: the route whose writes have cost less lately, measured from one decision to the next (what the writer sees), the other route one decision in 8 |
| WRITE to an O_DIRECT or O_APPEND file (`splice` refuses O_APPEND), or where buffered writes are inline | direct |

Every entry's pipe is made at setup, sized for the largest request plus a page: `max_write`, or
`fs.fuse.max_pages_limit` pages (1 MiB by default) where that is less. Past `pipe-max-size`
that needs `CAP_SYS_RESOURCE`, which zero-copy's `CAP_SYS_ADMIN` usually comes with. The pipes
take two descriptors per entry, `2 x possible CPUs x depth` (64 at 4 CPUs and depth 8, 2048 at
128 CPUs), capped at a quarter of the soft `RLIMIT_NOFILE` and split evenly over the rings, so
a ring set up last gets as many as the first, and within a ring over its queues (the first
entry of every queue, then the second, and so on; E6f), so that with the default ring of a
queue per CPU each CPU's requests find pipes while the ring has at least as many pipes as
queues (up to 128 CPUs at the default soft `RLIMIT_NOFILE` of 1024). An entry without one keeps the direct route, and
the session logs the first; so does a read larger than its entry's pipe, which a fill cut short
by the pipe would otherwise answer as the end of the file. A splice the file refuses falls back to the
direct route: the write's, and the read's, whose descriptor then reads direct.

The filesystem probe reads one byte with `RWF_NOWAIT`; on ext4 the type alone decides, without
a read. A write-only descriptor is probed through a read-only reopen (`/proc/self/fd`), made
`O_NONBLOCK` so that a lease on the file fails it at once instead of stalling the ring's thread
for `lease-break-time`. Where even that is refused the filesystem stays
unknown and uncached, and its writes are taken to punt (the pipe below 256 KiB), the cheaper
mistake.

The fourth version's learner counts the time from one decision to the next. The third timed
each operation, and by that a punted write looks cheap (`crossover-op-times.log`: 180 ns/KiB
direct, 265 through the pipe at 256 KiB, while the pipe moved 2.4x the bytes per second).

## Before / after (step 3)

5 repetitions per row, interleaved in Williams order, every transport mounted at once. Each
run waits up to 15 s for the host outside the VM to fall under 45% busy. "io_uring" is the copy
path (buffer pools), "io_uring zc" zero-copy as E6 measured it (before), "io_uring zc
adaptive" the adaptive routes (after). Paired ratios are medians of per-repetition ratios,
k/5 the repetitions the first column won, and "disjoint" marks non-overlapping min-max
spreads.

### Summary

| row | zc / copy (before) | adaptive / zc | adaptive / copy | adaptive >= max(zc, copy)? |
|---|---|---|---|---|
| ext4 write 4k | 0.09 | 9.41 (5/5, disjoint) | 0.79 | no: < copy |
| ext4 write 16k | 0.13 | 7.27 (5/5, disjoint) | 0.87 | no: < copy |
| ext4 write 64k | 0.16-0.17 | 4.31-4.85 (5/5, disjoint) | 0.76-0.77 | no: < copy |
| ext4 write 256k (v4) | 0.28 | 1.38 (5/5) | 0.48 | no: < copy |
| ext4 write 1M (v4) | 0.71 | 0.97 (2/5) | 0.62 | no: < copy |
| ext4 write 1M x4 (v4) | 0.68 | 0.91 (0/5) | 0.63 | no |
| xfs write 4k-64k | 0.80-0.90 | 0.91-0.96 | 0.76-0.88 | no: < copy, and < zc at 16k (0.91, 0/5) |
| xfs write 256k, 1M | 1.04, 1.18 | 0.94, 0.98 | 0.98, 1.10 | within noise |
| xfs write 1M x4 | 0.73 | 0.97 | 0.72 | no: < copy |
| tmpfs write 4k-64k | 0.09-0.20 | 4.14-9.67 (5/5, disjoint) | 0.83-0.89 | no: < copy |
| tmpfs write 256k (v4) | 0.46 | 1.48 (5/5, disjoint) | 0.68 | no: < copy |
| tmpfs write 1M (v4) | 0.99 | 0.88 (1/5) | 0.87 | no |
| tmpfs read 4k-16k | 0.08-0.11 | 8.67-9.94 (5/5, disjoint) | 0.85-0.90 | no: < copy |
| tmpfs read 64k-1M | 0.18-1.10 | 1.51-5.65 (5/5) | 1.07-1.63 | yes |
| ext4/xfs read 4k | 0.88-0.93 | 1.00-1.09 | 0.93-0.95 | no: < copy, = zc |
| ext4/xfs read 16k | 0.98-1.00 | 1.01-1.03 | 0.96-0.97 | within noise |
| ext4/xfs read 64k-1M | 1.13-2.03 | 0.89-1.01 | 1.10-1.78 | yes, but ext4 1M at 0.89 of zc (0/5) |
| ext4/xfs read 1M x4 | 1.56-1.67 | 1.00-1.03 | 1.61-1.70 | yes |
| ext4/xfs randread 4k | 0.92-0.94 | 0.89-0.99 | 0.87-0.96 | no: < copy; xfs 0.89 of zc (1/5) |
| O_DIRECT read 128k, 1M x4 | 1.00 | 0.99-1.00 | 1.00-1.07 | yes |
| O_DIRECT read 1M x1 | 1.23 | 0.86 (2/5) | 1.06 | no: beast's disk swings 2x between runs here |

Rows marked (v4) are from the fourth version's run (`runs-v4`, adaptive in the "(B)" column);
the rest are from the third's (`runs-v3`), which the fourth changes only for buffered writes of
256 KiB and more on filesystems that punt.

### Why adaptive cannot reach the copy path on small requests

A copied request is answered with one `pread` or `pwrite` and the commit. A zero-copied
one, on any route, also needs the kernel to register the reader's or writer's pages as a
fixed buffer, plus a fixed operation and its completion before the commit. A pipe-route write
also allocates pipe pages and copies twice (pages -> pipe -> page cache). At 4-64 KiB that is
10-25% of the request. Only the kernel can remove it, by copying requests below a size the
server registers, or by letting a handle opt out per request. The server cannot.

### Tables

### runs-v3/ext4-cross/table.md
| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 638.4 | 544.5 | 593.9 | 1.09 (4/5) | 0.95 (2/5) | 0.88 (0/5, disjoint) |
| read 16k direct x1 (MB/s) | 2018 | 1963 | 1981 | 1.01 (4/5) | 0.97 (1/5) | 0.98 (2/5) |
| read 64k direct x1 (MB/s) | 4312 | 4689 | 4971 | 0.99 (2/5) | 1.10 (5/5) | 1.13 (4/5) |
| read 256k direct x1 (MB/s) | 4709 | 7670 | 7725 | 0.99 (2/5) | 1.38 (4/5) | 1.38 (5/5) |
| read 1M direct x1 (MB/s) | 5932 | 1.023e+04 | 8801 | 0.89 (0/5) | 1.42 (5/5) | 1.64 (5/5, disjoint) |
| write 4k direct x1 (MB/s) | 541.2 | 46.2 | 422.1 | 9.41 (5/5, disjoint) | 0.79 (0/5) | 0.09 (0/5, disjoint) |
| write 16k direct x1 (MB/s) | 1517 | 184.6 | 1330 | 7.27 (5/5, disjoint) | 0.87 (1/5) | 0.13 (0/5, disjoint) |
| write 64k direct x1 (MB/s) | 4330 | 616.4 | 2818 | 4.31 (5/5, disjoint) | 0.77 (0/5) | 0.17 (0/5, disjoint) |
| write 256k direct x1 (MB/s) | 5478 | 1754 | 1845 | 1.05 (4/5) | 0.38 (0/5, disjoint) | 0.36 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 6354 | 4881 | 3640 | 1.04 (3/5) | 0.59 (0/5, disjoint) | 0.68 (0/5, disjoint) |
### runs-v3/ext4-plan/table.md
| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 1M direct x4 (MB/s) | 1.82e+04 | 2.497e+04 | 2.826e+04 | 1.03 (3/5) | 1.61 (5/5, disjoint) | 1.56 (5/5, disjoint) |
| write 1M direct x4 (MB/s) | 1.491e+04 | 1.063e+04 | 9256 | 0.97 (2/5) | 0.66 (0/5, disjoint) | 0.71 (0/5, disjoint) |
| randread 4k direct QD1 (ops/s) | 1.39e+05 | 1.324e+05 | 1.311e+05 | 0.99 (2/5) | 0.96 (1/5) | 0.94 (0/5) |
### runs-v3/p9/table.md
| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 128k direct x1 (MB/s) | 88.3 | 90.6 | 93.1 | 0.99 (2/5) | 1.07 (3/5) | 1.00 (3/5) |
| read 1M direct x1 (MB/s) | 459.1 | 566.9 | 278.5 | 0.86 (2/5) | 1.06 (3/5) | 1.23 (5/5) |
| read 1M direct x4 (MB/s) | 809.8 | 769.2 | 814.1 | 1.00 (4/5) | 1.00 (5/5) | 1.00 (3/5) |
### runs-v3/tmpfs-cross/table.md
| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 638 | 55 | 547.3 | 9.94 (5/5, disjoint) | 0.85 (0/5) | 0.08 (0/5, disjoint) |
| read 16k direct x1 (MB/s) | 1904 | 201.3 | 1721 | 8.67 (5/5, disjoint) | 0.90 (1/5) | 0.11 (0/5, disjoint) |
| read 64k direct x1 (MB/s) | 4178 | 778.1 | 4162 | 5.65 (5/5, disjoint) | 1.07 (3/5) | 0.18 (0/5, disjoint) |
| read 256k direct x1 (MB/s) | 5289 | 2413 | 6711 | 2.67 (5/5, disjoint) | 1.24 (5/5) | 0.43 (0/5, disjoint) |
| read 1M direct x1 (MB/s) | 5563 | 5742 | 9256 | 1.51 (5/5) | 1.63 (5/5) | 1.10 (5/5) |
| write 4k direct x1 (MB/s) | 607.7 | 51.5 | 504.8 | 9.67 (5/5, disjoint) | 0.83 (0/5) | 0.09 (0/5, disjoint) |
| write 16k direct x1 (MB/s) | 1826 | 202.1 | 1591 | 7.99 (5/5, disjoint) | 0.89 (0/5) | 0.11 (0/5, disjoint) |
| write 64k direct x1 (MB/s) | 3665 | 744.1 | 3244 | 4.14 (5/5, disjoint) | 0.83 (0/5) | 0.20 (0/5, disjoint) |
| write 256k direct x1 (MB/s) | 4859 | 2294 | 2413 | 1.03 (4/5) | 0.50 (0/5, disjoint) | 0.48 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 5563 | 5113 | 4312 | 0.89 (0/5) | 0.77 (0/5, disjoint) | 0.96 (1/5) |
### runs-v3/xfs-cross/table.md
| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 622.1 | 548.4 | 583.2 | 1.00 (2/5) | 0.93 (0/5) | 0.93 (1/5) |
| read 16k direct x1 (MB/s) | 1914 | 1796 | 1790 | 1.03 (4/5) | 0.96 (2/5) | 1.00 (2/5) |
| read 64k direct x1 (MB/s) | 4194 | 5089 | 4815 | 1.01 (3/5) | 1.18 (5/5) | 1.18 (3/5) |
| read 256k direct x1 (MB/s) | 6101 | 7670 | 7781 | 0.99 (2/5) | 1.31 (5/5, disjoint) | 1.43 (5/5, disjoint) |
| read 1M direct x1 (MB/s) | 5742 | 1.142e+04 | 1.096e+04 | 0.98 (1/5) | 1.78 (5/5, disjoint) | 2.03 (5/5, disjoint) |
| write 4k direct x1 (MB/s) | 569.3 | 459.3 | 430.4 | 0.96 (0/5) | 0.76 (0/5, disjoint) | 0.80 (0/5, disjoint) |
| write 16k direct x1 (MB/s) | 1945 | 1577 | 1527 | 0.91 (0/5) | 0.79 (0/5, disjoint) | 0.82 (0/5) |
| write 64k direct x1 (MB/s) | 4772 | 4178 | 4022 | 0.95 (1/5) | 0.88 (0/5) | 0.90 (0/5) |
| write 256k direct x1 (MB/s) | 6753 | 6669 | 6883 | 0.94 (2/5) | 0.98 (1/5) | 1.04 (3/5) |
| write 1M direct x1 (MB/s) | 8260 | 9502 | 9100 | 0.98 (2/5) | 1.10 (5/5) | 1.18 (4/5) |
### runs-v3/xfs-plan/table.md
| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 1M direct x4 (MB/s) | 1.917e+04 | 3.254e+04 | 3.254e+04 | 1.00 (2/5) | 1.70 (5/5, disjoint) | 1.67 (5/5, disjoint) |
| write 1M direct x4 (MB/s) | 2.105e+04 | 1.491e+04 | 1.491e+04 | 0.97 (1/5) | 0.72 (0/5) | 0.73 (1/5) |
| randread 4k direct QD1 (ops/s) | 1.477e+05 | 1.363e+05 | 1.209e+05 | 0.89 (1/5) | 0.87 (0/5) | 0.92 (1/5) |
### runs-v4/ext4-cross/table.md
| workload | io_uring | io_uring zc | io_uring zc adaptive (B) | io_uring zc adaptive | io_uring zc adaptive (B) / io_uring zc adaptive | io_uring zc adaptive (B) / io_uring zc | io_uring zc adaptive (B) / io_uring |
|---|---|---|---|---|---|---|---|
| read 1M direct x1 (MB/s) | 5535 | 1.096e+04 | 9851 | 1.13e+04 | 0.95 (2/5) | 1.01 (3/5) | 1.78 (5/5) |
| write 64k direct x1 (MB/s) | 4437 | 687.9 | 3335 | 2486 | 1.05 (5/5) | 4.85 (5/5, disjoint) | 0.76 (0/5) |
| write 256k direct x1 (MB/s) | 5622 | 1691 | 2833 | 1540 | 1.91 (5/5) | 1.38 (5/5) | 0.48 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 6508 | 3244 | 4295 | 4211 | 0.96 (2/5) | 0.97 (2/5) | 0.62 (0/5) |
### runs-v4/ext4-plan/table.md
| workload | io_uring | io_uring zc | io_uring zc adaptive (B) | io_uring zc adaptive | io_uring zc adaptive (B) / io_uring zc adaptive | io_uring zc adaptive (B) / io_uring zc | io_uring zc adaptive (B) / io_uring |
|---|---|---|---|---|---|---|---|
| write 1M direct x4 (MB/s) | 1.627e+04 | 1.107e+04 | 1.004e+04 | 1.096e+04 | 0.91 (1/5) | 0.91 (0/5) | 0.63 (0/5, disjoint) |
### runs-v4/tmpfs-cross/table.md
| workload | io_uring | io_uring zc | io_uring zc adaptive (B) | io_uring zc adaptive | io_uring zc adaptive (B) / io_uring zc adaptive | io_uring zc adaptive (B) / io_uring zc | io_uring zc adaptive (B) / io_uring |
|---|---|---|---|---|---|---|---|
| write 256k direct x1 (MB/s) | 5138 | 2446 | 3452 | 2457 | 1.43 (5/5, disjoint) | 1.48 (5/5, disjoint) | 0.68 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 5592 | 5535 | 4881 | 4531 | 1.01 (4/5) | 0.88 (1/5) | 0.87 (0/5, disjoint) |

## After merging E6c's fix round and master's read_from_extents

`63b4ee1` merges uring/e6c-pool-gap 46a89c5 (verify-E6c's fixes and master 98511e2). There,
`RingCommit::read_from` takes extents. The adaptive routes apply to a read's first extent;
the extents after it read direct, and a pipe fill that comes back short ends the read, as a
short extent does on every path. `vm_test` at 63b4ee1 passes on 7.3.9, all 17 steps
(`vm-test-merged-739.log`), including the adaptive runs of `zc.sh` and a new `zc4-adaptive`
in `extents.sh`, whose chunks on tmpfs put every first extent on the pipe. The rows the merge
touches, 5 repetitions (`runs-merged/`), match the runs before it:

### tmpfs

| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 644.9 | 52.9 | 553.5 | 10.65 (5/5, disjoint) | 0.88 (1/5) | 0.08 (0/5, disjoint) |
| read 64k direct x1 (MB/s) | 4211 | 776.9 | 4383 | 5.52 (5/5, disjoint) | 1.04 (3/5) | 0.19 (0/5, disjoint) |
| read 1M direct x1 (MB/s) | 5681 | 6032 | 9256 | 1.55 (5/5, disjoint) | 1.50 (5/5, disjoint) | 0.97 (1/5) |
| write 4k direct x1 (MB/s) | 617.1 | 49.7 | 460.2 | 9.34 (5/5, disjoint) | 0.77 (0/5) | 0.08 (0/5, disjoint) |
| write 256k direct x1 (MB/s) | 4881 | 2304 | 3149 | 1.37 (5/5, disjoint) | 0.71 (0/5, disjoint) | 0.48 (0/5, disjoint) |

### ext4, warm

| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| write 4k direct x1 (MB/s) | 486.3 | 46.9 | 393 | 8.51 (5/5, disjoint) | 0.82 (0/5, disjoint) | 0.10 (0/5, disjoint) |
| read 1M direct x1 (MB/s) | 6468 | 1.096e+04 | 1.096e+04 | 1.01 (3/5) | 1.60 (5/5, disjoint) | 1.61 (5/5, disjoint) |
| read 1M direct x4 (MB/s) | 1.627e+04 | 2.619e+04 | 2.753e+04 | 1.00 (2/5) | 1.74 (5/5, disjoint) | 1.57 (5/5, disjoint) |
| randread 4k direct QD1 (ops/s) | 1.38e+05 | 1.276e+05 | 1.281e+05 | 1.00 (2/5) | 0.93 (0/5, disjoint) | 0.96 (0/5) |

## verify-E6d fix round

verify-E6d (NEEDS-FIX at a09609d) found two correctness bugs, tests that asserted nothing, and
two surviving mutants. The fixes are in 7a6abd9, after a merge of fork master d4e7397 (E6c,
E10, E11) in 6f3c6cb.

| finding | fix | test |
|---|---|---|
| A write-only descriptor poisons its filesystem's verdict. The probe's `RWF_NOWAIT` read got `EBADF` on `O_WRONLY`, read as "inline" and cached per `st_dev` | The probe reads a read-only reopen (`/proc/self/fd/N`). Where that is refused the filesystem stays unknown and uncached, and its writes are taken to punt | `verify_probe_ignores_the_access_mode` (verify's), `an_unreadable_file_leaves_its_filesystem_unknown` |
| A pipe-route read whose splice is refused (procfs: `EINVAL`) was answered with that errno, in `read_from` and after a refused probe | It reads direct (`OpFile::File`), and the descriptor's verdict becomes `Direct`, as `splice_out` does for writes | `verify_unspliceable_refused_read_still_reads` (verify's, extended to the re-pushed plain `READ_FIXED` and the verdict), `an_unspliceable_pipe_read_reads_direct` |
| `large_punted_writes_learn_the_crossover` always skipped; `the_read_probe_matches_preadv2` asserted nothing (`File::create` is write-only) | The first sets its filesystem to punt; the second opens read-write and asserts the probe equals `preadv2` either way | themselves |
| M9: `answer_op` never empties the pipe | (the code was right) | `an_early_end_empties_the_pipe`, an error and an end of file mid-read |
| M12: a partial `fill_from` becomes an error | (the code was right) | `a_full_pipe_ends_a_fill_with_what_it_took` |
| Pipes sized from `max_write`: 32 MiB of slots each at 16 MiB; the no-pipe warning once per entry; the descriptors undocumented | Sized from the largest request (`fs.fuse.max_pages_limit` pages, or `max_write` if less); logged once per session; capped at a quarter of the soft `RLIMIT_NOFILE` and documented | `entry_pipes_hold_the_largest_request`, `entry_pipes_stay_within_their_share_of_descriptors` |
| `O_APPEND`: every write paid a failed splice | Cached as direct, with `O_DIRECT` | `append_and_direct_files_write_direct` |
| The README said the splices run in the serving thread | Corrected above: a write's runs on the ring's thread | |
| `u8` verdict with 0 as a sentinel; nested `Option<Result<..>>`; `as` casts | `Verdict`, `Probed`, `SplicedOut`; conversions | |

Each new test was run against its fix removed (or the mutant applied) and fails then. Mutants
that stay, all speed-only:
- **M5:** the descriptor cache is never revalidated.
- **M6:** the cache is keyed wrong (one slot).
- **M7:** contention is keyed by `st_dev` only.
- **M8:** the filesystem cache is keyed by a constant.
- **M13:** an `EAGAIN` probe is not retried. This one is equivalent: `op_done`'s own
  `EAGAIN` retry pushes the same plain read.

### New rows

5 repetitions, interleaved, Linux 7.3.9 guest on beast (`runs-fixround/`), after the fixes:

| workload | io_uring | io_uring zc | io_uring zc adaptive | adaptive / zc | adaptive / copy | zc / copy |
|---|---|---|---|---|---|---|
| tmpfs read 4k direct x1 (MB/s) | 596.2 | 51 | 548.7 | 11.13 (5/5, disjoint) | 0.92 (0/5) | 0.09 (0/5, disjoint) |
| xfs read 1M direct x1 (MB/s) | 6066 | 11670 | 11180 | 0.99 (1/5) | 1.82 (5/5, disjoint) | 1.82 (5/5, disjoint) |

Finding 1, measured (`runs-fixround/wronly.log`, `vm/guest/zc_wronly_ab.sh`): 4 KiB `O_DIRECT`
writes (fio psync, 64 MiB) to a tmpfs-backed `zc_passthrough` with the adaptive routes, release
builds, 5 reps in rotating order:

| arm | MB/s, median (min-max) |
|---|---|
| before the fix (6f3c6cb), first write through `dd of=` (write-only) | 30.6 (24.8-34.0) |
| after (7a6abd9), first write through `dd of=` | 240.6 (219.9-252.0) |
| after, no write-only first write | 237.9 (167.1-245.2) |
| zero-copy without the adaptive routes | 30.6 (23.0-31.8) |

After against before: 8.10x (5/5, 7.19-9.70). After the write-only first write against without
it: 1.03 (4/5). Before the fix, the poisoned verdict put adaptive where plain zero-copy is.

`vm_test` at 7a6abd9 passes on 7.3.9, 20 of 20 steps (`vm-test-fixround-739.log`).

## Tests

- Unit tests: the policy's decisions, the learned crossover, the read verdicts and re-probes,
  both pipe routes through `op_done` (bytes and offsets), the refused-read fallbacks, and the
  direct fallback when a splice is refused.
- `vm_test` (`vm-test-739.log`) runs `zc.sh` with `zc4-adaptive` and `zc2-128k-adaptive` (tmpfs
  backing, so every request takes the pipe). Every reader's bytes are checked against the
  backing files, writers' bytes reach them, and fio verifies crc32c.

## Reproduce

```sh
vm/build.sh
vm/vm.sh /work/vm/guest/nowait_probe.sh                      # which fixed ops punt, per fs
EXTRA_ENV="PROFILE_MODE=uring PROFILE_OUT=/var/out/p" EXTRA_ARGS="--around /work/vm/guest/profile.sh" \
  REPS=1 ROWS="write 4k direct x1,write 1M direct x4" vm/bench-matrix.sh OUT e6d-ext4-warm
python3 vm/results/e6d/uring.py vm/out/p/*.uring
SUITE=crossover ROWS="write 4k direct x1,write 256k direct x1" REPS=5 \
  EXTRA_ARGS="--around /work/vm/guest/wait-quiet.sh" vm/bench-matrix.sh OUT e6d-ext4-warm
python3 vm/results/e6c/analyze.py table OUT/e6d-ext4-warm "io_uring zc adaptive|io_uring zc"
```

`runs-v1` and `runs-v2` are the first two versions' runs, kept for the regressions they showed
(per-request `fstat`, per-read `RWF_NOWAIT`, lazily made pipes).
