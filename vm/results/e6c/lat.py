#!/usr/bin/env python3
"""Per-request server time from vm/guest/profile.sh lat files.

  lat.py REQUESTS FILE...

REQUESTS is the run's request count (1 GiB / block size for the sequential fio rows). For each
file: the server's user time between syscalls, and per syscall number its calls and on-CPU
time (total minus off-CPU), all per request, in microseconds.
"""

import re
import sys
from collections import defaultdict

NAMES = {0: "read", 1: "write", 17: "pread64", 18: "pwrite64", 20: "writev", 202: "futex",
         275: "splice", 278: "vmsplice", 426: "io_uring_enter", 9: "mmap", 11: "munmap",
         28: "madvise"}


def parse(path):
    maps = defaultdict(dict)
    pattern = re.compile(r"^@(\w+)\[([^\]]*)\]: (\d+)$")
    for line in open(path):
        m = pattern.match(line.strip())
        if m:
            maps[m.group(1)][tuple(k.strip() for k in m.group(2).split(","))] = int(m.group(3))
    return maps


def main():
    requests = int(sys.argv[1])
    for path in sys.argv[2:]:
        maps = parse(path)
        user = maps["user_ns"].get(("server",), 0) / requests / 1e3
        parts = [f"user {user:6.1f}"]
        total = user
        for (who, nr), n in sorted(maps["sys_n"].items(), key=lambda kv: -kv[1]):
            if who != "server" or n < requests // 2:
                continue
            on = (maps["sys_ns"][(who, nr)] - maps["sys_off_ns"].get((who, nr), 0))
            on = on / requests / 1e3
            total += on
            parts.append(f"{NAMES.get(int(nr), nr)} {n / requests:.2f}x {on:6.1f}")
        print(f"{path.rsplit('/', 1)[-1]:52s} on-CPU {total:6.1f} us/req: " + ", ".join(parts))


if __name__ == "__main__":
    main()
