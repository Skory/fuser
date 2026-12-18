#!/bin/sh
# transport-bench --around hook: holds each run until the host is quiet. Before a run it waits
# until the last QUIET_SECS (5) of vm/host-load.sh's 1 Hz samples (/var/out/host-load.tsv) all
# show the host busy outside this VM below QUIET_OTHER (25) percent of its CPUs, for at most
# QUIET_MAX (600) seconds; the run then goes ahead and its host load is in the TSV as always.
# On a shared host the guest's steal follows the rest of the host's load, which a check at
# boot alone does not hold back.
#
#   transport-bench ... --around /work/vm/guest/wait-quiet.sh
set -eu
[ "$1" = start ] || exit 0
samples=/var/out/host-load.tsv
[ -s "$samples" ] || exit 0
secs=${QUIET_SECS:-5} limit=${QUIET_OTHER:-25} waited=0
while [ "$waited" -lt "${QUIET_MAX:-600}" ]; do
  if tail -n "$secs" "$samples" | awk -v n="$secs" -v limit="$limit" \
      '!/^#/ && $4 < limit { ok++ } END { exit ok < n }'; then
    exit 0
  fi
  sleep 1
  waited=$((waited + 1))
done
echo "wait-quiet: host still busy after ${waited}s, running anyway" >&2
