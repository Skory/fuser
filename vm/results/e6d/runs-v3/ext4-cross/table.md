| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 638.4 | 544.5 | 593.9 | 1.09 (4/5) | 0.95 (2/5) | 0.88 (0/5, disjoint) |
| read 16k direct x1 (MB/s) | 2018 | 1963 | 1981 | 1.01 (4/5) | 0.97 (1/5) | 0.98 (2/5) |
| read 64k direct x1 (MB/s) | 4312 | 4689 | 4971 | 0.99 (2/5) | 1.10 (5/5) | 1.13 (4/5) |
| read 256k direct x1 (MB/s) | 4709 | 7670 | 7725 | 0.99 (2/5) | 1.38 (4/5) | 1.38 (5/5) |
| read 1M direct x1 (MB/s) | 5932 | 1.023e+04 | 8801 | 0.89 (0/5) | 1.42 (5/5) | 1.64 (5/5, disjoint) |
| write 4k direct x1 (MB/s) | 541.2 | 46.2 | 422.1 | 9.41 (5/5, disjoint) | 0.79 (0/5) | 0.09 (0/5, disjoint) |
| write 16k direct x1 (MB/s) | 1517 | 184.6 | 1330 | 7.27 (5/5, disjoint) | 0.87 (1/5) | 0.13 (0/5, disjoint) |
| write 64k direct x1 (MB/s) | 4330 | 616.4 | 2818 | 4.31 (5/5, disjoint) | 0.77 (0/5) | 0.17 (0/5, disjoint) |
| write 256k direct x1 (MB/s) | 5478 | 1754 | 1845 | 1.05 (4/5) | 0.38 (0/5, disjoint) | 0.36 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 6354 | 4881 | 3640 | 1.04 (3/5) | 0.59 (0/5, disjoint) | 0.68 (0/5, disjoint) |
