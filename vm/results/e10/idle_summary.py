#!/usr/bin/env python3
"""Markdown tables from vm/guest/idle_mem.sh's TSVs: median (min-max) over repetitions.

    idle_summary.py DIR    (DIR holds idle-mem.tsv and idle-next.tsv)
"""

import csv
import statistics
import sys
from collections import defaultdict


def spread(values, fmt):
    med = statistics.median(values)
    return f"{fmt.format(med)} ({fmt.format(min(values))}-{fmt.format(max(values))})"


def rows(path):
    with open(path) as f:
        return list(csv.DictReader(f, delimiter="\t"))


def main():
    d = sys.argv[1]
    mem = rows(f"{d}/idle-mem.tsv")
    nxt = rows(f"{d}/idle-next.tsv")
    arms = list(dict.fromkeys(r["arm"] for r in nxt))
    # Per rep: anon right after the burst (first idle sample), at the end of the idle time,
    # LazyFree at the end, and anon after the next burst
    at = defaultdict(lambda: defaultdict(list))
    for r in mem:
        at[(r["arm"], r["rep"])][r["phase"]].append(r)
    cols = defaultdict(lambda: defaultdict(list))
    for (arm, _rep), phases in at.items():
        idle = phases["idle"]
        mib = lambda r, k: int(r[k]) / 1024
        cols[arm]["mounted"].append(mib(phases["mounted"][0], "anon_kb"))
        cols[arm]["burst"].append(mib(idle[0], "anon_kb"))
        cols[arm]["idle"].append(mib(idle[-1], "anon_kb"))
        cols[arm]["rss_idle"].append(mib(idle[-1], "rss_kb"))
        cols[arm]["lazy"].append(mib(idle[-1], "lazyfree_kb"))
        cols[arm]["next"].append(mib(phases["after-next"][0], "anon_kb"))
        # When anon first fell 1 MiB below its value after the burst
        drop = next((int(r["t_ms"]) for r in idle
                     if int(r["anon_kb"]) < int(idle[0]["anon_kb"]) - 1024), None)
        if drop is not None:
            cols[arm]["drop_ms"].append(drop)
    for r in nxt:
        c = cols[r["arm"]]
        for k in ("first_us", "median8_us", "sum32_ms", "wall4_ms", "minflt",
                  "burst_read_mbs", "burst_write_mbs"):
            c[k].append(float(r[k]))
    print("**Server memory, RssAnon in MiB: median (min-max) over repetitions**\n")
    print("| arm | mounted | after the burst | after idle (end) | VmRSS after idle | LazyFree after idle | anon fell at (ms) | after the next burst |")
    print("|---|---|---|---|---|---|---|---|")
    for a in arms:
        c = cols[a]
        drop = spread(c["drop_ms"], "{:.0f}") if c["drop_ms"] else "-"
        print(f"| {a} | {spread(c['mounted'], '{:.1f}')} | {spread(c['burst'], '{:.1f}')} | "
              f"{spread(c['idle'], '{:.1f}')} | {spread(c['rss_idle'], '{:.1f}')} | "
              f"{spread(c['lazy'], '{:.1f}')} | {drop} | {spread(c['next'], '{:.1f}')} |")
    print("\n**The next burst after idle: one reader's first 32 O_DIRECT 1 MiB reads, then 4 "
          "readers of 16 MiB; server minor faults across it**\n")
    print("| arm | first read (us) | median of first 8 (us) | 32 reads (ms) | 4 readers (ms) | server minor faults | burst read MB/s | burst write MB/s |")
    print("|---|---|---|---|---|---|---|---|")
    for a in arms:
        c = cols[a]
        print(f"| {a} | {spread(c['first_us'], '{:.0f}')} | {spread(c['median8_us'], '{:.0f}')} | "
              f"{spread(c['sum32_ms'], '{:.2f}')} | {spread(c['wall4_ms'], '{:.1f}')} | "
              f"{spread(c['minflt'], '{:.0f}')} | {spread(c['burst_read_mbs'], '{:.0f}')} | "
              f"{spread(c['burst_write_mbs'], '{:.0f}')} |")


if __name__ == "__main__":
    main()
