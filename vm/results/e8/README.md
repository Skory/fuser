# E8: the linked commit (M7), shared-host run

**Verdict: do not ship.** P7 predicted at least +10% for `zc+link` over `zc` on 128k O_DIRECT
reads, and M7 merges only at +5% or more. The shared host measured +0.1%. The code stays in the
tree behind the private const `LINKED_COMMIT` in `src/uring/ring.rs`, which is `false`. The build
flag `--cfg fuser_uring_linked_commit` turns it on, and `vm/build.sh` uses that flag to build the
benchmark's second arm. CHANGELOG.md has no entry.

These numbers are relative only: the host is shared. A quiet GCP host reruns the decisive row
with this command, from a checkout of this branch:

```sh
RUNS=p7-ext4-warm vm/gcp-decisive.sh vm/results/e8/gcp-p7
```

## What the linked commit does

Without it, a zero-copied READ takes two passes of the ring thread. The thread pushes the
`READ_FIXED`. The read's CQE wakes the thread, which writes the reply header and pushes
COMMIT_AND_FETCH.

With it, the `READ_FIXED` of the reply's last extent carries `IOSQE_IO_LINK` and
`IOSQE_CQE_SKIP_SUCCESS`, and the commit follows it in the same submission. Before the push, the
reply header names every byte of the reply.

- **A read that moves every byte** posts no CQE. The kernel then issues the commit, and the next
  CQE of the entry is the commit's.
- **A read that comes back short or fails** posts its CQE. The kernel drops the linked commit
  without issuing it and without a CQE (`REQ_F_SKIP_LINK_CQES`, `io_uring/timeout.c`). The read
  then continues unlinked, as before. Its reply names the bytes that landed, or the errno, and an
  unlinked commit carries it.
- **With several extents** (`read_from_extents`, E7), only the last extent's read is linked, and
  only from its start. A short earlier extent ends the reply before any commit is linked.
- **The commit order still holds.** The kernel issues a linked commit only after its read
  completed in full. A commit for a short read goes out only after that read's CQE.
- **One cost.** The file of a read that moved every byte stays open until the commit's CQE, which
  is the entry's next request, instead of until the read's CQE.

## P7: `zc+link` against `zc`

The run is `p7-ext4-warm` in `vm/bench-matrix.sh`, in `p7-ext4-warm/`. It uses a warm 1 GiB file
on ext4 on a virtio-blk disk, 4 server threads, 7 repetitions, and 5 s per row. The two arms run
back to back in each repetition. The ratio is the median of the 7 paired ratios. "k/7" counts the
repetitions where `zc+link` was faster.

| row | `zc` MB/s, median (min-max) | `zc+link` MB/s, median (min-max) | paired ratio (min-max) | k/7 |
|---|---|---|---|---|
| **read 128k direct x1 (P7)** | 6796 (5676-7026) | 6811 (6666-7040) | **1.00** (0.98-1.19) | 4 |
| read 128k direct x4 | 25572 (21049-26428) | 25341 (22545-26560) | 1.01 (0.90-1.20) | 5 |
| read 1M direct x1 | 12204 (11478-12592) | 12207 (11601-12824) | 1.00 (0.96-1.03) | 4 |
| read 1M direct x4 | 36293 (34523-40635) | 36487 (34646-40020) | 1.00 (0.96-1.07) | 4 |
| read 4k direct x1 | 630 (595-638) | 652 (602-654) | 1.03 (1.01-1.05) | 7 |
| read 4k direct x4 | 2374 (2020-2524) | 2221 (2092-2563) | 1.03 (0.84-1.07) | 4 |
| randread 4k direct QD1, ops/s | 139653 (119258-142635) | 142618 (134913-146771) | 1.03 (0.96-1.13) | 6 |

The 1.19 at the top of the 128k x1 range comes from one repetition where `zc` dipped to
5676 MB/s. The `zc+link` number of that repetition is ordinary.

Server CPU per GiB, paired, is 0.94 at 4k x1 (7/7), 0.99 at 128k x1 (6/7) and 1.00 at 1M x1. The
same command adds a `pread 4k direct x8` row, at 1.01. Outside the VM, other work used a median
8.5% of the host's CPU (90th percentile 10.5%, max 56.9%). The analyzer output and every repetition are in `p7-ext4-warm/bench.tsv` and
`p7-ext4-warm/bench.txt`.

## Why P7 misses

- **The round trip is gone.** `vm/guest/zc_link_enters.sh` counts the server's `io_uring_enter`
  calls during 4096 128k O_DIRECT READs over one ring. The count is 2.00 per READ for `zc` and
  1.00 for `zc+link` (`enters.txt`). So the link did its work in the measured arm.
- **That round trip costs about 0.25 us.** At 4k x1, server CPU per READ falls from 3.84 us to
  3.59 us (1.006 to 0.942 s/GiB, 262144 READs per GiB). The rate rises 3.2%. A 4k READ takes
  6.5 us, and 0.25 us of it is 3.8%.
- **A 128k READ takes 19.3 us** at 6796 MB/s. The same 0.25 us is 1.3% of it, under the run's
  noise and under the 5% bar even if the whole saving were on the reader's wait. Most of the
  server's 14 us of CPU per 128k READ is the `READ_FIXED` copy from the backing file's page cache
  into the reader's pages, and the link does not change that copy. This split is inferred from the
  CPU counters, not from a profile.
- **What +10% would need.** At 128k x1, +10% means about 1.75 us saved per READ, about 7 times
  what one `io_uring_enter` pass costs here.

## Correctness

Every step ran in a 7.3.9 guest (FUSE 7.46) on the merge of master with E7 (`9fc3104`), once
built with the linked commit on and once with it off.

| check | linked on (`--cfg`, `ZC_LINKED=1`) | linked off (default) |
|---|---|---|
| io_uring smoke | pass | pass |
| library tests, plain and with registered pools | pass | pass |
| `fuser-tests linux-io-uring`, `simple` | pass | pass |
| `zc.sh`: sha256 of buffered, O_DIRECT and mmap readers against the backing files; sizes 0, 1, 4095, 4096, 4097, 1 MiB+1 and 64 MiB; unaligned offsets; reads past the end; sparse files; `fio --verify=crc32c` random reads, 4 jobs, 4k and 1M, buffered and O_DIRECT; over 1, 2 and 4 rings, registered pools, writeback, `data()` bounces and Bufpool as nobody | pass | pass |
| `zc_link.sh`: reads across the end of 1, 4095, 4097 and 1 MiB+1 byte files return the short count with the backing bytes, buffered and O_DIRECT | pass, 16 links broken | pass, 0 links broken |
| `zc_link.sh`: EIO from the backing file (ext4 on dm-error) reaches buffered and O_DIRECT readers as EIO | pass, 3 links broken | pass, 0 links broken |
| `extents.sh` (E7, `read_from_extents`) | pass | pass |
| pjdfstest: Bufpool, PerEntry, Bufpool registered | pass | pass |
| dmesg: no WARNING, BUG, Oops or Call Trace | pass | pass |

The 0 in the default build is the negative control for the link counter of `zc_link.sh`.

On the host, `cargo test --features io-uring` passes 581 tests in both builds. The ring test
`linked_commit_follows_only_a_full_read_of_the_last_extent` runs real `READ_FIXED`s on the host
kernel. It checks that a full read posts no CQE and that a short or failed read leaves no CQE of
the dropped commit behind. It covers one extent read to the end of the file, an EBADF, two full
extents, a short middle extent and a short last extent.

## Rerun

1. Build the image and the guest's binaries, including `bench_fs-zc-link`:

	```sh
	docker build -t fuser-uring-vm vm/ && BENCH_ONLY=1 vm/build.sh
	```

2. Run P7:

	```sh
	REPS=7 vm/bench-matrix.sh OUT p7-ext4-warm && python3 vm/results/e6/analyze.py runs OUT/p7-ext4-warm
	```

3. Count the enters:

	```sh
	vm/vm.sh /work/vm/guest/zc_link_enters.sh
	```

4. Run the correctness suite with the linked commit on:

	```sh
	RUSTFLAGS="--cfg fuser_uring_linked_commit" vm/build.sh && vm/vm.sh env ZC_LINKED=1 /work/vm/guest/test.sh
	```
