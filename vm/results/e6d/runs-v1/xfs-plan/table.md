| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 1M direct x4 (MB/s) | 1.603e+04 | 2.44e+04 | 2.334e+04 | 0.74 (1/5) | 1.67 (4/5) | 1.77 (5/5) |
| write 1M direct x4 (MB/s) | 1.342e+04 | 1.118e+04 | 1.193e+04 | 0.99 (2/5) | 0.70 (0/5) | 0.67 (1/5) |
| randread 4k direct QD1 (ops/s) | 1.251e+05 | 1.137e+05 | 1.139e+05 | 1.05 (3/5) | 0.91 (0/5) | 0.90 (0/5) |
