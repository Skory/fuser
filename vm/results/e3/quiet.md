
**Rate, median (min-max), runs with host other < 5.0%; ratio of medians, "win"/"loss" only when the spreads are disjoint**

| workload | `io_uring` | `io_uring reg` | io_uring reg / io_uring |
|---|---|---|---|
| read 4k direct x1 (MB/s) | 741 (666-866) n=7 | 711 (648-764) n=7 | 0.96x overlap |
| read 4k direct x4 (MB/s) | 2057 (1817-2275) n=7 | 2120 (1871-2350) n=8 | 1.03x overlap |
| read 4k buffered x1 (MB/s) | 1787 (1652-1924) n=7 | 1757 (1680-2022) n=8 | 0.98x overlap |
| read 4k buffered x4 (MB/s) | 5681 (5212-5836) n=7 | 5622 (5018-6243) n=8 | 0.99x overlap |
| write 4k direct x1 (MB/s) | 689 (615-712) n=8 | 687 (611-701) n=6 | 1.00x overlap |
| write 4k direct x4 (MB/s) | 1841 (1726-2089) n=6 | 1864 (1787-2182) n=7 | 1.01x overlap |
| write 4k buffered x1 (MB/s) | 590 (574-634) n=8 | 604 (543-647) n=8 | 1.02x overlap |
| write 4k buffered x4 (MB/s) | 381 (370-400) n=7 | 399 (371-417) n=7 | 1.05x overlap |
| read 128k direct x1 (MB/s) | 4794 (4648-5089) n=7 | 5162 (4794-5478) n=7 | 1.08x overlap |
| read 128k direct x4 (MB/s) | 17181 (16519-17602) n=8 | 17749 (15562-19523) n=8 | 1.03x overlap |
| read 128k buffered x1 (MB/s) | 2258 (1874-2344) n=8 | 2309 (2191-2429) n=7 | 1.02x overlap |
| read 128k buffered x4 (MB/s) | 6669 (6316-6796) n=6 | 6711 (5999-7018) n=7 | 1.01x overlap |
| write 128k direct x1 (MB/s) | 4668 (4474-4903) n=7 | 4804 (4244-5138) n=8 | 1.03x overlap |
| write 128k direct x4 (MB/s) | 8196 (7781-8522) n=7 | 8134 (7895-8590) n=7 | 0.99x overlap |
| write 128k buffered x1 (MB/s) | 2622 (2532-2671) n=6 | 2715 (2550-2789) n=8 | 1.04x overlap |
| write 128k buffered x4 (MB/s) | 2133 (2034-2178) n=8 | 2232 (2148-2299) n=8 | 1.05x overlap |
| read 1M direct x1 (MB/s) | 4772 (4474-5018) n=7 | 4925 (4608-5396) n=7 | 1.03x overlap |
| read 1M direct x4 (MB/s) | 16519 (14128-17602) n=8 | 16777 (12632-17896) n=8 | 1.02x overlap |
| read 1M buffered x1 (MB/s) | 2073 (1942-2139) n=7 | 2198 (1799-2251) n=8 | 1.06x overlap |
| read 1M buffered x4 (MB/s) | 4455 (3615-4589) n=7 | 4668 (4437-4751) n=7 | 1.05x overlap |
| write 1M direct x1 (MB/s) | 4455 (4178-4668) n=8 | 4872 (4668-5342) n=8 | 1.09x overlap |
| write 1M direct x4 (MB/s) | 7983 (7354-8324) n=8 | 8196 (7838-8260) n=8 | 1.03x overlap |
| write 1M buffered x1 (MB/s) | 2352 (2000-2397) n=8 | 2466 (2418-2606) n=8 | 1.05x win |
| write 1M buffered x4 (MB/s) | 2003 (1974-2061) n=7 | 2061 (1988-2187) n=8 | 1.03x overlap |
| randread 4k direct QD1 (ops/s) | 161918 (157538-167397) n=8 | 164560 (152144-168690) n=8 | 1.02x overlap |
| stat (lookup+getattr) x1 (ops/s) | 121893 (107094-128304) n=8 | 121702 (118286-126629) n=7 | 1.00x overlap |
| stat (lookup+getattr) x8 (ops/s) | 294483 (274818-304760) n=7 | 298145 (278836-307503) n=8 | 1.01x overlap |
| pread 4k x1 (ops/s) | 130312 (119118-142105) n=8 | 135616 (116045-141936) n=7 | 1.04x overlap |
| pread 4k direct x8 (ops/s) | 437844 (420756-465182) n=8 | 442278 (411726-514044) n=8 | 1.01x overlap |

**Server CPU per GiB or per op, runs with host other < 5.0%; "win" = less CPU**

| workload | `io_uring` | `io_uring reg` | io_uring reg / io_uring |
|---|---|---|---|
| read 4k direct x1 (s/GiB) | 0.827 (0.719-0.914) n=7 | 0.852 (0.789-0.936) n=7 | 1.03x overlap |
| read 4k direct x4 (s/GiB) | 1.161 (1.046-1.319) n=7 | 1.113 (1.016-1.246) n=8 | 0.96x overlap |
| read 4k buffered x1 (s/GiB) | 0.256 (0.241-0.270) n=7 | 0.244 (0.218-0.255) n=8 | 0.95x overlap |
| read 4k buffered x4 (s/GiB) | 0.296 (0.286-0.315) n=7 | 0.283 (0.263-0.315) n=8 | 0.96x overlap |
| write 4k direct x1 (s/GiB) | 0.907 (0.869-1.000) n=8 | 0.888 (0.871-1.014) n=6 | 0.98x overlap |
| write 4k direct x4 (s/GiB) | 1.280 (1.158-1.405) n=6 | 1.260 (1.106-1.345) n=7 | 0.98x overlap |
| write 4k buffered x1 (s/GiB) | 0.969 (0.907-0.997) n=8 | 0.923 (0.864-1.047) n=8 | 0.95x overlap |
| write 4k buffered x4 (s/GiB) | 1.352 (1.285-1.388) n=7 | 1.264 (1.208-1.346) n=7 | 0.94x overlap |
| read 128k direct x1 (s/GiB) | 0.186 (0.177-0.193) n=7 | 0.171 (0.162-0.184) n=7 | 0.92x overlap |
| read 128k direct x4 (s/GiB) | 0.203 (0.194-0.208) n=8 | 0.194 (0.177-0.216) n=8 | 0.96x overlap |
| read 128k buffered x1 (s/GiB) | 0.249 (0.239-0.299) n=8 | 0.235 (0.224-0.248) n=7 | 0.94x overlap |
| read 128k buffered x4 (s/GiB) | 0.300 (0.298-0.306) n=6 | 0.287 (0.283-0.311) n=7 | 0.96x overlap |
| write 128k direct x1 (s/GiB) | 0.194 (0.186-0.202) n=7 | 0.187 (0.175-0.207) n=8 | 0.96x overlap |
| write 128k direct x4 (s/GiB) | 0.460 (0.413-0.479) n=7 | 0.451 (0.432-0.482) n=7 | 0.98x overlap |
| write 128k buffered x1 (s/GiB) | 0.201 (0.196-0.206) n=6 | 0.186 (0.181-0.197) n=8 | 0.93x overlap |
| write 128k buffered x4 (s/GiB) | 0.238 (0.232-0.249) n=8 | 0.218 (0.210-0.226) n=8 | 0.92x win |
| read 1M direct x1 (s/GiB) | 0.203 (0.194-0.216) n=7 | 0.195 (0.178-0.209) n=7 | 0.96x overlap |
| read 1M direct x4 (s/GiB) | 0.227 (0.215-0.257) n=8 | 0.221 (0.209-0.257) n=8 | 0.97x overlap |
| read 1M buffered x1 (s/GiB) | 0.279 (0.271-0.298) n=7 | 0.250 (0.244-0.305) n=8 | 0.90x overlap |
| read 1M buffered x4 (s/GiB) | 0.488 (0.472-0.539) n=7 | 0.451 (0.443-0.459) n=7 | 0.92x win |
| write 1M direct x1 (s/GiB) | 0.209 (0.200-0.222) n=8 | 0.188 (0.172-0.196) n=8 | 0.90x win |
| write 1M direct x4 (s/GiB) | 0.448 (0.411-0.493) n=8 | 0.418 (0.401-0.453) n=8 | 0.93x overlap |
| write 1M buffered x1 (s/GiB) | 0.236 (0.232-0.274) n=8 | 0.215 (0.205-0.219) n=8 | 0.91x win |
| write 1M buffered x4 (s/GiB) | 0.267 (0.259-0.272) n=7 | 0.248 (0.236-0.254) n=8 | 0.93x win |
| randread 4k direct QD1 (us/op) | 3.571 (3.456-3.674) n=8 | 3.473 (3.396-3.769) n=8 | 0.97x overlap |
| stat (lookup+getattr) x1 (us/op) | 4.623 (4.371-5.250) n=8 | 4.553 (4.359-4.776) n=7 | 0.98x overlap |
| stat (lookup+getattr) x8 (us/op) | 7.867 (7.511-8.122) n=7 | 7.509 (7.239-8.035) n=8 | 0.95x overlap |
| pread 4k x1 (us/op) | 4.302 (4.024-4.679) n=8 | 4.083 (3.954-4.761) n=7 | 0.95x overlap |
| pread 4k direct x8 (us/op) | 5.512 (5.149-5.644) n=8 | 5.355 (4.773-5.881) n=8 | 0.97x overlap |

**Server RSS (VmRSS) after the run, runs with host other < 5.0%; "win" = less memory**

| workload | `io_uring` | `io_uring reg` | io_uring reg / io_uring |
|---|---|---|---|
| read 4k direct x1 (MiB) | 10.1 (2.2-12.1) n=7 | 34.3 (34.3-34.6) n=7 | 3.39x loss |
| read 4k direct x4 (MiB) | 10.1 (2.0-12.1) n=7 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| read 4k buffered x1 (MiB) | 10.1 (10.1-12.1) n=7 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| read 4k buffered x4 (MiB) | 10.1 (4.0-12.1) n=7 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| write 4k direct x1 (MiB) | 10.1 (4.0-12.1) n=8 | 34.3 (34.3-34.3) n=6 | 3.39x loss |
| write 4k direct x4 (MiB) | 10.1 (4.0-10.2) n=6 | 34.3 (34.3-34.3) n=7 | 3.39x loss |
| write 4k buffered x1 (MiB) | 10.1 (4.2-12.1) n=8 | 34.3 (34.3-34.4) n=8 | 3.39x loss |
| write 4k buffered x4 (MiB) | 10.1 (4.0-12.1) n=7 | 34.3 (34.3-34.3) n=7 | 3.39x loss |
| read 128k direct x1 (MiB) | 10.1 (4.0-12.1) n=7 | 34.3 (34.3-34.3) n=7 | 3.39x loss |
| read 128k direct x4 (MiB) | 10.1 (4.0-12.1) n=8 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| read 128k buffered x1 (MiB) | 10.1 (4.0-12.1) n=8 | 34.3 (34.3-34.3) n=7 | 3.39x loss |
| read 128k buffered x4 (MiB) | 10.1 (10.1-12.1) n=6 | 34.3 (34.3-34.3) n=7 | 3.39x loss |
| write 128k direct x1 (MiB) | 10.1 (10.1-12.1) n=7 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| write 128k direct x4 (MiB) | 10.1 (10.1-12.3) n=7 | 34.3 (34.3-34.3) n=7 | 3.39x loss |
| write 128k buffered x1 (MiB) | 10.1 (10.1-12.3) n=6 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| write 128k buffered x4 (MiB) | 10.1 (4.0-12.3) n=8 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| read 1M direct x1 (MiB) | 10.1 (5.5-12.3) n=7 | 34.3 (34.3-34.3) n=7 | 3.39x loss |
| read 1M direct x4 (MiB) | 10.1 (7.0-12.3) n=8 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| read 1M buffered x1 (MiB) | 10.1 (10.0-13.2) n=7 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| read 1M buffered x4 (MiB) | 10.1 (10.0-13.2) n=7 | 34.3 (34.3-34.3) n=7 | 3.39x loss |
| write 1M direct x1 (MiB) | 10.1 (10.0-13.2) n=8 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| write 1M direct x4 (MiB) | 10.1 (10.0-13.2) n=8 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| write 1M buffered x1 (MiB) | 10.1 (10.0-13.2) n=8 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| write 1M buffered x4 (MiB) | 10.1 (10.0-12.1) n=7 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| randread 4k direct QD1 (MiB) | 10.1 (10.0-13.2) n=8 | 34.3 (34.3-34.3) n=8 | 3.39x loss |
| stat (lookup+getattr) x1 (MiB) | 10.1 (9.8-13.2) n=8 | 34.3 (34.3-34.3) n=7 | 3.39x loss |
| stat (lookup+getattr) x8 (MiB) | 10.1 (9.8-13.2) n=7 | 34.3 (34.3-34.3) n=8 | 3.40x loss |
| pread 4k x1 (MiB) | 10.2 (10.1-13.3) n=8 | 34.4 (34.3-34.4) n=7 | 3.37x loss |
| pread 4k direct x8 (MiB) | 10.2 (10.1-13.3) n=8 | 34.4 (34.3-34.4) n=8 | 3.37x loss |

**Server private memory (RssAnon) after the run, runs with host other < 5.0%; "win" = less memory**

| workload | `io_uring` | `io_uring reg` | io_uring reg / io_uring |
|---|---|---|---|
| read 4k direct x1 (MiB) | 8.6 (0.5-10.7) n=7 | 32.5 (32.5-32.5) n=7 | 3.77x loss |
| read 4k direct x4 (MiB) | 8.6 (0.5-10.7) n=7 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| read 4k buffered x1 (MiB) | 8.6 (8.6-10.7) n=7 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| read 4k buffered x4 (MiB) | 8.6 (2.5-10.7) n=7 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| write 4k direct x1 (MiB) | 8.6 (2.5-10.7) n=8 | 32.5 (32.5-32.5) n=6 | 3.77x loss |
| write 4k direct x4 (MiB) | 8.6 (2.5-8.7) n=6 | 32.5 (32.5-32.5) n=7 | 3.77x loss |
| write 4k buffered x1 (MiB) | 8.6 (2.5-10.7) n=8 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| write 4k buffered x4 (MiB) | 8.6 (2.5-10.7) n=7 | 32.5 (32.5-32.5) n=7 | 3.77x loss |
| read 128k direct x1 (MiB) | 8.6 (2.5-10.7) n=7 | 32.5 (32.5-32.5) n=7 | 3.77x loss |
| read 128k direct x4 (MiB) | 8.6 (2.5-10.7) n=8 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| read 128k buffered x1 (MiB) | 8.6 (2.5-10.7) n=8 | 32.5 (32.5-32.5) n=7 | 3.77x loss |
| read 128k buffered x4 (MiB) | 8.6 (8.6-10.7) n=6 | 32.5 (32.5-32.5) n=7 | 3.76x loss |
| write 128k direct x1 (MiB) | 8.6 (8.6-10.7) n=7 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| write 128k direct x4 (MiB) | 8.6 (8.6-10.8) n=7 | 32.5 (32.5-32.5) n=7 | 3.77x loss |
| write 128k buffered x1 (MiB) | 8.6 (8.6-10.8) n=6 | 32.5 (32.5-32.5) n=8 | 3.76x loss |
| write 128k buffered x4 (MiB) | 8.6 (2.5-10.8) n=8 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| read 1M direct x1 (MiB) | 8.6 (4.0-10.8) n=7 | 32.5 (32.5-32.5) n=7 | 3.77x loss |
| read 1M direct x4 (MiB) | 8.6 (5.5-10.8) n=8 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| read 1M buffered x1 (MiB) | 8.6 (8.5-11.8) n=7 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| read 1M buffered x4 (MiB) | 8.6 (8.5-11.8) n=7 | 32.5 (32.5-32.5) n=7 | 3.77x loss |
| write 1M direct x1 (MiB) | 8.6 (8.5-11.8) n=8 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| write 1M direct x4 (MiB) | 8.6 (8.5-11.8) n=8 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| write 1M buffered x1 (MiB) | 8.6 (8.5-11.8) n=8 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| write 1M buffered x4 (MiB) | 8.6 (8.5-10.7) n=7 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| randread 4k direct QD1 (MiB) | 8.6 (8.5-11.8) n=8 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| stat (lookup+getattr) x1 (MiB) | 8.6 (8.5-11.8) n=8 | 32.5 (32.5-32.5) n=7 | 3.77x loss |
| stat (lookup+getattr) x8 (MiB) | 8.6 (8.5-11.8) n=7 | 32.5 (32.5-32.5) n=8 | 3.77x loss |
| pread 4k x1 (MiB) | 8.6 (8.6-11.8) n=8 | 32.5 (32.5-32.5) n=7 | 3.76x loss |
| pread 4k direct x8 (MiB) | 8.6 (8.6-11.8) n=8 | 32.5 (32.5-32.5) n=8 | 3.76x loss |
