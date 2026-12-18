#!/bin/sh
# E6e-2: under one hold of the shared VM lock, with load1 < 60 and the guest pinned to the
# three idlest SMT pairs, runs each STEP file (a shell fragment sourced in the tree) in order.
#   steps.sh STEPFILE...
set -eu
tree=$HOME/work/fuser-e6e-2
exec 9>"$HOME/work/fuser-vm.lock"
echo "waiting for the VM lock ($(date -u +%H:%M:%SZ))"
flock 9
echo "lock taken ($(date -u +%H:%M:%SZ))"
cd "$tree"
export VM_LOCK= IMAGE=fuser-uring-vm-e6e2 VM_NAME=fuser-vm-e6e2 REPS=${REPS:-7}
for step in "$@"; do
  while :; do
    l=$(cut -d' ' -f1 /proc/loadavg)
    [ "$(echo "$l < 60" | bc)" = 1 ] && break
    echo "load1 $l, waiting"; sleep 30
  done
  CPUSET=$(mpstat -P ALL 5 1 | awk '/^Average/ && $2 ~ /^[0-9]+$/ { print $2, $NF }' | awk '
    { idle[$1] = $2 }
    END { for (c = 0; c < 24; c++) print idle[c] + idle[c + 24], c "," c + 24 }' |
    sort -rn | head -3 | cut -d' ' -f2 | paste -sd,)
  export CPUSET
  echo "=== step $step: cpuset $CPUSET, load $(cat /proc/loadavg) ($(date -u +%H:%M:%SZ))"
  ( . "$step" ) || echo "step $step failed: $?"
done
echo "done ($(date -u +%H:%M:%SZ))"
