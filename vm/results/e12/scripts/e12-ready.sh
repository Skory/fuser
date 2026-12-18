#!/bin/sh
# The ready path alone: E11's build against E12's, with no wait and no Resume, three arms so
# that the rotation varies their order
set -eu
ARMS="async-dio@e11 async-dio sync-dio" ROWS="read:128k:1 read:128k:4" REPS=9 SECS=5 \
  /work/vm/guest/async_cost.sh
mv /var/out/async-cost.tsv /var/out/e12/ready.tsv
