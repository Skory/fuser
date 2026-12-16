#!/bin/sh
# Guest side of `make vm_bench`: transport-bench on a 1 GiB backing file in guest tmpfs.
# Arguments are passed to transport-bench; writes /var/out/bench.{txt,tsv}.
set -eu
target=/work/target/vm
backing=/dev/shm/fuser-bench
/work/vm/guest/probe.sh
mkdir -p "$backing"
dd if=/dev/urandom of="$backing/data" bs=1M count=1024 status=none
# The host samples land in /var/out/host-load.tsv; their clock should match the guest's
sleep 2
if [ -s /var/out/host-load.tsv ]; then
  last=$(tail -n 1 /var/out/host-load.tsv | cut -f 1)
  echo "guest clock minus last host sample: $(( $(date +%s%3N) - last )) ms (sampled at 1 Hz)"
  set -- --host-load /var/out/host-load.tsv "$@"
fi
FUSER_TESTS_PREBUILT=$target "$target/release/fuser-tests" transport-bench \
  --backing-dir "$backing" --raw /var/out/bench.tsv "$@" > /var/out/bench.txt
cat /var/out/bench.txt
