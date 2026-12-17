
### decisive-ext4-warm

- commit: 0e6fbdaede447f738fd35b6587ec273182d0fbed (dirty)
- image: sha256:bd61fab94979fd85452f698b17c9798cf2667e61040d6bd18cf2c622777dccab
- backing: ext4 on vm/out/bench-disk.img (virtio-blk, cache=none)
- guest command: env BENCH_DISK=/dev/vda BENCH_FS=ext4 /work/vm/guest/bench.sh --n-threads 4 --max-write 1048576 --reps 2 --suite plan --transports dev,uring-entry,uring,uring-reg,uring-zc,libfuse-bufpool --backing-cache warm --workloads "read 1M direct,write 1M direct,read 1M buffered,randread,stat,pread 4k"
- host load outside the VM (host other %, per run): median 4.5, 90th percentile 10.6, max 23.8

| workload | /dev/fuse | io_uring entry | io_uring | io_uring reg | io_uring zc | libfuse bufpool | /dev/fuse / io_uring entry | io_uring / io_uring entry | io_uring reg / io_uring entry | io_uring zc / io_uring entry | libfuse bufpool / io_uring entry |
|---|---|---|---|---|---|---|---|---|---|---|---|
| read 1M direct x1 (MB/s) | 4090 | 5334 | 5221 | 4808 | 9645 | 5660 | 0.76 (0/2, disjoint) | 0.98 (1/2) | 0.89 (1/2) | 1.80 (2/2, disjoint) | 1.06 (2/2) |
| read 1M direct x4 (MB/s) | 11947 | 11492 | 11801 | 11524 | 22060 | 15352 | 1.04 (1/2) | 1.03 (1/2) | 1.00 (1/2) | 1.93 (2/2, disjoint) | 1.34 (2/2, disjoint) |
| read 1M buffered x1 (MB/s) | 2506 | 1363 | 1288 | 1325 | 1394 | 2020 | 2.03 (2/2, disjoint) | 0.98 (1/2) | 0.98 (1/2) | 0.99 (1/2) | 1.65 (1/2) |
| read 1M buffered x4 (MB/s) | 3020 | 3300 | 3737 | 3696 | 5210 | 3136 | 0.89 (1/2) | 1.16 (1/2) | 1.14 (1/2) | 1.64 (2/2, disjoint) | 1.00 (1/2) |
| write 1M direct x1 (MB/s) | 4024 | 4728 | 4425 | 5111 | 5038 | 5058 | 0.86 (0/2, disjoint) | 0.94 (0/2) | 1.09 (2/2) | 1.09 (1/2) | 1.08 (1/2) |
| write 1M direct x4 (MB/s) | 8191 | 8298 | 8137 | 8625 | 7706 | 8804 | 0.99 (1/2) | 0.98 (1/2) | 1.04 (1/2) | 0.93 (1/2) | 1.06 (2/2, disjoint) |
| randread 4k direct QD1 (ops/s) | 62960 | 143729 | 117669 | 136677 | 131575 | 156625 | 0.44 (0/2, disjoint) | 0.82 (0/2, disjoint) | 0.95 (1/2) | 0.92 (0/2, disjoint) | 1.10 (1/2) |
| stat (lookup+getattr) x1 (ops/s) | 38692 | 101050 | 95981 | 111878 | 113623 | 67388 | 0.38 (0/2, disjoint) | 0.97 (1/2) | 1.14 (1/2) | 1.14 (1/2) | 0.67 (0/2, disjoint) |
| stat (lookup+getattr) x8 (ops/s) | 181246 | 247327 | 240070 | 235318 | 222056 | 156504 | 0.73 (0/2, disjoint) | 0.97 (1/2) | 0.95 (0/2) | 0.90 (0/2, disjoint) | 0.63 (0/2, disjoint) |
| pread 4k x1 (ops/s) | 58137 | 132811 | 128351 | 133004 | 127964 | 126978 | 0.44 (0/2, disjoint) | 0.97 (1/2) | 1.00 (1/2) | 0.96 (0/2, disjoint) | 0.96 (0/2, disjoint) |
| pread 4k direct x8 (ops/s) | 322415 | 373284 | 300381 | 346313 | 291789 | 428619 | 0.86 (0/2, disjoint) | 0.81 (0/2, disjoint) | 0.93 (0/2) | 0.79 (1/2) | 1.15 (2/2, disjoint) |

Server CPU (median; s/GiB or us/op), and each transport's paired ratio to io_uring entry (wins = less CPU):

| workload | /dev/fuse | io_uring entry | io_uring | io_uring reg | io_uring zc | libfuse bufpool | /dev/fuse / io_uring entry | io_uring / io_uring entry | io_uring reg / io_uring entry | io_uring zc / io_uring entry | libfuse bufpool / io_uring entry |
|---|---|---|---|---|---|---|---|---|---|---|---|
| read 1M direct x1 | 0.230 | 0.175 | 0.185 | 0.205 | 0.085 | 0.170 | 1.31 (0/2) | 1.05 (0/2) | 1.16 (0/2) | 0.49 (2/2, disjoint) | 0.97 (1/2) |
| read 1M direct x4 | 0.285 | 0.285 | 0.270 | 0.270 | 0.130 | 0.205 | 1.02 (1/2) | 0.95 (1/2) | 0.95 (1/2) | 0.46 (2/2, disjoint) | 0.73 (2/2, disjoint) |
| read 1M buffered x1 | 0.435 | 0.290 | 0.310 | 0.275 | 0.200 | 0.235 | 1.50 (0/2) | 1.06 (1/2) | 0.94 (1/2) | 0.71 (2/2, disjoint) | 0.81 (2/2) |
| read 1M buffered x4 | 0.595 | 0.535 | 0.495 | 0.465 | 0.180 | 0.430 | 1.10 (0/2) | 0.95 (1/2) | 0.88 (2/2) | 0.35 (2/2, disjoint) | 0.83 (1/2) |
| write 1M direct x1 | 0.225 | 0.195 | 0.210 | 0.170 | 0.160 | 0.175 | 1.17 (0/2) | 1.08 (0/2) | 0.88 (2/2) | 0.85 (1/2) | 0.91 (1/2) |
| write 1M direct x4 | 0.445 | 0.415 | 0.440 | 0.410 | 0.430 | 0.405 | 1.07 (0/2) | 1.08 (1/2) | 0.99 (1/2) | 1.04 (0/2) | 0.99 (1/2) |
| randread 4k direct QD1 | 9.003 | 3.986 | 4.845 | 4.196 | 4.425 | 3.452 | 2.26 (0/2) | 1.21 (0/2) | 1.05 (1/2) | 1.12 (0/2) | 0.87 (2/2, disjoint) |
| stat (lookup+getattr) x1 | 14.100 | 5.700 | 6.000 | 5.100 | 5.000 | 9.000 | 2.46 (0/2) | 1.07 (1/2) | 0.92 (1/2) | 0.89 (1/2) | 1.58 (0/2) |
| stat (lookup+getattr) x8 | 12.694 | 9.331 | 9.525 | 9.469 | 10.269 | 14.906 | 1.35 (0/2) | 1.02 (1/2) | 1.02 (0/2) | 1.11 (0/2) | 1.60 (0/2) |
| pread 4k x1 | 10.100 | 4.200 | 4.250 | 4.100 | 4.450 | 4.200 | 2.40 (0/2) | 1.01 (1/2) | 0.98 (1/2) | 1.06 (0/2) | 1.00 (0/2) |
| pread 4k direct x8 | 7.556 | 6.312 | 8.162 | 6.725 | 8.644 | 4.919 | 1.20 (0/2) | 1.30 (0/2) | 1.06 (0/2) | 1.38 (1/2) | 0.78 (2/2, disjoint) |

### p9-ext4

- commit: 0e6fbdaede447f738fd35b6587ec273182d0fbed (dirty)
- image: sha256:bd61fab94979fd85452f698b17c9798cf2667e61040d6bd18cf2c622777dccab
- backing: ext4 on vm/out/bench-disk.img (virtio-blk, cache=none)
- guest command: env BENCH_DISK=/dev/vda BENCH_FS=ext4 /work/vm/guest/bench.sh --n-threads 4 --max-write 1048576 --reps 2 --suite plan --transports uring-entry,uring,uring-zc --backing-direct --backing-cache cold --workloads "read 1M direct x1,read 1M direct x4,read 128k direct x1,read 4k direct x1"
- host load outside the VM (host other %, per run): median 5.4, 90th percentile 11.0, max 17.8

| workload | io_uring entry | io_uring | io_uring zc | io_uring / io_uring entry | io_uring zc / io_uring entry |
|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 32 | 26 | 28 | 0.84 (1/2) | 0.91 (1/2) |
| read 128k direct x1 (MB/s) | 477 | 490 | 538 | 1.03 (2/2, disjoint) | 1.13 (2/2, disjoint) |
| read 1M direct x1 (MB/s) | 694 | 659 | 773 | 0.95 (0/2) | 1.12 (2/2, disjoint) |
| read 1M direct x4 (MB/s) | 1329 | 1706 | 1615 | 1.30 (2/2, disjoint) | 1.24 (1/2) |

Server CPU (median; s/GiB or us/op), and each transport's paired ratio to io_uring entry (wins = less CPU):

| workload | io_uring entry | io_uring | io_uring zc | io_uring / io_uring entry | io_uring zc / io_uring entry |
|---|---|---|---|---|---|
| read 4k direct x1 | 3.890 | 5.068 | 4.187 | 1.35 (1/2) | 1.10 (1/2) |
| read 128k direct x1 | 0.325 | 0.320 | 0.140 | 0.99 (1/2) | 0.43 (2/2, disjoint) |
| read 1M direct x1 | 0.295 | 0.315 | 0.065 | 1.06 (1/2) | 0.22 (2/2, disjoint) |
| read 1M direct x4 | 0.410 | 0.315 | 0.050 | 0.81 (2/2) | 0.15 (2/2, disjoint) |

### meta

- commit: 0e6fbdaede447f738fd35b6587ec273182d0fbed (dirty)
- image: sha256:bd61fab94979fd85452f698b17c9798cf2667e61040d6bd18cf2c622777dccab
- backing: tmpfs
- guest command: env /work/vm/guest/bench.sh --n-threads 4 --max-write 1048576 --reps 2 --suite meta --transports uring-entry,uring,uring-reg,uring-zc,libfuse-bufpool
- host load outside the VM (host other %, per run): median 5.3, 90th percentile 15.4, max 18.4

| workload | io_uring entry | io_uring | io_uring reg | io_uring zc | libfuse bufpool | io_uring / io_uring entry | io_uring reg / io_uring entry | io_uring zc / io_uring entry | libfuse bufpool / io_uring entry |
|---|---|---|---|---|---|---|---|---|---|
| stat (lookup+getattr) x1 (ops/s) | 123781 | 117905 | 102586 | 105364 | 67615 | 0.96 (1/2) | 0.84 (0/2, disjoint) | 0.86 (0/2, disjoint) | 0.56 (0/2, disjoint) |
| stat (lookup+getattr) x8 (ops/s) | 218968 | 218524 | 218130 | 235216 | 123052 | 1.00 (1/2) | 1.00 (1/2) | 1.08 (2/2) | 0.57 (0/2, disjoint) |

Server CPU (median; s/GiB or us/op), and each transport's paired ratio to io_uring entry (wins = less CPU):

| workload | io_uring entry | io_uring | io_uring reg | io_uring zc | libfuse bufpool | io_uring / io_uring entry | io_uring reg / io_uring entry | io_uring zc / io_uring entry | libfuse bufpool / io_uring entry |
|---|---|---|---|---|---|---|---|---|---|
| stat (lookup+getattr) x1 | 4.650 | 4.800 | 5.400 | 5.450 | 8.900 | 1.04 (1/2) | 1.18 (0/2) | 1.19 (0/2) | 1.95 (0/2) |
| stat (lookup+getattr) x8 | 10.569 | 10.650 | 10.350 | 9.644 | 18.819 | 1.01 (0/2) | 0.98 (1/2) | 0.92 (2/2) | 1.79 (0/2) |
