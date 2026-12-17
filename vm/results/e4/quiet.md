
**Rate, median (min-max), runs with host other < 5.0%; ratio of medians, "win"/"loss" only when the spreads are disjoint**

| workload | `io_uring zc` | `io_uring` | `libfuse bufpool` | io_uring zc / io_uring | io_uring zc / libfuse bufpool |
|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 283 (261-362) n=5 | 700 (699-842) n=5 | 795 (732-856) n=5 | 0.41x loss | 0.36x loss |
| read 4k direct x4 (MB/s) | 1189 (1073-1591) n=4 | 2054 (1688-2509) n=4 | 2365 (2294-2698) n=3 | 0.58x loss | 0.50x loss |
| read 4k buffered x1 (MB/s) | 2199 (2101-2486) n=6 | 1866 (1506-2057) n=6 | 2049 (1105-2077) n=4 | 1.18x win | 1.07x win |
| read 4k buffered x4 (MB/s) | 6488 (6171-7255) n=6 | 5820 (4815-6391) n=6 | 5696 (5113-6430) n=6 | 1.11x overlap | 1.14x overlap |
| write 4k direct x1 (MB/s) | 663 (602-681) n=6 | 662 (640-692) n=4 | 713 (703-740) n=6 | 1.00x overlap | 0.93x loss |
| write 4k direct x4 (MB/s) | 1785 (1457-1874) n=6 | 1789 (1558-1836) n=6 | 1917 (1874-2148) n=5 | 1.00x overlap | 0.93x overlap |
| write 4k buffered x1 (MB/s) | 593 (537-630) n=6 | 588 (521-624) n=6 | 641 (599-690) n=5 | 1.01x overlap | 0.92x overlap |
| write 4k buffered x4 (MB/s) | 394 (362-402) n=6 | 395 (369-414) n=6 | 429 (413-441) n=6 | 1.00x overlap | 0.92x loss |
| read 128k direct x1 (MB/s) | 4926 (4569-5187) n=6 | 5089 (4815-5238) n=6 | 5900 (5622-6032) n=6 | 0.97x overlap | 0.83x loss |
| read 128k direct x4 (MB/s) | 21281 (18199-21913) n=6 | 17759 (14709-18199) n=6 | 19891 (17044-21054) n=6 | 1.20x overlap | 1.07x overlap |
| read 128k buffered x1 (MB/s) | 2950 (2760-2991) n=5 | 2297 (2174-2329) n=6 | 2438 (1988-2587) n=6 | 1.28x win | 1.21x win |
| read 128k buffered x4 (MB/s) | 8260 (6279-8324) n=5 | 6411 (5622-6927) n=6 | 6839 (6468-7018) n=5 | 1.29x overlap | 1.21x overlap |
| write 128k direct x1 (MB/s) | 4668 (4455-4794) n=5 | 4638 (4419-4903) n=6 | 5065 (4531-5289) n=5 | 1.01x overlap | 0.92x overlap |
| write 128k direct x4 (MB/s) | 8260 (8073-8659) n=6 | 8107 (7895-8324) n=6 | 7925 (7725-8196) n=6 | 1.02x overlap | 1.04x overlap |
| write 128k buffered x1 (MB/s) | 2600 (2370-2619) n=5 | 2569 (2515-2645) n=5 | 2632 (2563-2746) n=5 | 1.01x overlap | 0.99x overlap |
| write 128k buffered x4 (MB/s) | 1996 (1732-2152) n=5 | 2116 (2093-2178) n=4 | 2192 (1956-2275) n=6 | 0.94x overlap | 0.91x overlap |
| read 1M direct x1 (MB/s) | 7280 (5506-7562) n=6 | 5114 (4365-5187) n=4 | 5654 (5289-6171) n=4 | 1.42x win | 1.29x overlap |
| read 1M direct x4 (MB/s) | 23094 (21475-26189) n=6 | 15790 (14510-17044) n=5 | 19523 (18199-19884) n=6 | 1.46x win | 1.18x win |
| read 1M buffered x1 (MB/s) | 2793 (2684-2833) n=4 | 2105 (1924-2135) n=5 | 2352 (1985-2391) n=6 | 1.33x win | 1.19x win |
| read 1M buffered x4 (MB/s) | 6411 (6066-6927) n=6 | 4589 (4437-4668) n=5 | 4474 (4244-4709) n=6 | 1.40x win | 1.43x win |
| write 1M direct x1 (MB/s) | 4419 (4261-4709) n=5 | 4540 (4244-4751) n=6 | 5116 (3808-5263) n=6 | 0.97x overlap | 0.86x overlap |
| write 1M direct x4 (MB/s) | 7983 (7895-8134) n=6 | 7895 (7670-8196) n=5 | 8013 (7838-8134) n=5 | 1.01x overlap | 1.00x overlap |
| write 1M buffered x1 (MB/s) | 2408 (2370-2424) n=5 | 2332 (2178-2391) n=6 | 2474 (2391-2606) n=5 | 1.03x overlap | 0.97x overlap |
| write 1M buffered x4 (MB/s) | 1979 (1858-2053) n=6 | 1970 (1829-2069) n=6 | 2152 (2041-2275) n=5 | 1.00x overlap | 0.92x overlap |
| randread 4k direct QD1 (ops/s) | 64083 (60263-66248) n=6 | 155575 (152676-166546) n=5 | 169563 (159455-179182) n=5 | 0.41x loss | 0.38x loss |
| stat (lookup+getattr) x1 (ops/s) | 120855 (114606-122594) n=6 | 123145 (109940-130710) n=6 | 78950 (75240-83002) n=6 | 0.98x overlap | 1.53x win |
| stat (lookup+getattr) x8 (ops/s) | 284693 (276664-294340) n=4 | 293110 (271888-299175) n=3 | 195253 (190906-204101) n=4 | 0.97x overlap | 1.46x win |
| pread 4k x1 (ops/s) | 58820 (55581-63318) n=6 | 128470 (114282-138082) n=6 | 140160 (119971-147208) n=6 | 0.46x loss | 0.42x loss |
| pread 4k direct x8 (ops/s) | 300103 (291147-316563) n=5 | 429199 (414551-434593) n=4 | 517369 (495569-537910) n=5 | 0.70x loss | 0.58x loss |

**Server CPU per GiB or per op, runs with host other < 5.0%; "win" = less CPU**

| workload | `io_uring zc` | `io_uring` | `libfuse bufpool` | io_uring zc / io_uring | io_uring zc / libfuse bufpool |
|---|---|---|---|---|---|
| read 4k direct x1 (s/GiB) | 2.405 (-2.998-2.624) n=5 | 0.862 (0.726-0.883) n=5 | 0.747 (0.680-0.787) n=5 | 2.79x overlap | 3.22x overlap |
| read 4k direct x4 (s/GiB) | 2.557 (1.939-2.755) n=4 | 1.179 (0.950-1.406) n=4 | 0.950 (0.833-0.976) n=3 | 2.17x loss | 2.69x loss |
| read 4k buffered x1 (s/GiB) | 0.141 (0.128-0.145) n=6 | 0.245 (0.225-0.293) n=6 | 0.208 (0.184-0.210) n=4 | 0.58x win | 0.68x win |
| read 4k buffered x4 (s/GiB) | 0.173 (0.160-0.178) n=6 | 0.290 (0.270-0.331) n=6 | 0.275 (0.261-0.297) n=6 | 0.60x win | 0.63x win |
| write 4k direct x1 (s/GiB) | 0.936 (0.908-1.033) n=6 | 0.931 (0.904-0.959) n=4 | 0.832 (0.813-0.848) n=6 | 1.01x overlap | 1.12x loss |
| write 4k direct x4 (s/GiB) | 1.370 (1.304-1.556) n=6 | 1.341 (1.273-1.514) n=6 | 1.220 (1.084-1.236) n=5 | 1.02x overlap | 1.12x loss |
| write 4k buffered x1 (s/GiB) | 0.969 (0.912-1.069) n=6 | 0.963 (0.914-1.101) n=6 | 0.862 (0.803-0.914) n=5 | 1.01x overlap | 1.12x overlap |
| write 4k buffered x4 (s/GiB) | 1.303 (1.277-1.413) n=6 | 1.292 (1.225-1.379) n=6 | 1.101 (1.073-1.140) n=6 | 1.01x overlap | 1.18x loss |
| read 128k direct x1 (s/GiB) | 0.169 (0.162-0.182) n=6 | 0.175 (0.171-0.186) n=6 | 0.148 (0.143-0.154) n=6 | 0.97x overlap | 1.15x loss |
| read 128k direct x4 (s/GiB) | 0.156 (0.151-0.177) n=6 | 0.198 (0.192-0.222) n=6 | 0.170 (0.165-0.185) n=6 | 0.79x win | 0.91x overlap |
| read 128k buffered x1 (s/GiB) | 0.140 (0.138-0.149) n=5 | 0.244 (0.239-0.257) n=6 | 0.216 (0.204-0.260) n=6 | 0.57x win | 0.65x win |
| read 128k buffered x4 (s/GiB) | 0.178 (0.174-0.215) n=5 | 0.310 (0.295-0.356) n=6 | 0.282 (0.276-0.292) n=5 | 0.57x win | 0.63x win |
| write 128k direct x1 (s/GiB) | 0.195 (0.190-0.203) n=5 | 0.195 (0.186-0.204) n=6 | 0.177 (0.170-0.196) n=5 | 1.00x overlap | 1.10x overlap |
| write 128k direct x4 (s/GiB) | 0.454 (0.424-0.475) n=6 | 0.457 (0.452-0.475) n=6 | 0.471 (0.450-0.482) n=6 | 0.99x overlap | 0.96x overlap |
| write 128k buffered x1 (s/GiB) | 0.201 (0.200-0.220) n=5 | 0.204 (0.198-0.208) n=5 | 0.190 (0.183-0.195) n=5 | 0.99x overlap | 1.06x loss |
| write 128k buffered x4 (s/GiB) | 0.256 (0.235-0.290) n=5 | 0.237 (0.230-0.240) n=4 | 0.219 (0.211-0.243) n=6 | 1.08x overlap | 1.17x overlap |
| read 1M direct x1 (s/GiB) | 0.119 (0.115-0.156) n=6 | 0.189 (0.186-0.220) n=4 | 0.168 (0.154-0.178) n=4 | 0.63x win | 0.71x overlap |
| read 1M direct x4 (s/GiB) | 0.142 (0.132-0.150) n=6 | 0.237 (0.220-0.245) n=5 | 0.188 (0.184-0.195) n=6 | 0.60x win | 0.75x win |
| read 1M buffered x1 (s/GiB) | 0.144 (0.142-0.151) n=4 | 0.275 (0.273-0.303) n=5 | 0.222 (0.218-0.262) n=6 | 0.52x win | 0.65x win |
| read 1M buffered x4 (s/GiB) | 0.205 (0.199-0.210) n=6 | 0.473 (0.466-0.488) n=5 | 0.460 (0.450-0.473) n=6 | 0.43x win | 0.45x win |
| write 1M direct x1 (s/GiB) | 0.210 (0.196-0.218) n=5 | 0.206 (0.197-0.218) n=6 | 0.181 (0.175-0.237) n=6 | 1.02x overlap | 1.16x overlap |
| write 1M direct x4 (s/GiB) | 0.470 (0.459-0.486) n=6 | 0.474 (0.446-0.494) n=5 | 0.454 (0.373-0.481) n=5 | 0.99x overlap | 1.04x overlap |
| write 1M buffered x1 (s/GiB) | 0.233 (0.229-0.234) n=5 | 0.237 (0.232-0.252) n=6 | 0.213 (0.205-0.220) n=5 | 0.98x overlap | 1.09x loss |
| write 1M buffered x4 (s/GiB) | 0.270 (0.261-0.285) n=6 | 0.271 (0.259-0.291) n=6 | 0.240 (0.227-0.246) n=5 | 1.00x overlap | 1.12x loss |
| randread 4k direct QD1 (us/op) | 10.038 (9.772-10.564) n=6 | 3.678 (3.479-3.753) n=5 | 3.276 (3.139-3.475) n=5 | 2.73x loss | 3.06x loss |
| stat (lookup+getattr) x1 (us/op) | 4.668 (4.606-4.971) n=6 | 4.619 (4.335-5.168) n=6 | 7.588 (7.315-7.894) n=6 | 1.01x overlap | 0.62x win |
| stat (lookup+getattr) x8 (us/op) | 8.048 (7.751-8.498) n=4 | 7.984 (7.788-8.640) n=3 | 12.016 (11.636-12.290) n=4 | 1.01x overlap | 0.67x win |
| pread 4k x1 (us/op) | 10.487 (9.793-11.034) n=6 | 4.348 (4.106-4.852) n=6 | 3.779 (3.641-4.447) n=6 | 2.41x loss | 2.78x loss |
| pread 4k direct x8 (us/op) | 9.419 (8.943-9.594) n=5 | 5.691 (5.489-5.743) n=4 | 4.168 (4.065-4.302) n=5 | 1.66x loss | 2.26x loss |

**Server RSS (VmRSS) after the run, runs with host other < 5.0%; "win" = less memory**

| workload | `io_uring zc` | `io_uring` | `libfuse bufpool` | io_uring zc / io_uring | io_uring zc / libfuse bufpool |
|---|---|---|---|---|---|
| read 4k direct x1 (MiB) | 8.1 (2.0-9.1) n=5 | 10.5 (2.7-12.5) n=5 | 33.8 (33.8-34.2) n=5 | 0.76x overlap | 0.24x win |
| read 4k direct x4 (MiB) | 7.9 (1.7-8.2) n=4 | 10.6 (2.4-12.5) n=4 | 33.8 (33.8-33.8) n=3 | 0.75x overlap | 0.23x win |
| read 4k buffered x1 (MiB) | 8.1 (1.7-9.1) n=6 | 10.5 (4.4-12.5) n=6 | 33.8 (33.8-33.9) n=4 | 0.77x overlap | 0.24x win |
| read 4k buffered x4 (MiB) | 8.1 (1.7-9.1) n=6 | 10.5 (4.4-12.5) n=6 | 33.8 (33.8-33.8) n=6 | 0.77x overlap | 0.24x win |
| write 4k direct x1 (MiB) | 8.2 (1.8-9.2) n=6 | 10.5 (10.4-12.5) n=4 | 33.8 (33.8-34.2) n=6 | 0.78x win | 0.24x win |
| write 4k direct x4 (MiB) | 8.2 (1.8-9.2) n=6 | 10.5 (4.4-12.5) n=6 | 33.8 (33.8-33.8) n=5 | 0.78x overlap | 0.24x win |
| write 4k buffered x1 (MiB) | 8.2 (2.1-9.2) n=6 | 10.5 (4.7-12.5) n=6 | 33.9 (33.9-34.3) n=5 | 0.78x overlap | 0.24x win |
| write 4k buffered x4 (MiB) | 8.2 (1.8-9.2) n=6 | 10.5 (4.4-12.5) n=6 | 33.9 (33.9-33.9) n=6 | 0.78x overlap | 0.24x win |
| read 128k direct x1 (MiB) | 8.1 (1.7-9.1) n=6 | 10.5 (4.4-12.5) n=6 | 33.8 (33.8-33.8) n=6 | 0.77x overlap | 0.24x win |
| read 128k direct x4 (MiB) | 8.1 (1.7-9.1) n=6 | 10.5 (4.4-12.5) n=6 | 33.8 (33.8-33.8) n=6 | 0.77x overlap | 0.24x win |
| read 128k buffered x1 (MiB) | 8.1 (1.7-9.1) n=5 | 10.5 (4.4-12.5) n=6 | 33.8 (33.8-33.8) n=6 | 0.77x overlap | 0.24x win |
| read 128k buffered x4 (MiB) | 8.1 (1.7-8.2) n=5 | 10.5 (4.4-12.5) n=6 | 33.8 (33.8-33.8) n=5 | 0.77x overlap | 0.24x win |
| write 128k direct x1 (MiB) | 8.2 (2.0-8.3) n=5 | 10.5 (4.4-12.5) n=6 | 33.8 (33.8-33.8) n=5 | 0.78x overlap | 0.24x win |
| write 128k direct x4 (MiB) | 8.2 (2.5-9.2) n=6 | 10.5 (4.4-12.5) n=6 | 33.8 (33.8-33.8) n=6 | 0.78x overlap | 0.24x win |
| write 128k buffered x1 (MiB) | 8.3 (2.5-9.2) n=5 | 10.5 (4.4-12.5) n=5 | 33.9 (33.9-33.9) n=5 | 0.79x overlap | 0.24x win |
| write 128k buffered x4 (MiB) | 8.3 (2.5-9.2) n=5 | 10.5 (4.4-10.6) n=4 | 33.9 (33.9-33.9) n=6 | 0.79x overlap | 0.24x win |
| read 1M direct x1 (MiB) | 8.1 (2.4-9.1) n=6 | 10.5 (10.4-10.6) n=4 | 33.8 (33.8-33.8) n=4 | 0.77x win | 0.24x win |
| read 1M direct x4 (MiB) | 8.1 (2.4-9.1) n=6 | 10.5 (7.4-12.5) n=5 | 33.8 (33.8-33.8) n=6 | 0.77x overlap | 0.24x win |
| read 1M buffered x1 (MiB) | 8.1 (8.1-9.1) n=4 | 10.5 (10.4-12.5) n=5 | 33.8 (33.8-33.8) n=6 | 0.77x win | 0.24x win |
| read 1M buffered x4 (MiB) | 8.1 (2.4-9.1) n=6 | 10.5 (10.4-12.5) n=5 | 33.8 (33.8-33.8) n=6 | 0.77x win | 0.24x win |
| write 1M direct x1 (MiB) | 8.2 (3.4-9.2) n=5 | 10.5 (10.4-12.5) n=6 | 33.8 (33.8-33.8) n=6 | 0.78x win | 0.24x win |
| write 1M direct x4 (MiB) | 8.2 (7.9-9.2) n=6 | 10.5 (10.4-13.5) n=5 | 33.8 (33.8-33.8) n=5 | 0.78x win | 0.24x win |
| write 1M buffered x1 (MiB) | 8.2 (7.9-9.2) n=5 | 10.5 (10.4-13.5) n=6 | 33.9 (33.9-33.9) n=5 | 0.78x win | 0.24x win |
| write 1M buffered x4 (MiB) | 8.2 (7.9-9.2) n=6 | 10.5 (10.4-13.5) n=6 | 33.9 (33.9-33.9) n=5 | 0.78x win | 0.24x win |
| randread 4k direct QD1 (MiB) | 8.1 (7.8-9.1) n=6 | 10.5 (10.4-13.5) n=5 | 33.8 (33.8-33.8) n=5 | 0.77x win | 0.24x win |
| stat (lookup+getattr) x1 (MiB) | 8.2 (7.8-9.1) n=6 | 10.5 (10.2-13.5) n=6 | 33.5 (33.5-33.8) n=6 | 0.78x win | 0.24x win |
| stat (lookup+getattr) x8 (MiB) | 8.1 (7.8-8.2) n=4 | 10.4 (10.3-13.5) n=3 | 33.7 (33.5-33.8) n=4 | 0.77x win | 0.24x win |
| pread 4k x1 (MiB) | 8.2 (7.9-9.1) n=6 | 10.6 (10.5-13.5) n=6 | 33.8 (33.8-33.8) n=6 | 0.77x win | 0.24x win |
| pread 4k direct x8 (MiB) | 8.3 (7.9-9.1) n=5 | 10.6 (10.5-12.6) n=4 | 33.8 (33.8-33.8) n=5 | 0.78x win | 0.24x win |

**Server private memory (RssAnon) after the run, runs with host other < 5.0%; "win" = less memory**

| workload | `io_uring zc` | `io_uring` | `libfuse bufpool` | io_uring zc / io_uring | io_uring zc / libfuse bufpool |
|---|---|---|---|---|---|
| read 4k direct x1 (MiB) | 6.9 (0.5-7.9) n=5 | 8.7 (0.5-10.7) n=5 | 32.5 (32.5-32.5) n=5 | 0.80x overlap | 0.21x win |
| read 4k direct x4 (MiB) | 6.8 (0.5-7.1) n=4 | 8.7 (0.5-10.7) n=4 | 32.5 (32.5-32.5) n=3 | 0.78x overlap | 0.21x win |
| read 4k buffered x1 (MiB) | 6.9 (0.5-7.9) n=6 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=4 | 0.80x overlap | 0.21x win |
| read 4k buffered x4 (MiB) | 6.9 (0.5-7.9) n=6 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=6 | 0.80x overlap | 0.21x win |
| write 4k direct x1 (MiB) | 6.9 (0.5-7.9) n=6 | 8.7 (8.6-10.7) n=4 | 32.5 (32.5-32.5) n=6 | 0.80x win | 0.21x win |
| write 4k direct x4 (MiB) | 6.9 (0.5-7.9) n=6 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=5 | 0.80x overlap | 0.21x win |
| write 4k buffered x1 (MiB) | 6.9 (0.5-7.9) n=6 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=5 | 0.80x overlap | 0.21x win |
| write 4k buffered x4 (MiB) | 6.9 (0.5-7.9) n=6 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=6 | 0.80x overlap | 0.21x win |
| read 128k direct x1 (MiB) | 6.9 (0.5-7.9) n=6 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=6 | 0.80x overlap | 0.21x win |
| read 128k direct x4 (MiB) | 6.9 (0.5-7.9) n=6 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=6 | 0.80x overlap | 0.21x win |
| read 128k buffered x1 (MiB) | 6.9 (0.5-7.9) n=5 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=6 | 0.80x overlap | 0.21x win |
| read 128k buffered x4 (MiB) | 6.9 (0.5-7.1) n=5 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=5 | 0.80x overlap | 0.21x win |
| write 128k direct x1 (MiB) | 6.9 (0.8-7.1) n=5 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=5 | 0.80x overlap | 0.21x win |
| write 128k direct x4 (MiB) | 7.0 (1.3-7.9) n=6 | 8.7 (2.5-10.7) n=6 | 32.5 (32.5-32.5) n=6 | 0.80x overlap | 0.21x win |
| write 128k buffered x1 (MiB) | 7.1 (1.3-7.9) n=5 | 8.7 (2.5-10.7) n=5 | 32.5 (32.5-32.5) n=5 | 0.81x overlap | 0.22x win |
| write 128k buffered x4 (MiB) | 7.1 (1.3-7.9) n=5 | 8.6 (2.5-8.7) n=4 | 32.5 (32.5-32.5) n=6 | 0.82x overlap | 0.22x win |
| read 1M direct x1 (MiB) | 7.0 (1.3-7.9) n=6 | 8.7 (8.6-8.7) n=4 | 32.5 (32.5-32.5) n=4 | 0.80x win | 0.21x win |
| read 1M direct x4 (MiB) | 7.0 (1.3-7.9) n=6 | 8.7 (5.5-10.7) n=5 | 32.5 (32.5-32.5) n=6 | 0.80x overlap | 0.21x win |
| read 1M buffered x1 (MiB) | 7.0 (6.9-7.9) n=4 | 8.7 (8.5-10.7) n=5 | 32.5 (32.5-32.5) n=6 | 0.80x win | 0.21x win |
| read 1M buffered x4 (MiB) | 7.0 (1.3-7.9) n=6 | 8.7 (8.5-10.7) n=5 | 32.5 (32.5-32.5) n=6 | 0.80x win | 0.21x win |
| write 1M direct x1 (MiB) | 6.9 (2.2-7.9) n=5 | 8.7 (8.5-10.7) n=6 | 32.5 (32.5-32.5) n=6 | 0.80x win | 0.21x win |
| write 1M direct x4 (MiB) | 7.0 (6.6-7.9) n=6 | 8.7 (8.5-11.6) n=5 | 32.5 (32.5-32.5) n=5 | 0.80x win | 0.21x win |
| write 1M buffered x1 (MiB) | 6.9 (6.6-7.9) n=5 | 8.7 (8.5-11.6) n=6 | 32.5 (32.5-32.5) n=5 | 0.80x win | 0.21x win |
| write 1M buffered x4 (MiB) | 7.0 (6.6-7.9) n=6 | 8.7 (8.5-11.6) n=6 | 32.5 (32.5-32.5) n=5 | 0.80x win | 0.21x win |
| randread 4k direct QD1 (MiB) | 7.0 (6.6-7.9) n=6 | 8.7 (8.6-11.6) n=5 | 32.5 (32.5-32.5) n=5 | 0.80x win | 0.21x win |
| stat (lookup+getattr) x1 (MiB) | 7.0 (6.6-7.9) n=6 | 8.7 (8.5-11.6) n=6 | 32.5 (32.5-32.5) n=6 | 0.80x win | 0.21x win |
| stat (lookup+getattr) x8 (MiB) | 6.9 (6.7-7.1) n=4 | 8.7 (8.6-11.6) n=3 | 32.5 (32.5-32.5) n=4 | 0.80x win | 0.21x win |
| pread 4k x1 (MiB) | 7.0 (6.7-7.9) n=6 | 8.7 (8.6-11.6) n=6 | 32.5 (32.5-32.5) n=6 | 0.80x win | 0.22x win |
| pread 4k direct x8 (MiB) | 7.1 (6.7-7.9) n=5 | 8.7 (8.6-10.7) n=4 | 32.5 (32.5-32.5) n=5 | 0.81x win | 0.22x win |
