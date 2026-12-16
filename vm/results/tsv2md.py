#!/usr/bin/env python3
"""Markdown tables from `transport-bench --raw` TSVs: median (min-max) per workload and
transport, and the ratio of medians of one base transport to each other one, with a verdict
("win"/"loss") only where the two min-max spreads are disjoint.

    vm/results/tsv2md.py bench.tsv [more.tsv ...] [--max-host-other 5] [--base io_uring]

--max-host-other keeps only quiet runs, those whose mean host load outside the VM's container
was below that percentage (runs without a host sample are dropped too), and prints n per
cell: a cell with 2-3 runs makes no claim on its own. Rate, server CPU and, when the TSV has
them, server VmRSS and RssAnon after the run are tabulated.
"""
import argparse
import csv
import statistics
from collections import defaultdict


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("tsv", nargs="+")
    ap.add_argument("--max-host-other", type=float,
                    help="keep runs whose host_other_pct is below this")
    ap.add_argument("--base", help="transport the ratios compare (default: io_uring, else "
                    "the first column)")
    ap.add_argument("--no-cpu", action="store_true")
    args = ap.parse_args()

    all_rows = []
    for path in args.tsv:
        with open(path, newline="") as f:
            all_rows.extend(csv.DictReader(f, delimiter="\t"))
    rows = all_rows
    if args.max_host_other is not None:
        rows = [r for r in rows
                if r["host_other_pct"] and float(r["host_other_pct"]) < args.max_host_other]
    workloads = list(dict.fromkeys(r["workload"] for r in all_rows))
    transports = list(dict.fromkeys(r["transport"] for r in all_rows))
    base = args.base or ("io_uring" if "io_uring" in transports else transports[0])
    others = [t for t in transports if t != base]
    with_rss = all(r.get("server_rss_kb") for r in all_rows)
    with_anon = all(r.get("server_anon_kb") for r in all_rows)

    rate, cpu, rss, anon = (defaultdict(list) for _ in range(4))
    # From every run, so a workload whose runs were all filtered out still has its units
    unit = {r["workload"]: r["unit"] for r in all_rows}
    cpu_unit = {r["workload"]: r["cpu_unit"] for r in all_rows}
    rss_unit = {w: "MiB" for w in workloads}
    for r in rows:
        key = (r["workload"], r["transport"])
        rate[key].append(float(r["rate"]))
        cpu[key].append(float(r["server_cpu"]))
        if with_rss:
            rss[key].append(float(r["server_rss_kb"]) / 1024)
        if with_anon:
            anon[key].append(float(r["server_anon_kb"]) / 1024)

    def cell(xs, decimals):
        if not xs:
            return "-"
        n = f" n={len(xs)}" if args.max_host_other is not None else ""
        return (f"{statistics.median(xs):.{decimals}f} "
                f"({min(xs):.{decimals}f}-{max(xs):.{decimals}f}){n}")

    def ratio(a, b, higher_better):
        if not a or not b:
            return "-"
        hi, lo = (a, b) if higher_better else (b, a)
        verdict = "win" if min(hi) > max(lo) else "loss" if max(hi) < min(lo) else "overlap"
        return f"{statistics.median(a) / statistics.median(b):.2f}x {verdict}"

    def table(src, decimals, units, title, higher_better):
        header = (["workload"] + [f"`{t}`" for t in transports]
                  + [f"{base} / {t}" for t in others])
        print(f"\n**{title}**\n")
        print("| " + " | ".join(header) + " |")
        print("|" + "---|" * len(header))
        for w in workloads:
            cells = [f"{w} ({units[w]})"]
            cells += [cell(src[(w, t)], decimals) for t in transports]
            cells += [ratio(src[(w, base)], src[(w, t)], higher_better) for t in others]
            print("| " + " | ".join(cells) + " |")

    quiet = (f", runs with host other < {args.max_host_other}%"
             if args.max_host_other is not None else "")
    table(rate, 0, unit, f"Rate, median (min-max){quiet}; ratio of medians, \"win\"/\"loss\" "
          "only when the spreads are disjoint", True)
    if not args.no_cpu:
        table(cpu, 3, cpu_unit, f"Server CPU per GiB or per op{quiet}; \"win\" = less CPU",
              False)
    if with_rss:
        table(rss, 1, rss_unit, f"Server RSS (VmRSS) after the run{quiet}; "
              "\"win\" = less memory", False)
    if with_anon:
        table(anon, 1, rss_unit, f"Server private memory (RssAnon) after the run{quiet}; "
              "\"win\" = less memory", False)


if __name__ == "__main__":
    main()
