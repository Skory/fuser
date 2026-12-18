#!/bin/sh
# The per-request cost of E10's adapter (async@e10) and E11's (async-dio@e11) against sync, rechecked
set -eu
ARMS="bench sync-dio async@e10 async-dio@e11" ROWS="read:128k:1 write:128k:1 write:128k:4" \
  REPS=${REPS:-7} SECS=5 /work/vm/guest/async_cost.sh
mv /var/out/async-cost.tsv /var/out/e12-recheck.tsv
