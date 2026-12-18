# E6e-2: the copy-path gaps against libfuse, after E10

E6e (`../e6e/README.md`) traced four gaps E6c left. This round takes six from verify-E6c
(Skory/cas-daemon#1748), measures them again on the tree that has E6, E6c and E10
(`8cfc6ac`, the merge of origin/master), fixes one cause and explains the rest.

Everything ran on beast: a shared 48-CPU cloud VM with no PMU and other agents' load on it.
Each run held `~/work/fuser-vm.lock` and started at load1 < 60. The guest was pinned to the
three idlest SMT pairs (`probe/steps.sh`). Every number here is relative: the arms ran
interleaved in one guest, 7 repetitions in Williams order, and each cell is the median
per-repetition ratio, its min-max and k/7 (the repetitions the first arm won; for CPU, used
less). The tables come from `ratios.py`.

| arm | binary | built from |
|---|---|---|
| A (`io_uring`, `io_uring reg`, `io_uring entry`, `/dev/fuse`) | `bench_fs` | `8cfc6ac` |
| `nopin` (B in `runs/base739`, `base618`) | `bench_fs-nopin` | `8cfc6ac` with ring threads left unpinned (`pinned = false`) |
| `quiet` (B in `runs/ab-quiet*`) | `bench_fs-quiet` | `570bfab`, the fix below |
| `noidle` (B in `runs/ab-noidle739`) | `bench_fs-noidle` | `8cfc6ac` with `--io-uring-idle-release-ms 0`: no idle release, the fix's upper bound |

The binaries' hashes are in `binaries.sha256`.

## Summary

| gap | before (`8cfc6ac`) | after (`570bfab`) | vs libfuse | cause | verdict |
|---|---|---|---|---|---|
| 1. `pool` arm at 1M direct | 0.88 (0.85-0.90, 0/7) of libfuse bufpool | `quiet`/A 1.03 (6/7), within noise | `uring-reg`: 0.99 (2/7) | unregistered pools: 252 `get_user_pages_fast` per 1 MiB READ (`../e6e`, `runs/kfunc739`) | the bench's: an untuned arm. Registration (`io_uring_register_bufpool`) closes it and pins the pools. Registering by default is an API decision |
| 2. 4k direct and randread | `pool` 0.91 / 0.90, `uring-reg` 0.94 / 0.98, per-entry 0.92 / 0.89 (all 0/7); CPU 1.07-1.19x | `quiet`/A at 4k: rate 1.03 (6/7) `pool`, 1.02 (5/7) per-entry; CPU 0.96 / 0.97 (6/7, 7/7) | `pool` 0.91 (0/7), per-entry 0.95 (1/7) after | (a) E10's idle check, fixed; (b) about 38 atomic read-modify-writes per READ against libfuse's few | (a) fixed; (b) explained: the cost of replies from any thread and of interrupts over io_uring, which libfuse does not support |
| 3. 6.18 per-entry | 4k 0.87 (1/7), randread 0.91 (0/7), 128k 0.92 (1/7) | `quiet`/A 1.00 (4/7), CPU 1.00 | 4k 0.92 (0/7) after | the same per-request cost as gap 2. The user-space probe is level on both kernels | explained, not a 6.18 effect |
| 4. 7.3.9 buffered 1M | `pool` 0.94 (1/7), `uring-reg` 0.97 (2/7) | `quiet`/A 0.99 (3/7) | `pool` 0.93 (0/7) after | gap 1 on `pool`; for `uring-reg`, `DEFER_TASKRUN` (`../e6e`) and the same-CPU ring thread (gap 6) | explained; within noise for `uring-reg` |
| 5. /dev/fuse writes without splice | fuser /dev/fuse / libfuse /dev/fuse: 1.21-1.24 on 7.3.9, 1.00-1.26 on 6.18 | unchanged | libfuse's own splice / nosplice: 0.78-1.04 on writes | splice saves a copy only on buffered writes, and costs every request a syscall | not a gap: splicing writes buys libfuse nothing measurable |
| 6. buffered single reader, /dev/fuse ahead | /dev/fuse / `uring-reg`, 1M buffered: 1.32 (7/7) | unchanged | libfuse's rings have the same shape | the kernel queues a request on its CPU's queue, and the ring thread is pinned there, so reader and server share one CPU | a design trade: unpinned rings gain 1.38 on buffered 1M and lose 0.06x at 4k |

## The fix: no entry scan per serve pass (570bfab)

E10 added idle release. On every pass `Ring::serve` decided whether to wait with a timeout by
calling `Ring::idle`, which locks `live` and then each entry's state: nine lock pairs per
request at the default depth of 8. A lock pair costs 11-13 ns in both guests and on the host
(`runs/probe739.txt`, `probe618.txt`). Every ring without registered pools paid it, which is
the `pool` and per-entry arms. The pass also locked `live` twice more, once in
`flush_pending` and once for the exit decision.

`flush_pending` now makes the exit decision under the lock that finds `pending` empty. It
returns `quiet` from the counts held there: no entry held by userspace, and every entry
counted in the kernel. Every idle ring is quiet. `quiet` gates the timed wait, and `idle`,
the exact check, still runs in `release_if_idle` before any page is released. A pass takes
`live` once. Behaviour is unchanged, so no test can fail without the fix. The idle-release
tests (`an_idle_ring_*`) still pass, and they fail if `quiet` is never true.

`runs/ab-quiet739`, `quiet`/A:

| workload | `pool` rate | per-entry rate | `pool` CPU | per-entry CPU |
|---|---|---|---|---|
| read 4k direct x1 | 1.03 (0.97-1.13, 6/7) | 1.02 (0.98-1.08, 5/7) | 0.96 (0.87-1.01, 6/7) | 0.97 (0.91-0.99, 7/7) |
| randread 4k direct QD1 | 0.99 (0.96-1.06, 3/7) | 1.02 (1.00-1.13, 6/7) | 0.99 (0.94-1.02, 6/7) | 0.97 (0.87-0.99, 7/7) |
| read 128k direct x1 | 0.96 (0.85-1.01, 1/7) | 1.03 (0.99-1.19, 5/7) | 1.03 (0.99-1.17, 2/7) | 0.98 (0.83-1.00, 6/7) |
| read 1M direct x1 | 1.03 (0.92-1.17, 6/7) | 1.01 (0.97-1.09, 5/7) | 0.97 (0.90-1.09, 6/7) | 0.98 (0.93-1.03, 5/7) |
| read 1M buffered x1 | 0.99 (0.02-1.27, 3/7) | 1.00 (0.05-1.47, 3/7) | 1.00 (0.93-1.59, 3/7) | 1.01 (0.94-1.63, 3/7) |

The upper bound, idle release off (`runs/ab-noidle739`): 4k rate 1.03-1.04 (7/7), CPU
0.95 / 0.93 (7/7); randread rate 1.04-1.05, CPU 0.93-0.94. The 2-3% of CPU that is left at
4k is the timed wait itself, one hrtimer per sleep at queue depth 1 (What is left). On 6.18
(`runs/ab-quiet618`, host "other" up to 90% in some repetitions) the fix does not measure:
4k 1.00 (4/7), CPU 1.00.

## Gap 2: the per-request cost

User time per 4k READ is 2.09 µs for fuser's per-entry ring and 1.42 µs for libfuse, with the
same kernel time (`../e6e/profiles/profile-entry739`). One uncontended lock pair or `Arc`
clone and drop costs 11-13 ns in the 7.3.9 guest (`runs/probe739.txt`). Counted from the
source (inferred, not traced), a READ answered on the ring thread takes these read-modify-writes:

| where | after 570bfab |
|---|---|
| ring thread: `flush_pending` (2), `flush_one`, `last_command`, `handle_fetch` (2), `finish_dispatch` | 7 lock pairs |
| the reply: `reply_created`, `begin` (2), `queue` (2) | 5 lock pairs |
| session: `begin_dispatch` (`RwLock`), interrupt tracking `InFlight::begin` and `answered` | 3 lock pairs |
| `Arc<Ring>` clone into the commit and into the reply, `Arc<LoopRequests>`, `thread::current` | 4 pairs |

That is about 38 atomic read-modify-writes per READ. Before the fix there were 20 more:
the idle scan's nine lock pairs and the separate exit check.
libfuse's io_uring path takes almost none. It does not track interrupts on io_uring
(`fuse_free_req`: "for now no support for interrupts with io-uring"), and with a single issuer
it skips `ring_lock`. At 12 ns each, 38 is about 0.45 µs, most of the measured excess. These are
the cost of what fuser supports and libfuse does not: replies from any thread, a duplicate or
late reply refused under the entry lock, and interrupts of requests served over a ring. The
cuts that keep that behaviour come to about 1% at 4k (a thread-local in place of
`thread::current`, `begin` reading `exited` without `live`, `last_command` folded into
`handle_fetch`), which is below this host's noise, so they were left out.

## Gap 3: 6.18 per-entry

The same binaries were timed in both guests (`probe/`, `runs/probe618.txt`, `probe739.txt`):

| probe | 7.3.9 | 6.18 |
|---|---|---|
| lock pair | 12.0-12.5 ns | 12.7-13.2 ns |
| `Arc` clone and drop | 11.9-12.6 ns | 12.9-13.3 ns |
| 100-step ALU chain | 122-125 ns | 128-132 ns |
| `getppid` | 60-62 ns | 71 ns |
| `ring_path_cost` (handle_fetch, reply, flush) | 545 ns | 520 ns |

The vulnerabilities and mitigations are identical (Automatic IBRS, STIBP disabled). User
space is no slower under 6.18, so its larger excess under E6e's bpftrace (`../e6e`, 2.5 µs)
was the tracer's own cost there, which E6e suspected. Untraced, per-entry against libfuse is
0.87-0.92 on 6.18 (`runs/base618`) and 0.89-0.92 on 7.3.9 (`runs/base739`): the same gap,
gap 2.

## Gap 5: /dev/fuse writes

libfuse splices a WRITE from the device into a pipe and from the pipe into the backing file.
For a direct write the kernel copies the writer's pages into the pipe anyway (7.3.9
`fs/fuse/dev.c`: "Can't control lifetime of pipe buffers, so always copy user pages"), and
only page-cache folios are passed by reference, so splice saves a copy only on
buffered writes, and it costs every request a `splice` and a `read` of its header in place of one
`read`. libfuse's own A/B, `libfuse /dev/fuse` / `libfuse nosplice`:

| workload | 7.3.9 rate | 6.18 rate | 6.18 CPU |
|---|---|---|---|
| write 1M direct x1 | 0.78 (0.67-1.16, 2/7) | 0.86 (0.67-1.01, 1/7) | 1.28 (0/7) |
| write 128k direct x1 | 1.00 (0.75-1.15, 3/7) | | |
| write 1M buffered x1 | | 1.04 (0.92-1.38, 5/7) | 0.97 (7/7) |
| write 128k buffered x1 | | 1.01 (0.79-1.13, 4/7) | 0.98 (4/7) |

fuser's /dev/fuse against libfuse's is 1.21-1.24 on 7.3.9 direct writes and 1.00-1.26 on 6.18.
Splicing WRITEs would take an API that hands the filesystem a pipe, and on this evidence buys
at most the 3% of CPU it saves on buffered writes.

## Gap 6: buffered single reader

The kernel queues a FUSE request on the queue of the CPU that made it
(`fuse_uring_task_to_queue` in 7.3.9: `qid = task_cpu(current)`), readahead included, and
fuser pins each ring thread to its queue's CPU, as libfuse does (`fuse_uring_set_thread_core`).
A reader's READs are then served on its own CPU, one at a time. /dev/fuse's four threads run
next to the reader instead. `nopin`/`uring-reg` (`runs/base739`; B is `uring-reg` unpinned):

| workload | `nopin` / `uring-reg` | /dev/fuse / `uring-reg` |
|---|---|---|
| read 1M buffered x1 | 1.38 (1.24-1.53, 7/7) | 1.32 (1.13-1.42, 7/7) |
| read 128k buffered x1 | 1.04 (4/7) | 0.85 (2/7) |
| read 1M direct x1 | 0.56 (0.49-0.61, 0/7) | 0.57 (0/7) |
| read 4k direct x1 | 0.06 (0.05-0.06, 0/7) | 0.05 (0/7) |
| randread 4k direct QD1 | 0.06 (0/7) | 0.05 (0/7) |

On 6.18 `nopin` per-entry is 0.34-0.35 at 4k and 0.99 on buffered 1M (`runs/base618`). Waking a
thread on another vCPU costs far more than the work in this nested guest. Pinning gives up
buffered pipelining to be 17-20x faster on synchronous requests, and it stays.

## What is left

- **Gap 1:** registering pools by default, or when they fit `RLIMIT_MEMLOCK`, is an API decision.
  The `pool` arm stays at about 0.9 of libfuse bufpool at 1M direct until then.
- **The idle wait's timer:** with idle release on, a quiet ring arms an hrtimer for every sleep,
  2-3% of server CPU at 4k (`runs/ab-noidle739`). An `IORING_OP_TIMEOUT` armed once per idle
  period would remove it, but the release would then come between one and two periods after
  the ring went idle, which changes `io_uring_idle_release`'s contract.
- **Gap 2:** the atomics above. Fewer would mean one lock per entry transition, or a
  single-issuer mode without replies from other threads.
- **Gap 6:** concurrency within one queue would need several ring threads per queue, unpinned,
  which fuser does not have.

## Reproduce

```sh
IMAGE=fuser-uring-vm-e6e2 vm/build.sh
# B binaries: bench_fs built from the trees in the table above, under target/vm-alt
ROWS="read 4k direct x1,randread,read 1M direct x1,read 1M buffered x1,read 128k buffered x1,write 1M direct x1,write 128k direct x1" \
  TRANSPORTS=uring,uring-reg,uring-entry,libfuse-bufpool,libfuse-uring,dev,libfuse-dev,libfuse-dev-nosplice \
  EXTRA_ARGS="--alt-bench-fs /work/target/vm-alt/bench_fs-nopin --alt-transports uring-reg" \
  REPS=7 vm/bench-matrix.sh OUT e6c-739-ext4-warm
python3 vm/results/e6e2/ratios.py OUT/e6c-739-ext4-warm "io_uring|libfuse bufpool" "io_uring reg (B)|io_uring reg"
```

`probe/` holds the user-space probe (built in the image: `cargo build --release`), and
`probe/guest-probe.sh` runs it and `ring_path_cost` (from the release lib test binary of
`8cfc6ac`) in a guest. `probe/steps.sh` is the lock, load and CPU-pinning wrapper the runs
went through. `vm-test-739.log` is `vm_test` at `570bfab`.
