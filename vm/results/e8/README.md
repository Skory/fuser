# E8: the linked commit (M7), not shipped

M7 linked a zero-copied read's COMMIT_AND_FETCH behind its `READ_FIXED` with `IOSQE_IO_LINK`,
to save the ring thread one pass per read. P7 measured no gain at 128k, so the code was dropped.
This directory keeps the measurement. The design, its tests and its benchmark arm are in commit
88cb25e on the branch `uring/e8-linked-commit`, and the results commit there is ee56786.

## The design that was measured

- The `READ_FIXED` of a reply's last extent carried `IOSQE_IO_LINK` and `IOSQE_CQE_SKIP_SUCCESS`,
  with the commit in the same submission and the reply header already naming every byte.
- A read that moved every byte posted no CQE. The kernel then issued the commit.
- A read that came back short or failed posted its CQE. The kernel dropped the linked commit
  without issuing it and without a CQE (`REQ_F_SKIP_LINK_CQES`), and the read continued unlinked.

## P7: `zc+link` against `zc`

The run is in `p7-ext4-warm/`. It used a warm 1 GiB file on ext4 on a virtio-blk disk, 4 server
threads, 7 repetitions with the two arms back to back, and 5 s per row, on a shared 48-CPU host.
The ratio is the median of the 7 paired ratios.

| row | `zc` MB/s, median (min-max) | `zc+link` MB/s, median (min-max) | paired ratio (min-max) | `zc+link` faster |
|---|---|---|---|---|
| read 128k direct x1 (P7) | 6796 (5676-7026) | 6811 (6666-7040) | 1.00 (0.98-1.19) | 4/7 |
| read 128k direct x4 | 25572 (21049-26428) | 25341 (22545-26560) | 1.01 (0.90-1.20) | 5/7 |
| read 1M direct x1 | 12204 (11478-12592) | 12207 (11601-12824) | 1.00 (0.96-1.03) | 4/7 |
| read 1M direct x4 | 36293 (34523-40635) | 36487 (34646-40020) | 1.00 (0.96-1.07) | 4/7 |
| read 4k direct x1 | 630 (595-638) | 652 (602-654) | 1.03 (1.01-1.05) | 7/7 |
| read 4k direct x4 | 2374 (2020-2524) | 2221 (2092-2563) | 1.03 (0.84-1.07) | 4/7 |
| randread 4k direct QD1, ops/s | 139653 (119258-142635) | 142618 (134913-146771) | 1.03 (0.96-1.13) | 6/7 |

The 1.19 at the top of the 128k x1 range is repetition 6. There, `zc` dipped to 5676 MB/s while
other work used 24.8% of the host, against 3.3% to 10.5% in the other runs of that row.

The link did remove its round trip. During 4096 128k O_DIRECT READs over one ring, the server
made 2.00 `io_uring_enter` calls per READ for `zc` and 1.00 for `zc+link` (`enters.txt`).

The saving per READ, from the repetitions in `p7-ext4-warm/bench.tsv` (medians, the verify-E8
review's recomputation):

| row | wall time saved per READ | server CPU saved per READ |
|---|---|---|
| read 4k direct x1 | 0.20 us | 0.25 us |
| read 128k direct x1 | 0.01 us | 0.21 us |

Both sizes save about 0.2 us of CPU, which is one `io_uring_enter` pass. The ring runs with
`IORING_SETUP_SINGLE_ISSUER` and `IORING_SETUP_DEFER_TASKRUN`, and a warm `READ_FIXED` completes
inline during the submit. So the unlinked path's second step is one more system call, not a sleep
and a wakeup. That part is inferred from the setup flags and the counters, not from a profile.

## Why it does not ship

- **P7 missed.** The plan predicted at least +10% at 128k x1, and M7 merges only at +5% or more.
  The run measured 1.00. A 128k READ takes 19.3 us at 6796 MB/s, so even the whole 0.21 us of CPU
  would be 1.1% of it. +10% needs about 1.75 us saved per READ, 7 to 8 times what one
  `io_uring_enter` pass costs. A quieter host cannot close that gap.
- **It adds state to the ring's entry state machine for a mode nobody runs.** The link needs a
  third push state, a second way for an entry to leave `EntryState::Io`, a reply header written
  before the read, and a dependency on `REQ_F_SKIP_LINK_CQES`.
- **It held backing files open (verify-E8, finding H1).** With `IOSQE_CQE_SKIP_SUCCESS`, a read
  that moved every byte has no CQE. The ring therefore kept the backing file open until the
  commit's CQE, which comes only when the kernel gives that entry its next FUSE request. That
  request can come much later, or not before unmount. In 3 of 10 trials, `rm` of a 60 MiB file
  through the mount freed no space on the backing filesystem for seconds, and in one of them until
  unmount. With the link off, all 10 trials freed it at once.

A revival would start from this possible fix: keep `IOSQE_IO_LINK` and drop
`IOSQE_CQE_SKIP_SUCCESS`. A full read then posts its CQE, so the ring closes the file at once. The
kernel has already issued the commit, and when a warm read completes inline its CQE returns from
the same `io_uring_enter`, so the saved pass may survive. That is unmeasured. A short read would
then also post an `-ECANCELED` CQE for the dropped commit, which the ring would have to absorb.

## What stays

`vm/guest/zc_read_edges.sh` came out of E8 and tests the unlinked zero-copy path. It checks
that reads across the end of a 1, 4095, 4097 or 1 MiB+1 byte file return the short count with the
backing bytes. It also checks that EIO from a backing file on ext4 over a dm-error device reaches
the reader as EIO. Both checks run buffered and O_DIRECT, for `zc_passthrough` and
`async_zc_passthrough`, in `make vm_test`.

## Rerun

The benchmark arm `uring-zc-link` and its `bench_fs-zc-link` binary exist only on
`uring/e8-linked-commit`. From a checkout of that branch:

```sh
docker build -t fuser-uring-vm vm/ && BENCH_ONLY=1 vm/build.sh
REPS=7 vm/bench-matrix.sh OUT p7-ext4-warm
python3 vm/results/e6/analyze.py runs OUT/p7-ext4-warm
vm/vm.sh /work/vm/guest/zc_link_enters.sh
```

On a quiet GCP host, `RUNS=p7-ext4-warm vm/gcp-decisive.sh vm/results/e8/gcp-p7` runs the P7 row.
