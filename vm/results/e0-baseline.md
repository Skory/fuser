# E0 baseline: /dev/fuse and io_uring transports on Linux 7.3.9

Measured 2026-12-16 with `make vm_bench` at `uring/e0-harness` (fuser 0.19.0 fork, master
`842615a` plus the harness), before any buffer-pool or zero-copy code. This is the reference the
`pool`, `zc` and later columns of the plan's benchmark section get compared with.

## Setup

- Guest: Ubuntu mainline 7.3.9 (`7.3.9-070309-generic`), 4 vCPUs, 4 GiB, `fuse.enable_uring=1`,
  QEMU/KVM in Docker pinned to host CPUs 0-7 (the four P-cores of an i7-1260P, two threads each).
  Host: Linux 7.2.15 laptop, 16 CPUs, 15 GiB; it kept serving the user's desktop and other
  agents during the runs.
- Backing file: 1 GiB of random bytes in guest tmpfs (`/dev/shm`), shared by every column.
- Columns, all mounted at once:
  - `/dev/fuse`: `bench_fs --cached --backing data --max-write 1048576 --n-threads 4 --clone-fd`;
  - `io_uring`: the same with `--io-uring` (today's per-entry payload buffers, `reply.fill()`
    doing `pread` into the ring entry; 4 rings, one per CPU, depth 8); this is the plan's `uring`
    column;
  - `libfuse io_uring`: libfuse master `12de0f60` (3.19.0-rc0) `passthrough_hp --nocache
    --nopassthrough --max-write=1048576 -o io_uring`;
  - `libfuse bufpool`: the same with `-o io_uring_bufpool` (kernel buffer pools, unregistered).
  Both filesystems use zero attribute and entry TTLs, no FOPEN_KEEP_CACHE and no writeback
  cache; O_DIRECT opens get FOPEN_DIRECT_IO with FOPEN_PARALLEL_DIRECT_WRITES (passthrough_hp's
  behaviour, copied into `bench_fs`), buffered opens go through the page cache with readahead.
- Workloads (`transport-bench --suite plan`): fio 3.39 sync engine, `bs` 4k/128k/1M, sequential
  read and write, O_DIRECT and buffered, 1 and 4 jobs (4 jobs split the 1 GiB in quarters),
  each run capped at 15 s; fio 4k random read at QD1 (O_DIRECT); `stat` loops (a lookup plus a
  getattr each) and 4k `pread` loops from 1 and 8 threads. Caches are dropped before every
  fio run. Server CPU is the filesystem process's run time (sum of its threads' schedstat)
  per GiB moved, or per operation.
- 5 repetitions. Within a repetition every workload runs on the four columns back to back,
  in an order rotated by repetition and workload. Per run the guest's busy and steal
  percentages and load are recorded, and from `vm/host-load.sh` (1 Hz) the host's load, busy
  percentage and busy percentage outside the VM's container ("host other").
- Two full runs: run 1 overlapped another agent's `cargo miri` job for its first three
  repetitions, run 2 was started when no build was running, but other agents' and the desktop's load still came and went (host other load 3-10% mean per repetition, peaks to 62%). Run 2 is the primary table. Raw data:
  `vm/results/e0/run{1,2}/` (`bench.txt` as printed, `bench.tsv` per run, `host-load.tsv`).
  The guest clock trailed the host's by under a second (-635 ms and -89 ms against the last
  1 Hz sample), so a run is matched to host samples to within about a second.

## Load per repetition

Mean (max) over the runs of the repetition, from `bench.txt`.

| run | rep | seconds | guest busy % | guest steal % | guest load1 | host load1 | host busy % | host other % |
|---|---|---|---|---|---|---|---|---|
| 1 | 1 | 195 | 28.6 (98.1) | 0.1 (1.2) | 1.9 (4.9) | 3.6 (4.9) | 18.3 (45.2) | 8.1 (32.0) |
| 1 | 2 | 211 | 30.9 (98.1) | 0.1 (0.5) | 3.2 (4.9) | 4.1 (4.9) | 27.0 (52.8) | 15.7 (41.8) |
| 1 | 3 | 182 | 29.0 (99.0) | 0.1 (2.0) | 3.0 (4.7) | 4.1 (5.7) | 19.0 (67.7) | 8.3 (61.5) |
| 1 | 4 | 164 | 28.6 (99.2) | 0.0 (0.3) | 3.3 (5.0) | 3.7 (5.3) | 15.9 (45.5) | 5.4 (28.1) |
| 1 | 5 | 153 | 28.0 (98.0) | 0.0 (0.4) | 3.4 (5.1) | 2.8 (3.6) | 12.6 (31.2) | 2.8 (10.0) |
| 2 | 1 | 156 | 28.4 (98.4) | 0.0 (0.3) | 1.5 (4.0) | 2.4 (3.5) | 13.4 (35.6) | 3.3 (17.6) |
| 2 | 2 | 176 | 29.9 (98.9) | 0.1 (0.5) | 3.3 (4.5) | 3.8 (4.5) | 21.7 (46.6) | 10.4 (34.7) |
| 2 | 3 | 182 | 29.2 (98.9) | 0.1 (0.9) | 2.9 (4.5) | 4.0 (6.8) | 19.1 (61.9) | 8.4 (37.4) |
| 2 | 4 | 163 | 29.2 (99.2) | 0.0 (0.5) | 3.2 (5.1) | 4.2 (6.5) | 16.1 (45.5) | 5.4 (28.7) |
| 2 | 5 | 177 | 29.3 (99.7) | 0.0 (0.6) | 3.3 (5.1) | 4.2 (5.2) | 17.4 (48.8) | 6.9 (23.8) |

Guest steal stays near 0: the 4 vCPUs have 8 host threads to themselves. The host's other
load still matters, through shared caches, memory bandwidth and turbo headroom: in both runs
the low outliers of a row fall in runs whose host-other load is above about 10%. Treat
single rows with wide spreads accordingly; the second table below keeps only quiet runs.

## Run 2, all repetitions (primary)


**Rate, median (min-max); ratio of medians, "win"/"loss" only when the spreads are disjoint**

| workload | `/dev/fuse` | `io_uring` | `libfuse io_uring` | `libfuse bufpool` | io_uring / dev | io_uring / libfuse io_uring | io_uring / libfuse bufpool |
|---|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 306 (286-410) | 708 (288-817) | 754 (527-889) | 733 (489-848) | 2.31x overlap | 0.94x overlap | 0.97x overlap |
| read 4k direct x4 (MB/s) | 954 (632-1058) | 1864 (1749-2391) | 2077 (1642-2575) | 2097 (1033-2486) | 1.95x win | 0.90x overlap | 0.89x overlap |
| read 4k buffered x1 (MB/s) | 2228 (1409-2651) | 1591 (1346-1760) | 1757 (840-1874) | 1817 (1615-1931) | 0.71x overlap | 0.91x overlap | 0.88x overlap |
| read 4k buffered x4 (MB/s) | 3977 (2418-5563) | 4948 (2457-5263) | 3835 (2753-5478) | 4948 (3808-5804) | 1.24x overlap | 1.29x overlap | 1.00x overlap |
| write 4k direct x1 (MB/s) | 285 (232-325) | 599 (511-677) | 446 (417-718) | 648 (442-735) | 2.10x win | 1.34x overlap | 0.93x overlap |
| write 4k direct x4 (MB/s) | 915 (530-1006) | 1832 (1035-1917) | 1581 (990-1963) | 1871 (1556-2038) | 2.00x win | 1.16x overlap | 0.98x overlap |
| write 4k buffered x1 (MB/s) | 259 (207-309) | 543 (394-617) | 612 (488-641) | 570 (404-671) | 2.10x win | 0.89x overlap | 0.95x overlap |
| write 4k buffered x4 (MB/s) | 231 (210-246) | 388 (316-396) | 386 (352-414) | 395 (337-417) | 1.68x win | 1.00x overlap | 0.98x overlap |
| read 128k direct x1 (MB/s) | 2991 (2265-3591) | 4278 (3284-4628) | 5018 (3186-5316) | 5681 (4589-5900) | 1.43x overlap | 0.85x overlap | 0.75x overlap |
| read 128k direct x4 (MB/s) | 10737 (10130-13094) | 15339 (10956-16519) | 15562 (13945-18513) | 17318 (11930-18199) | 1.43x overlap | 0.99x overlap | 0.89x overlap |
| read 128k buffered x1 (MB/s) | 3177 (1743-3665) | 2081 (1309-2178) | 2187 (1647-2246) | 2402 (2135-2480) | 0.66x overlap | 0.95x overlap | 0.87x overlap |
| read 128k buffered x4 (MB/s) | 6136 (2804-6547) | 4261 (3205-6391) | 6171 (3215-6628) | 5622 (3086-7018) | 0.69x overlap | 0.69x overlap | 0.76x overlap |
| write 128k direct x1 (MB/s) | 2833 (1402-2950) | 3603 (2152-3962) | 4130 (2760-4194) | 3304 (2275-4772) | 1.27x overlap | 0.87x overlap | 1.09x overlap |
| write 128k direct x4 (MB/s) | 7304 (4648-7670) | 7895 (4589-8324) | 7456 (4022-8134) | 7456 (4709-7895) | 1.08x overlap | 1.06x overlap | 1.06x overlap |
| write 128k buffered x1 (MB/s) | 1820 (1197-2041) | 2435 (1361-2544) | 2556 (1032-2638) | 2246 (1351-2651) | 1.34x overlap | 0.95x overlap | 1.08x overlap |
| write 128k buffered x4 (MB/s) | 1657 (1011-1781) | 1781 (1001-2097) | 1887 (1209-2093) | 2000 (1432-2205) | 1.07x overlap | 0.94x overlap | 0.89x overlap |
| read 1M direct x1 (MB/s) | 2594 (2214-4244) | 3442 (2606-4383) | 3962 (3016-5263) | 3652 (3254-5965) | 1.33x overlap | 0.87x overlap | 0.94x overlap |
| read 1M direct x4 (MB/s) | 10956 (7304-14510) | 13766 (7206-16519) | 14510 (7064-16519) | 13422 (7725-17044) | 1.26x overlap | 0.95x overlap | 1.03x overlap |
| read 1M buffered x1 (MB/s) | 3264 (1356-3464) | 1832 (1168-1963) | 2034 (1174-2232) | 2130 (1035-2196) | 0.56x overlap | 0.90x overlap | 0.86x overlap |
| read 1M buffered x4 (MB/s) | 3703 (3532-5369) | 3665 (2739-4589) | 3728 (2958-4347) | 3475 (2958-4628) | 0.99x overlap | 0.98x overlap | 1.05x overlap |
| write 1M direct x1 (MB/s) | 3452 (2152-3794) | 3977 (2018-4211) | 3728 (2319-4083) | 4474 (2942-5065) | 1.15x overlap | 1.07x overlap | 0.89x overlap |
| write 1M direct x4 (MB/s) | 7405 (5867-7781) | 7838 (5932-8134) | 7405 (4881-7838) | 7354 (5535-7954) | 1.06x overlap | 1.06x overlap | 1.07x overlap |
| write 1M buffered x1 (MB/s) | 1752 (1512-2097) | 2069 (1740-2324) | 2200 (1354-2314) | 2178 (1527-2509) | 1.18x overlap | 0.94x overlap | 0.95x overlap |
| write 1M buffered x4 (MB/s) | 1363 (1156-1808) | 1718 (1196-1861) | 1790 (1089-1811) | 1864 (1309-2041) | 1.26x overlap | 0.96x overlap | 0.92x overlap |
| randread 4k direct QD1 (ops/s) | 64823 (62267-72919) | 137248 (108234-160529) | 144751 (140484-166758) | 151092 (116302-168473) | 2.12x win | 0.95x overlap | 0.91x overlap |
| stat (lookup+getattr) x1 (ops/s) | 39979 (28070-45932) | 94798 (68443-127274) | 68150 (47292-76556) | 71249 (49728-79916) | 2.37x win | 1.39x overlap | 1.33x overlap |
| stat (lookup+getattr) x8 (ops/s) | 218746 (197531-234309) | 244372 (180534-283148) | 162750 (108008-177362) | 165562 (152895-193393) | 1.12x overlap | 1.50x win | 1.48x overlap |
| pread 4k x1 (ops/s) | 59291 (53275-65128) | 102953 (93402-117410) | 116346 (87112-139092) | 131841 (100938-140770) | 1.74x win | 0.88x overlap | 0.78x overlap |
| pread 4k x8 (ops/s) | 398578 (298255-485319) | 380722 (322063-438478) | 410918 (296876-441182) | 420769 (272134-430544) | 0.96x overlap | 0.93x overlap | 0.90x overlap |

**Server CPU per GiB or per op, median (min-max); ratios as above, io_uring "win" = less CPU**

| workload | `/dev/fuse` | `io_uring` | `libfuse io_uring` | `libfuse bufpool` | io_uring / dev | io_uring / libfuse io_uring | io_uring / libfuse bufpool |
|---|---|---|---|---|---|---|---|
| read 4k direct x1 (s/GiB) | 1.982 (1.481-2.141) | 0.854 (0.750-2.034) | 0.778 (0.667-1.111) | 0.795 (0.693-1.157) | 0.43x overlap | 1.10x overlap | 1.07x overlap |
| read 4k direct x4 (s/GiB) | 2.102 (1.897-3.197) | 1.278 (1.008-1.355) | 1.099 (0.897-1.371) | 1.082 (0.917-1.679) | 0.61x win | 1.16x overlap | 1.18x overlap |
| read 4k buffered x1 (s/GiB) | 0.313 (0.289-0.537) | 0.280 (0.258-0.329) | 0.246 (0.236-0.262) | 0.231 (0.221-0.257) | 0.89x overlap | 1.14x overlap | 1.21x loss |
| read 4k buffered x4 (s/GiB) | 0.375 (0.295-0.590) | 0.325 (0.312-0.613) | 0.359 (0.298-0.479) | 0.303 (0.275-0.353) | 0.87x overlap | 0.91x overlap | 1.07x overlap |
| write 4k direct x1 (s/GiB) | 2.041 (1.795-2.493) | 1.031 (0.917-1.187) | 1.309 (0.838-1.413) | 0.905 (0.824-1.313) | 0.51x win | 0.79x overlap | 1.14x overlap |
| write 4k direct x4 (s/GiB) | 2.136 (1.964-3.731) | 1.323 (1.234-2.131) | 1.482 (1.220-2.053) | 1.253 (1.131-1.458) | 0.62x overlap | 0.89x overlap | 1.06x overlap |
| write 4k buffered x1 (s/GiB) | 2.192 (1.836-2.734) | 1.056 (0.929-1.459) | 0.921 (0.876-1.150) | 0.970 (0.824-1.367) | 0.48x win | 1.15x overlap | 1.09x overlap |
| write 4k buffered x4 (s/GiB) | 2.193 (2.045-2.392) | 1.299 (1.264-1.587) | 1.250 (1.162-1.359) | 1.196 (1.143-1.387) | 0.59x win | 1.04x overlap | 1.09x overlap |
| read 128k direct x1 (s/GiB) | 0.287 (0.243-0.376) | 0.209 (0.194-0.269) | 0.175 (0.165-0.271) | 0.153 (0.148-0.188) | 0.73x overlap | 1.19x overlap | 1.36x loss |
| read 128k direct x4 (s/GiB) | 0.277 (0.235-0.297) | 0.226 (0.205-0.273) | 0.209 (0.188-0.241) | 0.190 (0.184-0.265) | 0.82x overlap | 1.08x overlap | 1.19x overlap |
| read 128k buffered x1 (s/GiB) | 0.302 (0.287-0.595) | 0.264 (0.256-0.420) | 0.248 (0.241-0.325) | 0.219 (0.213-0.244) | 0.87x overlap | 1.06x overlap | 1.21x loss |
| read 128k buffered x4 (s/GiB) | 0.319 (0.299-0.697) | 0.434 (0.310-0.531) | 0.316 (0.298-0.540) | 0.335 (0.276-0.506) | 1.36x overlap | 1.37x overlap | 1.29x overlap |
| write 128k direct x1 (s/GiB) | 0.291 (0.280-0.575) | 0.247 (0.226-0.419) | 0.216 (0.214-0.319) | 0.260 (0.187-0.372) | 0.85x overlap | 1.15x overlap | 0.95x overlap |
| write 128k direct x4 (s/GiB) | 0.397 (0.382-0.653) | 0.466 (0.432-0.789) | 0.478 (0.378-0.881) | 0.506 (0.441-0.755) | 1.17x overlap | 0.97x overlap | 0.92x overlap |
| write 128k buffered x1 (s/GiB) | 0.311 (0.274-0.479) | 0.215 (0.204-0.381) | 0.204 (0.198-0.486) | 0.222 (0.189-0.362) | 0.69x overlap | 1.05x overlap | 0.97x overlap |
| write 128k buffered x4 (s/GiB) | 0.337 (0.311-0.538) | 0.283 (0.240-0.495) | 0.265 (0.238-0.403) | 0.236 (0.215-0.328) | 0.84x overlap | 1.07x overlap | 1.20x overlap |
| read 1M direct x1 (s/GiB) | 0.344 (0.226-0.408) | 0.280 (0.221-0.370) | 0.241 (0.182-0.314) | 0.256 (0.159-0.287) | 0.81x overlap | 1.16x overlap | 1.09x overlap |
| read 1M direct x4 (s/GiB) | 0.304 (0.236-0.460) | 0.263 (0.229-0.459) | 0.251 (0.218-0.429) | 0.260 (0.213-0.416) | 0.87x overlap | 1.05x overlap | 1.01x overlap |
| read 1M buffered x1 (s/GiB) | 0.354 (0.332-0.821) | 0.319 (0.298-0.495) | 0.272 (0.246-0.454) | 0.245 (0.237-0.481) | 0.90x overlap | 1.17x overlap | 1.30x overlap |
| read 1M buffered x4 (s/GiB) | 0.535 (0.374-0.563) | 0.541 (0.471-0.677) | 0.540 (0.495-0.605) | 0.520 (0.461-0.597) | 1.01x overlap | 1.00x overlap | 1.04x overlap |
| write 1M direct x1 (s/GiB) | 0.260 (0.242-0.403) | 0.233 (0.221-0.449) | 0.247 (0.227-0.392) | 0.204 (0.182-0.304) | 0.90x overlap | 0.94x overlap | 1.14x overlap |
| write 1M direct x4 (s/GiB) | 0.489 (0.463-0.591) | 0.496 (0.440-0.610) | 0.500 (0.467-0.760) | 0.492 (0.443-0.659) | 1.01x overlap | 0.99x overlap | 1.01x overlap |
| write 1M buffered x1 (s/GiB) | 0.316 (0.268-0.362) | 0.266 (0.238-0.312) | 0.251 (0.238-0.397) | 0.240 (0.212-0.331) | 0.84x overlap | 1.06x overlap | 1.11x overlap |
| write 1M buffered x4 (s/GiB) | 0.374 (0.299-0.438) | 0.304 (0.285-0.427) | 0.293 (0.289-0.465) | 0.266 (0.250-0.376) | 0.81x overlap | 1.04x overlap | 1.14x overlap |
| randread 4k direct QD1 (us/op) | 8.631 (7.875-9.043) | 4.215 (3.580-5.215) | 3.843 (3.367-3.967) | 3.703 (3.312-4.712) | 0.49x win | 1.10x overlap | 1.14x overlap |
| stat (lookup+getattr) x1 (us/op) | 12.780 (11.066-18.457) | 5.896 (4.454-8.268) | 8.824 (7.843-12.806) | 8.458 (7.614-12.164) | 0.46x win | 0.67x overlap | 0.70x overlap |
| stat (lookup+getattr) x8 (us/op) | 10.094 (9.359-11.218) | 9.137 (8.128-12.572) | 14.668 (13.329-21.980) | 14.039 (12.130-15.488) | 0.91x overlap | 0.62x win | 0.65x overlap |
| pread 4k x1 (us/op) | 9.327 (8.589-10.511) | 5.299 (4.653-5.851) | 4.067 (3.807-6.100) | 4.051 (3.692-5.261) | 0.57x win | 1.30x overlap | 1.31x overlap |
| pread 4k x8 (us/op) | 2.703 (2.234-3.650) | 2.584 (2.255-3.049) | 2.356 (2.203-3.253) | 2.285 (2.244-3.537) | 0.96x overlap | 1.10x overlap | 1.13x overlap |

## Runs 1 and 2 pooled, only runs with host other load below 5%

Up to 10 runs per cell; `n` is how many passed the filter. The filter is on a variable the
transports do not drive (CPU use outside the VM), and it narrows the spreads enough to split
rows that overlap above.


**Rate, median (min-max); ratio of medians, "win"/"loss" only when the spreads are disjoint**

| workload | `/dev/fuse` | `io_uring` | `libfuse io_uring` | `libfuse bufpool` | io_uring / dev | io_uring / libfuse io_uring | io_uring / libfuse bufpool |
|---|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 306 (282-410) n=7 | 708 (633-817) n=6 | 771 (729-794) n=4 | 765 (682-848) n=6 | 2.31x win | 0.92x overlap | 0.93x overlap |
| read 4k direct x4 (MB/s) | 971 (935-1058) n=5 | 1942 (1749-2391) n=5 | 2118 (1642-2575) n=5 | 2122 (2049-2486) n=4 | 2.00x win | 0.92x overlap | 0.91x overlap |
| read 4k buffered x1 (MB/s) | 2651 (2209-2712) n=5 | 1710 (1591-1760) n=5 | 1757 (840-1921) n=7 | 1899 (1639-2030) n=6 | 0.64x loss | 0.97x overlap | 0.90x overlap |
| read 4k buffered x4 (MB/s) | 4721 (3977-5563) n=4 | 4948 (4837-5162) n=3 | 5478 (5450-5592) n=3 | 5451 (3808-5804) n=4 | 1.05x overlap | 0.90x loss | 0.91x overlap |
| write 4k direct x1 (MB/s) | 307 (285-325) n=5 | 648 (588-677) n=5 | 699 (669-718) n=4 | 727 (648-735) n=4 | 2.11x win | 0.93x overlap | 0.89x overlap |
| write 4k direct x4 (MB/s) | 930 (827-1006) n=6 | 1868 (1732-1974) n=6 | 1763 (1525-1963) n=5 | 1919 (1848-2218) n=4 | 2.01x win | 1.06x overlap | 0.97x overlap |
| write 4k buffered x1 (MB/s) | 276 (259-309) n=4 | 567 (531-617) n=4 | 636 (612-651) n=6 | 614 (568-671) n=6 | 2.05x win | 0.89x overlap | 0.92x overlap |
| write 4k buffered x4 (MB/s) | 244 (231-248) n=6 | 388 (369-396) n=6 | 397 (382-417) n=6 | 413 (395-425) n=5 | 1.59x win | 0.98x overlap | 0.94x overlap |
| read 128k direct x1 (MB/s) | 3355 (2581-3591) n=7 | 4531 (4130-4709) n=7 | 5212 (5018-5316) n=5 | 5711 (5212-5965) n=7 | 1.35x win | 0.87x loss | 0.79x loss |
| read 128k direct x4 (MB/s) | 11930 (10130-13094) n=9 | 15821 (10956-17602) n=6 | 16040 (11671-18513) n=6 | 16794 (11930-18513) n=8 | 1.33x overlap | 0.99x overlap | 0.94x overlap |
| read 128k buffered x1 (MB/s) | 3652 (2999-3665) n=7 | 2156 (2081-2191) n=6 | 2237 (2122-2365) n=7 | 2408 (2135-2480) n=5 | 0.59x loss | 0.96x overlap | 0.90x overlap |
| read 128k buffered x4 (MB/s) | 6136 (5932-6628) n=7 | 6129 (3677-6547) n=6 | 6298 (5773-6628) n=6 | 6711 (6628-7064) n=6 | 1.00x overlap | 0.97x overlap | 0.91x loss |
| write 128k direct x1 (MB/s) | 2950 (2833-3059) n=5 | 4052 (3603-4330) n=5 | 4178 (3677-4730) n=8 | 4994 (3304-5316) n=5 | 1.37x win | 0.97x overlap | 0.81x overlap |
| write 128k direct x4 (MB/s) | 7509 (7304-7670) n=5 | 8134 (7838-8324) n=7 | 7697 (6508-8455) n=8 | 7924 (6839-8073) n=4 | 1.08x win | 1.06x overlap | 1.03x overlap |
| write 128k buffered x1 (MB/s) | 1861 (1568-2041) n=6 | 2386 (2097-2544) n=5 | 2556 (2381-2698) n=7 | 2600 (1351-2671) n=8 | 1.28x win | 0.93x overlap | 0.92x overlap |
| write 128k buffered x4 (MB/s) | 1707 (1657-1781) n=5 | 2081 (1924-2118) n=5 | 1996 (1887-2089) n=4 | 2126 (1391-2218) n=7 | 1.22x win | 1.04x overlap | 0.98x overlap |
| read 1M direct x1 (MB/s) | 4244 (3862-4278) n=3 | 4542 (3977-5018) n=4 | 5330 (5138-5450) n=4 | 5965 (5316-6243) n=5 | 1.07x overlap | 0.85x loss | 0.76x loss |
| read 1M direct x4 (MB/s) | 13766 (11671-14510) n=5 | 15804 (14317-16777) n=6 | 15562 (8730-16519) n=7 | 15676 (10527-18838) n=6 | 1.15x overlap | 1.02x overlap | 1.01x overlap |
| read 1M buffered x1 (MB/s) | 3234 (1802-3464) n=7 | 1832 (1667-1963) n=7 | 2097 (1963-2232) n=5 | 2163 (1974-2223) n=6 | 0.57x overlap | 0.87x overlap | 0.85x loss |
| read 1M buffered x4 (MB/s) | 5329 (5289-5369) n=2 | 4455 (3665-4589) n=3 | 4278 (2999-4531) n=7 | 4162 (3703-4628) n=4 | 0.84x loss | 1.04x overlap | 1.07x overlap |
| write 1M direct x1 (MB/s) | 3314 (2612-3794) n=5 | 4052 (3728-4401) n=5 | 3906 (3464-4837) n=4 | 4645 (4052-5238) n=2 | 1.22x overlap | 1.04x overlap | 0.87x overlap |
| write 1M direct x4 (MB/s) | 7781 (5187-8073) n=7 | 7781 (6032-8134) n=6 | 7457 (6927-8134) n=6 | 7535 (6753-8196) n=6 | 1.00x overlap | 1.04x overlap | 1.03x overlap |
| write 1M buffered x1 (MB/s) | 1826 (1647-2097) n=5 | 2119 (1977-2280) n=6 | 2200 (2069-2339) n=7 | 2232 (1627-2509) n=7 | 1.16x overlap | 0.96x overlap | 0.95x overlap |
| write 1M buffered x4 (MB/s) | 1566 (1363-1769) n=2 | 1861 (1848-1900) n=3 | 1808 (1514-2038) n=7 | 1961 (1864-2073) n=4 | 1.19x win | 1.03x overlap | 0.95x overlap |
| randread 4k direct QD1 (ops/s) | 66483 (62267-72919) n=7 | 159746 (147107-160923) n=5 | 163058 (141165-172463) n=6 | 173147 (168473-175347) n=3 | 2.40x win | 0.98x overlap | 0.92x loss |
| stat (lookup+getattr) x1 (ops/s) | 44661 (39979-49634) n=6 | 108724 (99148-127274) n=4 | 73262 (68150-79570) n=5 | 74335 (67014-79916) n=6 | 2.43x win | 1.48x win | 1.46x win |
| stat (lookup+getattr) x8 (ops/s) | 233329 (223181-236266) n=4 | 278960 (272805-284802) n=5 | 176722 (174856-178589) n=2 | 191557 (189722-193393) n=2 | 1.20x win | 1.58x win | 1.46x win |
| pread 4k x1 (ops/s) | 60652 (53446-68120) n=7 | 116836 (93402-123992) n=7 | 137592 (103492-141539) n=6 | 134404 (126208-146093) n=5 | 1.93x win | 0.85x overlap | 0.87x loss |
| pread 4k x8 (ops/s) | 480708 (439513-485319) n=3 | 408766 (371867-438478) n=4 | 433399 (410918-441182) n=4 | 424002 (416931-458163) n=5 | 0.85x loss | 0.94x overlap | 0.96x overlap |

## Findings

Rows count as a difference only where the min-max spreads are disjoint.

1. **io_uring beats `/dev/fuse` on small requests.** Run 2: 4k direct reads (x4) 1.95x,
   4k direct and buffered writes 1.7-2.1x, 4k random read at QD1 2.12x (137k against 65k
   ops/s), `stat` x1 2.37x, 4k `pread` x1 1.74x; server CPU per 4k operation is roughly
   halved (randread 4.2 against 8.6 us/op). At 128k and 1M the medians favour io_uring by
   1.1-1.4x on direct I/O, but most spreads overlap.
2. **Single-stream buffered reads are slower over io_uring, in both fuser and libfuse.**
   Quiet runs: 4k buffered read x1 0.64x, 128k 0.59x, both disjoint; 1M 0.57x with one low
   `/dev/fuse` outlier. libfuse's io_uring modes are just as far behind `/dev/fuse` (fuser is
   0.85-0.97x of them), so this belongs to the transport, not to fuser's implementation. [inferred] Readahead issues
   several asynchronous FUSE_READs from one client CPU; over io_uring they all land on that
   CPU's queue and one ring thread serves them in turn, while `/dev/fuse` with 4 cloned
   fds spreads them over 4 threads. With 4 jobs the gap closes (0.84-1.05x). This matters
   for P5, whose `zc` must beat this `uring` row, and is worth a per-queue trace in E2.
3. **fuser's io_uring trails libfuse on large direct reads.** Quiet runs, 1M direct read x1:
   fuser 4542, libfuse io_uring 5330 (0.85x), libfuse bufpool 5965 (0.76x), both disjoint;
   128k direct x1 0.87x and 0.79x, disjoint. Server CPU per GiB is higher by the same order
   (run 2, 128k direct read x1: 0.209 against 0.153 s/GiB for libfuse bufpool, disjoint).
   Where libfuse spends less is not measured here. [inferred] Both `pread` the data into a
   ring payload buffer, so the copy itself is shared; the candidates are fuser's per-request
   path around it (staging, reply assembly, the dispatch to `Filesystem::read`) and SQE
   submission. A `perf` profile of the ring thread at 1M direct read is the next step.
4. **fuser wins metadata.** Quiet runs: `stat` x1 1.46-1.48x and x8 1.46-1.58x against
   both libfuse modes, disjoint, with about 2/3 of libfuse's server CPU per `stat`.
5. **libfuse's buffer pool does not change throughput much** against its per-entry mode on this
   guest (most rows overlap; run 2 medians from -8% to +13% on direct reads), which fits the plan's view that
   pools are about memory, not speed.
6. Multi-job 1M writes (x4) run at 7.3-7.9 GB/s in every column, and multi-job 4k
   `pread` (x8) at about 400k ops/s in every column: those rows are bound by something the
   transports share (the 4 vCPUs) and will not separate future columns.

## Pre-registered predictions

None of P1-P10 can be decided at E0: each needs a `pool`, `pool+reg`, `zc` or `zc+link`
column, which E2-E8 add. The reference values they will be measured against, from the
`io_uring` column (the plan's `uring`), run 2 (quiet-run pool in brackets):

| # | Reference at E0 | What it means for the prediction |
|---|---|---|
| P1 | 1M direct read x1: 3442 MB/s (4542) | `zc` must reach 1.5-1.8x; wrong below 1.2x, i.e. about 5450 MB/s on quiet runs |
| P2 | 1M direct write x1: 3977 MB/s (4052) | `zc` 1.3-1.5x; wrong below 1.15x |
| P3 | 4k random read QD1: 137k ops/s (160k), 4.2 us/op server CPU | `zc` 0.8-1.0x; wrong above 1.1x |
| P4 | `stat` x1 94.8k ops/s (109k), 4k `pread` x1 103k ops/s (117k) | `pool` within +/-5%; server RSS is not recorded by transport-bench yet, E2 has to add it |
| P5 | 1M buffered read x1: 1832 MB/s (1832) | `zc` at least 1.3x; note that `/dev/fuse` already reaches 3234 here (finding 2) |
| P6 | needs `pool` | - |
| P7 | needs `zc` | - |
| P8 | fuser `io_uring` / libfuse bufpool at 1M direct read x1: 0.94x in run 2, 0.76x (disjoint) on quiet runs | `pool` must be within +/-15% of libfuse; at E0 the per-entry mode is 24% behind on quiet runs, close to the "more than 25% behind" line, so finding 3 is on E2's path |
| P9 | needs a virtio-blk backing disk, not in this suite yet | - |
| P10 | server CPU at 1M direct read x1: 0.280 s/GiB (run 2) | `zc` must cut it by at least 30% |
