| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 128k direct x1 (MB/s) | 88.3 | 90.6 | 93.1 | 0.99 (2/5) | 1.07 (3/5) | 1.00 (3/5) |
| read 1M direct x1 (MB/s) | 459.1 | 566.9 | 278.5 | 0.86 (2/5) | 1.06 (3/5) | 1.23 (5/5) |
| read 1M direct x4 (MB/s) | 809.8 | 769.2 | 814.1 | 1.00 (4/5) | 1.00 (5/5) | 1.00 (3/5) |
