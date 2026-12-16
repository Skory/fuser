#!/bin/sh
# What the booted kernel offers for FUSE-over-io_uring.
echo "kernel=$(uname -r) cpus=$(nproc) possible=$(cat /sys/devices/system/cpu/possible)"
echo "enable_uring=$(cat /sys/module/fuse/parameters/enable_uring)" \
  "io_uring_disabled=$(cat /proc/sys/kernel/io_uring_disabled)"
# shellcheck disable=SC3045 # the guest's sh is dash, which has ulimit -l
echo "uid=$(id -u) memlock=$(ulimit -l) mem=$(awk '/MemTotal/ { print $2 " kB" }' /proc/meminfo)"
