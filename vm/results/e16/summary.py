#!/usr/bin/env python3
"""Per (backing, bs, extents): median, min and max of throughput and server CPU per GiB over
the reps of an extents_bench.sh runs.tsv, and the median's change against 1 extent.
Usage: summary.py runs.tsv [after.tsv]: with two files, the second's medians against the
first's for the same row."""
import csv
import statistics
import sys


def load(path):
    rows = {}
    with open(path) as f:
        for r in csv.DictReader(f, delimiter="\t"):
            key = (r["backing"], r["bs"], int(r["extents"]))
            rows.setdefault(key, []).append(r)
    return rows


def stats(rs, field, scale=1.0):
    xs = [float(r[field]) * scale for r in rs]
    return statistics.median(xs), min(xs), max(xs)


def main():
    runs = [load(p) for p in sys.argv[1:]]
    first = runs[0]
    hdr = "| backing | bs | extents | MiB/s median (min-max) | vs 1 extent | server CPU s/GiB median (min-max) | vs 1 extent |"
    if len(runs) == 2:
        hdr += " after MiB/s median (min-max) | after vs 1 extent | after CPU s/GiB | after/before MiB/s |"
    print(hdr)
    print("|" + "---|" * (hdr.count("|") - 1))
    for key in sorted(first, key=lambda k: (k[0], k[1] != "128k", k[2])):
        backing, bs, n = key
        bw = stats(first[key], "KiB_s", 1 / 1024)
        cpu = stats(first[key], "server_cpu_s_per_GiB")
        base_bw = stats(first[(backing, bs, 1)], "KiB_s", 1 / 1024)[0]
        base_cpu = stats(first[(backing, bs, 1)], "server_cpu_s_per_GiB")[0]
        line = (f"| {backing} | {bs} | {n} | {bw[0]:.0f} ({bw[1]:.0f}-{bw[2]:.0f}) | "
                f"{100 * (bw[0] / base_bw - 1):+.1f}% | {cpu[0]:.4f} ({cpu[1]:.4f}-{cpu[2]:.4f}) | "
                f"{100 * (cpu[0] / base_cpu - 1):+.1f}% |")
        if len(runs) == 2 and key in runs[1]:
            after = runs[1]
            abw = stats(after[key], "KiB_s", 1 / 1024)
            acpu = stats(after[key], "server_cpu_s_per_GiB")
            abase = stats(after[(backing, bs, 1)], "KiB_s", 1 / 1024)[0]
            line += (f" {abw[0]:.0f} ({abw[1]:.0f}-{abw[2]:.0f}) | {100 * (abw[0] / abase - 1):+.1f}% | "
                     f"{acpu[0]:.4f} | {100 * (abw[0] / bw[0] - 1):+.1f}% |")
        print(line)


main()
