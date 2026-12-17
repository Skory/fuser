| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 128k direct x1 (MB/s) | 94.6 | 94.9 | 97.1 | 1.02 (4/5) | 1.06 (4/5) | 1.00 (3/5) |
| read 1M direct x1 (MB/s) | 374.9 | 483.9 | 498 | 1.06 (3/5) | 1.17 (5/5) | 1.22 (4/5) |
| read 1M direct x4 (MB/s) | 803.7 | 813.4 | 743.1 | 0.91 (0/5) | 0.91 (2/5) | 1.01 (4/5) |
