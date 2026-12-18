#!/bin/sh
# One guest for every E12 step, once the host is quiet and the VM lock is free
cd ~/work/fuser-e12 || exit 1
L=$HOME/work/fuser-e12-logs
while [ "$(cut -d' ' -f1 /proc/loadavg | cut -d. -f1)" -ge 60 ]; do sleep 30; done
echo "$(date -u +%FT%TZ) all waiting load $(cut -d' ' -f1-3 /proc/loadavg)" >> $L/bench.events
flock ~/work/fuser-vm.lock sh -c 'echo "$(date -u +%FT%TZ) all got the lock, load $(cut -d" " -f1-3 /proc/loadavg)" >> '$L'/bench.events; exec env IMAGE=fuser-uring-vm-e12 KERNEL=v7.3.9 CPUSET=8-15 MEM=5G CPUS=4 DISKS=vm/out/e12-disk.img HOST_LOAD=vm/out/host-load-all.tsv VM_NAME=fuser-vm-e12-all vm/vm.sh /var/out/e12-all.sh' > $L/vm-all.log 2>&1
echo "$(date -u +%FT%TZ) all exit $? load $(cut -d' ' -f1-3 /proc/loadavg)" >> $L/bench.events
