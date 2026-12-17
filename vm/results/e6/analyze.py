#!/usr/bin/env python3
"""Tables for E6 from vm/bench-matrix.sh output directories (each holds a transport-bench
--raw bench.tsv).

    analyze.py runs DIR...        every run: median rate and server CPU per workload and
                                  transport, and each transport's paired ratio to a base
    analyze.py crossover DIR...   zero-copy over pool per block size, rate and server CPU, and
                                  the crossover: the first size where zero-copy is ahead (CPU:
                                  uses no more) in all repetitions but at most one
    analyze.py rss DIR...         the servers' memory after each run's last workload
    analyze.py ratio DIR WORKLOAD NUM DEN [cpu|cpulive]
                                  one paired ratio, as the P-table uses it

A paired ratio divides the two transports' rates within each repetition, which ran back to
back; the cell is the median of those ratios, "k/n" the repetitions where the numerator won,
and "disjoint" marks min-max spreads that do not overlap (the plan's bar for a win).
"""
import csv
import statistics
import sys
from collections import defaultdict
from pathlib import Path


# Columns in the plan's order: dev, uring (PerEntry), pool, pool+reg, zc, libfuse
ORDER = ["/dev/fuse", "io_uring entry", "io_uring", "io_uring reg", "io_uring zc",
         "io_uring zc+link", "libfuse io_uring", "libfuse bufpool", "libfuse zc"]


def load(run_dir):
    rows = list(csv.DictReader(open(Path(run_dir) / "bench.tsv"), delimiter="\t"))
    rate = defaultdict(dict)  # (workload, transport) -> {rep: rate}
    cpu = defaultdict(dict)
    cpulive = defaultdict(dict)  # live threads' schedstat, where the TSV has it
    rss = defaultdict(dict)
    other = []
    workloads, transports = [], []
    for r in rows:
        key = (r["workload"], r["transport"])
        rep = int(r["rep"])
        rate[key][rep] = float(r["rate"])
        cpu[key][rep] = float(r["server_cpu"])
        if r.get("server_cpu_live"):
            cpulive[key][rep] = float(r["server_cpu_live"])
        rss[key][rep] = (int(r["server_rss_kb"]), int(r["server_anon_kb"]))
        if r.get("host_other_pct"):
            other.append(float(r["host_other_pct"]))
        if r["workload"] not in workloads:
            workloads.append(r["workload"])
        if r["transport"] not in transports:
            transports.append(r["transport"])
    transports.sort(key=lambda t: ORDER.index(t) if t in ORDER else len(ORDER))
    units = {r["workload"]: (r["unit"], r["cpu_unit"]) for r in rows}
    return dict(rate=rate, cpu=cpu, cpulive=cpulive, rss=rss, workloads=workloads, transports=transports,
                units=units, other=other)


def paired(d, workload, num, den, table="rate"):
    """(median ratio, wins, n, disjoint) of num over den, or None."""
    a, b = d[table].get((workload, num)), d[table].get((workload, den))
    if not a or not b:
        return None
    reps = sorted(set(a) & set(b))
    ratios = [a[i] / b[i] for i in reps if b[i]]
    if not ratios:
        return None
    if table in ("cpu", "cpulive"):
        wins = sum(a[i] < b[i] for i in reps)
    else:
        wins = sum(a[i] > b[i] for i in reps)
    # Either way round: a disjoint loss is as clear as a disjoint win
    disjoint = min(a.values()) > max(b.values()) or max(a.values()) < min(b.values())
    return statistics.median(ratios), wins, len(reps), disjoint


def fmt_ratio(p):
    if p is None:
        return "-"
    r, w, n, disjoint = p
    return f"{r:.2f} ({w}/{n}{', disjoint' if disjoint else ''})"


def median(values):
    return statistics.median(values) if values else float("nan")


def runs(dirs):
    for run_dir in dirs:
        d = load(run_dir)
        name = Path(run_dir).name
        ts = d["transports"]
        base = "io_uring entry" if "io_uring entry" in ts else ts[0]
        others = [t for t in ts if t != base]
        print(f"\n### {name}\n")
        meta = Path(run_dir) / "meta.txt"
        if meta.exists():
            for line in open(meta):
                if line.startswith(("backing:", "guest command:", "image:", "commit:")):
                    print(f"- {line.strip()}")
        if d["other"]:
            o = sorted(d["other"])
            print(f"- host load outside the VM (host other %, per run): median {median(o):.1f}, "
                  f"90th percentile {o[int(0.9 * (len(o) - 1))]:.1f}, max {o[-1]:.1f}")
        print()
        print("| workload | " + " | ".join(ts) + " | " + " | ".join(f"{t} / {base}" for t in others) + " |")
        print("|---" * (1 + len(ts) + len(others)) + "|")
        for w in d["workloads"]:
            unit = d["units"][w][0]
            cells = [f"{median(list(d['rate'].get((w, t), {}).values())):.0f}" for t in ts]
            ratios = [fmt_ratio(paired(d, w, t, base)) for t in others]
            print(f"| {w} ({unit}) | " + " | ".join(cells) + " | " + " | ".join(ratios) + " |")
        print(f"\nServer CPU (median; s/GiB or us/op), and each transport's paired ratio to {base}"
              " (wins = less CPU):\n")
        print("| workload | " + " | ".join(ts) + " | " + " | ".join(f"{t} / {base}" for t in others) + " |")
        print("|---" * (1 + len(ts) + len(others)) + "|")
        for w in d["workloads"]:
            cells = [f"{median(list(d['cpu'].get((w, t), {}).values())):.3f}" for t in ts]
            ratios = [fmt_ratio(paired(d, w, t, base, 'cpu')) for t in others]
            print(f"| {w} | " + " | ".join(cells) + " | " + " | ".join(ratios) + " |")


def crossover(dirs):
    print("| run | pattern | " + " | ".join(f"{1 << s >> 10}k" if s < 20 else "1M" for s in range(12, 21))
          + " | crossover |")
    print("|---" * 12 + "|")
    for run_dir in dirs:
        d = load(run_dir)
        for pattern in ("read", "write"):
            for table in ("rate", "cpu"):
                cells, cross = [], "-"
                for shift in range(12, 21):
                    size = f"{1 << shift >> 10}k" if shift < 20 else "1M"
                    w = f"{pattern} {size} direct x1"
                    p = paired(d, w, "io_uring zc", "io_uring", table)
                    cells.append(fmt_ratio(p).replace(", disjoint", "*"))
                    better = p and (p[0] >= 1.0 if table == "rate" else p[0] <= 1.0)
                    if better and cross == "-" and p[1] >= p[2] - 1:
                        cross = size
                label = pattern if table == "rate" else f"{pattern} CPU"
                if any(c != "-" for c in cells):
                    print(f"| {Path(run_dir).name} | {label} | " + " | ".join(cells)
                          + f" | {cross} |")


def rss(dirs):
    """Server memory after the last workload of each run (the meta suite's stat x8)."""
    for run_dir in dirs:
        d = load(run_dir)
        last = d["workloads"][-1]
        print(f"\n{Path(run_dir).name}, after '{last}' (median of the repetitions, MiB):\n")
        print("| transport | VmRSS | RssAnon |")
        print("|---|---|---|")
        for t in d["transports"]:
            vals = list(d["rss"].get((last, t), {}).values())
            if vals:
                total = median([v[0] for v in vals]) / 1024
                anon = median([v[1] for v in vals]) / 1024
                print(f"| {t} | {total:.1f} | {anon:.1f} |")


def ratio(args):
    run_dir, workload, num, den = args[:4]
    table = args[4] if len(args) > 4 else "rate"
    print(fmt_ratio(paired(load(run_dir), workload, num, den, table)))


if __name__ == "__main__":
    cmd, rest = sys.argv[1], sys.argv[2:]
    {"runs": runs, "crossover": crossover, "rss": rss, "ratio": ratio}[cmd](rest)
