| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 1M direct x4 (MB/s) | 1.82e+04 | 2.497e+04 | 2.826e+04 | 1.03 (3/5) | 1.61 (5/5, disjoint) | 1.56 (5/5, disjoint) |
| write 1M direct x4 (MB/s) | 1.491e+04 | 1.063e+04 | 9256 | 0.97 (2/5) | 0.66 (0/5, disjoint) | 0.71 (0/5, disjoint) |
| randread 4k direct QD1 (ops/s) | 1.39e+05 | 1.324e+05 | 1.311e+05 | 0.99 (2/5) | 0.96 (1/5) | 0.94 (0/5) |
