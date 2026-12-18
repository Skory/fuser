Every run started on a quiet host (quiet.log).

decisive-ext4-warm:
- disk O_DIRECT 1M sequential read x1: 307 MB/s
- disk O_DIRECT 1M sequential read x4: 308 MB/s

p9-ext4:
- disk O_DIRECT 1M sequential read x1: 307 MB/s
- disk O_DIRECT 1M sequential read x4: 308 MB/s


### decisive-ext4-warm

- commit: 9430b2ae4baa7b9369c4810cda78fed205fe7ce7
- image: sha256:43bc5be0fb9cbc6a63a1a71cd9d368f8bf90d14e5f6c54af5c397f8298f0dd82
- backing: ext4 on vm/out/bench-disk.img (virtio-blk, cache=none)
- guest command: env BENCH_DISK=/dev/vda BENCH_FS=ext4 /work/vm/guest/bench.sh --n-threads 4 --max-write 1048576 --reps 7 --suite plan --transports dev,uring-entry,uring,uring-reg,uring-zc,libfuse-bufpool,libfuse-zc --backing-cache warm --time-based 5 --workloads "read 1M direct,write 1M direct,read 1M buffered,randread,stat,pread 4k"
- host load outside the VM (host other %, per run): median 0.1, 90th percentile 0.5, max 11.8

| workload | /dev/fuse | io_uring entry | io_uring | io_uring reg | io_uring zc | libfuse bufpool | libfuse zc | /dev/fuse / io_uring entry | io_uring / io_uring entry | io_uring reg / io_uring entry | io_uring zc / io_uring entry | libfuse bufpool / io_uring entry | libfuse zc / io_uring entry |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| read 1M direct x1 (MB/s) | 2599 | 6235 | 6119 | 6548 | 11388 | 7104 | 12159 | 0.41 (0/7, disjoint) | 0.95 (2/7) | 1.03 (5/7) | 1.83 (7/7, disjoint) | 1.13 (7/7) | 1.91 (7/7, disjoint) |
| read 1M direct x4 (MB/s) | 11917 | 15890 | 15901 | 17893 | 28323 | 19368 | 28314 | 0.73 (0/7, disjoint) | 1.00 (4/7) | 1.14 (5/7) | 1.78 (7/7, disjoint) | 1.18 (7/7) | 1.77 (7/7, disjoint) |
| read 1M buffered x1 (MB/s) | 3274 | 2746 | 2796 | 2991 | 3615 | 3130 | 3544 | 1.21 (7/7) | 1.02 (5/7) | 1.09 (7/7) | 1.32 (7/7) | 1.15 (7/7) | 1.29 (7/7, disjoint) |
| read 1M buffered x4 (MB/s) | 4794 | 4178 | 4312 | 5113 | 6927 | 6279 | 6171 | 1.03 (4/7) | 0.95 (3/7) | 1.17 (6/7) | 1.66 (7/7, disjoint) | 1.39 (6/7) | 1.60 (7/7, disjoint) |
| write 1M direct x1 (MB/s) | 2776 | 6991 | 6772 | 7526 | 4502 | 7633 | 4970 | 0.39 (0/7, disjoint) | 0.97 (1/7) | 1.10 (5/7) | 0.68 (0/7, disjoint) | 1.12 (5/7) | 0.72 (0/7, disjoint) |
| write 1M direct x4 (MB/s) | 10980 | 14261 | 14277 | 14765 | 10216 | 14865 | 9907 | 0.83 (0/7) | 1.02 (5/7) | 1.04 (5/7) | 0.74 (0/7, disjoint) | 1.02 (4/7) | 0.70 (0/7, disjoint) |
| randread 4k direct QD1 (ops/s) | 5720 | 145765 | 149530 | 145941 | 138237 | 159077 | 141515 | 0.04 (0/7, disjoint) | 1.03 (4/7) | 0.97 (2/7) | 0.95 (2/7) | 1.09 (6/7) | 0.99 (3/7) |
| stat (lookup+getattr) x1 (ops/s) | 3011 | 103180 | 102301 | 98999 | 101503 | 68323 | 66266 | 0.03 (0/7, disjoint) | 0.99 (3/7) | 0.98 (3/7) | 0.97 (3/7) | 0.68 (0/7, disjoint) | 0.66 (0/7, disjoint) |
| stat (lookup+getattr) x8 (ops/s) | 136248 | 308022 | 321552 | 311748 | 309752 | 232353 | 214515 | 0.44 (0/7, disjoint) | 1.01 (5/7) | 1.02 (5/7) | 1.02 (4/7) | 0.75 (0/7, disjoint) | 0.70 (0/7, disjoint) |
| pread 4k x1 (ops/s) | 5743 | 130000 | 132263 | 132822 | 122909 | 139230 | 79427 | 0.04 (0/7, disjoint) | 0.94 (3/7) | 1.00 (3/7) | 0.94 (1/7) | 1.08 (5/7) | 0.61 (0/7, disjoint) |
| pread 4k direct x8 (ops/s) | 344894 | 511516 | 509206 | 515776 | 473095 | 594083 | 597984 | 0.67 (0/7, disjoint) | 1.00 (3/7) | 1.00 (3/7) | 0.94 (1/7) | 1.21 (7/7, disjoint) | 1.18 (7/7, disjoint) |

Server CPU (median; s/GiB or us/op), and each transport's paired ratio to io_uring entry (wins = less CPU):

| workload | /dev/fuse | io_uring entry | io_uring | io_uring reg | io_uring zc | libfuse bufpool | libfuse zc | /dev/fuse / io_uring entry | io_uring / io_uring entry | io_uring reg / io_uring entry | io_uring zc / io_uring entry | libfuse bufpool / io_uring entry | libfuse zc / io_uring entry |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| read 1M direct x1 | 0.264 | 0.147 | 0.149 | 0.137 | 0.069 | 0.125 | 0.065 | 1.81 (0/7, disjoint) | 1.04 (2/7) | 0.96 (6/7) | 0.47 (7/7, disjoint) | 0.86 (7/7) | 0.46 (7/7, disjoint) |
| read 1M direct x4 | 0.244 | 0.235 | 0.236 | 0.206 | 0.119 | 0.188 | 0.120 | 1.07 (0/7) | 1.00 (3/7) | 0.87 (5/7) | 0.52 (7/7, disjoint) | 0.82 (7/7) | 0.52 (7/7, disjoint) |
| read 1M buffered x1 | 0.290 | 0.180 | 0.180 | 0.150 | 0.080 | 0.130 | 0.090 | 1.57 (1/7) | 0.94 (4/7) | 0.88 (7/7) | 0.47 (7/7, disjoint) | 0.71 (7/7, disjoint) | 0.44 (7/7, disjoint) |
| read 1M buffered x4 | 0.320 | 0.280 | 0.270 | 0.240 | 0.130 | 0.220 | 0.130 | 1.23 (1/7) | 1.08 (2/7) | 0.86 (5/7) | 0.50 (7/7, disjoint) | 0.83 (5/7) | 0.48 (7/7, disjoint) |
| write 1M direct x1 | 0.246 | 0.128 | 0.133 | 0.117 | 0.178 | 0.116 | 0.163 | 1.97 (0/7, disjoint) | 1.04 (1/7) | 0.90 (6/7) | 1.32 (0/7, disjoint) | 0.88 (5/7) | 1.25 (0/7, disjoint) |
| write 1M direct x4 | 0.291 | 0.261 | 0.263 | 0.253 | 0.358 | 0.253 | 0.362 | 1.06 (3/7) | 0.97 (5/7) | 0.96 (5/7) | 1.34 (0/7, disjoint) | 0.99 (4/7) | 1.38 (0/7, disjoint) |
| randread 4k direct QD1 | 80.400 | 3.896 | 3.780 | 3.824 | 4.296 | 3.419 | 4.041 | 21.14 (0/7, disjoint) | 0.97 (5/7) | 1.02 (2/7) | 1.11 (2/7) | 0.88 (7/7) | 1.03 (2/7) |
| stat (lookup+getattr) x1 | 152.200 | 5.300 | 5.400 | 5.400 | 5.400 | 8.300 | 8.700 | 28.72 (0/7, disjoint) | 1.02 (2/7) | 1.00 (3/7) | 1.02 (3/7) | 1.53 (0/7, disjoint) | 1.64 (0/7, disjoint) |
| stat (lookup+getattr) x8 | 12.287 | 7.250 | 7.188 | 7.088 | 7.388 | 10.025 | 10.925 | 1.67 (0/7, disjoint) | 1.01 (3/7) | 0.97 (6/7) | 1.02 (2/7) | 1.35 (0/7, disjoint) | 1.49 (0/7, disjoint) |
| pread 4k x1 | 81.300 | 4.200 | 4.100 | 4.000 | 4.600 | 3.700 | 7.300 | 20.64 (0/7, disjoint) | 1.05 (3/7) | 0.98 (4/7) | 1.12 (1/7) | 0.88 (5/7) | 1.74 (0/7, disjoint) |
| pread 4k direct x8 | 6.412 | 4.800 | 4.825 | 4.638 | 5.175 | 3.663 | 3.950 | 1.30 (0/7) | 1.01 (3/7) | 1.00 (3/7) | 1.08 (0/7) | 0.74 (7/7, disjoint) | 0.81 (7/7, disjoint) |

### p9-ext4

- commit: 9430b2ae4baa7b9369c4810cda78fed205fe7ce7
- image: sha256:43bc5be0fb9cbc6a63a1a71cd9d368f8bf90d14e5f6c54af5c397f8298f0dd82
- backing: ext4 on vm/out/bench-disk.img (virtio-blk, cache=none)
- guest command: env BENCH_DISK=/dev/vda BENCH_FS=ext4 /work/vm/guest/bench.sh --n-threads 4 --max-write 1048576 --reps 7 --suite plan --transports uring-entry,uring,uring-zc --backing-direct --backing-cache cold --time-based 5 --workloads "read 1M direct x1,read 1M direct x4,read 128k direct x1,read 4k direct x1"
- host load outside the VM (host other %, per run): median 0.0, 90th percentile 0.5, max 0.9

| workload | io_uring entry | io_uring | io_uring zc | io_uring / io_uring entry | io_uring zc / io_uring entry |
|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 4 | 4 | 4 | 1.00 (2/7) | 1.05 (4/7) |
| read 128k direct x1 (MB/s) | 101 | 98 | 102 | 0.97 (1/7) | 1.03 (4/7) |
| read 1M direct x1 (MB/s) | 308 | 308 | 308 | 1.00 (2/7) | 1.00 (3/7) |
| read 1M direct x4 (MB/s) | 308 | 308 | 308 | 1.00 (4/7) | 1.00 (1/7) |

Server CPU (median; s/GiB or us/op), and each transport's paired ratio to io_uring entry (wins = less CPU):

| workload | io_uring entry | io_uring | io_uring zc | io_uring / io_uring entry | io_uring zc / io_uring entry |
|---|---|---|---|---|---|
| read 4k direct x1 | 44.318 | 42.559 | 42.092 | 0.98 (5/7) | 0.95 (7/7) |
| read 128k direct x1 | 1.734 | 1.721 | 1.470 | 1.02 (3/7) | 0.87 (7/7) |
| read 1M direct x1 | 0.495 | 0.411 | 0.272 | 1.06 (3/7) | 0.56 (7/7) |
| read 1M direct x4 | 0.514 | 0.494 | 0.257 | 1.05 (2/7) | 0.53 (6/7) |

### meta

- commit: 9430b2ae4baa7b9369c4810cda78fed205fe7ce7
- image: sha256:43bc5be0fb9cbc6a63a1a71cd9d368f8bf90d14e5f6c54af5c397f8298f0dd82
- backing: tmpfs
- guest command: env /work/vm/guest/bench.sh --n-threads 4 --max-write 1048576 --reps 7 --suite meta --transports uring-entry,uring,uring-reg,uring-zc,libfuse-bufpool,libfuse-zc
- host load outside the VM (host other %, per run): median 0.3, 90th percentile 0.6, max 1.2

| workload | io_uring entry | io_uring | io_uring reg | io_uring zc | libfuse bufpool | libfuse zc | io_uring / io_uring entry | io_uring reg / io_uring entry | io_uring zc / io_uring entry | libfuse bufpool / io_uring entry | libfuse zc / io_uring entry |
|---|---|---|---|---|---|---|---|---|---|---|---|
| stat (lookup+getattr) x1 (ops/s) | 93184 | 92193 | 93832 | 88098 | 63084 | 61587 | 0.99 (3/7) | 1.03 (4/7) | 1.00 (4/7) | 0.71 (0/7, disjoint) | 0.67 (0/7, disjoint) |
| stat (lookup+getattr) x8 (ops/s) | 299082 | 298746 | 271528 | 259022 | 212262 | 202349 | 0.98 (1/7) | 0.99 (3/7) | 0.97 (0/7) | 0.72 (0/7, disjoint) | 0.69 (0/7, disjoint) |

Server CPU (median; s/GiB or us/op), and each transport's paired ratio to io_uring entry (wins = less CPU):

| workload | io_uring entry | io_uring | io_uring reg | io_uring zc | libfuse bufpool | libfuse zc | io_uring / io_uring entry | io_uring reg / io_uring entry | io_uring zc / io_uring entry | libfuse bufpool / io_uring entry | libfuse zc / io_uring entry |
|---|---|---|---|---|---|---|---|---|---|---|---|
| stat (lookup+getattr) x1 | 5.900 | 6.000 | 5.900 | 6.200 | 9.200 | 9.600 | 1.02 (2/7) | 0.97 (4/7) | 1.00 (3/7) | 1.47 (0/7, disjoint) | 1.63 (0/7, disjoint) |
| stat (lookup+getattr) x8 | 7.763 | 7.775 | 8.238 | 8.812 | 10.900 | 11.725 | 1.02 (2/7) | 0.98 (5/7) | 1.03 (1/7) | 1.38 (0/7, disjoint) | 1.46 (0/7, disjoint) |

meta, after 'stat (lookup+getattr) x8' (median of the repetitions, MiB):

| transport | VmRSS | RssAnon |
|---|---|---|
| io_uring entry | 1.9 | 0.6 |
| io_uring | 1.9 | 0.6 |
| io_uring reg | 33.8 | 32.5 |
| io_uring zc | 2.5 | 0.6 |
| libfuse bufpool | 33.7 | 32.5 |
| libfuse zc | 35.6 | 0.5 |
