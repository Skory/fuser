# E6e: the copy-path gaps E6c left

E6c left four gaps where libfuse beats fuser without zero-copy (its "What is left"):

- **G1:** the `pool` arm (unregistered pools) at 1M.
- **G2:** about 0.5 µs more user time per 4k request.
- **G3:** a larger excess on 6.18's per-entry rings.
- **G4:** buffered 1M reads.

E6e traces each one to a cause, fixes what fuser can, and measures the fix.

Everything ran on beast, a shared 48-CPU cloud VM with other agents' load on it. The VM was
pinned to the three idlest SMT pairs and each run waited for load1 < 30 (`/tmp` gate, as in
E6c). Numbers are **relative only**: arms are interleaved in Williams order, ratios are paired
within a repetition, "k/n" counts the repetitions the first arm won (for CPU: used less), and
"disjoint" marks min-max spreads that do not overlap. Servers ran as root in the guest. Tables
come from `../e6c/analyze.py`, per-request times from `../e6c/lat.py`.

In an A/B, B is a second `bench_fs` built from the same tree with one change, mounted next to
the first with `--alt-bench-fs` (columns "... (B)"). An A/A control
(`runs/aa-dev739`), with B an exact copy of A, measures that slot's own bias on the noisiest
row: /dev/fuse 128k direct reads read 0.97 (2/7) in rate and 1.09 (1/7) in CPU with identical
binaries. Smaller effects than that on /dev/fuse rows are noise.

## Summary

| gap | cause | fix | before → after |
|---|---|---|---|
| G1, `pool` at 1M | Unregistered pools make the kernel pin each payload page per request: 252 `get_user_pages_fast` calls per 1 MiB READ. Registered pools (`uring-reg`, libfuse bufpool, which always registers) import a fixed buffer instead, with no gup (`runs/kfunc739`). In `io_uring_enter` that is 86-90 µs on-CPU per 1M READ against 61-80 µs for libfuse | None in code: registration exists (`io_uring_register_bufpool`) and is opt-in because it pins the pools in full for the session (512 MiB at the defaults with 4 CPUs). Its docs now give the cost of leaving it off | `pool`/libfuse bufpool 0.76 (0/2, disjoint) under kprobes, 0.91/0.94 untraced (E6c verify); `uring-reg`/libfuse bufpool 1.06 (2/2) |
| G2, 4k user time | Two mallocs and two frees per READ that libfuse does not make, from E7's `Extent` plumbing: `read_from` boxed its file into an `Extent` (8 bytes) and `take_extents` pushed it into a `Vec` (4 × 32 bytes). Then about 10 uncontended mutex pairs and several `Arc` clones per READ on the ring path. In the perf record, lock `cmpxchg` and `inc` take about 37% of `Ring::serve`'s samples | `ReplyData::read_from` borrows its file on every request that is not zero-copied (`Piece`), so it allocates nothing. Only a zero-copied read, which outlives the call, still builds an `Extent`. `flush_pending` reuses its batch (738c9c8). The lock structure is not changed | mallocs per 4k READ: `uring-reg` 2.0 → 0, /dev/fuse 3.0 → 1.0. Rate 1.00-1.02, CPU 0.98-1.00 on 7.3.9; 1.01-1.03, CPU 0.98 on 6.18 per-entry; within noise. User time per READ is still 1.9-2.3 against 1.4-1.7 µs |
| G3, 6.18 per-entry | Unknown. Ruled out: page faults (under 140 per run on both sides), allocations (the same 2 per READ as on 7.3.9, now 0), and `DEFER_TASKRUN` (without it the user time is unchanged) | None | 4k: 0.88 (0/5, disjoint), CPU 5.82 against 4.95 s/GiB (`runs/ab-coop618`); user time 5.9-6.0 against 3.4-3.5 µs per READ (traced) |
| G4, buffered 1M | `DEFER_TASKRUN`: fuser enters the ring 1.01 times per READ, libfuse 0.57-0.66 times, and fuser without it (or with `COOP_TASKRUN`) 0.54-0.57 times: the deferred completions come one per wait. The `pool` arm's larger loss here is G1 | None: `COOP_TASKRUN` gains on large and buffered reads but loses more at 4k (below), so `DEFER_TASKRUN` stays | `uring-reg`/libfuse bufpool 0.96 (0/5); with `COOP_TASKRUN` 1.05 (4/5) over `uring-reg`, but 4k 0.95-0.96 |

## G1: the `pool` arm pins every page of every request

`runs/kfunc739` counts the guest kernel's calls during one run of 1024 sequential 1 MiB direct
reads (profile.sh `kfunc` mode). About 1,040 READs reached the ring, and each was committed once:

| arm | `get_user_pages_fast` | `io_import_reg_buf` | `fuse_uring_import_payload` |
|---|---|---|---|
| `uring` (unregistered pools) | 262,175 (252 per READ) | 0 | 2,078 |
| `uring-reg` | 0 | 2,074 | 2,078 |
| libfuse bufpool | 0 | 2,090 | 2,094 |

The first repetition of `uring` is cut short, because bpftrace was still attaching its
wildcards; the table is the second. The same pinning shows at 4k. In `runs/rec739`, `gup_fast`
takes 27 of the 1,165 samples of the `uring` ring threads, and libfuse has `io_import_fixed`
in its place.

With registration fuser is level with libfuse (`uring-reg`/libfuse bufpool 1.06 here, 0.97-1.0
in E6c and below). Two changes could close the gap for the `pool` arm itself, and both are API
decisions: registering by default, or an opt-in "register if the pinned total fits
`RLIMIT_MEMLOCK`".

## G2: the per-request cost on the ring path

User time per 4k direct READ (`lat` mode, the time between syscalls; 3 reps each):

| run | fuser | libfuse |
|---|---|---|
| 7.3.9 pools (`uring`/`uring-reg` vs bufpool), `runs/nodefer739`, `coop739` | 1.5-2.4 µs | 1.0-1.7 µs |
| 7.3.9 per-entry (`uring-entry` vs `libfuse-uring`), `runs/entry739` | 1.9-2.1 µs | 1.4-1.6 µs |
| 6.18 per-entry, `runs/nodefer618` | 5.9-6.0 µs | 3.4-3.5 µs |

Kernel time per READ is the same on both sides (`io_uring_enter` 3.5-4.7 µs, `pread64`
1.0-1.3 µs at 7.3.9). The perf record (`runs/rec739`, `profiles/profile-rec739/*.folded`)
puts the ring threads' user-space samples at 281 for fuser against 124 for libfuse, with kernel
samples 884 against 923. The fuser samples are spread out:

| function | samples |
|---|---|
| `syscall` | 64 |
| `Ring::serve` (the CQE loop with `handle_fetch`, `flush_pending` and `hand_off` inlined) | 51 |
| `Ring::queue` | 16 |
| `dispatch` | 13 |
| `submit_and_wait` | 12 |
| `sender` | 10 |
| `finish_dispatch` | 8 |
| `send_read_from` | 8 |
| `fill_as` | 7 |
| `InFlight::begin` with its `HashMap` insert | 9 |
| `thread::current` | 3 |

In `Ring::serve`, `perf annotate` puts 37% of the samples on `lock cmpxchg` and `lock inc`: the
entry and live mutexes and the `Arc` clone of the commit.

The bpf counts (`runs/bpf618`, `bpf739`) found two mallocs and two frees per READ, about 68
bytes on average. libfuse makes none: it frees once per request with nothing allocated. These
come from `read_from`, which since E7 builds an `Extent` (`Box<dyn AsFd>`, 8 bytes) and
`take_extents`'s `Vec` (4 slots of 32 bytes on its first push), so (8 + 128) / 2 = 68.

**Fix.** On a request that is not zero-copied, the file is read before `read_from` returns, so
it is only borrowed (`Piece`: a `BorrowedFd`, offset and length). `ReplySender::read_from`
borrows the extents of `read_from_extents` the same way, into a `SmallVec`. Only a
zero-copied read keeps its `Extent`. The counts afterwards (`runs/bpf-piece`, 1 rep): 10 mallocs
in a whole `uring-reg` run against 2 per READ before, and on /dev/fuse 1 per READ (the reply
buffer of a 4k pread) against 3.

`runs/ab-piece739` (5 interleaved reps):

| workload | `uring-reg` | /dev/fuse | /dev/fuse (B) | `uring-reg` (B) | `uring-reg` (B) / `uring-reg` | /dev/fuse (B) / /dev/fuse |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 648.8 | 32 | 32.4 | 653.5 | 1.00 (2/5) | 1.03 (3/5) |
| read 4k direct x4 (MB/s) | 1699 | 242.8 | 245.9 | 1737 | 1.02 (4/5) | 1.01 (4/5) |
| read 128k direct x1 (MB/s) | 5836 | 848.1 | 805.5 | 5867 | 1.01 (3/5) | 0.93 (0/5) |
| read 4k direct x1 (s/GiB) | 0.917 | 15.41 | 14.8 | 0.9029 | 1.00 (2/5) | 0.96 (5/5) |
| read 4k direct x4 (s/GiB) | 1.433 | 7.387 | 7.269 | 1.397 | 0.98 (4/5) | 0.98 (5/5) |
| read 128k direct x1 (s/GiB) | 0.1393 | 0.6115 | 0.6477 | 0.1381 | 0.99 (4/5) | 0.99 (3/5) |

The /dev/fuse 128k rate row is the one the A/A control covers. With identical binaries it reads
0.97 (2/7) and 1.09 in CPU (`runs/aa-dev739`). A 7-rep repeat of the A/B gives medians of 857.6
against 863.8 MB/s and a paired 0.90 (2/7), with CPU 1.04 (3/7) and 4k CPU 0.97 (6/7)
(`runs/ab-piece-dev739`).

`runs/ab-piece618`, 6.18 per-entry (5 reps):

| workload | `uring-entry` | `uring-entry` (B) | B / A |
|---|---|---|---|
| read 4k direct x1 (MB/s) | 106.5 | 108.1 | 1.01 (4/5) |
| read 4k direct x4 (MB/s) | 975.2 | 965.6 | 1.03 (3/5) |
| read 4k direct x1 (s/GiB) | 6.044 | 5.813 | 0.98 (4/5) |
| read 4k direct x4 (s/GiB) | 1.792 | 1.752 | 1.00 (3/5) |

The pending-`Vec` reuse (738c9c8) was measured only on `uring::ring::test::ring_path_cost`, the
ignored microbenchmark of one READ through `handle_fetch`, a `fill_stale` reply and
`flush_pending`: 296 → 294 ns on the host, within its noise. Both arms above include it.

## G3: 6.18 per-entry

fuser's per-entry user time per 4k READ is 2.5 µs over libfuse's on 6.18, against 0.5 µs on
7.3.9 (table above), and untraced it is 0.88 (0/5, disjoint) of libfuse at 4k. What it is not:

- **Page faults:** under 140 per run on both sides (`runs/bpf618`).
- **Allocations:** the same two per READ as on 7.3.9 (now none), so they are not kernel-dependent.
- **`DEFER_TASKRUN`:** the server without it (`runs/nodefer618`, B) has the same 5.9-6.1 µs.
  Task work that libfuse runs on return to user space would count in its user time, not
  fuser's, so the excess is not that either.

The `lat` trace perturbs 6.18 far more than 7.3.9 (4k at 65 against 110 MB/s untraced, with
about 250,000 lost bpftrace events per run), and fuser's count of its own syscalls is 0.91 per
READ there, so some of its probes were missed. The cause needs a quieter measurement, such as
perf with frame pointers on 6.18, or a 6.18 host.

## G4: buffered 1M and `DEFER_TASKRUN`

Kernel requests are identical on both sides (`runs/fuse739`): about 1,820 READs per run, 5-8 in
flight. What differs is the waiting. Calls of `io_uring_enter` per READ (`runs/nodefer739`,
`coop739`, reps 1-2; rep 0 of every arm is a collapsed run at about 65 MB/s):

| server | `io_uring_enter` per READ | on-CPU per READ |
|---|---|---|
| fuser, `SINGLE_ISSUER \| DEFER_TASKRUN` | 1.01 | 163-167 µs |
| fuser, no setup flags | 0.55-0.57 | 151-152 µs |
| fuser, `SINGLE_ISSUER \| COOP_TASKRUN` | 0.54-0.55 | 165-167 µs |
| libfuse bufpool | 0.57-0.66 | 132-153 µs |

The remaining on-CPU difference against libfuse is G1 (these are the `uring` arm's unregistered
pools). E6c measured "no setup flags" on 6.18 and kept the flags: 4k lost 0.95. The A/B of
`COOP_TASKRUN` (`runs/ab-coop739`, `ab-coop618`, 5 reps), with B = `SINGLE_ISSUER | COOP_TASKRUN`:

| workload | `uring-reg` | libfuse bufpool | `uring-reg` (B) | B / A | A / libfuse |
|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 644.5 | 703.6 | 621 | 0.96 (1/5) | 0.92 (0/5, disjoint) |
| read 4k direct x4 (MB/s) | 1752 | 2007 | 1662 | 0.95 (0/5, disjoint) | 0.88 (0/5, disjoint) |
| read 128k buffered x1 (MB/s) | 2879 | 2871 | 2856 | 1.03 (3/5) | 1.00 (2/5) |
| read 128k buffered x4 (MB/s) | 5316 | 5423 | 5369 | 1.02 (4/5) | 0.98 (1/5) |
| read 1M direct x1 (MB/s) | 6972 | 7304 | 7255 | 1.02 (4/5) | 0.97 (2/5) |
| read 1M buffered x1 (MB/s) | 3196 | 3314 | 3366 | 1.05 (4/5) | 0.96 (0/5) |
| read 4k direct x1 (s/GiB) | 0.9234 | 0.811 | 0.9748 | 1.06 (1/5) | |
| read 4k direct x4 (s/GiB) | 1.277 | 1.05 | 1.476 | 1.07 (0/5) | |
| read 1M buffered x1 (s/GiB) | 0.1327 | 0.1247 | 0.1244 | 0.94 (5/5, disjoint) | |

| 6.18 workload | `uring-entry` | libfuse io_uring | `uring-entry` (B) | B / A | A / libfuse |
|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 109.5 | 123 | 99.4 | 0.95 (1/5) | 0.88 (0/5, disjoint) |
| read 4k direct x4 (MB/s) | 1174 | 1148 | 1106 | 0.87 (1/5) | 1.14 (3/5) |
| read 128k direct x1 (MB/s) | 2014 | 2069 | 2105 | 1.04 (3/5) | 0.90 (2/5) |
| read 1M buffered x1 (MB/s) | 2270 | 1593 | 2746 | 1.11 (4/5) | 1.01 (3/5) |
| read 4k direct x1 (s/GiB) | 5.821 | 4.949 | 6.629 | 1.09 (1/5) | |
| read 4k direct x4 (s/GiB) | 1.636 | 1.376 | 1.636 | 1.18 (1/5) | |
| read 1M buffered x1 (s/GiB) | 0.1825 | 0.1644 | 0.1733 | 0.95 (5/5) | |

The ring's flags are fixed when it is set up, so neither can be chosen per request. A server
whose load is large buffered reads would gain 2-11% from `COOP_TASKRUN`; small direct reads lose
4-13%. It stays a measured option, not a default.

One more observation, not traced further. Buffered 1M reads over /dev/fuse beat both io_uring
servers in `runs/fuse739` (2 reps): fuser 3702 MB/s and libfuse 3346, against 1958-2447 for the
io_uring arms. The same READs spend longer between send and reply on the rings (reply time
summed over a run: 667-816 ms against 483-535 ms on /dev/fuse). A per-CPU queue served by one
ring thread handles a reader's readahead one READ at a time, while /dev/fuse's session threads
read several at once; libfuse's io_uring has the same shape.

## Tools

- `vm/guest/profile.sh` modes `fuse` (the kernel's FUSE_READs: count, reply sizes and times,
  most in flight) and `kfunc` (`PROFILE_KFUNCS`: kernel function counts against READs). The
  E6c modes `lat`, `bpf` and `record` did the rest. Saved `.lat` files have bpftrace's
  "Can't delete map element" warnings stripped.
- `uring::ring::test::ring_path_cost` (ignored): ns per READ of the ring path without kernel or
  filesystem.
- `profiles/profile-rec739/*.folded` take `perf annotate` against the guest binaries, with
  `--symfs` pointing at a directory where `work` is this tree.

## What is left

- **G1:** registering pools by default, or when they fit `RLIMIT_MEMLOCK`, is an API decision.
  Until then the `pool` arm stays at 0.91-0.94 of libfuse at 1M.
- **G2:** about 0.5 µs of user time per 4k READ is still over libfuse, in mutexes and `Arc`
  refcounts on the ring path (about 10 lock pairs per READ, in `handle_fetch`, `begin`,
  `hand_off`, `finish_dispatch`, `flush_pending` and `flush_one`) and the session's interrupt
  tracking (`InFlight`'s `HashMap`). Closing it means restructuring the entry state machine,
  for example atomics for `exited`/`conn_dead` instead of the live lock in `begin`, or one
  lock per entry transition.
- **G3:** the cause of 6.18's per-entry excess is not found. It needs a quieter tool than
  bpftrace on 6.18.
- **G4:** `COOP_TASKRUN` as an opt-in setting for large-read workloads, if that is wanted.
  The /dev/fuse-over-io_uring difference on buffered reads (one ring thread per queue) is
  E6c's and libfuse's design too.
