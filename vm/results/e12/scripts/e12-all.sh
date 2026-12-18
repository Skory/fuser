#!/bin/sh
# Every E12 guest step in one guest: a 1-rep smoke of the main run (stops here if it fails),
# the main run, the E10/E11 recheck, then vm/guest/test.sh. Logs and TSVs under /var/out/e12/
set -u
o=/var/out/e12
mkdir -p $o
step() { name=$1; shift; echo "== $name $(date -u +%FT%TZ)" >> $o/steps; "$@" > $o/$name.log 2>&1; rc=$?; echo "$name rc=$rc $(date -u +%FT%TZ)" >> $o/steps; return $rc; }
reset_disk() { umount /tmp/b 2>/dev/null; true; }
step smoke env REPS=1 SECS=1 /var/out/e12-main.sh || exit 1
mv /var/out/e12-main.tsv $o/smoke.tsv; reset_disk
step main /var/out/e12-main.sh && mv /var/out/e12-main.tsv $o/main.tsv; reset_disk
step recheck /var/out/e12-recheck.sh && mv /var/out/e12-recheck.tsv $o/recheck.tsv; reset_disk
step vmtest /work/vm/guest/test.sh
