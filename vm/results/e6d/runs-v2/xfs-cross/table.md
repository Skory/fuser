| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 588 | 402.2 | 545.9 | 1.06 (3/5) | 0.88 (1/5) | 0.92 (0/5) |
| read 16k direct x1 (MB/s) | 1632 | 1357 | 1286 | 0.98 (2/5) | 0.99 (1/5) | 0.89 (2/5) |
| read 64k direct x1 (MB/s) | 2848 | 4022 | 4419 | 0.99 (2/5) | 1.16 (5/5) | 1.06 (3/5) |
| read 256k direct x1 (MB/s) | 4772 | 7509 | 5478 | 1.02 (3/5) | 1.39 (5/5) | 1.55 (5/5) |
| read 1M direct x1 (MB/s) | 5506 | 9942 | 8073 | 1.05 (3/5) | 1.78 (5/5) | 1.69 (5/5) |
| write 4k direct x1 (MB/s) | 435.4 | 343.9 | 365.7 | 0.94 (1/5) | 0.78 (0/5) | 0.83 (0/5) |
| write 16k direct x1 (MB/s) | 1554 | 971.7 | 1007 | 0.97 (2/5) | 0.65 (0/5) | 0.78 (0/5) |
| write 64k direct x1 (MB/s) | 3420 | 3130 | 3196 | 1.02 (3/5) | 0.90 (0/5) | 0.85 (1/5) |
| write 256k direct x1 (MB/s) | 5187 | 5396 | 5289 | 1.06 (3/5) | 0.96 (2/5) | 1.00 (2/5) |
| write 1M direct x1 (MB/s) | 5423 | 4751 | 5041 | 1.02 (3/5) | 0.95 (1/5) | 0.97 (2/5) |
