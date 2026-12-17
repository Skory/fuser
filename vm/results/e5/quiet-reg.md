
**Rate, median (min-max), runs with host other < 5.0%; ratio of medians, "win"/"loss" only when the spreads are disjoint**

| workload | `io_uring reg` | `io_uring` | `io_uring zc` | io_uring / io_uring reg | io_uring / io_uring zc |
|---|---|---|---|---|---|
| read 4k direct x1 (MB/s) | 600 (593-774) n=4 | 596 (583-611) n=5 | 574 (545-598) n=5 | 0.99x overlap | 1.04x overlap |
| read 4k direct x4 (MB/s) | 1410 (960-1506) n=4 | 1393 (1363-1508) n=3 | 1382 (1272-1426) n=5 | 0.99x overlap | 1.01x overlap |
| read 4k buffered x1 (MB/s) | 1388 (1351-1416) n=4 | 1344 (1281-1402) n=5 | 1517 (1286-1632) n=5 | 0.97x overlap | 0.89x overlap |
| read 4k buffered x4 (MB/s) | 2444 (2148-2999) n=6 | 2424 (2114-2856) n=4 | 2767 (2705-3555) n=5 | 0.99x overlap | 0.88x overlap |
| write 4k direct x1 (MB/s) | 573 (569-577) n=3 | 535 (486-584) n=5 | 252 (248-258) n=5 | 0.93x overlap | 2.12x win |
| write 4k direct x4 (MB/s) | 1208 (1134-1295) n=5 | 1193 (1151-1215) n=6 | 783 (639-836) n=6 | 0.99x overlap | 1.52x win |
| write 4k buffered x1 (MB/s) | 542 (509-550) n=4 | 530 (516-544) n=4 | 238 (226-244) n=5 | 0.98x overlap | 2.23x win |
| write 4k buffered x4 (MB/s) | 360 (356-372) n=6 | 359 (356-364) n=6 | 186 (183-188) n=4 | 1.00x overlap | 1.93x win |
| read 128k direct x1 (MB/s) | 3876 (3387-4052) n=6 | 3652 (3520-3741) n=5 | 4837 (4608-5238) n=6 | 0.94x overlap | 0.76x loss |
| read 128k direct x4 (MB/s) | 5251 (3933-5773) n=6 | 5089 (3962-5711) n=6 | 5637 (4162-6354) n=6 | 0.97x overlap | 0.90x overlap |
| read 128k buffered x1 (MB/s) | 1733 (1660-1887) n=4 | 1688 (1632-1757) n=5 | 2205 (1686-2275) n=6 | 0.97x overlap | 0.77x overlap |
| read 128k buffered x4 (MB/s) | 2715 (2294-2841) n=4 | 2746 (2515-2796) n=5 | 2760 (1942-3167) n=5 | 1.01x overlap | 0.99x overlap |
| write 128k direct x1 (MB/s) | 4083 (3652-4098) n=3 | 3876 (3821-4330) n=3 | 3224 (3050-3335) n=3 | 0.95x overlap | 1.20x win |
| write 128k direct x4 (MB/s) | 5396 (5187-6032) n=5 | 5126 (4689-5965) n=6 | 5596 (5316-6587) n=4 | 0.95x overlap | 0.92x overlap |
| write 128k buffered x1 (MB/s) | 2390 (2000-2457) n=6 | 1881 (1622-2446) n=4 | 1941 (1890-1992) n=2 | 0.79x overlap | 0.97x overlap |
| write 128k buffered x4 (MB/s) | 1967 (1588-2045) n=5 | 1914 (1504-1970) n=5 | 1777 (1718-1829) n=4 | 0.97x overlap | 1.08x overlap |
| read 1M direct x1 (MB/s) | 4189 (4037-4531) n=4 | 3835 (3555-4022) n=5 | 6279 (3345-6391) n=5 | 0.92x loss | 0.61x overlap |
| read 1M direct x4 (MB/s) | 5563 (4948-5867) n=5 | 5212 (4512-5592) n=5 | 6547 (5900-6972) n=5 | 0.94x overlap | 0.80x loss |
| read 1M buffered x1 (MB/s) | 1615 (1382-1793) n=4 | 1704 (1574-1772) n=4 | 2251 (1772-2440) n=5 | 1.06x overlap | 0.76x overlap |
| read 1M buffered x4 (MB/s) | 2509 (2304-2760) n=3 | 2678 (2569-2796) n=5 | 3376 (2767-3603) n=5 | 1.07x overlap | 0.79x overlap |
| write 1M direct x1 (MB/s) | 4211 (3345-4244) n=5 | 3634 (3520-3794) n=4 | 4347 (4162-4512) n=3 | 0.86x overlap | 0.84x loss |
| write 1M direct x4 (MB/s) | 5087 (4628-5342) n=4 | 4971 (4162-5450) n=4 | 5089 (3821-5681) n=5 | 0.98x overlap | 0.98x overlap |
| write 1M buffered x1 (MB/s) | 2130 (1781-2169) n=5 | 2061 (1959-2122) n=3 | 2178 (2011-2275) n=5 | 0.97x overlap | 0.95x overlap |
| write 1M buffered x4 (MB/s) | 1917 (1802-1992) n=5 | 1760 (1547-1836) n=5 | 2214 (2049-2265) n=5 | 0.92x overlap | 0.80x loss |
| randread 4k direct QD1 (ops/s) | 58306 (54945-65307) n=5 | 57888 (56827-63860) n=6 | 56182 (54252-63612) n=5 | 0.99x overlap | 1.03x overlap |
| stat (lookup+getattr) x1 (ops/s) | 121985 (116243-124065) n=6 | 118849 (109425-125333) n=6 | 119350 (114711-121162) n=6 | 0.97x overlap | 1.00x overlap |
| stat (lookup+getattr) x8 (ops/s) | 287378 (279812-295149) n=5 | 287450 (264239-306333) n=4 | 287675 (284873-297609) n=5 | 1.00x overlap | 1.00x overlap |
| pread 4k x1 (ops/s) | 137091 (121254-140270) n=5 | 137621 (113078-143153) n=4 | 124971 (114105-141302) n=5 | 1.00x overlap | 1.10x overlap |
| pread 4k direct x8 (ops/s) | 422617 (395992-478029) n=6 | 428320 (394078-458510) n=5 | 472230 (450069-483432) n=3 | 1.01x overlap | 0.91x overlap |

**Server CPU per GiB or per op, runs with host other < 5.0%; "win" = less CPU**

| workload | `io_uring reg` | `io_uring` | `io_uring zc` | io_uring / io_uring reg | io_uring / io_uring zc |
|---|---|---|---|---|---|
| read 4k direct x1 (s/GiB) | 1.029 (0.802-1.046) n=4 | 1.043 (1.012-1.065) n=5 | 1.111 (1.057-1.158) n=5 | 1.01x overlap | 0.94x overlap |
| read 4k direct x4 (s/GiB) | 1.553 (1.452-2.165) n=4 | 1.578 (1.448-1.595) n=3 | 1.640 (1.554-1.811) n=5 | 1.02x overlap | 0.96x overlap |
| read 4k buffered x1 (s/GiB) | 0.359 (0.343-0.365) n=4 | 0.383 (0.376-0.411) n=5 | 0.261 (0.239-0.308) n=5 | 1.07x loss | 1.47x loss |
| read 4k buffered x4 (s/GiB) | 0.544 (0.439-0.641) n=6 | 0.569 (0.474-0.691) n=4 | 0.455 (0.332-0.459) n=5 | 1.05x overlap | 1.25x loss |
| write 4k direct x1 (s/GiB) | 1.126 (1.118-1.142) n=3 | 1.211 (1.120-1.345) n=5 | 2.811 (2.772-2.892) n=5 | 1.08x overlap | 0.43x win |
| write 4k direct x4 (s/GiB) | 1.746 (1.662-1.811) n=5 | 1.784 (1.701-1.847) n=6 | 3.264 (3.174-3.865) n=6 | 1.02x overlap | 0.55x win |
| write 4k buffered x1 (s/GiB) | 1.112 (1.095-1.199) n=4 | 1.155 (1.115-1.189) n=4 | 2.866 (2.787-2.990) n=5 | 1.04x overlap | 0.40x win |
| write 4k buffered x4 (s/GiB) | 1.513 (1.455-1.535) n=6 | 1.525 (1.503-1.548) n=6 | 3.356 (3.316-3.438) n=4 | 1.01x overlap | 0.45x win |
| read 128k direct x1 (s/GiB) | 0.231 (0.221-0.267) n=6 | 0.248 (0.242-0.261) n=5 | 0.176 (0.162-0.189) n=6 | 1.07x overlap | 1.41x loss |
| read 128k direct x4 (s/GiB) | 0.340 (0.321-0.439) n=6 | 0.361 (0.341-0.441) n=6 | 0.290 (0.263-0.382) n=6 | 1.06x overlap | 1.25x overlap |
| read 128k buffered x1 (s/GiB) | 0.322 (0.294-0.337) n=4 | 0.332 (0.313-0.349) n=5 | 0.220 (0.205-0.289) n=6 | 1.03x overlap | 1.51x loss |
| read 128k buffered x4 (s/GiB) | 0.535 (0.510-0.651) n=4 | 0.532 (0.514-0.592) n=5 | 0.504 (0.426-0.738) n=5 | 0.99x overlap | 1.05x overlap |
| write 128k direct x1 (s/GiB) | 0.220 (0.217-0.244) n=3 | 0.230 (0.209-0.235) n=3 | 0.245 (0.237-0.259) n=3 | 1.05x overlap | 0.94x win |
| write 128k direct x4 (s/GiB) | 0.381 (0.356-0.421) n=5 | 0.432 (0.393-0.475) n=6 | 0.397 (0.365-0.402) n=4 | 1.13x overlap | 1.09x overlap |
| write 128k buffered x1 (s/GiB) | 0.213 (0.207-0.255) n=6 | 0.285 (0.215-0.330) n=4 | 0.248 (0.241-0.255) n=2 | 1.34x overlap | 1.15x overlap |
| write 128k buffered x4 (s/GiB) | 0.252 (0.244-0.314) n=5 | 0.270 (0.259-0.345) n=5 | 0.267 (0.260-0.279) n=4 | 1.07x overlap | 1.01x overlap |
| read 1M direct x1 (s/GiB) | 0.228 (0.210-0.237) n=4 | 0.252 (0.239-0.271) n=5 | 0.144 (0.140-0.279) n=5 | 1.10x loss | 1.75x overlap |
| read 1M direct x4 (s/GiB) | 0.349 (0.319-0.379) n=5 | 0.374 (0.341-0.457) n=5 | 0.194 (0.178-0.209) n=5 | 1.07x overlap | 1.93x loss |
| read 1M buffered x1 (s/GiB) | 0.360 (0.333-0.423) n=4 | 0.358 (0.343-0.399) n=4 | 0.195 (0.181-0.231) n=5 | 0.99x overlap | 1.83x loss |
| read 1M buffered x4 (s/GiB) | 0.593 (0.549-0.701) n=3 | 0.593 (0.577-0.612) n=5 | 0.365 (0.331-0.434) n=5 | 1.00x overlap | 1.62x loss |
| write 1M direct x1 (s/GiB) | 0.220 (0.218-0.275) n=5 | 0.258 (0.245-0.265) n=4 | 0.195 (0.190-0.205) n=3 | 1.17x overlap | 1.32x loss |
| write 1M direct x4 (s/GiB) | 0.441 (0.421-0.464) n=4 | 0.441 (0.405-0.552) n=4 | 0.429 (0.416-0.549) n=5 | 1.00x overlap | 1.03x overlap |
| write 1M buffered x1 (s/GiB) | 0.253 (0.249-0.300) n=5 | 0.277 (0.265-0.287) n=3 | 0.206 (0.195-0.226) n=5 | 1.10x overlap | 1.34x loss |
| write 1M buffered x4 (s/GiB) | 0.271 (0.261-0.285) n=5 | 0.307 (0.289-0.347) n=5 | 0.207 (0.203-0.214) n=5 | 1.13x loss | 1.48x loss |
| randread 4k direct QD1 (us/op) | 9.172 (8.171-9.721) n=5 | 9.266 (8.407-9.441) n=6 | 9.765 (8.649-10.058) n=5 | 1.01x overlap | 0.95x overlap |
| stat (lookup+getattr) x1 (us/op) | 4.574 (4.530-4.796) n=6 | 4.800 (4.524-5.211) n=6 | 4.743 (4.647-4.959) n=6 | 1.05x overlap | 1.01x overlap |
| stat (lookup+getattr) x8 (us/op) | 7.724 (7.544-7.908) n=5 | 7.873 (7.570-8.733) n=4 | 8.059 (7.655-8.124) n=5 | 1.02x overlap | 0.98x overlap |
| pread 4k x1 (us/op) | 4.030 (3.959-4.553) n=5 | 4.055 (3.941-4.929) n=4 | 4.253 (3.926-4.784) n=5 | 1.01x overlap | 0.95x overlap |
| pread 4k direct x8 (us/op) | 5.635 (4.996-6.000) n=6 | 5.693 (5.332-6.101) n=5 | 5.101 (5.052-5.394) n=3 | 1.01x overlap | 1.12x overlap |

**Server RSS (VmRSS) after the run, runs with host other < 5.0%; "win" = less memory**

| workload | `io_uring reg` | `io_uring` | `io_uring zc` | io_uring / io_uring reg | io_uring / io_uring zc |
|---|---|---|---|---|---|
| read 4k direct x1 (MiB) | 33.8 (33.8-34.1) n=4 | 26.1 (2.1-26.1) n=5 | 2.3 (2.3-2.6) n=5 | 0.77x win | 11.19x overlap |
| read 4k direct x4 (MiB) | 33.8 (33.8-33.8) n=4 | 22.6 (1.9-26.1) n=3 | 2.3 (2.3-2.4) n=5 | 0.67x win | 9.69x overlap |
| read 4k buffered x1 (MiB) | 33.8 (33.8-33.8) n=4 | 23.6 (3.4-26.1) n=5 | 2.3 (2.3-2.3) n=5 | 0.70x win | 10.11x loss |
| read 4k buffered x4 (MiB) | 33.8 (33.8-33.8) n=6 | 24.8 (7.1-26.1) n=4 | 2.4 (2.3-2.5) n=5 | 0.73x win | 10.42x loss |
| write 4k direct x1 (MiB) | 33.8 (33.8-33.8) n=3 | 23.6 (7.1-26.1) n=5 | 2.3 (2.3-2.3) n=5 | 0.70x win | 10.11x loss |
| write 4k direct x4 (MiB) | 33.8 (33.8-33.8) n=5 | 24.8 (7.1-26.1) n=6 | 2.3 (2.3-2.3) n=6 | 0.73x win | 10.67x loss |
| write 4k buffered x1 (MiB) | 33.8 (33.8-33.8) n=4 | 24.8 (22.8-26.1) n=4 | 2.3 (2.3-2.3) n=5 | 0.73x win | 10.65x loss |
| write 4k buffered x4 (MiB) | 33.8 (33.8-33.8) n=6 | 24.8 (7.1-26.1) n=6 | 2.3 (2.3-2.3) n=4 | 0.73x win | 10.67x loss |
| read 128k direct x1 (MiB) | 33.8 (33.8-33.8) n=6 | 23.6 (7.1-26.1) n=5 | 2.3 (2.3-2.3) n=6 | 0.70x win | 10.13x loss |
| read 128k direct x4 (MiB) | 33.8 (33.8-33.8) n=6 | 24.8 (7.1-26.1) n=6 | 2.3 (2.3-2.3) n=6 | 0.73x win | 10.67x loss |
| read 128k buffered x1 (MiB) | 33.8 (33.8-33.8) n=4 | 26.1 (7.1-26.1) n=5 | 2.3 (2.3-2.3) n=6 | 0.77x win | 11.20x loss |
| read 128k buffered x4 (MiB) | 33.8 (33.8-33.9) n=4 | 23.6 (7.6-26.4) n=5 | 2.4 (2.3-2.5) n=5 | 0.70x win | 9.88x loss |
| write 128k direct x1 (MiB) | 33.8 (33.8-33.8) n=3 | 23.6 (7.6-26.1) n=3 | 2.3 (2.3-2.3) n=3 | 0.70x win | 10.11x loss |
| write 128k direct x4 (MiB) | 33.8 (33.8-33.8) n=5 | 24.8 (7.6-26.3) n=6 | 2.3 (2.3-2.3) n=4 | 0.73x win | 10.67x loss |
| write 128k buffered x1 (MiB) | 33.8 (33.8-33.8) n=6 | 23.2 (7.6-26.3) n=4 | 2.3 (2.3-2.3) n=2 | 0.69x win | 10.01x loss |
| write 128k buffered x4 (MiB) | 33.8 (33.8-33.8) n=5 | 26.1 (22.8-26.3) n=5 | 2.3 (2.3-2.3) n=4 | 0.77x win | 11.19x loss |
| read 1M direct x1 (MiB) | 33.8 (33.8-33.8) n=4 | 26.1 (22.8-26.3) n=5 | 2.3 (2.3-2.3) n=5 | 0.77x win | 11.22x loss |
| read 1M direct x4 (MiB) | 33.8 (33.8-33.8) n=5 | 23.6 (16.6-26.3) n=5 | 2.3 (2.3-2.3) n=5 | 0.70x win | 10.15x loss |
| read 1M buffered x1 (MiB) | 33.8 (33.8-33.8) n=4 | 24.8 (22.8-26.3) n=4 | 2.3 (2.3-2.3) n=5 | 0.73x win | 10.69x loss |
| read 1M buffered x4 (MiB) | 33.8 (33.8-33.8) n=3 | 26.1 (22.6-27.1) n=5 | 2.3 (2.3-2.5) n=5 | 0.77x win | 11.19x loss |
| write 1M direct x1 (MiB) | 33.8 (33.8-33.8) n=5 | 26.1 (26.1-27.1) n=4 | 2.3 (2.3-2.3) n=3 | 0.77x win | 11.19x loss |
| write 1M direct x4 (MiB) | 33.8 (33.8-33.8) n=4 | 26.1 (26.1-27.1) n=4 | 2.3 (2.3-2.3) n=5 | 0.77x win | 11.19x loss |
| write 1M buffered x1 (MiB) | 33.8 (33.8-33.8) n=5 | 26.1 (23.6-27.1) n=3 | 2.3 (2.3-2.3) n=5 | 0.77x win | 11.22x loss |
| write 1M buffered x4 (MiB) | 33.8 (33.8-33.8) n=5 | 26.1 (23.6-27.1) n=5 | 2.3 (2.3-2.3) n=5 | 0.77x win | 11.19x loss |
| randread 4k direct QD1 (MiB) | 33.8 (33.8-33.8) n=5 | 26.1 (22.6-27.1) n=6 | 2.3 (2.3-2.3) n=5 | 0.77x win | 11.22x loss |
| stat (lookup+getattr) x1 (MiB) | 33.7 (33.7-33.8) n=6 | 26.0 (22.5-27.1) n=6 | 2.3 (2.3-2.3) n=6 | 0.77x win | 11.15x loss |
| stat (lookup+getattr) x8 (MiB) | 33.7 (33.7-33.8) n=5 | 26.0 (22.5-27.1) n=4 | 2.3 (2.3-2.3) n=5 | 0.77x win | 11.16x loss |
| pread 4k x1 (MiB) | 33.9 (33.8-33.9) n=5 | 26.1 (22.7-27.1) n=4 | 2.5 (2.4-2.5) n=5 | 0.77x win | 10.65x loss |
| pread 4k direct x8 (MiB) | 33.9 (33.8-33.9) n=6 | 26.1 (22.7-27.1) n=5 | 2.5 (2.4-2.5) n=3 | 0.77x win | 10.66x loss |

**Server private memory (RssAnon) after the run, runs with host other < 5.0%; "win" = less memory**

| workload | `io_uring reg` | `io_uring` | `io_uring zc` | io_uring / io_uring reg | io_uring / io_uring zc |
|---|---|---|---|---|---|
| read 4k direct x1 (MiB) | 32.5 (32.5-32.5) n=4 | 24.8 (0.5-24.8) n=5 | 0.6 (0.5-0.6) n=5 | 0.76x win | 41.74x overlap |
| read 4k direct x4 (MiB) | 32.5 (32.5-32.5) n=4 | 21.3 (0.6-24.8) n=3 | 0.6 (0.6-0.6) n=5 | 0.65x win | 36.34x overlap |
| read 4k buffered x1 (MiB) | 32.5 (32.5-32.5) n=4 | 22.3 (2.0-24.8) n=5 | 0.6 (0.6-0.6) n=5 | 0.68x win | 37.53x loss |
| read 4k buffered x4 (MiB) | 32.5 (32.5-32.5) n=6 | 23.5 (5.8-24.8) n=4 | 0.6 (0.6-0.6) n=5 | 0.72x win | 40.16x loss |
| write 4k direct x1 (MiB) | 32.5 (32.5-32.5) n=3 | 22.3 (5.8-24.8) n=5 | 0.6 (0.6-0.6) n=5 | 0.68x win | 37.53x loss |
| write 4k direct x4 (MiB) | 32.5 (32.5-32.5) n=5 | 23.5 (5.8-24.8) n=6 | 0.6 (0.6-0.6) n=6 | 0.72x win | 39.89x loss |
| write 4k buffered x1 (MiB) | 32.5 (32.5-32.5) n=4 | 23.5 (21.5-24.8) n=4 | 0.6 (0.6-0.6) n=5 | 0.72x win | 39.63x loss |
| write 4k buffered x4 (MiB) | 32.5 (32.5-32.5) n=6 | 23.5 (5.8-24.8) n=6 | 0.6 (0.6-0.6) n=4 | 0.72x win | 39.89x loss |
| read 128k direct x1 (MiB) | 32.5 (32.5-32.5) n=6 | 22.3 (5.8-24.8) n=5 | 0.6 (0.6-0.6) n=6 | 0.68x win | 37.77x loss |
| read 128k direct x4 (MiB) | 32.5 (32.5-32.5) n=6 | 23.5 (5.8-24.8) n=6 | 0.6 (0.6-0.6) n=6 | 0.72x win | 39.89x loss |
| read 128k buffered x1 (MiB) | 32.5 (32.5-32.5) n=4 | 24.8 (5.8-24.8) n=5 | 0.6 (0.6-0.6) n=6 | 0.76x win | 42.01x loss |
| read 128k buffered x4 (MiB) | 32.5 (32.5-32.5) n=4 | 22.3 (6.3-25.0) n=5 | 0.6 (0.6-0.6) n=5 | 0.68x win | 38.03x loss |
| write 128k direct x1 (MiB) | 32.5 (32.5-32.5) n=3 | 22.3 (6.3-24.8) n=3 | 0.6 (0.6-0.6) n=3 | 0.68x win | 37.53x loss |
| write 128k direct x4 (MiB) | 32.5 (32.5-32.5) n=5 | 23.5 (6.3-25.0) n=6 | 0.6 (0.6-0.6) n=4 | 0.72x win | 39.89x loss |
| write 128k buffered x1 (MiB) | 32.5 (32.5-32.5) n=6 | 21.9 (6.3-25.0) n=4 | 0.6 (0.6-0.6) n=2 | 0.67x win | 37.76x loss |
| write 128k buffered x4 (MiB) | 32.5 (32.5-32.5) n=5 | 24.8 (21.5-25.0) n=5 | 0.6 (0.6-0.6) n=4 | 0.76x win | 41.74x loss |
| read 1M direct x1 (MiB) | 32.5 (32.5-32.5) n=4 | 24.8 (21.5-25.0) n=5 | 0.6 (0.6-0.6) n=5 | 0.76x win | 42.29x loss |
| read 1M direct x4 (MiB) | 32.5 (32.5-32.5) n=5 | 22.3 (15.3-25.0) n=5 | 0.6 (0.6-0.6) n=5 | 0.68x win | 38.03x loss |
| read 1M buffered x1 (MiB) | 32.5 (32.5-32.5) n=4 | 23.5 (21.5-25.0) n=4 | 0.6 (0.6-0.6) n=5 | 0.72x win | 40.16x loss |
| read 1M buffered x4 (MiB) | 32.5 (32.5-32.5) n=3 | 24.8 (21.3-25.8) n=5 | 0.6 (0.6-0.6) n=5 | 0.76x win | 41.74x loss |
| write 1M direct x1 (MiB) | 32.5 (32.5-32.5) n=5 | 24.8 (24.8-25.8) n=4 | 0.6 (0.6-0.6) n=3 | 0.76x win | 41.74x loss |
| write 1M direct x4 (MiB) | 32.5 (32.5-32.5) n=4 | 24.8 (24.8-25.8) n=4 | 0.6 (0.6-0.6) n=5 | 0.76x win | 41.74x loss |
| write 1M buffered x1 (MiB) | 32.5 (32.5-32.5) n=5 | 24.8 (22.3-25.8) n=3 | 0.6 (0.6-0.6) n=5 | 0.76x win | 42.29x loss |
| write 1M buffered x4 (MiB) | 32.5 (32.5-32.5) n=5 | 24.8 (22.3-25.8) n=5 | 0.6 (0.6-0.6) n=5 | 0.76x win | 41.74x loss |
| randread 4k direct QD1 (MiB) | 32.5 (32.5-32.5) n=5 | 24.8 (21.3-25.8) n=6 | 0.6 (0.6-0.6) n=5 | 0.76x win | 42.29x loss |
| stat (lookup+getattr) x1 (MiB) | 32.5 (32.5-32.5) n=6 | 24.8 (21.3-25.8) n=6 | 0.6 (0.6-0.6) n=6 | 0.76x win | 42.01x loss |
| stat (lookup+getattr) x8 (MiB) | 32.5 (32.5-32.5) n=5 | 24.8 (21.3-25.8) n=4 | 0.6 (0.6-0.6) n=5 | 0.76x win | 41.74x loss |
| pread 4k x1 (MiB) | 32.5 (32.5-32.5) n=5 | 24.8 (21.3-25.8) n=4 | 0.6 (0.6-0.6) n=5 | 0.76x win | 41.74x loss |
| pread 4k direct x8 (MiB) | 32.5 (32.5-32.5) n=6 | 24.8 (21.3-25.8) n=5 | 0.6 (0.6-0.6) n=3 | 0.76x win | 41.74x loss |
