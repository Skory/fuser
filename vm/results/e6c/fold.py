#!/usr/bin/env python3
"""Summaries of FlameGraph folded stacks (vm/guest/profile.sh record mode).

  fold.py comms FILE...                  samples per command, per file
  fold.py leaves FILE COMM [N]           the N hottest leaf frames of COMM's threads
  fold.py frames FILE COMM PATTERN...    share of COMM's samples whose stack has each frame
                                         matching PATTERN (a regular expression)

A folded line is `comm;frame;frame;... count`, root first. Samples are perf's -F 999 clock
ticks of the whole guest, idle included (comm `swapper`).
"""

import re
import sys
from collections import Counter


def read(path):
    for line in open(path):
        stack, _, count = line.rstrip("\n").rpartition(" ")
        if not stack:
            continue
        frames = stack.split(";")
        yield frames[0], frames[1:], int(count)


def comm_matches(comm, want):
    # perf names threads; the servers' are bench_fs or passthrough_hp, or a thread name
    return re.fullmatch(want, comm) is not None


def comms(paths):
    for path in paths:
        counts = Counter()
        for comm, _, n in read(path):
            counts[comm] += n
        total = sum(counts.values())
        print(f"== {path} ({total} samples)")
        for comm, n in counts.most_common(12):
            print(f"  {n:7d} {100 * n / total:5.1f}%  {comm}")


def leaves(path, want, top=25):
    counts = Counter()
    for comm, frames, n in read(path):
        if comm_matches(comm, want) and frames:
            counts[frames[-1]] += n
    total = sum(counts.values())
    print(f"== {path} {want}: {total} samples")
    for frame, n in counts.most_common(top):
        print(f"  {n:7d} {100 * n / max(total, 1):5.1f}%  {frame}")


def frames(path, want, patterns):
    total = 0
    hits = Counter()
    for comm, stack, n in read(path):
        if not comm_matches(comm, want):
            continue
        total += n
        for pattern in patterns:
            if any(re.search(pattern, f) for f in stack):
                hits[pattern] += n
    print(f"== {path} {want}: {total} samples")
    for pattern in patterns:
        print(f"  {hits[pattern]:7d} {100 * hits[pattern] / max(total, 1):5.1f}%  {pattern}")


def main():
    cmd, args = sys.argv[1], sys.argv[2:]
    if cmd == "comms":
        comms(args)
    elif cmd == "leaves":
        leaves(args[0], args[1], int(args[2]) if len(args) > 2 else 25)
    elif cmd == "frames":
        frames(args[0], args[1], args[2:])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
