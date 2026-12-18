| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 638 | 55 | 547.3 | 9.94 (5/5, disjoint) | 0.85 (0/5) | 0.08 (0/5, disjoint) |
| read 16k direct x1 (MB/s) | 1904 | 201.3 | 1721 | 8.67 (5/5, disjoint) | 0.90 (1/5) | 0.11 (0/5, disjoint) |
| read 64k direct x1 (MB/s) | 4178 | 778.1 | 4162 | 5.65 (5/5, disjoint) | 1.07 (3/5) | 0.18 (0/5, disjoint) |
| read 256k direct x1 (MB/s) | 5289 | 2413 | 6711 | 2.67 (5/5, disjoint) | 1.24 (5/5) | 0.43 (0/5, disjoint) |
| read 1M direct x1 (MB/s) | 5563 | 5742 | 9256 | 1.51 (5/5) | 1.63 (5/5) | 1.10 (5/5) |
| write 4k direct x1 (MB/s) | 607.7 | 51.5 | 504.8 | 9.67 (5/5, disjoint) | 0.83 (0/5) | 0.09 (0/5, disjoint) |
| write 16k direct x1 (MB/s) | 1826 | 202.1 | 1591 | 7.99 (5/5, disjoint) | 0.89 (0/5) | 0.11 (0/5, disjoint) |
| write 64k direct x1 (MB/s) | 3665 | 744.1 | 3244 | 4.14 (5/5, disjoint) | 0.83 (0/5) | 0.20 (0/5, disjoint) |
| write 256k direct x1 (MB/s) | 4859 | 2294 | 2413 | 1.03 (4/5) | 0.50 (0/5, disjoint) | 0.48 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 5563 | 5113 | 4312 | 0.89 (0/5) | 0.77 (0/5, disjoint) | 0.96 (1/5) |
