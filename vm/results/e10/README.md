# E10: zero-copy for the async API, and idle buffer memory

All numbers come from a QEMU guest (Linux 7.3.9, 4 vCPUs, 5 GiB) on a shared 48-core host,
pinned to the least busy host CPUs of the moment. Other jobs loaded the host during the runs
(`host_other_pct` in the TSVs), so compare arms only against each other within a run.
Absolute rates say little.

## A. Zero-copy for `AsyncFilesystem`

The async API gets the same two zero-copy paths as the sync one. The tokens carry no bytes:
they only say which file the bytes come from or go to.

- **Reads.** `ReadResponse::from_file(file, offset, len)` answers a read from a file. On a
  zero-copied read the adapter hands the file to `ReplyData::read_from`, and a fixed read moves
  the bytes from the file straight into the reader's pages. Everywhere else (PerEntry, buffer
  pools, `/dev/fuse`) the same call reads the file into the reply. `ReadResponse::new(bytes)`
  is unchanged.
- **Writes.** A filesystem opts in by returning true from `AsyncFilesystem::zero_copy_writes`.
  Its zero-copied writes then arrive at `AsyncFilesystem::write_zero_copy`, with a
  `ZeroCopyWriteData` that is `#[must_use]` and gives no access to the bytes. The method
  answers with one of:
  - `data.write_to(file, offset)`: a fixed write, with no copy in userspace;
  - `data.copy_to_write()`: the bytes are passed to `write`. This is the default.

  A filesystem that has not opted in sees every write at `write`, as before.
- **Ordering.** The reply still commits only after every fixed op of the request has
  completed. The adapter turns the token into `ReplyData::read_from` or
  `ZeroCopyWrite::write_to` once the method has returned, so the sync path does the
  sequencing. `InterruptibleRequest::run` gives the request up before the reply.

### Test matrix

`make vm_test` (vm/guest/test.sh) runs `zc.sh` twice: once with `zc_passthrough` and once
with the new `async_zc_passthrough` example (`ZC_EXAMPLE`).

Each arm checks:
- sha256 of reads, and of writes read back, buffered, O_DIRECT and through mmap;
- sizes 0, 1, 4095, 4096, 4097 and 1 MiB+1 at unaligned offsets;
- `fio --verify=crc32c`;
- that dmesg stays clean.

| arm (async_zc_passthrough) | mode | result |
|---|---|---|
| zc4: 4 rings, zero-copy reads and writes | ZeroCopy | identical; every read and write zero-copied; no bounce warning |
| zc1: one ring | ZeroCopy | identical; all zero-copied |
| zc2-128k: max_write 128 KiB | ZeroCopy | identical; all zero-copied |
| zc4-reg: registered pools beside the zero-copy table | ZeroCopy | identical; all zero-copied |
| zc4-wb: writeback cache | ZeroCopy | identical; all zero-copied |
| zc4-data: `--reply-data`, the bytes path on a zero-copy queue | ZeroCopy | identical; bounce warnings logged, as expected |
| noopt: `--no-zero-copy-writes` | ZeroCopy | identical; 0 zero-copied writes (all at `write`) |
| user, user-data: not root | Bufpool (CAP_SYS_ADMIN fallback) | identical |

`zc_passthrough` passed the same matrix again. So did fuser's lib tests with and without
`io-uring` and `tokio`, fuser-tests linux-io-uring and simple, and pjdfstest on Bufpool,
PerEntry and registered pools. New unit tests cover:
- `from_file` over `/dev/fuse`: offsets, a short final read, past the end, `len` 0, and an
  offset that overflows;
- an async filesystem answering on a ring: a zero-copied read and write go out as fixed ops
  on the file, a copied read becomes a payload, an error becomes an error reply, and the
  default `write_zero_copy` bounces.

### A/B: async zc against async bounce

Run `async-ext4-warm` in vm/bench-matrix.sh: ext4 backing with a warm page cache, O_DIRECT,
5 s per cell, 5 repetitions, transports interleaved in Williams order. `meta.txt` records
commit d3b53c8 as dirty. The uncommitted part was the transport-bench arms and the
bench-matrix run, committed unchanged as 0adc652. Any idle-release code in the tree at the
time cannot affect these numbers. The async arms run on zero-copy rings, which never release,
and a release happens only after 10 s with no requests.
- *async zc*: `async_zc_passthrough --zero-copy`.
- *async bounce*: the same binary and queue with `--reply-data --bounce-writes`. Reads come
  back as bytes in the reply and writes go through `copy_to_write`.

Summary from `ab_summary.py async-ext4-warm/bench.tsv "async zc" "async bounce"`. Each rate is
the median (min-max) over the 5 repetitions. The ratio column is the median, over
repetitions, of the ratio within each repetition.

| workload | async zc MB/s | async bounce MB/s | zc / bounce | zc won | spreads | server CPU s/GiB zc / bounce |
|---|---|---|---|---|---|---|
| read 128k direct x1 | 386 (300-484) | 321 (204-427) | 1.27 | 5/5 | overlap | 2.163 / 2.706 (0.80x) |
| read 128k direct x4 | 2502 (2166-2668) | 2119 (1523-2307) | 1.26 | 5/5 | overlap | 0.869 / 1.152 (0.75x) |
| write 128k direct x1 | 384 (303-472) | 206 (164-250) | 1.65 | 5/5 | disjoint | 2.393 / 4.448 (0.54x) |
| write 128k direct x4 | 334 (240-390) | 229 (212-241) | 1.56 | 5/5 | overlap | 2.405 / 3.931 (0.61x) |
| read 1M direct x1 | 2568 (2187-2700) | 1701 (1212-1804) | 1.50 | 5/5 | disjoint | 0.337 / 0.518 (0.65x) |
| read 1M direct x4 | 12439 (11777-12968) | 8189 (6603-8933) | 1.48 | 5/5 | disjoint | 0.182 / 0.319 (0.57x) |
| write 1M direct x1 | 2063 (1288-2368) | 1322 (915-1432) | 1.62 | 5/5 | overlap | 0.422 / 0.718 (0.59x) |
| write 1M direct x4 | 1980 (1464-2078) | 1172 (918-1191) | 1.66 | 5/5 | disjoint | 0.396 / 0.765 (0.52x) |

Results:
- Async zc won all 40 paired cells, by 1.26x to 1.66x.
- It used 20-48% less server CPU per GiB.
- The server's RSS during the run was 3.4 MiB for async zc and 28.4 MiB for async bounce.

**Both async arms are far slower than sync zero-copy.** The same run measured sync zc
(`io_uring zc`, zc_passthrough) against async zc:

| workload | sync zc MB/s | async zc MB/s | sync / async (paired median) |
|---|---|---|---|
| read 128k direct x1 | 6630 | 386 | 16.1 |
| read 1M direct x1 | 11167 | 2568 | 4.3 |
| write 1M direct x4 | 12740 | 1980 | 6.4 |

At 128 KiB, async takes about 330 µs per request against about 20 µs for sync. That cost is
per request, not per byte, so it sits outside the zero-copy path this task changed. Two
likely causes, neither proven:
- the adapter's hop to a tokio task and back to the ring thread through the eventfd, on a
  loaded host;
- something serializes the async example's writes: its x4 write rows run no faster than x1,
  while sync zc's x4 writes are 2.7x to 8x its x1. Neither example sets
  `FOPEN_PARALLEL_DIRECT_WRITES`, so the cause is more likely on the async side.

Both are listed under follow-ups.

## B. Memory of idle buffers

### Measurement

vm/guest/idle_mem.sh:
- mounts bench_fs (4 threads, a 256 MiB tmpfs backing file, max_write 1 MiB);
- runs a 2 s burst of 4 × 1 MiB O_DIRECT readers, then writers;
- samples the server's `RssAnon`, `VmRSS` and `LazyFree` every 0.5 s while it is idle;
- times the next burst: the first 32 reads of one reader, then 4 readers of 16 MiB, and counts
  the server's minor faults across it.

Five repetitions, arms rotated per repetition.

The arms in `idle-prototype/` ran on a prototype that took its policy from an environment
variable and released after 2 s:
- *-free*: `MADV_FREE`;
- *-dontneed*: `MADV_DONTNEED`;
- *nr2*, *nr4*: smaller buffer pools;
- the others: no change.

The prototype released with the same madvise as the code that shipped. Two things changed
afterwards:
- the trigger moved to `Config::io_uring_idle_release`;
- a timing bug was fixed (see the note under the table).

Tables from `idle_summary.py idle-prototype`, median
(min-max):

| arm | RssAnon after burst (MiB) | after idle | LazyFree after idle | anon fell at | after next burst | next burst: server minor faults | first read (µs) | 4 readers (ms) |
|---|---|---|---|---|---|---|---|---|
| uring (PerEntry), keep | 8.5 (6.5-8.5) | 8.5 | 0 | - | 8.5 | 5 | 814 (702-1409) | 7.2 (6.7-9.7) |
| uring, MADV_FREE | 8.5 (5.5-8.5) | 8.5 | 7.9 | - | 8.5 | 6 | 1131 (664-1450) | 18.2 (7.5-28.3) |
| uring, MADV_DONTNEED | 8.5 (5.5-8.5) | **0.5** | 0 | 3986 ms | 4.5 | 1029 | 1115 (969-1955) | 11.7 (8.5-19.0) |
| pool (Bufpool), keep | 8.5 (7.5-9.5) | 8.5 | 0 | - | 8.5 | 5 | 1096 (668-1214) | 13.1 (7.2-35.3) |
| pool, MADV_FREE | 8.5 (8.5-8.5) | 8.5 | 7.9 | - | 8.5 | 5 | 1107 (900-1148) | 11.0 (8.2-17.9) |
| pool, MADV_DONTNEED | 8.5 (7.5-9.5) | **0.5** | 0 | 4043 ms | 4.5 | 1029 | 1302 (1041-1391) | 9.2 (7.8-15.9) |
| pool, nr_bufs 2 | 7.5 (6.5-8.5) | 7.5 | 0 | - | 7.5 | 5 | 1025 (587-1292) | 14.3 (6.7-18.9) |
| pool, nr_bufs 4 | 7.5 (5.5-8.5) | 7.5 | 0 | - | 7.5 | 5 | 776 (749-1034) | 8.0 (6.5-16.7) |
| pool, registered | 32.5 (pinned at mount) | 32.5 | 0 | - | 32.5 | 5 | 762 (692-1094) | 8.6 (6.3-28.9) |
| zc | 0.6 | 0.6 | 0 | - | 0.6 | 3 | 932 (500-1239) | 9.3 (8.2-19.2) |

On "anon fell at": the threshold was 2 s, but the prototype released at 4 s, twice the
threshold. When the ring's idle wait also submits SQEs (the last commits of the burst),
`io_uring_enter` returns their count instead of `ETIME` when the wait times out, so the
prototype missed the first timeout and released only after a second one. The shipped ring
also treats an idle wait that returns with an empty completion queue as timed out. The unit
test now ends the ring at 1.7 times the threshold, so code that releases at 2 times fails
it. The check below shows the release at the threshold.

What the numbers say:
- **MADV_DONTNEED** returns everything the burst touched, 8 MiB in this setup. The next burst
  pays about 1000 extra minor faults: one per 4 KiB page of the 4 MiB it touches again. Its
  first read and 4-reader times sit inside the spread of the arms that keep their pages. At
  this noise level the cost does not show; a fault on a page already zeroed costs around a
  microsecond.
- **MADV_FREE** changes nothing visible. RSS stays put, and the pages show up only as
  `LazyFree`, which the kernel reclaims under memory pressure. Neither a cgroup limit nor RSS
  monitoring sees it fall before then.
- **A smaller nr_bufs** saves about 1 MiB here and only lowers the ceiling. It does nothing for
  PerEntry, whose ring entries each hold a buffer. It also costs throughput when there are
  more requests in flight than buffers.

The burst here touched only 8 buffers. Worst case, a server holds queues × buffers ×
max_write of touched pages, which is 32 MiB at max_write 1 MiB. At the default max_write of
16 MiB, each buffer a large request touches is 16 MiB.

### Decision

**Release with MADV_DONTNEED after 10 s of idle, by default.**
- `Config::io_uring_idle_release: Option<Duration>` sets the delay: `Some(10 s)` by default,
  `None` to keep the pages.
- The examples take `--io-uring-idle-release-ms` (0 keeps the pages).
- 10 s is longer than any gap inside a burst, so a busy server never refaults. It is short
  enough that an idle one gives its memory back. jemalloc's default decay works on the same
  scale.

How it works:
- A ring is idle when:
  - nothing is outstanding and nothing is pending;
  - every entry is in the kernel;
  - its completion queue is empty;
  - its submission queue is empty.

  The last condition is needed because an entry counts as in the kernel as soon as its
  COMMIT is pushed. An enter that cannot allocate a request submits only part of the SQ and
  returns at once with an empty CQ. A COMMIT still in the SQ is a reply in its payload buffer
  that the kernel has not read yet, and a release would zero it.
- While idle, the ring waits in `io_uring_enter` with a timeout. The wait counts as timed out
  in either of two cases:
  - it returns `ETIME`;
  - it returns the count of SQEs it submitted, with an empty completion queue.

  On a timeout the ring checks idleness again. If it is still idle, it madvises its payload
  buffers once (headers are kept) and does not madvise again until a completion arrives.
- The ring is set up with `IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN`, so the
  kernel copies a request into a payload buffer only while this thread is inside its own
  `io_uring_enter`. Between that enter returning and the madvise, nothing can write the
  buffers.

**Where madvise is skipped, and why it cannot help there.** Registered buffer pools (`pool,
registered`) and zero-copy slot tables are pinned by `io_uring_register_buffers`.
- The kernel holds the physical pages and goes on writing to them.
- `MADV_DONTNEED` would only unmap them from the process. The next access would fault in a
  fresh zero page, while the kernel keeps writing to the old one. That is silent data
  corruption, not a saving.
- `MADV_FREE` on pinned pages is never reclaimed, so it saves nothing either.

Such rings keep their buffers. Their 32 MiB at mount (above) is the price of registration.
Zero-copy queues hold almost nothing in userspace anyway (0.6 MiB).

### Check of the final build

The shipped code at its default of 10 s, 3 repetitions, 14 s of idle sampled (from the
burst's end to the last sample is about 19.5 s), with `idle_mem.sh` run as
`IDLE_REPS=3 IDLE_SECS=14`.
- `final-default/`: max_write 1 MiB, 1 MiB requests.
- `final-4m/`: the session's default max_write of 16 MiB and 4 MiB requests.

*-keep* arms set `--io-uring-idle-release-ms 0`.

| arm | RssAnon after burst (MiB) | after idle | anon fell at | after next burst | next burst: minor faults | first read (µs) | 4 readers (ms) |
|---|---|---|---|---|---|---|---|
| uring, keep | 9.5 (9.5-11.5) | 9.5 | - | 9.5 | 5 | 1001 (804-1021) | 14.9 (13.3-17.9) |
| uring, release at 10 s | 10.5 (8.5-10.5) | **0.5** | 10215 ms (10062-10420) | 4.5 | 1029 | 1335 (1253-1741) | 15.1 (10.2-19.6) |
| pool, keep | 9.5 (8.5-10.5) | 9.5 | - | 9.5 | 5 | 1272 (781-11078) | 13.4 (11.4-22.0) |
| pool, release at 10 s | 9.5 (9.5-10.5) | **0.5** | 9875 ms (9680-10254) | 4.5 | 1030 | 1095 (1015-1202) | 12.1 (10.9-12.8) |
| pool, registered (never releases) | 32.5 | 32.5 | - | 32.5 | 5 | 755 (669-1000) | 7.4 (7.0-11.3) |
| zc (never releases) | 0.6 | 0.6 | - | 0.6 | 3 | 717 (715-787) | 15.6 (9.9-20.1) |
| pool, keep, max_write 16 MiB | 9.5 (8.5-11.5) | 9.5 | - | 9.5 | 5 | 1067 (940-1262) | 13.6 (7.9-15.8) |
| pool, release, max_write 16 MiB | 8.5 (8.5-9.5) | **0.5** | 9793 ms (9756-10279) | 4.5 | 1030 | 1041 (1031-1330) | 9.5 (9.2-12.1) |

The release costs about 1024 minor faults on the next burst; first-read and 4-reader times
stay within the spread of the *keep* arms. Registered pools and zero-copy queues are left
alone, as designed.

## Files

- `async-ext4-warm/`: the A/B run: bench.tsv (raw, one row per cell), bench.txt,
  host-load.tsv, guest.log and meta.txt.
- `ab_summary.py`: the paired A/B table above.
- `idle-prototype/`: idle-mem.tsv (one row per memory sample) and idle-next.tsv (one row per
  next burst).
- `idle_summary.py`: the B tables.
- `final-default/`, `final-4m/`: the check of the final build.

## Follow-ups

- **Async per-request latency.** The async adapter costs about 300 µs per request on the
  ring, against about 20 µs for sync. Profile the tokio hop and the eventfd wake before tuning
  anything else in the async path.
- **Serialized async writes.** Find why `async_zc_passthrough`'s x4 writes do not scale
  while sync zc's do. The adapter's dispatch of WRITE and the kernel's per-inode write locking
  on the async path are the first places to look.
- **Zero-copy visibility.** An async filesystem cannot tell whether a read will be
  zero-copied. It can always return `from_file` and let the transport choose, but one that
  keeps bytes in its own cache has no way to prefer them only when they would be copied
  anyway.
- **Flaky tests.** Under host load, the lib tests
  `session::uring_test::dropped_session_unmounts_and_drains` (1 in 5 VM runs),
  `asynchronous::tests::a_flush_is_not_interrupted` and
  `session::test::an_interrupt_answered_eagain_holds_up_no_other_request` fail now and then.
  The host lib tests fail about as often on master (5 of 15 runs) as on this branch (1 of 15),
  so the flakiness predates this work. The 200 ms "unanswered" windows are the likely cause.
