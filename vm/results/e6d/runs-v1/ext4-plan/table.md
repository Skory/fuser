| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 1M direct x4 (MB/s) | 1.851e+04 | 2.983e+04 | 2.983e+04 | 1.03 (3/5) | 1.66 (5/5, disjoint) | 1.61 (5/5, disjoint) |
| write 1M direct x4 (MB/s) | 1.471e+04 | 9761 | 9851 | 1.08 (3/5) | 0.66 (0/5, disjoint) | 0.70 (0/5, disjoint) |
| randread 4k direct QD1 (ops/s) | 1.454e+05 | 1.344e+05 | 1.263e+05 | 1.02 (3/5) | 0.86 (0/5) | 0.92 (0/5) |
