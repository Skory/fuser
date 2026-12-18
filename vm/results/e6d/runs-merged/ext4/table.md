| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| write 4k direct x1 (MB/s) | 486.3 | 46.9 | 393 | 8.51 (5/5, disjoint) | 0.82 (0/5, disjoint) | 0.10 (0/5, disjoint) |
| read 1M direct x1 (MB/s) | 6468 | 1.096e+04 | 1.096e+04 | 1.01 (3/5) | 1.60 (5/5, disjoint) | 1.61 (5/5, disjoint) |
| read 1M direct x4 (MB/s) | 1.627e+04 | 2.619e+04 | 2.753e+04 | 1.00 (2/5) | 1.74 (5/5, disjoint) | 1.57 (5/5, disjoint) |
| randread 4k direct QD1 (ops/s) | 1.38e+05 | 1.276e+05 | 1.281e+05 | 1.00 (2/5) | 0.93 (0/5, disjoint) | 0.96 (0/5) |
