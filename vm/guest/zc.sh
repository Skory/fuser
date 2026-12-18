#!/bin/sh
# Zero-copy reads (M4) and writes (M5): mounts examples/zc_passthrough over a backing
# directory and checks that every reader sees the backing bytes and every writer's bytes reach
# them: zc_check.py (buffered, O_DIRECT, mmap, unaligned preads, past the end, sparse files),
# zc_write_check.py (buffered, O_DIRECT and mmap writers over the same sizes, unaligned
# overwrites, a hole), fio random reads and random writes with crc32c verification, 4 jobs,
# buffered and O_DIRECT. As root the session must run ZeroCopy and serve every read and write
# zero-copied, with read_from/write_to and with data()/the default write_zero_copy (the bounce
# paths), over 1, 2 and 4 rings, with registered pools and with the writeback cache; as nobody
# it must fall back to Bufpool with a warning and pass the same checks. Without the opt-in to
# zero-copied writes (--no-zero-copy-writes) reads stay zero-copied and every write is copied. Fails on any
# difference and on a WARNING or BUG in dmesg. ZC_RUNS limits the runs (all by default).
# ZC_EXAMPLE=async_zc_passthrough runs the same checks on the AsyncFilesystem example, which
# cannot count zero-copied reads, only those it answered from a file: there every read must be
# answered from a file (none with --reply-data), and a zero-copied read shows as the absence of
# the bounce warning that answering one with bytes logs.
set -u
target=${TARGET:-/work/target/vm}
example=${ZC_EXAMPLE:-zc_passthrough}
zc=$target/debug/examples/$example
here=$(dirname "$0")
work=/tmp/zc
backing=$work/backing
mnt=$work/mnt
log=$work/log
failed=

fail() { echo "FAIL: $*"; failed="$failed
  $*"; }

rm -rf "$work"
mkdir -p "$backing/files/dir" "$backing/fio" "$backing/writes" "$backing/fiow" "$mnt"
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
chown nobody "$mnt" "$backing/writes" "$backing/fiow"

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

# fio random writes through the mount, each block read back and verified after the writes
fio_write_verify() {
  user=$1 bs=$2 direct=$3
  out=$(cd /tmp && as_user "$user" fio --name="w$bs" --directory="$mnt/fiow" --numjobs=4 \
    --size=16M --bs="$bs" --rw=randwrite --direct="$direct" --verify=crc32c --verify_fatal=1 \
    --verify_state_save=0 --group_reporting 2>&1)
  rc=$?
  errs=$(echo "$out" | grep -E 'err= *[1-9]|verify:|bad magic|crc32c' | head -5)
  if [ $rc -ne 0 ] || [ -n "$errs" ]; then
    fail "fio randwrite bs=$bs direct=$direct ($user, rc $rc): $errs"
    echo "$out" | tail -20
  else
    echo "ok fio randwrite bs=$bs direct=$direct: $(echo "$out" | grep -E '^ *write:' | head -1)"
  fi
}

# run NAME USER MODE ARGS...: mount, check, unmount, and match the log
run() {
  name=$1 user=$2 mode=$3; shift 3
  case " $* " in *" --bounce-writes "*) bounce=1 ;; *) bounce=0 ;; esac
  case " $* " in *" --no-zero-copy-writes "*) zcw=0 ;; *) zcw=1 ;; esac
  case " $* " in *" --reply-data "*) data=1 ;; *) data=0 ;; esac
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
  rm -rf "$backing/writes"/* "$backing/fiow"/*
  as_user "$user" python3 "$here/zc_write_check.py" "$mnt/writes" "$backing/writes" ||
    fail "$name: zc_write_check"
  fio_write_verify "$user" 4k 0
  fio_write_verify "$user" 4k 1
  fio_write_verify "$user" 1M 0
  fio_write_verify "$user" 1M 1
  if [ "$user" = root ]; then umount "$mnt"; else as_user "$user" fusermount3 -u "$mnt"; fi
  wait $pid || fail "$name: $example exited $?"
  cat "$log"
  grep -q "io_uring mode $mode " "$log" || fail "$name: not in mode $mode"
  if [ "$example" = zc_passthrough ]; then
    counts=$(sed -n 's/^zc_passthrough: \([0-9]*\) reads, \([0-9]*\) zero-copied; \([0-9]*\) writes, \([0-9]*\) zero-copied$/\1 \2 \3 \4/p' "$log")
  else
    counts=$(sed -n "s/^$example: \\([0-9]*\\) reads, \\([0-9]*\\) from a file; \\([0-9]*\\) writes, \\([0-9]*\\) zero-copied$/\\1 \\2 \\3 \\4/p" "$log")
  fi
  [ -n "$counts" ] || fail "$name: no counts from $example"
  set -- $counts
  reads=${1:-0} zero=${2:-0} writes=${3:-0} zwrites=${4:-0}
  if [ "$reads" -eq 0 ]; then fail "$name: no reads counted"; fi
  if [ "$example" != zc_passthrough ]; then
    # `zero` counts the reads answered from a file: all of them, or none with --reply-data
    files=$zero
    if [ "$data" = 1 ]; then want_files=0; else want_files=$reads; fi
    [ "$files" -eq "$want_files" ] || fail "$name: $files of $reads reads answered from a file"
    # A read answered from a file never bounces, so where reads arrive zero-copied (ZeroCopy,
    # opted in) the bounce warning must be absent; --reply-data checks it appears
    if [ "$mode" = ZeroCopy ] && [ "$zcw" = 1 ] && [ "$data" = 0 ] &&
      grep -q "zero-copied read was answered with bytes" "$log"; then
      fail "$name: a read answered from a file bounced"
    fi
    case $mode in ZeroCopy) zero=$reads ;; *) zero=0 ;; esac
    uncounted=1
  else
    uncounted=0
  fi
  # `writes` counts Filesystem::write calls: none when write_to takes every zero-copied write,
  # one per zero-copied write when they are bounced to it
  case $mode in
    ZeroCopy)
      if [ "$zcw" = 0 ]; then
        # Not opted in: writable opens lost the flag, so every write and the reads of files
        # open for writing were copied; read-only opens kept it
        [ "$uncounted" = 1 ] || { [ "$zero" -gt 0 ] && [ "$zero" -lt "$reads" ]; } ||
          fail "$name: $zero of $reads reads zero-copied"
        [ "$zwrites" -eq 0 ] || fail "$name: $zwrites writes zero-copied without the opt-in"
        [ "$writes" -gt 0 ] || fail "$name: no writes"
      else
        [ "$zero" -eq "$reads" ] || fail "$name: $zero of $reads reads zero-copied"
        [ "$zwrites" -gt 0 ] || fail "$name: no write zero-copied"
        if [ "$bounce" = 1 ]; then
          [ "$writes" -eq "$zwrites" ] || fail "$name: $writes writes for $zwrites bounced ones"
        else
          [ "$writes" -eq 0 ] || fail "$name: $writes writes not zero-copied"
        fi
      fi ;;
    *)
      [ "$zero" -eq 0 ] || fail "$name: $zero reads zero-copied in mode $mode"
      [ "$zwrites" -eq 0 ] || fail "$name: $zwrites writes zero-copied in mode $mode"
      [ "$writes" -gt 0 ] || fail "$name: no writes" ;;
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
# Buffered writes through the page cache, arriving as writeback
want zc4-wb && run zc4-wb root ZeroCopy --zero-copy --writeback --n-threads 4
# Reads answered with data() and writes left to the default write_zero_copy: both bounce
if want zc4-data; then
  run zc4-data root ZeroCopy --zero-copy --reply-data --bounce-writes --n-threads 4
  grep -q "zero-copied read was answered with bytes" "$log" || fail "zc4-data: no read bounce warning"
  grep -q "zero-copied write was answered without write_zero_copy" "$log" ||
    fail "zc4-data: no write bounce warning"
fi
# A filesystem that does not opt in to zero-copied writes: reads zero-copied, writes copied
want zc4-noopt && run zc4-noopt root ZeroCopy --zero-copy --no-zero-copy-writes --n-threads 4
if want user; then
  run user nobody Bufpool --zero-copy --n-threads 4
  grep -q "zero-copy needs CAP_SYS_ADMIN" "$log" || fail "user: no CAP_SYS_ADMIN warning"
fi
want user-data && run user-data nobody Bufpool --zero-copy --reply-data --bounce-writes \
  --n-threads 4
want pool && run pool root Bufpool --io-uring --n-threads 4

if dmesg | grep -E 'WARNING:|BUG:|Oops|Kernel panic|Call Trace'; then
  fail "dmesg has a WARNING, BUG, Oops or panic"
fi
if [ -n "$failed" ]; then echo "zc FAILED:$failed"; exit 1; fi
echo "zc passed on $(uname -r)"
