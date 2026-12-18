| workload | io_uring | io_uring zc | io_uring zc adaptive (B) | io_uring zc adaptive | io_uring zc adaptive (B) / io_uring zc adaptive | io_uring zc adaptive (B) / io_uring zc | io_uring zc adaptive (B) / io_uring |
|---|---|---|---|---|---|---|---|
| read 1M direct x1 (MB/s) | 5535 | 1.096e+04 | 9851 | 1.13e+04 | 0.95 (2/5) | 1.01 (3/5) | 1.78 (5/5) |
| write 64k direct x1 (MB/s) | 4437 | 687.9 | 3335 | 2486 | 1.05 (5/5) | 4.85 (5/5, disjoint) | 0.76 (0/5) |
| write 256k direct x1 (MB/s) | 5622 | 1691 | 2833 | 1540 | 1.91 (5/5) | 1.38 (5/5) | 0.48 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 6508 | 3244 | 4295 | 4211 | 0.96 (2/5) | 0.97 (2/5) | 0.62 (0/5) |
