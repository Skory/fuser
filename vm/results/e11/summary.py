#!/usr/bin/env python3
"""Tables from vm/guest/async_cost.sh's async-cost.tsv.

    summary.py TSV [BASE ARM...]

Per row and arm: the median (min-max) over repetitions of MB/s, fio's mean completion
latency, and the server's context switches and CPU per request. With BASE and ARMs, one more
column per ARM: the median over repetitions of ARM's rate over BASE's in the same repetition,
and how many repetitions ARM won.
"""
import csv
import statistics
import sys
from collections import defaultdict


def spread(values, fmt):
    med = statistics.median(values)
    return f"{fmt.format(med)} ({fmt.format(min(values))}-{fmt.format(max(values))})"


def main():
    path = sys.argv[1]
    pairs = sys.argv[2:]
    cells = defaultdict(list)  # (row, arm) -> rows
    by_rep = {}  # (rep, row, arm) -> MB/s
    rows, arms = [], []
    with open(path) as f:
        for r in csv.DictReader(f, delimiter="\t"):
            if r["errors"] != "0":
                sys.exit(f"errors in {r}")
            key = (r["row"], r["arm"])
            cells[key].append(r)
            by_rep[(r["rep"], r["row"], r["arm"])] = float(r["MBps"])
            if r["row"] not in rows:
                rows.append(r["row"])
            if r["arm"] not in arms:
                arms.append(r["arm"])
    base, others = (pairs[0], pairs[1:]) if pairs else (None, [])
    head = ["row", "arm", "MB/s", "clat us", "server csw/req", "server CPU us/req", "reps"]
    if base:
        head.append(f"rate / {base} (won)")
    print("| " + " | ".join(head) + " |")
    print("|" + "---|" * len(head))
    for row in rows:
        for arm in arms:
            runs = cells.get((row, arm))
            if not runs:
                continue
            line = [
                row.replace(":", " x", 2).replace(" x", " ", 1),
                arm,
                spread([float(r["MBps"]) for r in runs], "{:.0f}"),
                spread([float(r["clat_us"]) for r in runs], "{:.1f}"),
                spread([float(r["server_csw_per_req"]) for r in runs], "{:.2f}"),
                spread([float(r["server_cpu_us_per_req"]) for r in runs], "{:.1f}"),
                str(len(runs)),
            ]
            if base:
                if arm in others:
                    ratios = [
                        float(r["MBps"]) / by_rep[(r["rep"], row, base)]
                        for r in runs
                        if (r["rep"], row, base) in by_rep
                    ]
                    won = sum(x > 1 for x in ratios)
                    line.append(f"{statistics.median(ratios):.2f} ({won}/{len(ratios)})")
                else:
                    line.append("")
            print("| " + " | ".join(line) + " |")


if __name__ == "__main__":
    main()
