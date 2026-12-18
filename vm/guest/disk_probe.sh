#!/bin/sh
# Lists the guest's virtio disks and checks each can hold an ext4 and an xfs filesystem.
set -eu
for d in /sys/block/vd*; do
  [ -e "$d" ] || continue
  dev=/dev/$(basename "$d")
  echo "$dev serial=$(cat "$d/serial" 2>/dev/null || echo -) size=$(($(cat "$d/size") / 2048))MiB rotational=$(cat "$d/queue/rotational")"
  mkfs.xfs -q -f "$dev" && mount "$dev" /mnt && df -h /mnt | tail -1 && umount /mnt
  mkfs.ext4 -q -F "$dev" && mount "$dev" /mnt && df -h /mnt | tail -1 && umount /mnt
done
