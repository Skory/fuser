#!/bin/sh
# verify-E6d finding 1: sequential 4 KiB O_DIRECT writes (fio psync, 64 MiB) to a tmpfs-backed
# zc_passthrough with the adaptive routes, after the mount's first write came through a
# write-only descriptor (`dd of=`), which before the fix made the probe cache tmpfs as
# writing inline. Arms, in an order that rotates each repetition:
#   before-wronly  BEFORE's binary, first write write-only
#   after-wronly   AFTER's binary, first write write-only
#   after-rw       AFTER's binary, no first write (fio's own read-write descriptor probes)
#   zc             AFTER's binary without the adaptive routes
# Prints one line per run: rep, arm, MB/s. REPS (5).
set -u
before=${BEFORE:?the zc_passthrough before the fix}
after=${AFTER:?the zc_passthrough after it}
b=/tmp/wo/backing m=/tmp/wo/mnt
mkdir -p /tmp/wo && mount -t tmpfs -o size=1G tmpfs /tmp/wo && mkdir -p $b $m
pid=
mnt() {
  log=$1; shift
  env RUST_LOG=warn "$@" --backing $b $m > "$log" 2>&1 &
  pid=$!
  i=0
  until grep -q " $m " /proc/mounts; do
    i=$((i + 1))
    if [ $i -gt 100 ] || ! kill -0 $pid 2>/dev/null; then echo "not mounted: $*"; cat "$log"; exit 1; fi
    sleep 0.1
  done
}
umnt() { umount $m; wait $pid; }
w4k() {
  (cd /tmp && fio --name=w --filename=$m/f4k --size=64M --bs=4k --rw=write --direct=1 \
    --ioengine=psync --output-format=json 2>/dev/null) \
    | python3 -c 'import json, sys; print("%.1f" % (json.load(sys.stdin)["jobs"][0]["write"]["bw"] / 1024))'
}
opts="--zero-copy --n-threads 4 --max-write 1048576"
run() { # ARM
  rm -f $b/*
  case $1 in
    before-wronly) mnt /tmp/wo/log $before $opts --io-uring-zero-copy-adaptive
      dd if=/dev/zero of=$m/first bs=4k count=1 status=none ;;
    after-wronly) mnt /tmp/wo/log $after $opts --io-uring-zero-copy-adaptive
      dd if=/dev/zero of=$m/first bs=4k count=1 status=none ;;
    after-rw) mnt /tmp/wo/log $after $opts --io-uring-zero-copy-adaptive ;;
    zc) mnt /tmp/wo/log $after $opts ;;
  esac
  echo "$rep $1 $(w4k)"
  umnt
}
arms="before-wronly after-wronly after-rw zc"
for rep in $(seq 1 "${REPS:-5}"); do
  for arm in $arms; do run $arm; done
  # rotate the order
  arms="$(echo $arms | cut -d' ' -f2-) $(echo $arms | cut -d' ' -f1)"
done
