#!/usr/bin/env python3
"""Tables for E6c from vm/bench-matrix.sh output directories (transport-bench --raw bench.tsv).

    analyze.py table DIR [--max-host-other PCT] [--cpu] PAIR...

One markdown table: per workload the median rate (or with --cpu the median server CPU from
the live threads' schedstat, server_cpu_live) of every transport in the run, then each PAIR,
"NUM|DEN" with the two transport names, as a paired ratio: the median over the repetitions of
NUM over DEN within the same repetition, "k/n" the repetitions NUM won (for CPU: used less),
and "disjoint" where the min-max spreads do not overlap. --max-host-other drops every run
whose host load outside the VM (host_other_pct, vm/host-load.sh) was above PCT, and a
repetition that lost either side of a pair.
"""
import csv
import statistics
import sys
from collections import defaultdict
from pathlib import Path


def load(run_dir, max_other, column):
    values = defaultdict(dict)  # (workload, transport) -> {rep: value}
    workloads, transports, units = [], [], {}
    dropped = 0
    for r in csv.DictReader(open(Path(run_dir) / "bench.tsv"), delimiter="\t"):
        if max_other is not None and float(r.get("host_other_pct") or 0) > max_other:
            dropped += 1
            continue
        values[(r["workload"], r["transport"])][int(r["rep"])] = float(r[column])
        units[r["workload"]] = r["cpu_unit"] if column != "rate" else r["unit"]
        if r["workload"] not in workloads:
            workloads.append(r["workload"])
        if r["transport"] not in transports:
            transports.append(r["transport"])
    return values, workloads, transports, units, dropped


def paired(values, workload, num, den, lower_wins):
    a, b = values.get((workload, num)), values.get((workload, den))
    if not a or not b:
        return "-"
    reps = sorted(set(a) & set(b))
    ratios = [a[i] / b[i] for i in reps if b[i]]
    if not ratios:
        return "-"
    wins = sum((a[i] < b[i]) if lower_wins else (a[i] > b[i]) for i in reps)
    xa, xb = [a[i] for i in reps], [b[i] for i in reps]
    disjoint = min(xa) > max(xb) or max(xa) < min(xb)
    return f"{statistics.median(ratios):.2f} ({wins}/{len(reps)}{', disjoint' if disjoint else ''})"


def table(args):
    run_dir, rest = args[0], args[1:]
    max_other, column, pairs = None, "rate", []
    i = 0
    while i < len(rest):
        if rest[i] == "--max-host-other":
            max_other = float(rest[i + 1])
            i += 2
        elif rest[i] == "--cpu":
            column = "server_cpu_live"
            i += 1
        else:
            pairs.append(rest[i].split("|", 1))
            i += 1
    values, workloads, transports, units, dropped = load(run_dir, max_other, column)
    head = ["workload"] + transports + [f"{n} / {d}" for n, d in pairs]
    print("| " + " | ".join(head) + " |")
    print("|" + "---|" * len(head))
    for w in workloads:
        cells = [f"{w} ({units[w]})"]
        for t in transports:
            v = list(values.get((w, t), {}).values())
            cells.append(f"{statistics.median(v):.4g}" if v else "-")
        for n, d in pairs:
            cells.append(paired(values, w, n, d, lower_wins=column != "rate"))
        print("| " + " | ".join(cells) + " |")
    if max_other is not None:
        print(f"\n{dropped} runs dropped with host other above {max_other:g}%")


if __name__ == "__main__":
    {"table": table}[sys.argv[1]](sys.argv[2:])
