#!/bin/sh
# transport-bench --around hook: profiles one run of one filesystem. Called as
#   profile.sh start LABEL PID   before the run (PID: the run's filesystem process)
#   profile.sh stop LABEL PID    after it
# PROFILE_MODE picks what is collected into PROFILE_OUT (/var/out/profile), one file per run:
#   stat    perf stat of PID's threads: task-clock, cycles, instructions, cache misses, page
#           faults, context switches, migrations, syscalls (LABEL.stat)
#   record  perf record -a -g of the whole guest (LABEL.data, then LABEL.folded for
#           FlameGraph), so the kernel's copies in the reader's context are in it too
#   bpf     bpftrace counts for PID: syscalls by number, allocator calls, user memcpy/memset
#           calls and bytes, page faults, context switches, io-wq work and task work
#           (LABEL.bpf); the kernel's copy routines are not kprobe-able, their share is in
#           the record mode's profile
#   lat     bpftrace timing of PID's threads, exact rather than sampled (the guest's
#           cpu-clock samples land mostly in idle): per syscall number its count, total time
#           and the part of it spent off CPU; time in user space between syscalls; and with
#           PROFILE_FIO=1 the same for the reader, fio (LABEL.lat)
#   uring   bpftrace of PID's io_uring requests by opcode (4 READ_FIXED, 5 WRITE_FIXED, 46
#           URING_CMD): submitted, handed to io-wq (punted), and submit-to-completion time;
#           and the off-CPU time of its io-wq workers (iou-wrk) by kernel stack (LABEL.uring)
#   fuse    bpftrace of the kernel's FUSE_READs during the run: count, reply sizes, send-to-reply
#           times, most in flight at once (LABEL.fuse)
#   kfunc   bpftrace counts of the guest's calls to the kernel functions PROFILE_KFUNCS names
#           (bpftrace kprobe wildcards, comma separated, as in "*pin_user_pages*,fuse_uring_*"),
#           and of FUSE_READs, so they read as calls per READ (LABEL.kfunc)
set -eu
phase=$1 label=$2 pid=$3
out=${PROFILE_OUT:-/var/out/profile}
mode=${PROFILE_MODE:-stat}
mkdir -p "$out"
state=/tmp/profile-$label.pid
libc=$(ldd /bin/true | awk '/libc.so/ {print $3}')

start_bpf() {
  bpftrace -q -o "$out/$label.bpf" -e "
    tracepoint:raw_syscalls:sys_enter /pid == $pid/ { @syscalls[args.id] = count(); }
    uprobe:$libc:malloc /pid == $pid/ { @alloc[\"malloc\"] = count(); @alloc_bytes[\"malloc\"] = sum(arg0); }
    uprobe:$libc:calloc /pid == $pid/ { @alloc[\"calloc\"] = count(); @alloc_bytes[\"calloc\"] = sum(arg0 * arg1); }
    uprobe:$libc:realloc /pid == $pid/ { @alloc[\"realloc\"] = count(); }
    uprobe:$libc:posix_memalign /pid == $pid/ { @alloc[\"posix_memalign\"] = count(); @alloc_bytes[\"posix_memalign\"] = sum(arg2); }
    uprobe:$libc:free /pid == $pid/ { @alloc[\"free\"] = count(); }
    uprobe:$libc:__memmove_* /pid == $pid/ { @ucopy[\"memmove\"] = count(); @ucopy_bytes[\"memmove\"] = sum(arg2); }
    uprobe:$libc:__memcpy_* /pid == $pid/ { @ucopy[\"memcpy\"] = count(); @ucopy_bytes[\"memcpy\"] = sum(arg2); }
    uprobe:$libc:__memset_* /pid == $pid/ { @ucopy[\"memset\"] = count(); @ucopy_bytes[\"memset\"] = sum(arg2); }
    software:page-faults:1 /pid == $pid/ { @faults = count(); }
    tracepoint:sched:sched_switch /args.prev_pid != 0 && pid == $pid/ { @switches = count(); }
    tracepoint:io_uring:io_uring_queue_async_work /pid == $pid/ { @iowq = count(); }
    tracepoint:io_uring:io_uring_task_add /pid == $pid/ { @task_add = count(); }
  " &
  echo $! > "$state"
  # bpftrace attaches its probes before it runs; give it that time
  sleep 3
  kill -0 "$(cat "$state")" || { echo "profile.sh: bpftrace failed" >&2; exit 1; }
}

start_lat() {
  bpftrace -q -o "$out/$label.lat" -e "
    tracepoint:raw_syscalls:sys_enter /pid == $pid || (${PROFILE_FIO:-0} && comm == \"fio\")/ {
      \$who = pid == $pid ? \"server\" : \"fio\";
      if (@left[tid]) { @user_ns[\$who] = sum(nsecs - @left[tid]); }
      @entered[tid] = nsecs; @nr[tid] = args.id;
    }
    tracepoint:raw_syscalls:sys_exit /@entered[tid]/ {
      \$who = pid == $pid ? \"server\" : \"fio\";
      @sys_n[\$who, @nr[tid]] = count();
      @sys_ns[\$who, @nr[tid]] = sum(nsecs - @entered[tid]);
      @sys_off_ns[\$who, @nr[tid]] = sum(@off[tid]);
      @left[tid] = nsecs; delete(@entered[tid]); delete(@off[tid]);
    }
    tracepoint:sched:sched_switch /@entered[args.prev_pid]/ { @out_at[args.prev_pid] = nsecs; }
    tracepoint:sched:sched_switch /@out_at[args.next_pid]/ {
      @off[args.next_pid] += nsecs - @out_at[args.next_pid]; delete(@out_at[args.next_pid]);
    }
    tracepoint:sched:sched_wakeup /@out_at[args.pid]/ { @wakeups[comm, args.target_cpu] = count(); }
  " &
  echo $! > "$state"
  sleep 3
  kill -0 "$(cat "$state")" || { echo "profile.sh: bpftrace failed" >&2; exit 1; }
}

start_uring() {
  bpftrace -q -o "$out/$label.uring" -e "
    tracepoint:io_uring:io_uring_submit_req /pid == $pid/ {
      @submitted[args.opcode] = count(); @at[args.req] = nsecs; @op[args.req] = args.opcode;
    }
    tracepoint:io_uring:io_uring_queue_async_work /pid == $pid/ { @punted[args.opcode] = count(); }
    tracepoint:io_uring:io_uring_complete /@at[args.req]/ {
      \$us = (nsecs - @at[args.req]) / 1000;
      @latency_us[@op[args.req]] = hist(\$us); @latency_sum_us[@op[args.req]] = sum(\$us);
      delete(@at[args.req]); delete(@op[args.req]);
    }
    tracepoint:sched:sched_switch /curtask->tgid == $pid && strncmp(comm, \"iou-wrk\", 7) == 0/ {
      @off_at[tid] = nsecs; @off_stack[tid] = kstack(12);
    }
    tracepoint:sched:sched_switch /@off_at[args.next_pid]/ {
      @worker_wait_us[@off_stack[args.next_pid]] = sum((nsecs - @off_at[args.next_pid]) / 1000);
      delete(@off_at[args.next_pid]); delete(@off_stack[args.next_pid]);
    }
    END { clear(@at); clear(@op); clear(@off_at); clear(@off_stack); }
  " &
  echo $! > "$state"
  sleep 3
  kill -0 "$(cat "$state")" || { echo "profile.sh: bpftrace failed" >&2; exit 1; }
}

# fuse mode: the kernel's FUSE_READs during the run, whichever mount serves them (one runs at
# a time): replies' sizes, send-to-reply time, and the most in flight at once
start_fuse() {
  bpftrace -q -o "$out/$label.fuse" -e '
    tracepoint:fuse:fuse_request_send /args.opcode == 15/ {
      @sent[args.unique] = nsecs; @in_flight = @in_flight + 1;
      if (@in_flight > @max_in_flight) { @max_in_flight = @in_flight; }
      @reads = count();
    }
    tracepoint:fuse:fuse_request_end /@sent[args.unique]/ {
      @reply_bytes = hist(args.len - 16);
      @reply_us = hist((nsecs - @sent[args.unique]) / 1000);
      @reply_us_sum = sum((nsecs - @sent[args.unique]) / 1000);
      @in_flight = @in_flight - 1; delete(@sent[args.unique]);
    }
    END { clear(@sent); }
  ' &
  echo $! > "$state"
  sleep 3
  kill -0 "$(cat "$state")" || { echo "profile.sh: bpftrace failed" >&2; exit 1; }
}

# kfunc mode: how often the kernel calls PROFILE_KFUNCS during the run, against its FUSE_READs
start_kfunc() {
  probes=$(echo "${PROFILE_KFUNCS:?kfunc mode needs PROFILE_KFUNCS}" | sed 's/[^,]*/kprobe:&/g')
  bpftrace -q -o "$out/$label.kfunc" -e "
    $probes { @calls[func] = count(); }
    tracepoint:fuse:fuse_request_send /args.opcode == 15/ { @reads = count(); }
  " &
  echo $! > "$state"
  sleep 3
  kill -0 "$(cat "$state")" || { echo "profile.sh: bpftrace failed" >&2; exit 1; }
}

case $phase.$mode in
  start.stat)
    perf stat -x, -o "$out/$label.stat" -p "$pid" \
      -e task-clock,cycles,instructions,cache-references,cache-misses \
      -e page-faults,context-switches,cpu-migrations,raw_syscalls:sys_enter &
    echo $! > "$state"
    sleep 1 ;;
  start.record)
    # perf ends cleanly when its command does, and stop ends that sleep. It writes to tmpfs:
    # on the virtiofs /var/out it records nothing. Without build-ids;
    # even so perf takes 15-20 s to start on the guest's virtiofs root, and it is ready once
    # it has forked the sleep
    perf record -B -N -a -g -F 999 -o "/tmp/$label.data" -- sleep 100000 \
      </dev/null >"$out/$label.log" 2>&1 &
    p=$!
    echo $p > "$state"
    until [ -n "$(cat /proc/$p/task/*/children 2>/dev/null)" ]; do
      kill -0 $p || { echo "profile.sh: perf record failed" >&2; exit 1; }
      sleep 0.1
    done ;;
  start.bpf) start_bpf ;;
  start.lat) start_lat ;;
  start.uring) start_uring ;;
  start.fuse) start_fuse ;;
  start.kfunc) start_kfunc ;;
  stop.record)
    p=$(cat "$state")
    kill $(cat /proc/$p/task/*/children)
    while kill -0 "$p" 2>/dev/null; do sleep 0.1; done
    rm -f "$state"
    perf script -i "/tmp/$label.data" 2>/dev/null \
      | /opt/FlameGraph/stackcollapse-perf.pl > "$out/$label.folded"
    mv "/tmp/$label.data" "$out/" ;;
  stop.*)
    p=$(cat "$state")
    kill -INT "$p"
    wait "$p" 2>/dev/null || true
    # perf and bpftrace are children of an earlier invocation, so wait cannot see them
    while kill -0 "$p" 2>/dev/null; do sleep 0.2; done
    rm -f "$state" ;;
  *) echo "profile.sh: unknown phase or mode $phase.$mode" >&2; exit 2 ;;
esac
