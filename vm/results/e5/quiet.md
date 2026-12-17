
**Rate, median (min-max), runs with host other < 5.0%; ratio of medians, "win"/"loss" only when the spreads are disjoint**

| workload | `io_uring zc` | `io_uring` | `libfuse bufpool` | io_uring zc / io_uring | io_uring zc / libfuse bufpool |
|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 581 (567-728) n=4 | 587 (575-685) n=6 | 168 (156-180) n=6 | 0.99x overlap | 3.47x win |
| read 4k direct x4 (MB/s) | 1379 (1359-1457) n=4 | 1418 (1370-1439) n=5 | 524 (452-544) n=6 | 0.97x overlap | 2.63x win |
| read 4k buffered x1 (MB/s) | 1694 (1547-1814) n=5 | 1393 (1303-1407) n=6 | 1320 (739-1346) n=4 | 1.22x win | 1.28x win |
| read 4k buffered x4 (MB/s) | 2837 (2569-2958) n=6 | 2556 (2097-2638) n=5 | 2691 (2242-2818) n=5 | 1.11x overlap | 1.05x overlap |
| write 4k direct x1 (MB/s) | 251 (230-258) n=6 | 577 (551-591) n=6 | 154 (145-172) n=6 | 0.43x loss | 1.62x win |
| write 4k direct x4 (MB/s) | 815 (759-888) n=5 | 1176 (1105-1268) n=6 | 339 (314-376) n=6 | 0.69x loss | 2.40x win |
| write 4k buffered x1 (MB/s) | 236 (225-244) n=6 | 506 (478-536) n=6 | 570 (555-587) n=5 | 0.47x loss | 0.41x loss |
| write 4k buffered x4 (MB/s) | 185 (175-187) n=5 | 354 (348-362) n=6 | 373 (332-387) n=6 | 0.52x loss | 0.50x loss |
| read 128k direct x1 (MB/s) | 4312 (3442-4794) n=5 | 3294 (2698-3652) n=5 | 2007 (1657-2069) n=5 | 1.31x overlap | 2.15x win |
| read 128k direct x4 (MB/s) | 4130 (3992-4347) n=3 | 3821 (3677-3876) n=3 | 5521 (5342-5932) n=4 | 1.08x win | 0.75x loss |
| read 128k buffered x1 (MB/s) | 2214 (2209-2397) n=3 | 1712 (1540-1799) n=6 | 1673 (1475-1754) n=6 | 1.29x win | 1.32x win |
| read 128k buffered x4 (MB/s) | 2830 (2632-3167) n=6 | 2575 (2260-2739) n=5 | 3018 (2645-3158) n=6 | 1.10x overlap | 0.94x overlap |
| write 128k direct x1 (MB/s) | 3008 (2712-3186) n=5 | 3768 (3420-3919) n=5 | 2030 (1563-2413) n=4 | 0.80x loss | 1.48x win |
| write 128k direct x4 (MB/s) | 5396 (5041-6279) n=5 | 5555 (5212-6279) n=4 | 3581 (3335-3741) n=4 | 0.97x overlap | 1.51x win |
| write 128k buffered x1 (MB/s) | 2015 (1959-2057) n=4 | 2300 (2089-2424) n=6 | 2491 (1985-2509) n=6 | 0.88x loss | 0.81x overlap |
| write 128k buffered x4 (MB/s) | 1787 (1699-1799) n=4 | 1911 (1259-1921) n=6 | 2030 (1740-2118) n=5 | 0.94x overlap | 0.88x overlap |
| read 1M direct x1 (MB/s) | 5711 (5289-6066) n=5 | 3656 (3355-4022) n=6 | 3387 (3094-3520) n=5 | 1.56x win | 1.69x win |
| read 1M direct x4 (MB/s) | 5018 (4455-5212) n=6 | 4162 (4098-4295) n=6 | 6108 (5742-6753) n=6 | 1.21x win | 0.82x loss |
| read 1M buffered x1 (MB/s) | 2273 (2246-2329) n=4 | 1632 (1240-1775) n=6 | 1694 (1508-1712) n=5 | 1.39x win | 1.34x win |
| read 1M buffered x4 (MB/s) | 3299 (2563-3314) n=4 | 2429 (2174-2612) n=5 | 2632 (2413-2664) n=5 | 1.36x overlap | 1.25x overlap |
| write 1M direct x1 (MB/s) | 4180 (3335-4401) n=4 | 3716 (3077-3890) n=4 | 3255 (3068-3442) n=2 | 1.12x overlap | 1.28x overlap |
| write 1M direct x4 (MB/s) | 5195 (4569-5742) n=6 | 4751 (3077-5369) n=5 | 4156 (4052-4295) n=4 | 1.09x overlap | 1.25x win |
| write 1M buffered x1 (MB/s) | 2026 (1743-2182) n=3 | 1869 (1724-2014) n=2 | 2191 (2191-2191) n=1 | 1.08x overlap | 0.92x loss |
| write 1M buffered x4 (MB/s) | 2122 (2045-2191) n=3 | 1781 (1306-1874) n=5 | 1886 (1842-1911) n=4 | 1.19x win | 1.13x win |
| randread 4k direct QD1 (ops/s) | 52293 (52033-63259) n=5 | 57475 (49322-63137) n=6 | 41185 (39767-41276) n=4 | 0.91x overlap | 1.27x win |
| stat (lookup+getattr) x1 (ops/s) | 121306 (112577-122783) n=5 | 114147 (112502-122805) n=6 | 78701 (72644-82020) n=6 | 1.06x overlap | 1.54x win |
| stat (lookup+getattr) x8 (ops/s) | 287730 (285973-289854) n=4 | 283637 (272961-305290) n=6 | 198126 (190817-207189) n=6 | 1.01x overlap | 1.45x win |
| pread 4k x1 (ops/s) | 136054 (37971-141568) n=4 | 127264 (105746-144259) n=6 | 134695 (120065-149058) n=4 | 1.07x overlap | 1.01x overlap |
| pread 4k direct x8 (ops/s) | 467262 (418016-481752) n=6 | 419050 (399806-484655) n=6 | 129044 (125994-131778) n=5 | 1.12x overlap | 3.62x win |

**Server CPU per GiB or per op, runs with host other < 5.0%; "win" = less CPU**

| workload | `io_uring zc` | `io_uring` | `libfuse bufpool` | io_uring zc / io_uring | io_uring zc / libfuse bufpool |
|---|---|---|---|---|---|
| read 4k direct x1 (s/GiB) | 1.100 (0.877-1.122) n=4 | 1.072 (0.923-1.099) n=6 | 2.852 (2.639-3.076) n=6 | 1.03x overlap | 0.39x win |
| read 4k direct x4 (s/GiB) | 1.646 (1.535-1.651) n=4 | 1.558 (1.554-1.645) n=5 | 2.730 (2.607-3.136) n=6 | 1.06x overlap | 0.60x win |
| read 4k buffered x1 (s/GiB) | 0.231 (0.223-0.269) n=5 | 0.392 (0.378-0.400) n=6 | 0.336 (0.333-0.688) n=4 | 0.59x win | 0.69x win |
| read 4k buffered x4 (s/GiB) | 0.426 (0.394-0.487) n=6 | 0.539 (0.510-0.651) n=5 | 0.393 (0.371-0.461) n=5 | 0.79x win | 1.09x overlap |
| write 4k direct x1 (s/GiB) | 2.847 (2.778-3.081) n=6 | 1.141 (1.111-1.205) n=6 | 3.083 (2.679-3.304) n=6 | 2.49x loss | 0.92x overlap |
| write 4k direct x4 (s/GiB) | 3.178 (3.167-3.361) n=5 | 1.760 (1.706-1.903) n=6 | 3.535 (3.349-3.825) n=6 | 1.81x loss | 0.90x overlap |
| write 4k buffered x1 (s/GiB) | 2.871 (2.791-3.019) n=6 | 1.216 (1.155-1.301) n=6 | 1.037 (1.004-1.070) n=5 | 2.36x loss | 2.77x loss |
| write 4k buffered x4 (s/GiB) | 3.378 (3.322-3.586) n=5 | 1.564 (1.521-1.587) n=6 | 1.369 (1.323-1.544) n=6 | 2.16x loss | 2.47x loss |
| read 128k direct x1 (s/GiB) | 0.202 (0.178-0.247) n=5 | 0.278 (0.248-0.337) n=5 | 0.235 (0.227-0.289) n=5 | 0.73x win | 0.86x overlap |
| read 128k direct x4 (s/GiB) | 0.379 (0.354-0.381) n=3 | 0.450 (0.441-0.473) n=3 | 0.175 (0.160-0.182) n=4 | 0.84x win | 2.16x loss |
| read 128k buffered x1 (s/GiB) | 0.224 (0.211-0.228) n=3 | 0.347 (0.339-0.380) n=6 | 0.319 (0.305-0.352) n=6 | 0.65x win | 0.70x win |
| read 128k buffered x4 (s/GiB) | 0.496 (0.422-0.528) n=6 | 0.582 (0.528-0.681) n=5 | 0.383 (0.380-0.449) n=6 | 0.85x win | 1.30x overlap |
| write 128k direct x1 (s/GiB) | 0.268 (0.250-0.291) n=5 | 0.241 (0.229-0.260) n=5 | 0.188 (0.154-0.252) n=4 | 1.11x overlap | 1.42x overlap |
| write 128k direct x4 (s/GiB) | 0.438 (0.388-0.476) n=5 | 0.391 (0.379-0.499) n=4 | 0.191 (0.184-0.208) n=4 | 1.12x overlap | 2.29x loss |
| write 128k buffered x1 (s/GiB) | 0.239 (0.233-0.244) n=4 | 0.230 (0.219-0.261) n=6 | 0.202 (0.201-0.255) n=6 | 1.04x overlap | 1.18x overlap |
| write 128k buffered x4 (s/GiB) | 0.269 (0.267-0.281) n=4 | 0.269 (0.266-0.413) n=6 | 0.240 (0.230-0.280) n=5 | 1.00x overlap | 1.12x overlap |
| read 1M direct x1 (s/GiB) | 0.161 (0.149-0.173) n=5 | 0.264 (0.241-0.286) n=6 | 0.117 (0.113-0.133) n=5 | 0.61x win | 1.37x loss |
| read 1M direct x4 (s/GiB) | 0.233 (0.214-0.289) n=6 | 0.414 (0.402-0.439) n=6 | 0.121 (0.106-0.141) n=6 | 0.56x win | 1.93x loss |
| read 1M buffered x1 (s/GiB) | 0.201 (0.197-0.207) n=4 | 0.379 (0.353-0.528) n=6 | 0.330 (0.309-0.347) n=5 | 0.53x win | 0.61x win |
| read 1M buffered x4 (s/GiB) | 0.375 (0.348-0.459) n=4 | 0.636 (0.592-0.749) n=5 | 0.535 (0.516-0.591) n=5 | 0.59x win | 0.70x win |
| write 1M direct x1 (s/GiB) | 0.204 (0.197-0.252) n=4 | 0.253 (0.240-0.301) n=4 | 0.110 (0.108-0.112) n=2 | 0.80x overlap | 1.85x loss |
| write 1M direct x4 (s/GiB) | 0.450 (0.366-0.546) n=6 | 0.471 (0.419-0.825) n=5 | 0.167 (0.153-0.179) n=4 | 0.96x overlap | 2.69x loss |
| write 1M buffered x1 (s/GiB) | 0.207 (0.205-0.255) n=3 | 0.307 (0.279-0.334) n=2 | 0.248 (0.248-0.248) n=1 | 0.68x win | 0.83x overlap |
| write 1M buffered x4 (s/GiB) | 0.212 (0.211-0.214) n=3 | 0.297 (0.290-0.408) n=5 | 0.275 (0.272-0.281) n=4 | 0.71x win | 0.77x win |
| randread 4k direct QD1 (us/op) | 10.371 (8.621-10.515) n=5 | 9.409 (8.445-10.922) n=6 | 10.485 (10.351-10.905) n=4 | 1.10x overlap | 0.99x overlap |
| stat (lookup+getattr) x1 (us/op) | 4.687 (4.637-5.100) n=5 | 4.976 (4.630-5.099) n=6 | 7.592 (7.467-8.219) n=6 | 0.94x overlap | 0.62x win |
| stat (lookup+getattr) x8 (us/op) | 7.947 (7.743-7.980) n=4 | 8.041 (7.498-8.347) n=6 | 11.766 (11.316-12.153) n=6 | 0.99x overlap | 0.68x win |
| pread 4k x1 (us/op) | 4.052 (3.968-13.098) n=4 | 4.308 (3.887-5.263) n=6 | 3.929 (3.488-4.372) n=4 | 0.94x overlap | 1.03x overlap |
| pread 4k direct x8 (us/op) | 5.237 (5.032-5.656) n=6 | 5.763 (5.061-6.162) n=6 | 10.248 (10.029-10.462) n=5 | 0.91x overlap | 0.51x win |

**Server RSS (VmRSS) after the run, runs with host other < 5.0%; "win" = less memory**

| workload | `io_uring zc` | `io_uring` | `libfuse bufpool` | io_uring zc / io_uring | io_uring zc / libfuse bufpool |
|---|---|---|---|---|---|
| read 4k direct x1 (MiB) | 1.8 (1.8-2.1) n=4 | 25.6 (2.5-26.4) n=6 | 33.8 (33.8-34.2) n=6 | 0.07x win | 0.05x win |
| read 4k direct x4 (MiB) | 1.8 (1.7-1.8) n=4 | 25.6 (2.4-25.6) n=5 | 33.8 (33.8-33.9) n=6 | 0.07x win | 0.05x win |
| read 4k buffered x1 (MiB) | 1.8 (1.7-1.8) n=5 | 25.6 (4.4-26.4) n=6 | 33.8 (33.8-33.8) n=4 | 0.07x win | 0.05x win |
| read 4k buffered x4 (MiB) | 1.8 (1.7-1.8) n=6 | 25.6 (7.1-26.4) n=5 | 33.8 (33.8-33.8) n=5 | 0.07x win | 0.05x win |
| write 4k direct x1 (MiB) | 1.8 (1.7-1.8) n=6 | 25.6 (7.1-26.4) n=6 | 33.8 (33.8-34.2) n=6 | 0.07x win | 0.05x win |
| write 4k direct x4 (MiB) | 1.8 (1.7-1.8) n=5 | 25.6 (7.1-26.4) n=6 | 33.8 (33.8-33.8) n=6 | 0.07x win | 0.05x win |
| write 4k buffered x1 (MiB) | 1.8 (1.8-2.1) n=6 | 25.6 (7.5-26.4) n=6 | 33.9 (33.9-34.3) n=5 | 0.07x win | 0.05x win |
| write 4k buffered x4 (MiB) | 1.8 (1.7-1.8) n=5 | 25.6 (7.1-26.4) n=6 | 33.9 (33.9-33.9) n=6 | 0.07x win | 0.05x win |
| read 128k direct x1 (MiB) | 1.8 (1.7-1.8) n=5 | 25.6 (7.1-25.6) n=5 | 33.8 (33.8-33.8) n=5 | 0.07x win | 0.05x win |
| read 128k direct x4 (MiB) | 1.8 (1.8-1.8) n=3 | 25.6 (7.1-26.4) n=3 | 33.8 (33.8-33.8) n=4 | 0.07x win | 0.05x win |
| read 128k buffered x1 (MiB) | 1.8 (1.7-1.8) n=3 | 25.6 (7.1-26.4) n=6 | 33.8 (33.8-33.8) n=6 | 0.07x win | 0.05x win |
| read 128k buffered x4 (MiB) | 1.8 (1.7-1.8) n=6 | 25.6 (8.1-26.4) n=5 | 33.8 (33.8-33.8) n=6 | 0.07x win | 0.05x win |
| write 128k direct x1 (MiB) | 1.8 (1.7-1.8) n=5 | 25.6 (8.1-26.4) n=5 | 33.8 (33.8-33.8) n=4 | 0.07x win | 0.05x win |
| write 128k direct x4 (MiB) | 1.8 (1.7-1.8) n=5 | 24.9 (8.1-26.4) n=4 | 33.8 (33.8-33.8) n=4 | 0.07x win | 0.05x win |
| write 128k buffered x1 (MiB) | 1.8 (1.8-1.8) n=4 | 25.6 (8.1-26.4) n=6 | 33.9 (33.9-33.9) n=6 | 0.07x win | 0.05x win |
| write 128k buffered x4 (MiB) | 1.8 (1.7-1.8) n=4 | 25.6 (8.1-26.4) n=6 | 33.9 (33.9-33.9) n=5 | 0.07x win | 0.05x win |
| read 1M direct x1 (MiB) | 1.8 (1.7-1.8) n=5 | 25.6 (10.4-26.4) n=6 | 33.8 (33.8-33.8) n=5 | 0.07x win | 0.05x win |
| read 1M direct x4 (MiB) | 1.8 (1.7-1.8) n=6 | 25.6 (17.9-26.4) n=6 | 33.8 (33.8-33.8) n=6 | 0.07x win | 0.05x win |
| read 1M buffered x1 (MiB) | 1.8 (1.7-1.8) n=4 | 25.6 (17.9-26.4) n=6 | 33.8 (33.8-33.8) n=5 | 0.07x win | 0.05x win |
| read 1M buffered x4 (MiB) | 1.8 (1.8-1.8) n=4 | 25.6 (24.0-26.4) n=5 | 33.8 (33.8-33.8) n=5 | 0.07x win | 0.05x win |
| write 1M direct x1 (MiB) | 1.8 (1.7-1.8) n=4 | 26.0 (23.9-26.4) n=4 | 33.8 (33.8-33.8) n=2 | 0.07x win | 0.05x win |
| write 1M direct x4 (MiB) | 1.8 (1.7-1.8) n=6 | 25.6 (23.9-26.4) n=5 | 33.8 (33.8-33.8) n=4 | 0.07x win | 0.05x win |
| write 1M buffered x1 (MiB) | 1.8 (1.7-1.8) n=3 | 26.0 (25.6-26.4) n=2 | 33.9 (33.9-33.9) n=1 | 0.07x win | 0.05x win |
| write 1M buffered x4 (MiB) | 1.8 (1.7-1.8) n=3 | 25.6 (23.9-26.4) n=5 | 33.9 (33.9-33.9) n=4 | 0.07x win | 0.05x win |
| randread 4k direct QD1 (MiB) | 1.8 (1.7-1.8) n=5 | 25.6 (23.9-26.4) n=6 | 33.8 (33.8-33.8) n=4 | 0.07x win | 0.05x win |
| stat (lookup+getattr) x1 (MiB) | 1.8 (1.8-1.8) n=5 | 25.6 (23.8-26.4) n=6 | 33.6 (33.5-33.8) n=6 | 0.07x win | 0.05x win |
| stat (lookup+getattr) x8 (MiB) | 1.8 (1.8-1.8) n=4 | 25.6 (23.8-26.4) n=6 | 33.6 (33.5-33.8) n=6 | 0.07x win | 0.05x win |
| pread 4k x1 (MiB) | 1.8 (1.8-1.8) n=4 | 25.7 (23.9-26.5) n=6 | 33.8 (33.8-33.9) n=4 | 0.07x win | 0.05x win |
| pread 4k direct x8 (MiB) | 1.8 (1.8-1.8) n=6 | 25.7 (23.9-26.5) n=6 | 33.8 (33.8-33.9) n=5 | 0.07x win | 0.05x win |

**Server private memory (RssAnon) after the run, runs with host other < 5.0%; "win" = less memory**

| workload | `io_uring zc` | `io_uring` | `libfuse bufpool` | io_uring zc / io_uring | io_uring zc / libfuse bufpool |
|---|---|---|---|---|---|
| read 4k direct x1 (MiB) | 0.6 (0.5-0.6) n=4 | 23.8 (0.5-24.5) n=6 | 32.5 (32.5-32.5) n=6 | 0.02x overlap | 0.02x win |
| read 4k direct x4 (MiB) | 0.6 (0.5-0.6) n=4 | 23.8 (0.6-23.8) n=5 | 32.5 (32.5-32.5) n=6 | 0.02x overlap | 0.02x win |
| read 4k buffered x1 (MiB) | 0.6 (0.5-0.6) n=5 | 23.8 (2.5-24.5) n=6 | 32.5 (32.5-32.5) n=4 | 0.02x win | 0.02x win |
| read 4k buffered x4 (MiB) | 0.6 (0.5-0.6) n=6 | 23.8 (5.3-24.5) n=5 | 32.5 (32.5-32.5) n=5 | 0.02x win | 0.02x win |
| write 4k direct x1 (MiB) | 0.6 (0.5-0.6) n=6 | 23.8 (5.3-24.5) n=6 | 32.5 (32.5-32.5) n=6 | 0.02x win | 0.02x win |
| write 4k direct x4 (MiB) | 0.6 (0.6-0.6) n=5 | 23.8 (5.3-24.5) n=6 | 32.5 (32.5-32.5) n=6 | 0.02x win | 0.02x win |
| write 4k buffered x1 (MiB) | 0.6 (0.6-0.6) n=6 | 23.8 (5.3-24.5) n=6 | 32.5 (32.5-32.5) n=5 | 0.02x win | 0.02x win |
| write 4k buffered x4 (MiB) | 0.6 (0.6-0.6) n=5 | 23.8 (5.3-24.5) n=6 | 32.5 (32.5-32.5) n=6 | 0.02x win | 0.02x win |
| read 128k direct x1 (MiB) | 0.6 (0.6-0.6) n=5 | 23.8 (5.3-23.8) n=5 | 32.5 (32.5-32.5) n=5 | 0.02x win | 0.02x win |
| read 128k direct x4 (MiB) | 0.6 (0.6-0.6) n=3 | 23.8 (5.3-24.5) n=3 | 32.5 (32.5-32.5) n=4 | 0.02x win | 0.02x win |
| read 128k buffered x1 (MiB) | 0.6 (0.6-0.6) n=3 | 23.8 (5.3-24.5) n=6 | 32.5 (32.5-32.5) n=6 | 0.02x win | 0.02x win |
| read 128k buffered x4 (MiB) | 0.6 (0.6-0.6) n=6 | 23.8 (6.3-24.5) n=5 | 32.5 (32.5-32.5) n=6 | 0.02x win | 0.02x win |
| write 128k direct x1 (MiB) | 0.6 (0.6-0.6) n=5 | 23.8 (6.3-24.5) n=5 | 32.5 (32.5-32.5) n=4 | 0.02x win | 0.02x win |
| write 128k direct x4 (MiB) | 0.6 (0.6-0.6) n=5 | 23.0 (6.3-24.5) n=4 | 32.5 (32.5-32.5) n=4 | 0.03x win | 0.02x win |
| write 128k buffered x1 (MiB) | 0.6 (0.6-0.6) n=4 | 23.8 (6.3-24.5) n=6 | 32.5 (32.5-32.5) n=6 | 0.02x win | 0.02x win |
| write 128k buffered x4 (MiB) | 0.6 (0.6-0.6) n=4 | 23.8 (6.3-24.5) n=6 | 32.5 (32.5-32.5) n=5 | 0.02x win | 0.02x win |
| read 1M direct x1 (MiB) | 0.6 (0.6-0.6) n=5 | 23.8 (8.5-24.5) n=6 | 32.5 (32.5-32.5) n=5 | 0.02x win | 0.02x win |
| read 1M direct x4 (MiB) | 0.6 (0.6-0.6) n=6 | 23.8 (16.0-24.5) n=6 | 32.5 (32.5-32.5) n=6 | 0.02x win | 0.02x win |
| read 1M buffered x1 (MiB) | 0.6 (0.6-0.6) n=4 | 23.8 (16.0-24.5) n=6 | 32.5 (32.5-32.5) n=5 | 0.02x win | 0.02x win |
| read 1M buffered x4 (MiB) | 0.6 (0.6-0.6) n=4 | 23.8 (22.0-24.5) n=5 | 32.5 (32.5-32.5) n=5 | 0.02x win | 0.02x win |
| write 1M direct x1 (MiB) | 0.6 (0.6-0.6) n=4 | 24.2 (22.0-24.5) n=4 | 32.5 (32.5-32.5) n=2 | 0.02x win | 0.02x win |
| write 1M direct x4 (MiB) | 0.6 (0.6-0.6) n=6 | 23.8 (22.0-24.5) n=5 | 32.5 (32.5-32.5) n=4 | 0.02x win | 0.02x win |
| write 1M buffered x1 (MiB) | 0.6 (0.6-0.6) n=3 | 24.2 (23.8-24.5) n=2 | 32.5 (32.5-32.5) n=1 | 0.02x win | 0.02x win |
| write 1M buffered x4 (MiB) | 0.6 (0.6-0.6) n=3 | 23.8 (22.0-24.5) n=5 | 32.5 (32.5-32.5) n=4 | 0.02x win | 0.02x win |
| randread 4k direct QD1 (MiB) | 0.6 (0.6-0.6) n=5 | 23.8 (22.0-24.5) n=6 | 32.5 (32.5-32.5) n=4 | 0.02x win | 0.02x win |
| stat (lookup+getattr) x1 (MiB) | 0.6 (0.6-0.6) n=5 | 23.8 (22.0-24.5) n=6 | 32.5 (32.5-32.5) n=6 | 0.02x win | 0.02x win |
| stat (lookup+getattr) x8 (MiB) | 0.6 (0.6-0.6) n=4 | 23.8 (22.0-24.5) n=6 | 32.5 (32.5-32.5) n=6 | 0.02x win | 0.02x win |
| pread 4k x1 (MiB) | 0.6 (0.6-0.6) n=4 | 23.8 (22.0-24.5) n=6 | 32.5 (32.5-32.5) n=4 | 0.02x win | 0.02x win |
| pread 4k direct x8 (MiB) | 0.6 (0.6-0.6) n=6 | 23.8 (22.0-24.5) n=6 | 32.5 (32.5-32.5) n=5 | 0.02x win | 0.02x win |
