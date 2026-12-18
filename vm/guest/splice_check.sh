#!/bin/sh
# Spliced READ replies over /dev/fuse: bench_fs serves a backing file with read_from, and every
# read of the mounted file, direct and buffered, at block sizes from 4k (pread) to 1M
# (spliced), must return the backing file's bytes, including its last partial page. Backing
# files on tmpfs and on ext4; bench_fs as root (pipes may grow past pipe-max-size) and with
# a pipe-max-size too small for 1M replies (the pread fallback); and on a cached mount the
# backing file keeps its page cache, which SPLICE_F_MOVE could take.
set -eu
bench_fs=${BENCH_FS:-/work/target/vm/release/examples/bench_fs}
fail=0
# Bytes of FILE in the page cache: mincore(2) over a private map, which faults nothing in
resident_bytes() {
  python3 -I - "$1" <<'PY'
import ctypes, mmap, os, sys
with open(sys.argv[1], "rb") as f:
    size = os.fstat(f.fileno()).st_size
    m = mmap.mmap(f.fileno(), size, access=mmap.ACCESS_COPY)
    page = mmap.PAGESIZE
    vec = (ctypes.c_ubyte * ((size + page - 1) // page))()
    addr = ctypes.addressof(ctypes.c_char.from_buffer(m))
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.mincore(ctypes.c_void_p(addr), ctypes.c_size_t(size), vec) != 0:
        sys.exit(f"mincore: {os.strerror(ctypes.get_errno())}")
    print(sum(b & 1 for b in vec) * page)
PY
}
# check BACKING LABEL SPLICES [bench_fs args]: SPLICES is whether 1M direct reads must be
# spliced (counted with strace: two splices per spliced READ, a pread per other one)
check() {
  backing=$1 label=$2 splices=$3; shift 3
  mnt=$(mktemp -d)
  ${LAUNCH:-} "$bench_fs" "$mnt" --backing "$backing" --max-write 1048576 "$@" &
  pid=$!
  i=0; until [ -e "$mnt/data" ]; do i=$((i + 1)); [ $i -lt 100 ] || { echo "no mount"; exit 1; }; sleep 0.1; done
  for bs in 4k 8k 64k 128k 1M; do
    for flag in iflag=direct ""; do
      echo 3 > /proc/sys/vm/drop_caches
      if dd if="$mnt/data" bs=$bs $flag status=none | cmp -s - "$backing"; then
        echo "ok   $label bs=$bs ${flag:-buffered}"
      else
        echo "FAIL $label bs=$bs ${flag:-buffered}"; fail=1
      fi
    done
  done
  # Spliced pages are copied to the reader, never moved (SPLICE_F_MOVE would let the kernel
  # take them out of the backing file's page cache): after a buffered read of the whole
  # file through a cached mount, the backing file is still in memory
  case $label in
    *cached*)
      echo 3 > /proc/sys/vm/drop_caches
      dd if="$mnt/data" of=/dev/null bs=1M status=none
      resident=$(resident_bytes "$backing")
      size=$(stat -c %s "$backing")
      # Every page: the kernel moves only whole small folios, so a moving build loses about
      # 1 MiB of this 64 MiB file, not most of it
      if [ "$resident" -ge $((size / 4096 * 4096)) ]; then
        echo "ok   $label: backing file still cached after a buffered read ($resident of $size)"
      else
        echo "FAIL $label: backing file lost its pages ($resident of $size bytes resident)"; fail=1
      fi ;;
  esac
  strace -f -c -e trace=splice,pread64 -o /tmp/splice-strace -p $pid 2>/dev/null &
  tracer=$!
  sleep 1
  dd if="$mnt/data" of=/dev/null bs=1M iflag=direct count=16 status=none
  kill -INT $tracer; wait $tracer 2>/dev/null || true
  n=$(awk '$NF == "splice" { print $4 }' /tmp/splice-strace)
  case $splices.${n:-0} in
    yes.0|no.[1-9]*) echo "FAIL $label: ${n:-0} splices for 16 1M reads"; fail=1 ;;
    *) echo "ok   $label: ${n:-0} splices for 16 1M reads" ;;
  esac
  umount "$mnt"; wait $pid || true; rmdir "$mnt"
}
size=$((64 * 1048576 + 12345))
head -c $size /dev/urandom > /dev/shm/splice-backing
check /dev/shm/splice-backing tmpfs yes
check /dev/shm/splice-backing "tmpfs cached" yes --cached
dd if=/dev/zero of=/dev/shm/ext4.img bs=1M count=200 status=none
mkfs.ext4 -q -F /dev/shm/ext4.img && mkdir -p /tmp/ext4 && mount -o loop /dev/shm/ext4.img /tmp/ext4
cp /dev/shm/splice-backing /tmp/ext4/backing
check /tmp/ext4/backing ext4 yes
check /tmp/ext4/backing "ext4 cached" yes --cached
# Without CAP_SYS_RESOURCE a pipe grows only to pipe-max-size: 64k holds no 1M reply, so those
# fall back to pread, while 8k ones still splice
old=$(cat /proc/sys/fs/pipe-max-size)
echo 65536 > /proc/sys/fs/pipe-max-size
LAUNCH="setpriv --bounding-set=-sys_resource --inh-caps=-sys_resource --" \
  check /tmp/ext4/backing "ext4 small pipes" no
echo "$old" > /proc/sys/fs/pipe-max-size
umount /tmp/ext4
[ $fail = 0 ] && echo "splice_check: all ok" || { echo "splice_check: FAILED"; exit 1; }
