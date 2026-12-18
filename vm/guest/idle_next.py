#!/usr/bin/env python3
"""The next burst after an idle server, for idle_mem.sh.

    idle_next.py FILE

Times the first 32 O_DIRECT 1 MiB reads of one reader, one by one, then 4 readers of 16 MiB
each at once (offsets 64 MiB apart). Prints, tab-separated: the first read's latency (us), the
median of the first 8 (us), the sum of the 32 (ms) and the 4 readers' wall time (ms).
"""

import mmap
import os
import statistics
import sys
import time

MIB = 1 << 20


def reads(path, start, count, times=None):
    buf = mmap.mmap(-1, MIB)
    fd = os.open(path, os.O_RDONLY | os.O_DIRECT)
    try:
        for i in range(count):
            t = time.perf_counter_ns()
            n = os.preadv(fd, [buf], start + i * MIB)
            if times is not None:
                times.append(time.perf_counter_ns() - t)
            if n != MIB:
                sys.exit(f"short read {n} at {start + i * MIB}")
    finally:
        os.close(fd)


def main():
    path = sys.argv[1]
    times = []
    reads(path, 128 * MIB, 32, times)
    t = time.perf_counter_ns()
    pids = []
    for k in range(4):
        pid = os.fork()
        if pid == 0:
            reads(path, k * 64 * MIB, 16)
            os._exit(0)
        pids.append(pid)
    for pid in pids:
        _, status = os.waitpid(pid, 0)
        if status != 0:
            sys.exit("a reader failed")
    wall = time.perf_counter_ns() - t
    first8 = statistics.median(times[:8]) / 1000
    print(f"{times[0] / 1000:.0f}\t{first8:.0f}\t{sum(times) / 1e6:.2f}\t{wall / 1e6:.2f}")


if __name__ == "__main__":
    main()
