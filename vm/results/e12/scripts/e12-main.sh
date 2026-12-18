#!/bin/sh
# E12 main run: the pending path with each kind of wait, E11's adapter against Resume::RingThread
set -eu
arms="sync-dio async-dio@e11 async-dio"
for k in yield sleep blocking task; do arms="$arms async-dio+$k@e11 async-dio+$k+ring"; done
ARMS="$arms" ROWS="read:128k:1 read:128k:4 write:128k:1 write:128k:4" REPS=${REPS:-7} SECS=${SECS:-5} \
  /work/vm/guest/async_cost.sh
mv /var/out/async-cost.tsv /var/out/e12-main.tsv
