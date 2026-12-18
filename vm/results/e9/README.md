# E9: abort and teardown hardening on a debug kernel (M8)

Branch `uring/e9-hardening`, on master `de182a5`, then merged with master at E6c `51664be8`.
Guest kernels: `v7.3.9` (the release build `make vm_test` boots) and `7.3.9-debug` (KASAN,
lockdep, `DEBUG_LIST`, `DEBUG_ATOMIC_SLEEP`, hung task detector; see `vm/README.md`).
The guests had 4 CPUs on a shared 48-core host.

## Abort and teardown matrix

`vm/guest/teardown.sh`, run by `test.sh` (so by `make vm_test`), serves `examples/zc_passthrough`
with `--max-write 1048576` and holds each request 2 s. After each case it checks that:
- the clients ended;
- no user task is in D state;
- the mount is gone;
- the server exited (0 unless killed), so no ring thread is left;
- the server's log has no panic;
- `dmesg` has no splat (KASAN, lockdep, list corruption, sleeping in atomic context, hung task,
  WARNING, BUG).

| case | PerEntry | Bufpool | Registered | ZeroCopy |
|---|---|---|---|---|
| kill9-read: kill -9 of the server with READs held | PASS / PASS | PASS / PASS | PASS / PASS | PASS / PASS |
| kill9-write: kill -9 of the server with WRITEs held | PASS / PASS | PASS / PASS | PASS / PASS | PASS / PASS |
| umount-load: lazy unmount under readers and writers | PASS / PASS | PASS / PASS | PASS / PASS | PASS / PASS |
| fusermount: `fusermount3 -u` with requests held (busy), then `-u -z` | PASS / PASS | PASS / PASS | PASS / PASS | PASS / PASS |
| abort-held: fusectl abort with requests held | PASS / PASS | PASS / PASS | PASS / PASS | PASS / PASS |

Each cell reads `v7.3.9 / 7.3.9-debug`, from the final `make vm_test` runs at this branch's head.
The two debug-kernel runs (before and after the merge with master) were also 20 of 20, and no case
left a splat in `dmesg`.

Dropping a session with requests in flight is the lib test
`dropping_a_session_with_requests_in_flight_leaves_no_ring_thread`. It runs in PerEntry, Bufpool,
registered and ZeroCopy, and passes on both kernels.

## Suites

| suite | host (no io_uring in the kernel) | v7.3.9 | 7.3.9-debug |
|---|---|---|---|
| fuser lib tests, `--features io-uring` | pass, but for the pre-existing flakes below | 594 pass, twice (plain and registered pools) | 594 pass, twice |
| fuser lib tests, default features | 461 pass | | |
| `fuser-tests linux-io-uring`, `simple` | | pass | pass |
| `make vm_test` (`vm/guest/test.sh`, including pjdfstest in 3 modes) | | pass, 1813 s | pass, 2771 s |

`make vm_test` took 1.5 times as long on the debug kernel: 2771 s against 1813 s, both started
at load1 under 20. pjdfstest went from about 400 s to about 700 s per mode, and zero-copy from
133 s to 222 s. That is slow but workable, so the full option set was kept. The master tree
(`de182a5`) also passed `make vm_test` on the debug kernel with no splat, before any change
here.

## Bugs fixed (cause -> fix -> test)

| input | cause | fix | test that failed before |
|---|---|---|---|
| 1 | `has_out_args` listed the opcodes with out-arguments in a `matches!`, so a new opcode silently had none, and CUSE_INIT, which has some, was missing | an exhaustive match over `fuse_opcode` with no wildcard: a new opcode does not compile until it is classified | `out_args_follow_the_kernel` checks 7.3.9's list (1..=53 without 7 and 19, plus CUSE_INIT) |
| 2 | registered pools were registered, and so pinned, at any size: 16 MiB x 8 x 48 queues is 6 GiB, refused late with a bare ENOMEM (non-root), or pinned in full (root) | before registering, the pinned size is checked against RLIMIT_MEMLOCK (unless CAP_IPC_LOCK) and half of MemTotal. Either is refused with ENOMEM and a message giving the sizes, the limit and the ways out | unit test `registered_pools_are_refused_past_the_pin_budget`; `fuser-tests linux-io-uring` half_memory_refusal (root) |
| 3 | a failed INIT replied EIO whatever the cause: `Errno::from(io::Error)` took EIO for any error without an OS errno | `Errno::of_io_error` uses the raw errno, else the errno of the error's kind | `a_failed_init_answers_with_the_errno_of_its_cause`, `errno_of_an_error_kind_reads_back_as_that_kind` |
| 4 | `examples/simple` read and changed its inode table without a lock, so `--n-threads 4` lost creates (1332 and 1497 inodes of 1600) and panicked | the filesystem sits behind one `Mutex`, so it serves one operation at a time | `fuser-tests simple`: 8 processes create 1600 files at once on `--n-threads 4` |
| 6 | the abort tests unmounted with `umount2`, which needs root, so as non-root they failed and left mounts | `detach()` tries `umount2(MNT_DETACH)`, then `fusermount3 -u -z` | the two tests as `nobody` in the guest: 2 failed and 3 mounts left before, both pass and 0 left after |
| 7 | no test killed a mutant that swaps the entry index in `same_fetch` (cargo-mutants: TIMEOUT) | `same_fetch_needs_the_ring_the_entry_and_the_unique` | cargo-mutants on `same_fetch`: 6 of 6 caught |
| (found) | `assert_unanswered` took EINTR from a read with `SO_RCVTIMEO` for an answer; such a read fails with EINTR whenever the thread is woken, SA_RESTART or not | wait out the rest of the 200 ms window | `a_flush_is_not_interrupted`: 5 of 25 host runs failed before, 0 of 25 after |
| (found) | `teardown.sh` counted kernel threads in D state and listed them in a second sample | user tasks only, from one sample | `teardown.sh` on v7.3.9 after the merge: 2 of 20 cases failed with an empty list before, 20 of 20 pass after |

Input 5 (`a_ring_for_every_cpu_runs_on_its_cpu` flaking on a leftover ring thread) did not
reproduce:
- the lib suite passed 3 times on each kernel, and once more in each final run;
- 30 runs of it beside `umount_and_join_on_a_ring_thread_reports_deadlock` (which starts ring
  threads without the serial lock) on 2 test threads: 0 failed;
- `assert_threads` already waits 5 s for the count.

No change was made for it.

## Pre-existing failures, not fixed here

All four happen on `origin/master` (`51664be8`), in its lib tests with `--features io-uring` on
the host, 40 runs:
- `asynchronous::tests::a_signal_does_not_interrupt_a_flush_of_a_mounted_filesystem` hangs, about
  once in 100 runs, on master `de182a5` (default features) and on this branch. The hung process
  had the test thread, `fuser-bg` and one session thread waiting on futexes. In one hang the
  closing thread was still in `request_wait_answer`. Cause not found. The test has no timeout, so
  the whole binary hangs and leaves its mount.
- `request::test::an_interrupt_that_comes_first_is_passed_on_once_the_handler_returns`: 3 of 40.
  The interrupt reaches the filesystem from `fuser-interrupt` rather than from the thread that
  read the request.
- `session::test::an_interrupt_answered_eagain_holds_up_no_other_request`: a timing bound
  (150 ms) missed under host load.
- `session::uring_test::unwritable_init_reply_fails_only_a_ring_session`: 1 of 40.

## Debug kernel

- Built from linux-7.3.9. The tarball's sha256 was checked against kernel.org's `sha256sums.asc`,
  whose signature is good (autosigner key, fetched by WKD).
- Built by `vm/kernel/build-debug.sh` in the VM image at `-j 16` (3.3 GB tree, about 6 minutes).
- The bzImage is pinned by `vm/kernel/7.3.9-debug.sha256`; the full config is
  `vm/kernel/7.3.9-debug.config`.
- The bzImage (30 MB since XFS was added) is kept out of git, in the build host's `vm/.cache/7.3.9-debug/`, which
  `vm.sh` boots from.

The guest's dmesg showed lockdep on. The pinned config has `KASAN`, `KASAN_GENERIC`,
`KASAN_INLINE`, `PROVE_LOCKING`, `DEBUG_LIST`, `DEBUG_ATOMIC_SLEEP` and `DETECT_HUNG_TASK`.

## Master merge c9c15d7 (E10, E11, E8, E12) and follow-ups

- E12 records a ring's exit inside `serve` on every path, where it used to be set after an error
  only. That is ring teardown, so `make vm_test`, the teardown matrix included, ran again on both
  kernels. On v7.3.9 all of it passed in 2443 s, with the teardown matrix 20 of 20 and the lib
  tests at 606, 616 with tokio, and 606 with registered pools. On 7.3.9-debug all of it passed in
  3052 s, with the teardown matrix 20 of 20 and no splat.
- Spot preemptions of the build host cut four VM runs short. Every shutdown in the journal is
  an ACPI power-key press, including one with no VM running, so the runs did not cause them.
- `cargo clippy -p fuser-tests -- -D warnings` passes: `fuse_conf.rs` no longer uses `format!`
  per line, and libfuse 2's fusermount is `Fusermount::Fusermount2`.
- The release kernel is pinned like the debug one. `vm/kernel/v7.3.9.sha256` holds the sha256 of
  the `vmlinuz` unpacked from the pinned debs, which is what boots. `vm.sh` refuses a mismatch with
  exit 3, checked with a cache whose `vmlinuz` had one byte appended.
- Review round (verify-E9):
  - F1: `PinBudget::from_parts` parses its inputs as text and is unit-tested.
    `memlock_refusal` requires the pre-check's own "would pin". cargo-mutants on the budget
    gives 21 caught and 0 missed, where 11 survived before.
  - F4: `after_registration` takes the errno from the cause before adding context, so a refused
    `io_uring_setup` answers EPERM, not EACCES, and a failed thread spawn EMFILE, not EIO.
  - F2, F3, F8: one doc line each.
  - F5, F6, F9: one payload-size function, no `as` casts in the budget, boundary asserts.
  - These came after the VM runs above, which ran at the merge, before them. F1 and F4 change no
    path that a passing VM test takes, except the text that `memlock_refusal` now requires.

## Master merge 39357266 (E13, E13b, E15, E12b, E12c, E14, E14b, E6e, E6d, E6f)

- COPY_FILE_RANGE_64 (opcode 53) is now known to fuser, and is in the out-arguments arm of the
  exhaustive match. Only 48 and 49 of the 7.3 list are unknown.
- The two test-module `detach` helpers are now one, master's. The tokio abort test uses it
  rather than `umount2`, as the two other abort tests do.
- `assert_unanswered` keeps its EINTR fix for its remaining callers. E13 moved
  `a_flush_is_not_interrupted` off it.
- Host gates at the merge pass:
  - fmt, clippy `-D warnings` (workspace with io-uring, all features, default, fuser-tests) and
    rustdoc;
  - lib tests: 470 default, 646 with io-uring, 656 with io-uring and tokio;
  - fuser-tests: 7.
- cargo-mutants on the pin budget and `after_registration`: 21 caught, 0 missed, 3 unviable.
- The VM runs (`make vm_test` on v7.3.9 and 7.3.9-debug) are left to the verifier, off the
  preemptible host.
- recheck-E9 found that the debug kernel had no xfs, which `copy_range.sh` (E14) needs. The
  fragment now builds `CONFIG_XFS_FS=y` in, and the new bzImage is pinned
  (`96ac3004...`). `make vm_test KERNEL=7.3.9-debug` then passed all 24 steps, the teardown
  matrix 20 of 20 and copy_file_range included, with no splat.
