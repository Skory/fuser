# E16: zero-copied reads from several extents, serial against parallel

`ReplyData::read_from_extents` on a zero-copied READ (E7) read its extents one `READ_FIXED`
after another, so a reply of N extents waited for N reads in a row. The question: how much
do N extents cost against one, and does reading them at once recover it.

## Method

`vm/guest/extents_bench.sh` in a 7.3.9 guest (4 vCPUs, `MEM=5G`) on the laptop, under the VM
lock. `bench_fs --extents N` answers every read as N consecutive extents of equal length of one
backing file, so only the extent count changes between rows. The backing file (512 MiB) is on
xfs on a loop device over guest memory, opened buffered (page cache warm) or `O_DIRECT`
(`--backing-direct`). Each N has its own mount, all mounted at once. One fio job reads the
mount sequentially with `O_DIRECT` (queue depth 1) for 2 s per run, at 128 KiB and 1 MiB.
The mounts run in a rotating order within each of 5 repetitions. Server CPU per GiB is
utime + stime of the server from `/proc/<pid>/stat`, io-wq workers included.

Checks per run (the script fails otherwise): each mount's first 64 MiB match the backing
file at both block sizes, one 1 MiB read arrives as one zero-copied READ at every N, every
READ was zero-copied, no error in the server logs, no splat in `dmesg`. The host was quiet
(other load outside the VM: median 1.1% before, 1.2% after).

`before.tsv` is the fork's master (d81d402) plus the bench option; `after.tsv` is with the
parallel lanes. `summary.md` is `summary.py before.tsv after.tsv`: medians with min-max.

## Result

Medians of 5, MiB/s (change against 1 extent of the same build):

| backing | bs | extents | serial | parallel | parallel/serial |
|---|---|---|---|---|---|
| direct | 128k | 4 | 1725 (-45%) | 2882 (-9%) | 1.67x |
| direct | 128k | 16 | 619 (-80%) | 2268 (-28%) | 3.66x |
| direct | 1M | 4 | 4967 (-17%) | 5646 (-4%) | 1.14x |
| direct | 1M | 16 | 2952 (-50%) | 5117 (-13%) | 1.73x |
| buffered | 128k | 4 | 6526 (-15%) | 6931 (-4%) | 1.06x |
| buffered | 128k | 16 | 4601 (-40%) | 5586 (-22%) | 1.21x |
| buffered | 1M | 16 | 8554 (-11%) | 8810 (-9%) | 1.03x |

Serial chaining cost far more than the 5% bar at 128 KiB to 1 MiB with 4 to 16 extents. The
cost scaled with the extent count, and on direct backing the server CPU per GiB grew with it
too (128 KiB, 16 extents: 0.71 s/GiB against 0.10), since every extent was one more pass of
the ring.

## What limits it now

- Direct backing: each extent is a separate block I/O through the loop device. With them in
  flight at once, the reply waits for the slowest, not the sum. What is left of the gap
  follows the op count: about 1.3 us of server CPU per extra extent (128 KiB: 0.27 s/GiB at
  16 extents, 0.42 at 32, against 0.10 at 1), on a queue-depth-1 path where that CPU is
  latency.
- Buffered backing: a `READ_FIXED` of cached pages completes inline at submit, so the reads
  of one reply run one after another on the ring thread whatever is in flight. Parallelism
  only removes the ring passes between them. The rest, about 0.35 us per extra extent, is
  per-op work. Fewer ops (merging adjacent extents of one file) would be the next lever. A
  chunk store's extents are separate files, so that was not done.
- 32 extents: `LANES` is 16, so the reply runs in two waves. The rows that matter (16
  extents at most) fit in one.
- Buffered 128 KiB rows are the noisiest (the 1-extent row ranges 6141-8763 MiB/s after), so
  differences under about 10% there are not measurable.

## After the review fix (CQ sized for the lanes)

`fix-round.tsv`: the 128 KiB direct rows at 1 and 16 extents, 3 reps, after `ring_sizes` began
sizing a zero-copy ring's CQ for `1 + LANES` CQEs per entry. Medians: 4317 MiB/s at 1 extent,
3241 at 16 (−25%). This boot ran in the guest's faster mode (about 30% above the boots above,
at about 0.07 s/GiB of server CPU per extent-1 read), which the review also saw in 4 of 12
boots of the earlier head. There the 16-extent row was 22% to 29% below 1 extent, so the CQ
change costs nothing measurable.
