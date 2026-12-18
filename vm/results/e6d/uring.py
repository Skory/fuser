#!/usr/bin/env python3
"""Summaries of vm/guest/profile.sh's uring mode (one LABEL.uring file per run).

  uring.py FILE...

Per file: for READ_FIXED (4) and WRITE_FIXED (5), the operations submitted, the share handed
to io-wq ("punted"), and the mean submit-to-completion time; and the io-wq workers' off-CPU
time other than idle (parked in io_wq_worker), total and by the two innermost kernel frames
(past the scheduler's) of its three largest stacks: what punted work waited for.
"""

import re
import sys
from collections import defaultdict

OPS = {4: "READ_FIXED", 5: "WRITE_FIXED"}


def parse(path):
    maps = defaultdict(dict)
    stack, stack_lines = None, []
    for line in open(path):
        line = line.rstrip("\n")
        m = re.match(r"^@(\w+)\[(-?\d+)\]: (\d+)$", line)
        if m:
            maps[m.group(1)][int(m.group(2))] = int(m.group(3))
            continue
        if line.startswith("@worker_wait_us["):
            stack, stack_lines = True, []
            continue
        if stack:
            m = re.match(r"^\]: (\d+)$", line)
            if m:
                frames = [f.strip().split("+")[0] for f in stack_lines if f.strip()]
                # The scheduler's own frames say nothing about what the worker waits for
                frames = [f for f in frames if not re.search(r"sched|perf_trace", f)]
                maps["wait"][tuple(frames)] = int(m.group(1))
                stack = None
            else:
                stack_lines.append(line)
    return maps


def main():
    for path in sys.argv[1:]:
        m = parse(path)
        parts = []
        for op, name in OPS.items():
            n = m["submitted"].get(op, 0)
            if not n:
                continue
            punted = m["punted"].get(op, 0)
            mean = m["latency_sum_us"].get(op, 0) / n
            parts.append(f"{name} {n} ({100 * punted / n:.0f}% punted, {mean:.0f} us)")
        # A worker parked in io_wq_worker is idle, waiting for work
        waits = sorted(((s, us) for s, us in m["wait"].items() if s and s[0] != "io_wq_worker"),
                       key=lambda kv: -kv[1])
        total = sum(us for _, us in waits) / 1e3
        top = "; ".join(f"{'<'.join(s[:2])} {us / 1e3:.0f} ms" for s, us in waits[:3])
        print(f"{path.rsplit('/', 1)[-1]:48s} {', '.join(parts) or 'no fixed ops'}"
              f" | io-wq waits {total:.0f} ms: {top}")


if __name__ == "__main__":
    main()
