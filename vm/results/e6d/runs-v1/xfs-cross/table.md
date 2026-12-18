| workload | io_uring | io_uring zc | io_uring zc adaptive | io_uring zc adaptive / io_uring zc | io_uring zc adaptive / io_uring | io_uring zc / io_uring |
|---|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 696.3 | 656.3 | 647.6 | 1.00 (3/5) | 0.90 (0/5) | 0.95 (0/5, disjoint) |
| read 16k direct x1 (MB/s) | 2275 | 2101 | 2165 | 1.00 (2/5) | 0.94 (1/5) | 0.95 (0/5) |
| read 64k direct x1 (MB/s) | 4730 | 5316 | 5681 | 1.07 (4/5) | 1.17 (4/5) | 1.13 (5/5) |
| read 256k direct x1 (MB/s) | 6468 | 8730 | 8730 | 1.00 (1/5) | 1.37 (5/5, disjoint) | 1.34 (5/5, disjoint) |
| read 1M direct x1 (MB/s) | 6587 | 1.193e+04 | 1.249e+04 | 1.03 (3/5) | 1.86 (5/5, disjoint) | 1.85 (5/5, disjoint) |
| write 4k direct x1 (MB/s) | 606.3 | 491.2 | 481.7 | 0.96 (2/5) | 0.78 (0/5, disjoint) | 0.78 (0/5, disjoint) |
| write 16k direct x1 (MB/s) | 2069 | 1726 | 1610 | 0.87 (0/5) | 0.78 (0/5, disjoint) | 0.88 (0/5) |
| write 64k direct x1 (MB/s) | 5162 | 4493 | 4419 | 0.95 (2/5) | 0.85 (0/5, disjoint) | 0.90 (0/5, disjoint) |
| write 256k direct x1 (MB/s) | 7670 | 7725 | 7954 | 1.03 (4/5) | 1.03 (4/5) | 1.00 (2/5) |
| write 1M direct x1 (MB/s) | 8196 | 1.063e+04 | 1.004e+04 | 1.00 (0/5) | 1.27 (5/5, disjoint) | 1.30 (5/5, disjoint) |
