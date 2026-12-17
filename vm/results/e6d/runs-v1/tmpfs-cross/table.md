| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 757.8 | 57.4 | 666.5 | 11.61 (5/5, disjoint) | 0.88 (0/5, disjoint) | 0.08 (0/5, disjoint) |
| read 16k direct x1 (MB/s) | 2251 | 233.6 | 2143 | 9.18 (5/5, disjoint) | 0.94 (0/5) | 0.10 (0/5, disjoint) |
| read 64k direct x1 (MB/s) | 5065 | 852.9 | 4837 | 5.72 (5/5, disjoint) | 0.96 (1/5) | 0.17 (0/5, disjoint) |
| read 256k direct x1 (MB/s) | 7018 | 2753 | 7255 | 2.74 (5/5, disjoint) | 1.01 (4/5) | 0.38 (0/5, disjoint) |
| read 1M direct x1 (MB/s) | 7206 | 6207 | 9761 | 1.56 (5/5, disjoint) | 1.32 (5/5, disjoint) | 0.84 (0/5, disjoint) |
| write 4k direct x1 (MB/s) | 700 | 56.1 | 539.3 | 9.73 (5/5, disjoint) | 0.77 (0/5) | 0.08 (0/5, disjoint) |
| write 16k direct x1 (MB/s) | 2057 | 216.4 | 1637 | 7.98 (5/5, disjoint) | 0.84 (0/5) | 0.11 (0/5, disjoint) |
| write 64k direct x1 (MB/s) | 4455 | 819.7 | 3876 | 4.73 (5/5, disjoint) | 0.85 (0/5) | 0.18 (0/5, disjoint) |
| write 256k direct x1 (MB/s) | 5711 | 2526 | 5041 | 1.98 (5/5, disjoint) | 0.88 (0/5) | 0.44 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 5999 | 6101 | 5622 | 0.99 (1/5) | 1.01 (3/5) | 1.01 (3/5) |
