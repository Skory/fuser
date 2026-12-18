| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 591.9 | 571.1 | 575.1 | 1.01 (3/5) | 0.92 (1/5) | 0.96 (1/5) |
| read 16k direct x1 (MB/s) | 1914 | 1911 | 1858 | 1.03 (4/5) | 0.97 (2/5) | 0.94 (2/5) |
| read 64k direct x1 (MB/s) | 4211 | 4347 | 4261 | 1.05 (4/5) | 1.14 (5/5) | 1.09 (4/5) |
| read 256k direct x1 (MB/s) | 5369 | 7562 | 7405 | 0.99 (2/5) | 1.32 (5/5) | 1.31 (5/5) |
| read 1M direct x1 (MB/s) | 5965 | 1.053e+04 | 1.085e+04 | 1.06 (3/5) | 2.00 (5/5, disjoint) | 1.76 (5/5, disjoint) |
| write 4k direct x1 (MB/s) | 538.5 | 49.3 | 439.9 | 8.92 (5/5, disjoint) | 0.80 (0/5, disjoint) | 0.09 (0/5, disjoint) |
| write 16k direct x1 (MB/s) | 1784 | 176.9 | 1447 | 8.04 (5/5, disjoint) | 0.81 (0/5) | 0.10 (0/5, disjoint) |
| write 64k direct x1 (MB/s) | 3442 | 489.4 | 2424 | 4.95 (5/5, disjoint) | 0.76 (0/5) | 0.16 (0/5, disjoint) |
| write 256k direct x1 (MB/s) | 4512 | 1688 | 1721 | 1.02 (4/5) | 0.38 (0/5, disjoint) | 0.37 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 5773 | 3186 | 3215 | 1.01 (3/5) | 0.64 (0/5) | 0.57 (0/5) |
