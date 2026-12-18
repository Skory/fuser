| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 1M direct x4 (MB/s) | 1.917e+04 | 3.254e+04 | 3.254e+04 | 1.00 (2/5) | 1.70 (5/5, disjoint) | 1.67 (5/5, disjoint) |
| write 1M direct x4 (MB/s) | 2.105e+04 | 1.491e+04 | 1.491e+04 | 0.97 (1/5) | 0.72 (0/5) | 0.73 (1/5) |
| randread 4k direct QD1 (ops/s) | 1.477e+05 | 1.363e+05 | 1.209e+05 | 0.89 (1/5) | 0.87 (0/5) | 0.92 (1/5) |
