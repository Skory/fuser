| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 1M direct x4 (MB/s) | 1.79e+04 | 2.826e+04 | 2.386e+04 | 0.95 (0/5) | 1.58 (5/5) | 1.67 (5/5) |
| write 1M direct x4 (MB/s) | 1.471e+04 | 8948 | 8324 | 0.98 (1/5) | 0.59 (0/5) | 0.62 (0/5) |
| randread 4k direct QD1 (ops/s) | 1.242e+05 | 1.202e+05 | 1.218e+05 | 1.05 (3/5) | 0.97 (1/5) | 0.92 (1/5) |
