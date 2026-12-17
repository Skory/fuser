#!/bin/sh
# Negative controls for zc.sh: fio's crc32c random-read verification and zc_check.py must
# fail when one backing byte differs from what the mount was laid out with.
set -u
target=${TARGET:-/work/target/vm}
here=$(dirname "$0")
work=/tmp/zcneg
rm -rf "$work"; mkdir -p "$work/backing/fio" "$work/mnt" "$work/ref"
fio --name=v1m --directory="$work/backing/fio" --numjobs=1 --size=8M --bs=1M --rw=write \
  --verify=crc32c --do_verify=0 --verify_state_save=0 --output=/dev/null
cp -r "$work/backing/fio" "$work/ref/"
# Flip one byte inside block 5's data, past its verify header
printf 'X' | dd of="$work/backing/fio/v1m.0.0" bs=1 seek=$((5 * 1048576 + 4000)) conv=notrunc status=none
RUST_LOG=warn "$target/debug/examples/zc_passthrough" --zero-copy --backing "$work/backing" "$work/mnt" &
pid=$!
until grep -q " $work/mnt " /proc/mounts; do sleep 0.1; done
fio --name=v1m --directory="$work/mnt/fio" --numjobs=1 --size=8M --bs=1M --rw=randread \
  --readonly --verify=crc32c --verify_fatal=1 --verify_state_load=0 > "$work/fio.out" 2>&1
echo "fio on a corrupted block: rc $? (want non-zero)"
grep -E "verify|crc32c" "$work/fio.out" | head -3
python3 "$here/zc_check.py" "$work/ref/fio" "$work/mnt/fio" > "$work/check.out" 2>&1
echo "zc_check against the uncorrupted copy: rc $? (want 1): $(head -1 "$work/check.out")"
umount "$work/mnt"; wait $pid
