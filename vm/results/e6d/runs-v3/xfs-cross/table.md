| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 622.1 | 548.4 | 583.2 | 1.00 (2/5) | 0.93 (0/5) | 0.93 (1/5) |
| read 16k direct x1 (MB/s) | 1914 | 1796 | 1790 | 1.03 (4/5) | 0.96 (2/5) | 1.00 (2/5) |
| read 64k direct x1 (MB/s) | 4194 | 5089 | 4815 | 1.01 (3/5) | 1.18 (5/5) | 1.18 (3/5) |
| read 256k direct x1 (MB/s) | 6101 | 7670 | 7781 | 0.99 (2/5) | 1.31 (5/5, disjoint) | 1.43 (5/5, disjoint) |
| read 1M direct x1 (MB/s) | 5742 | 1.142e+04 | 1.096e+04 | 0.98 (1/5) | 1.78 (5/5, disjoint) | 2.03 (5/5, disjoint) |
| write 4k direct x1 (MB/s) | 569.3 | 459.3 | 430.4 | 0.96 (0/5) | 0.76 (0/5, disjoint) | 0.80 (0/5, disjoint) |
| write 16k direct x1 (MB/s) | 1945 | 1577 | 1527 | 0.91 (0/5) | 0.79 (0/5, disjoint) | 0.82 (0/5) |
| write 64k direct x1 (MB/s) | 4772 | 4178 | 4022 | 0.95 (1/5) | 0.88 (0/5) | 0.90 (0/5) |
| write 256k direct x1 (MB/s) | 6753 | 6669 | 6883 | 0.94 (2/5) | 0.98 (1/5) | 1.04 (3/5) |
| write 1M direct x1 (MB/s) | 8260 | 9502 | 9100 | 0.98 (2/5) | 1.10 (5/5) | 1.18 (4/5) |
