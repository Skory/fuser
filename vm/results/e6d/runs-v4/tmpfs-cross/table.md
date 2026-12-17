| workload | io_uring | io_uring zc | io_uring zc adaptive (B) | io_uring zc adaptive | io_uring zc adaptive (B) / io_uring zc adaptive | io_uring zc adaptive (B) / io_uring zc | io_uring zc adaptive (B) / io_uring |
|---|---|---|---|---|---|---|---|
| write 256k direct x1 (MB/s) | 5138 | 2446 | 3452 | 2457 | 1.43 (5/5, disjoint) | 1.48 (5/5, disjoint) | 0.68 (0/5, disjoint) |
| write 1M direct x1 (MB/s) | 5592 | 5535 | 4881 | 4531 | 1.01 (4/5) | 0.88 (1/5) | 0.87 (0/5, disjoint) |
