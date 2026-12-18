#!/usr/bin/env python3
"""Paired ratios for E6e-2 from vm/bench-matrix.sh output directories.

    ratios.py DIR [--cpu] PAIR...

Per workload and PAIR ("NUM|DEN", two transport names as bench.tsv has them): the median over
the repetitions of NUM / DEN within one repetition, the min-max of those ratios, and "k/n",
the repetitions NUM won (higher rate, or with --cpu less server CPU per GiB). Arms ran
interleaved in the same guest, so only the ratios are compared, never absolute numbers.
"""
import csv
import statistics
import sys
from collections import defaultdict
from pathlib import Path


def main():
    run_dir, rest = sys.argv[1], sys.argv[2:]
    column = "rate"
    if "--cpu" in rest:
        rest.remove("--cpu")
        column = "server_cpu_live"
    values = defaultdict(dict)
    workloads = []
    for r in csv.DictReader(open(Path(run_dir) / "bench.tsv"), delimiter="\t"):
        values[(r["workload"], r["transport"])][int(r["rep"])] = float(r[column])
        if r["workload"] not in workloads:
            workloads.append(r["workload"])
    pairs = [p.split("|") for p in rest]
    print("| workload | " + " | ".join(f"{n} / {d}" for n, d in pairs) + " |")
    print("|---|" + "---|" * len(pairs))
    for w in workloads:
        cells = []
        for num, den in pairs:
            a, b = values.get((w, num)), values.get((w, den))
            reps = sorted(set(a or {}) & set(b or {}))
            ratios = [a[i] / b[i] for i in reps if b[i]]
            if not ratios:
                cells.append("-")
                continue
            lower = column != "rate"
            wins = sum((a[i] < b[i]) if lower else (a[i] > b[i]) for i in reps)
            cells.append(f"{statistics.median(ratios):.2f} ({min(ratios):.2f}-{max(ratios):.2f}, "
                         f"{wins}/{len(reps)})")
        print(f"| {w} | " + " | ".join(cells) + " |")


if __name__ == "__main__":
    main()
