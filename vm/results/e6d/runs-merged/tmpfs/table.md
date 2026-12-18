| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 644.9 | 52.9 | 553.5 | 10.65 (5/5, disjoint) | 0.88 (1/5) | 0.08 (0/5, disjoint) |
| read 64k direct x1 (MB/s) | 4211 | 776.9 | 4383 | 5.52 (5/5, disjoint) | 1.04 (3/5) | 0.19 (0/5, disjoint) |
| read 1M direct x1 (MB/s) | 5681 | 6032 | 9256 | 1.55 (5/5, disjoint) | 1.50 (5/5, disjoint) | 0.97 (1/5) |
| write 4k direct x1 (MB/s) | 617.1 | 49.7 | 460.2 | 9.34 (5/5, disjoint) | 0.77 (0/5) | 0.08 (0/5, disjoint) |
| write 256k direct x1 (MB/s) | 4881 | 2304 | 3149 | 1.37 (5/5, disjoint) | 0.71 (0/5, disjoint) | 0.48 (0/5, disjoint) |
