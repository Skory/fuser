# E11: what one request costs through the async API

E10 measured async zero-copy at 2.3x to 28x below sync zero-copy, about 300 µs a request
against 20 µs, and found that async writes with 4 writers ran no faster than with one. E11
found two separate causes, fixed fuser's side of the first, and added a zero-copy signal for
async filesystems.

All numbers come from a QEMU guest on a laptop: Linux 7.3.9, 4 vCPUs, 5 GiB, pinned to the
host's 8 performance threads, with other work on the host. Compare arms only within a run;
the absolute rates mean little.

## Method

`vm/guest/async_cost.sh` mounts every arm at once over one 1 GiB file on ext4, on a virtio
disk with a warm page cache. Each run is fio's sync engine with O_DIRECT for 5 s. The arms
run one after another within a row, and their order rotates by one each repetition. Every
table has 5 repetitions per cell. Each run records:

- fio's rate and mean completion latency;
- the server's context switches, summed over its threads from `/proc`;
- the server's CPU time from `/proc/<pid>/stat`.

Both server numbers are given per request. The script can also run `perf stat`, for the
server's system calls, wakeups and context switches, and a system-wide `perf record`.
`summary.py` builds the tables. Each cell is the median, with the min-max range in brackets.
A ratio column is the median of the within-repetition ratios, with the number of
repetitions that arm won.

The arms:

| arm | server | open flags for an O_DIRECT open |
|---|---|---|
| bench | `bench_fs --cached --backing` (sync; transport-bench's "io_uring zc", E10's sync reference) | `FOPEN_DIRECT_IO \| FOPEN_PARALLEL_DIRECT_WRITES` |
| sync | `zc_passthrough --zero-copy` (sync, the async example's twin) | none |
| sync-dio | `zc_passthrough --zero-copy --direct-io` | as bench |
| async | `async_zc_passthrough --zero-copy` (E10's async arm) | none |
| async-dio | `async_zc_passthrough --zero-copy --direct-io` | as bench |
| async-dio-y | async-dio `--yield-once`: read and write wait once, then answer from a runtime thread | as bench |

`ARM@base` runs the arm on a build whose adapter is E10's (`d843002`).

## Cause 1: the x4 writes. The example's open flags, not the async path

The like-for-like run (`like-for-like/`, 3 repetitions, before any fix) shows two things:

- The sync twin `zc_passthrough` doesn't scale either. Its x4 writes run at 2482 MB/s against
  2963 for x1.
- With `--direct-io`, both examples scale. sync-dio goes from 3542 to 7421 MB/s, and
  async-dio from 2138 to 5862.

| write 128k | x1 MB/s | x4 MB/s | x4 clat µs |
|---|---|---|---|
| bench | 3582 | 7663 | 66.8 |
| sync | 2963 | 2482 | 207.1 |
| sync-dio | 3542 | 7421 | 69.0 |
| async | 2203 | 2106 | 244.0 |
| async-dio | 2138 | 5862 | 87.2 |

`bench_fs --cached` answers an O_DIRECT open with `FOPEN_DIRECT_IO |
FOPEN_PARALLEL_DIRECT_WRITES`. Both passthrough examples answer with neither. E10's README
says that neither example sets the flag, which is wrong for `bench_fs`.

Without the flags, the kernel takes an O_DIRECT write through its page-cache write path. That
path holds the inode lock across the whole request, so 4 writers of one file are served one
at a time. This is inferred from the measurement and from `fs/fuse/file.c`
(`fuse_cache_write_iter` against `fuse_direct_write_iter`); this session did not read the
7.3 source. So E10 compared two filesystems with different open flags, and nothing in the
async adapter serialized the writes.

Fixes:
- `--direct-io` in both examples.
- transport-bench passes it to the async arms in the plan suite, as it passes `--cached` to
  `bench_fs`.
- zc.sh runs `zc4-dio` with both examples.

## Cause 2: the per-request cost. Two thread hops per request

`perf stat` of the server during 128 KiB x1 reads (`perf-base/`, E10's adapter):

| per request | sync | async (E10 adapter) | async (E11, `perf-inline/`) |
|---|---|---|---|
| context switches | 1.0 | 4.0 | 1.0 |
| futex calls | 0 | 4.0 | 0 |
| io_uring_enter | 2.0 | 3.0 | 2.0 |
| eventfd write / read | 0 / 0 | 1.0 / 1.0 | 0 / 0 |

The async path took this route for every request:

1. The ring thread calls the adapter.
2. The adapter spawns a tokio task. The spawn comes from outside the runtime, so a parked
   worker is woken with a futex.
3. The worker polls the method, which answers at once.
4. The reply is queued for the ring, and the eventfd is written.
5. The ring thread wakes from `io_uring_enter`, drains the eventfd and pushes the fixed read.

That is two cross-CPU wakes on the critical path. The CPU profile of the guest is 77-80%
idle in both arms (`perf-base/*.comm.txt`), so the rate is set by wake latency, not CPU.
The 30 µs extra per request over two wakes puts each wake of a halted vCPU at about 15 µs on
this laptop. That figure is inferred, not measured directly. On E10's shared 48-core host, vCPU wakes cost far more, which fits its
300 µs.

The other two futex calls and one context switch are tokio's wake of a second worker. The
woken worker stops searching and wakes another, which finds nothing and parks again. On a
runtime with one worker (`async-dio-y-w1`, `workers/`) a request costs 3 context switches
instead of 4. 128k x1 reads get 1.10x faster there (4 of 5 repetitions won), so the second
worker's wake is mostly off the critical path.

### Fix: poll a method where its request was read, and hop only if it waits

With the `tokio` feature, `AsyncAdapter` polls each method's task once on the thread that
read the request: the ring thread, or the `/dev/fuse` session thread. It polls inside the
runtime's context, so tokio timers, sockets and `tokio::spawn` work. Only a task that is
still pending goes to `Handle::spawn`. The runtime polls a spawned task again at once with
its own waker, so a wake meant for the first poll's no-op waker is never lost.

Two behaviours stay as they were, and each has a test:
- A runtime that has shut down still answers `EIO`. tokio has no way to report that a runtime
  has stopped, so a watch task holds a flag that clears when the runtime drops it.
- A method that panics still gets `EIO`, and the session goes on.

New tests pin where a method runs, both when it is ready at once and after it waits. Mutating
the inline poll, the panic catch and the shutdown watch each fails a test.

What a method does before its first `.await` that is not ready now runs on the session's
thread, as a sync `Filesystem` method does. The `AsyncAdapter` docs say so.

Inline A/B (`inline/`), base adapter against the new one, `--direct-io` on both:

| row | async-dio@base | async-dio | ratio (won) | server csw/req | server CPU µs/req | sync-dio |
|---|---|---|---|---|---|---|
| read 128k x1 | 2856 | 7692 | 2.69 (5/5) | 4 → 1 | 40.0 → 12.2 | 8030 |
| read 128k x4 | 9189 | 16767 | 1.78 (5/5) | 2.60 → 1.00 | 35.5 → 21.8 | 17055 |
| write 128k x1 | 2268 | 3519 | 1.53 (5/5) | 7 → 4 | 49.4 → 27.0 | 3560 |
| write 128k x4 | 5676 | 7397 | 1.27 (5/5) | 5.91 → 3.87 | 62.4 → 61.1 | 7526 |

The pending path (`pending/`, `--yield-once`) is unchanged, as expected. The ratios are 0.99
to 1.04 across the four rows, inside the spread, so the extra poll costs nothing measurable.

## The zero-copy signal: `RequestContext::is_zero_copy()`

`AsyncFilesystem::read` can now tell whether its read is zero-copied, which the sync API
already tells through `ReplyData::is_zero_copy()`. On a zero-copied read, `from_file` reads
straight into the reader's pages and `ReadResponse::new` bounces through a file. On a copied
read, both copy into the reply. The flag is false for every other request. The rustdoc shows
a filesystem that answers from its own cache only where the bytes are copied anyway.

Tests:
- `/dev/fuse` (lib test): false.
- A zero-copy ring (lib test): true for a zero-copied READ, false for a copied READ on the
  same queue.
- Bufpool, PerEntry and ZeroCopy queues (zc.sh): `async_zc_passthrough` now counts its
  zero-copied reads with the flag and prints `zc_passthrough`'s line. zc.sh checks both
  examples the same way: every read zero-copied in ZeroCopy, none in Bufpool (`pool`,
  `user`, `user-data`) or PerEntry (the new `entry` run). The two examples' counts match run
  for run (`zc/`).

Mutating the flag to always false fails the ring test, and to always true fails the
`/dev/fuse` and ring tests.

## Async against sync, before and after

Run `final/`: all five arms in one guest, 5 repetitions. Before means E10 as shipped
(`async@base`, no `--direct-io`), and after means E11 (`async-dio`). The sync columns are E10's
reference (`bench`) and the async example's sync twin (`sync-dio`). The rates are MB/s.

| workload | bench (sync) | sync-dio | async before | async after | after / before (won) | sync-dio / async before | sync-dio / async after |
|---|---|---|---|---|---|---|---|
| read 1M x1 | 9962 | 9814 | 5972 | 9397 | 1.57 (5/5) | 1.64 | 1.04 |
| read 1M x4 | 19306 | 20233 | 14649 | 18889 | 1.31 (5/5) | 1.38 | 1.07 |
| write 1M x1 | 5571 | 5679 | 4622 | 5533 | 1.20 (5/5) | 1.23 | 1.03 |
| write 1M x4 | 7206 | 7196 | 4662 | 7226 | 1.53 (4/5) | 1.54 | 1.00 |
| read 128k x1 | 8084 | 7924 | 2728 | 7191 | 2.59 (5/5) | 2.90 | 1.10 |
| read 128k x4 | 16924 | 16502 | 9051 | 16494 | 1.82 (5/5) | 1.82 | 1.00 |
| write 128k x1 | 3316 | 3548 | 2130 | 3363 | 1.55 (5/5) | 1.67 | 1.06 |
| write 128k x4 | 7295 | 7472 | 2122 | 6899 | 3.50 (5/5) | 3.52 | 1.08 |

Ranges, latencies, and the server's context switches and CPU per request are in the full
table: `python3 summary.py final/async-cost.tsv async@base async-dio@base async-dio sync-dio
bench`. The async-dio@base column there separates the two fixes. `--direct-io` alone gives
the x4 writes 1.48x at 1M and 2.73x at 128k, and the inline poll gives the rest.

After E11, async and sync are equal within their spreads on every row. The after-rows'
ranges overlap sync-dio's in all 8. Async after costs 1.00-1.01 context switches per read
request, and sync-dio costs 1.00. Its CPU per request is within the spread of sync-dio's.
One write 1M x4 repetition of async after ran at 2777 MB/s, a host-noise dip that the other
arms did not share. The median holds.

Limits of these numbers:
- The rates are bounded by wake latency and the guest's 4 vCPUs. The CPU profile is mostly
  idle at x1.
- Every arm completed every request: the errors column is zero in all runs, and
  `zero-copied` equals `reads` in the servers' exit lines.

## What is left

- **The pending path.** A method that waits still hops twice: the ring wakes a runtime
  worker, then the worker's reply wakes the ring through the eventfd. With `--yield-once`
  that is 4 context switches and about 30 µs per request on this laptop (`pending/`).
  - For real I/O the count is worse. With `spawn_blocking` it is the spawn, the blocking
    thread's wake, and the eventfd. A ring thread that ran its own pending tasks, woken
    through its eventfd, would cut that to one wake.
  - The cost of that design: tasks would live on ring threads, so `finish()`, shutdown and
    `with_runtime`'s promise all change. It was not built or measured.
- **tokio's second-worker wake.** It costs one context switch and about 6 µs of CPU per
  pending request (`workers/`). It sits inside tokio, and a 1-worker runtime avoids it at the
  price of parallelism.
- **Eventfd coalescing.** A foreign commit could skip the eventfd write when the ring's
  pending list is already non-empty. The measured runs have 1-2 requests in flight per ring
  and about one eventfd write per request, so this has nothing to save here. It would matter
  only with deep queues.
- **Beast/GCP.** The 300 µs E10 saw came from slow vCPU wakes on a loaded host. The inline
  poll removes both wakes for methods that are ready at once, so the gap should close there
  too. That is unmeasured.

## Files

- `like-for-like/`: the first run, all five flag and API arms, 3 repetitions.
- `perf-base/`: perf stat counts (`*.stat.txt`) and per-thread CPU (`*.comm.txt`), E10's adapter.
- `perf-inline/`: the same counts with the inline poll.
- `vm_test.txt`: the steps of `vm/guest/test.sh` at this branch's code, all passing on 7.3.9.
- `inline/`: the inline-poll A/B, plus the sync reference.
- `pending/`: the `--yield-once` A/B, with perf stat counts.
- `workers/`: the pending path on 1 and 2 runtime workers.
- `final/`: the before/after table.
- `zc/`: zc.sh logs for both examples, all 12 runs each.
- `summary.py`: the tables.

Each run directory holds `async-cost.tsv` (one row per run) and `guest.log`.
