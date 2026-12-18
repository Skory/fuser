#!/usr/bin/env python3
"""Paired A/B of two transports in a transport-bench --raw TSV.

    ab_summary.py BENCH_TSV A B

Per workload: each transport's median rate (min-max) and server CPU, the median over
repetitions of A/B within the same repetition, how many repetitions A won, and whether the
min-max spreads are disjoint.
"""

import csv
import statistics
import sys
from collections import defaultdict


def main():
    path, a, b = sys.argv[1:4]
    rate = defaultdict(dict)
    cpu = defaultdict(lambda: defaultdict(list))
    order = []
    with open(path) as f:
        for r in csv.DictReader(f, delimiter="\t"):
            w = r["workload"]
            if w not in order:
                order.append(w)
            rate[(w, r["transport"])][r["rep"]] = float(r["rate"])
            cpu[w][r["transport"]].append(float(r["server_cpu"]))
    fmt = lambda v: f"{statistics.median(v):.0f} ({min(v):.0f}-{max(v):.0f})"
    print(f"| workload | `{a}` MB/s | `{b}` MB/s | {a} / {b} (paired median) | {a} won | spreads | "
          f"server CPU s/GiB {a} / {b} |")
    print("|---|---|---|---|---|---|---|")
    for w in order:
        ra, rb = rate[(w, a)], rate[(w, b)]
        reps = sorted(set(ra) & set(rb))
        ratios = [ra[k] / rb[k] for k in reps]
        wins = sum(ra[k] > rb[k] for k in reps)
        va, vb = list(ra.values()), list(rb.values())
        disjoint = min(va) > max(vb) or min(vb) > max(va)
        ca, cb = statistics.median(cpu[w][a]), statistics.median(cpu[w][b])
        print(f"| {w} | {fmt(va)} | {fmt(vb)} | {statistics.median(ratios):.2f} | "
              f"{wins}/{len(reps)} | {'disjoint' if disjoint else 'overlap'} | "
              f"{ca:.3f} / {cb:.3f} ({ca / cb:.2f}x) |")


if __name__ == "__main__":
    main()
