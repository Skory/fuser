| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 653.9 | 608 | 595.2 | 0.97 (1/5) | 0.91 (0/5) | 0.95 (1/5) |
| read 16k direct x1 (MB/s) | 2089 | 2034 | 2038 | 0.99 (1/5) | 0.96 (0/5) | 0.96 (0/5) |
| read 64k direct x1 (MB/s) | 4569 | 4971 | 4948 | 1.02 (4/5) | 1.13 (4/5) | 1.11 (5/5) |
| read 256k direct x1 (MB/s) | 6171 | 7206 | 8134 | 0.99 (2/5) | 1.31 (5/5) | 1.32 (5/5) |
| read 1M direct x1 (MB/s) | 6391 | 1.118e+04 | 1.107e+04 | 1.02 (3/5) | 1.77 (5/5) | 1.75 (5/5) |
| write 4k direct x1 (MB/s) | 557.8 | 46.2 | 448.9 | 9.53 (5/5, disjoint) | 0.79 (0/5) | 0.08 (0/5, disjoint) |
| write 16k direct x1 (MB/s) | 1874 | 180.3 | 1453 | 8.17 (5/5, disjoint) | 0.78 (0/5) | 0.10 (0/5, disjoint) |
| write 64k direct x1 (MB/s) | 4312 | 671.9 | 3274 | 4.85 (5/5, disjoint) | 0.77 (0/5, disjoint) | 0.15 (0/5, disjoint) |
| write 256k direct x1 (MB/s) | 5932 | 1836 | 4211 | 2.29 (5/5, disjoint) | 0.70 (0/5, disjoint) | 0.30 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 6508 | 3741 | 3345 | 0.82 (2/5) | 0.51 (0/5, disjoint) | 0.57 (0/5, disjoint) |
