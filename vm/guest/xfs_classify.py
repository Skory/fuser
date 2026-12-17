#!/usr/bin/env python3
"""One line per test of a fuse-xfstests check log: name, then ok, fail, notrun or excluded.

    xfs_classify.py check.log > results.tsv
"""
import re, sys
res, order, failed = {}, [], set()
for line in open(sys.argv[1]):
    m = re.match(r'^(generic/\d+)', line)
    if m:
        t = m.group(1)
        if '[not run]' in line: r = 'notrun'
        elif '[expunged]' in line: r = 'excluded'
        elif re.search(r'\[failed|output mismatch|- no qualified output', line): r = 'fail'
        else: r = 'ok'
        if t not in res: order.append(t)
        res[t] = r
    if line.startswith('Failures:'):
        failed.update(line.split()[1:])
for t in order:
    print(f"{t}\t{'fail' if t in failed else res[t]}")
