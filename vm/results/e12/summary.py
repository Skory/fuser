#!/usr/bin/env python3
"""E12 tables from vm/guest/async_cost.sh's TSV.

    summary.py TSV

For each row and each wait (none, yield, sleep, blocking, task): the median over repetitions of
fio's mean completion latency (us) and the server's context switches and CPU (us) per request,
for E11's adapter (async-dio[+WAIT]@e11) and for Resume::RingThread (async-dio+WAIT+ring, or
async-dio for no wait, which is E11's path on this build), with the min-max range of the
latency. The last columns: the median of the within-repetition rate ratio E12 / E11, and how
many repetitions E12 won. sync-dio is the sync reference.
"""
import csv
import statistics
import sys
from collections import defaultdict

WAITS = ["none", "yield", "sleep", "blocking", "task"]


def arms(wait):
    if wait == "none":
        return "async-dio@e11", "async-dio"
    return f"async-dio+{wait}@e11", f"async-dio+{wait}+ring"


def med(rows, key):
    return statistics.median(float(r[key]) for r in rows)


def lat(rows):
    values = [float(r["clat_us"]) for r in rows]
    return f"{statistics.median(values):.1f} ({min(values):.1f}-{max(values):.1f})"


def main():
    cells = defaultdict(list)
    rate = {}
    rows = []
    with open(sys.argv[1]) as f:
        for r in csv.DictReader(f, delimiter="\t"):
            if r["errors"] != "0":
                sys.exit(f"errors in {r}")
            cells[(r["row"], r["arm"])].append(r)
            rate[(r["rep"], r["row"], r["arm"])] = float(r["MBps"])
            if r["row"] not in rows:
                rows.append(r["row"])
    print("| row | wait | E11 clat us | E12 clat us | csw/req E11 → E12 | CPU us/req E11 → E12 "
          "| E12/E11 rate (won) | sync-dio clat us |")
    print("|---|---|---|---|---|---|---|---|")
    for row in rows:
        sync = cells[(row, "sync-dio")]
        for wait in WAITS:
            old, new = arms(wait)
            a, b = cells.get((row, old)), cells.get((row, new))
            if not a or not b:
                continue
            ratios = [rate[(r["rep"], row, new)] / rate[(r["rep"], row, old)] for r in a
                      if (r["rep"], row, new) in rate]
            won = sum(x > 1 for x in ratios)
            print(f"| {row} | {wait} | {lat(a)} | {lat(b)} "
                  f"| {med(a, 'server_csw_per_req'):.2f} → {med(b, 'server_csw_per_req'):.2f} "
                  f"| {med(a, 'server_cpu_us_per_req'):.1f} → {med(b, 'server_cpu_us_per_req'):.1f} "
                  f"| {statistics.median(ratios):.2f} ({won}/{len(ratios)}) "
                  f"| {lat(sync) if sync else '-'} |")


if __name__ == "__main__":
    main()
