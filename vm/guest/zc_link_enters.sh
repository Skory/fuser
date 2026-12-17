#!/bin/sh
# What the linked commit (M7) saves, counted: io_uring_enter calls of the server per FUSE READ,
# for bench_fs (zc) and bench_fs-zc-link (zc+link), both from vm/build.sh. Each serves a warm
# 512 MiB file on ext4 in guest memory over one ring, and fio reads it once with 128k O_DIRECT
# reads while bpftrace counts the server's io_uring_enter calls; the READs are fio's I/Os.
# A profiling run: bpftrace slows the work, so its rates are not benchmark numbers.
set -eu
t=/work/target/vm/release/examples
w=/tmp/enters
mkdir -p "$w/b" "$w/m"
truncate -s 640M /dev/shm/enters.img
loop=$(losetup -f --show /dev/shm/enters.img)
mkfs.ext4 -q -F "$loop"
mount -t ext4 "$loop" "$w/b"
dd if=/dev/urandom of="$w/b/data" bs=1M count=512 status=none
for arm in bench_fs bench_fs-zc-link; do
  cat "$w/b/data" > /dev/null
  RUST_LOG=warn,fuser::session=debug "$t/$arm" "$w/m" --n-threads 1 --io-uring \
    --io-uring-zero-copy --cached --backing "$w/b/data" > "$w/$arm.log" 2>&1 &
  pid=$!
  i=0
  until grep -q " $w/m " /proc/mounts; do
    i=$((i + 1)); [ $i -lt 100 ] || { cat "$w/$arm.log"; exit 1; }
    sleep 0.1
  done
  grep -q "io_uring: mode ZeroCopy" "$w/$arm.log" || { echo "$arm: not ZeroCopy"; cat "$w/$arm.log"; exit 1; }
  # bpftrace -c splits its command on single spaces, so the reader is a script
  printf '#!/bin/sh\nexec fio --name=r --filename=%s --readonly --rw=read --bs=128k --direct=1 --ioengine=sync --size=512M --output-format=terse --terse-version=3 --output=%s\n' \
    "$w/m/data" "$w/$arm.fio" > "$w/fio.sh"
  chmod +x "$w/fio.sh"
  bpftrace -q -e "tracepoint:syscalls:sys_enter_io_uring_enter /pid == $pid/ { @enters = count(); }" \
    -c "/bin/sh $w/fio.sh" > "$w/$arm.bt"
  umount "$w/m"
  wait $pid
  # terse v3: field 6 is the KiB read
  kib=$(cut -d';' -f6 "$w/$arm.fio")
  enters=$(sed -n 's/^@enters: //p' "$w/$arm.bt")
  awk -v a="$arm" -v k="$kib" -v e="$enters" \
    'BEGIN { r = k / 128; printf "%s: %d READs of 128k, %d io_uring_enter, %.2f per READ\n", a, r, e, e / r }'
done
umount "$w/b"
losetup -d "$loop"
rm -f /dev/shm/enters.img
