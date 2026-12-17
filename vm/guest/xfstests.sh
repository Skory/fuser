#!/bin/sh
# fuse-xfstests' generic quick group on examples/zc_passthrough, as root, in one mode:
#   XFS_MODE=zc    --zero-copy (ZeroCopy: reads with read_from, writes with write_to)
#   XFS_MODE=pool  --io-uring  (Bufpool: the same filesystem, copied payloads)
# The exclusions are those of the repository's xfstests.sh, so the set matches what CI runs on
# `simple`. XFS_TESTS overrides the group with a comma-separated list of tests. Writes the check output and a
# pass/fail/notrun list per test to /var/out/xfstests-$XFS_MODE.{log,tsv}, and the failed
# tests' .out.bad files to /var/out/xfstests-$XFS_MODE-bad/. Every mount's stderr goes to
# /var/out/xfstests-$XFS_MODE-mounts.log, and the summary counts its io_uring modes and adds up
# its reads, writes and zero-copied ones, so a run shows which transport it tested.
set -u
mode=${XFS_MODE:-zc}
target=${TARGET:-/work/target/vm}
case $mode in
  zc) flags=--zero-copy ;;
  pool) flags=--io-uring ;;
  *) echo "unknown XFS_MODE $mode"; exit 2 ;;
esac
out=/var/out/xfstests-$mode
mounts=$out-mounts.log
rm -rf /tmp/fuse-xfstests "$out-bad" /var/tmp/fuse-xfstests "$mounts"
cp -a /opt/fuse-xfstests /tmp/fuse-xfstests
mkdir -p /tmp/xfstests-logs /tmp/zc-bin "$out-bad"
# fuse-xfstests mounts with `fuser --data-dir D --mount-point M [--suid] $FUSER_EXTRA_MOUNT_OPTIONS`
# and finds the mount by source `fuser` and type `fuse.fuser`
cat > /tmp/zc-bin/fuser <<EOF
#!/bin/sh
set -u
data= mnt= extra=
while [ \$# -gt 0 ]; do
  case \$1 in
    --data-dir) data=\$2; shift 2 ;;
    --mount-point) mnt=\$2; shift 2 ;;
    -v*) shift ;;
    *) extra="\$extra \$1"; shift ;;
  esac
done
exec $target/debug/examples/zc_passthrough --backing "\$data" --fsname fuser --subtype fuser \
  $flags \$extra "\$mnt" 2>> $mounts
EOF
chmod +x /tmp/zc-bin/fuser
export PATH=/tmp/zc-bin:$PATH
cd /tmp/fuse-xfstests || exit 1
grep -o '"generic/[0-9]*"' /work/xfstests.sh | tr -d '"' > xfs_excludes.txt
echo "$(wc -l < xfs_excludes.txt) tests excluded, as in xfstests.sh"
if [ -n "${XFS_TESTS:-}" ]; then set -- $(echo "$XFS_TESTS" | tr , " "); else set -- -g quick; fi
FUSER_EXTRA_MOUNT_OPTIONS="--auto-unmount --dev" ./check-fuser -E xfs_excludes.txt "$@" \
  > "$out.log" 2>&1
rc=$?
python3 /work/vm/guest/xfs_classify.py "$out.log" > "$out.tsv"
cp results/generic/*.bad "$out-bad/" 2>/dev/null
tail -5 "$out.log"
echo "xfstests $mode: $(grep -c 'ok$' "$out.tsv") ok, $(grep -c 'fail$' "$out.tsv") failed, \
$(grep -c 'notrun$' "$out.tsv") not run, $(grep -c 'excluded$' "$out.tsv") excluded; check exited $rc"
echo "mounts: $(grep -c 'io_uring mode' "$mounts") started; modes:" \
  "$(sed -n 's/.*io_uring mode \([A-Za-z]*\).*/\1/p' "$mounts" | sort | uniq -c | tr -s ' \n' ' ')"
awk '/^zc_passthrough: [0-9]+ reads/ { r += $2; zr += $4; w += $6; zw += $8; n++ }
  END { printf "counters of %d unmounts: %d reads, %d zero-copied; %d writes, %d zero-copied\n", n, r, zr, w, zw }' \
  "$mounts"
grep -h 'buffered writes to' "$mounts" | sed 's|to /[^ ]*|to the backing|' | sort | uniq -c
dmesg | grep -E 'WARNING:|BUG:|Oops|Kernel panic|Call Trace' && echo "dmesg has a WARNING or BUG"
exit 0
