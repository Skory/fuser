#!/bin/sh
# Zero-copy reads (M4): mounts examples/zc_passthrough over a backing directory and checks
# that every reader sees the backing bytes: zc_check.py (buffered, O_DIRECT, mmap, unaligned
# preads, past the end, sparse files) and fio random reads with crc32c verification, 4 jobs,
# buffered and O_DIRECT. As root the session must run ZeroCopy and serve every read
# zero-copied, with read_from and with data() (the bounce path), over 1, 2 and 4 rings, and
# with registered pools; as nobody it must fall back to Bufpool with a warning and pass the
# same checks. Fails on any
# difference and on a WARNING or BUG in dmesg. ZC_RUNS limits the runs (all by default).
set -u
target=${TARGET:-/work/target/vm}
zc=$target/debug/examples/zc_passthrough
here=$(dirname "$0")
work=/tmp/zc
backing=$work/backing
mnt=$work/mnt
log=$work/log
failed=

fail() { echo "FAIL: $*"; failed="$failed
  $*"; }

rm -rf "$work"
mkdir -p "$backing/files/dir" "$backing/fio" "$mnt"
for size in 0 1 4095 4096 4097 1048577 67108864; do
  head -c "$size" /dev/urandom > "$backing/files/f$size"
done
# Sparse: data islands at odd offsets in holes, and a file that is all hole
truncate -s 8M "$backing/files/sparse"
printf island | dd of="$backing/files/sparse" bs=1 seek=12345 conv=notrunc status=none
head -c 12288 /dev/urandom | dd of="$backing/files/sparse" bs=4096 seek=1000 conv=notrunc status=none
head -c 777 /dev/urandom | dd of="$backing/files/sparse" bs=1 seek=8387000 conv=notrunc status=none
truncate -s 3M "$backing/files/hole"
head -c 300001 /dev/urandom > "$backing/files/dir/nested"
# fio's verified layouts, written to the backing files directly: 4 jobs of 4 KiB and of 1 MiB
# blocks, each block carrying its crc32c and offset
fio_layout() {
  fio --name="$1" --directory="$backing/fio" --numjobs=4 --size="$2" --bs="$3" \
    --rw=write --verify=crc32c --do_verify=0 --verify_state_save=0 --output=/dev/null ||
    fail "fio layout $1"
}
fio_layout v4k 16M 4k
fio_layout v1m 32M 1M
chmod -R a+rX "$work"
chown nobody "$mnt"

as_user() {
  if [ "$1" = root ]; then shift; "$@"; else shift; setpriv --reuid=65534 --regid=65534 --clear-groups "$@"; fi
}

# fio random reads of a layout through the mount, verifying every block
fio_verify() {
  user=$1 name=$2 size=$3 bs=$4 direct=$5
  out=$(cd /tmp && as_user "$user" fio --name="$name" --directory="$mnt/fio" --numjobs=4 \
    --size="$size" --bs="$bs" --rw=randread --direct="$direct" --readonly --verify=crc32c \
    --verify_fatal=1 --verify_state_load=0 --group_reporting 2>&1)
  rc=$?
  errs=$(echo "$out" | grep -E 'err= *[1-9]|verify:|bad magic|crc32c' | head -5)
  if [ $rc -ne 0 ] || [ -n "$errs" ]; then
    fail "fio $name direct=$direct ($user, rc $rc): $errs"
    echo "$out" | tail -20
  else
    echo "ok fio $name bs=$bs direct=$direct: $(echo "$out" | grep -E '^ *read:' | head -1)"
  fi
}

# run NAME USER MODE ARGS...: mount, check, unmount, and match the log
run() {
  name=$1 user=$2 mode=$3; shift 3
  echo "=== $name: $user, $*"
  : > "$log"; chmod a+w "$log"
  as_user "$user" env RUST_LOG=warn "$zc" --backing "$backing" "$@" "$mnt" >> "$log" 2>&1 &
  pid=$!
  i=0
  until grep -q " $mnt " /proc/mounts; do
    i=$((i + 1))
    if [ $i -gt 100 ] || ! kill -0 $pid 2>/dev/null; then
      fail "$name: not mounted"; cat "$log"; return
    fi
    sleep 0.1
  done
  as_user "$user" python3 "$here/zc_check.py" "$backing/files" "$mnt/files" || fail "$name: zc_check"
  fio_verify "$user" v4k 16M 4k 0
  fio_verify "$user" v4k 16M 4k 1
  fio_verify "$user" v1m 32M 1M 0
  fio_verify "$user" v1m 32M 1M 1
  if [ "$user" = root ]; then umount "$mnt"; else as_user "$user" fusermount3 -u "$mnt"; fi
  wait $pid || fail "$name: zc_passthrough exited $?"
  cat "$log"
  grep -q "io_uring mode $mode " "$log" || fail "$name: not in mode $mode"
  counts=$(sed -n 's/^zc_passthrough: \([0-9]*\) reads, \([0-9]*\) zero-copied$/\1 \2/p' "$log")
  set -- $counts
  reads=${1:-0} zero=${2:-0}
  if [ "$reads" -eq 0 ]; then fail "$name: no reads counted"; fi
  case $mode in
    ZeroCopy) [ "$zero" -eq "$reads" ] || fail "$name: $zero of $reads reads zero-copied" ;;
    *) [ "$zero" -eq 0 ] || fail "$name: $zero reads zero-copied in mode $mode" ;;
  esac
  if grep -q "ERROR" "$log"; then fail "$name: errors logged"; fi
}

want() { [ -z "${ZC_RUNS:-}" ] || echo " $ZC_RUNS " | grep -q " $1 "; }

want zc4 && run zc4 root ZeroCopy --zero-copy --n-threads 4
want zc1 && run zc1 root ZeroCopy --zero-copy --n-threads 1
want zc2-128k && run zc2-128k root ZeroCopy --zero-copy --n-threads 2 --max-write 131072
# Registered pools and zero-copy slots in one buffer table per ring
want zc4-reg && run zc4-reg root ZeroCopy --zero-copy --io-uring-register-bufpool --n-threads 4 \
  --max-write 1048576
if want zc4-data; then
  run zc4-data root ZeroCopy --zero-copy --reply-data --n-threads 4
  grep -q "through ring .* bounce file" "$log" || fail "zc4-data: no bounce warning"
fi
if want user; then
  run user nobody Bufpool --zero-copy --n-threads 4
  grep -q "zero-copy needs CAP_SYS_ADMIN" "$log" || fail "user: no CAP_SYS_ADMIN warning"
fi
want user-data && run user-data nobody Bufpool --zero-copy --reply-data --n-threads 4
want pool && run pool root Bufpool --io-uring --n-threads 4

if dmesg | grep -E 'WARNING:|BUG:|Oops|Kernel panic|Call Trace'; then
  fail "dmesg has a WARNING, BUG, Oops or panic"
fi
if [ -n "$failed" ]; then echo "zc FAILED:$failed"; exit 1; fi
echo "zc passed on $(uname -r)"
