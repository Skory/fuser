# E12: a method that waits goes on on its ring's thread

After E11, an `AsyncFilesystem` method that is ready at its first poll costs what a sync
`Filesystem` method costs: the ring thread polls it inline and commits the reply itself. A
method that returns `Pending` still went to tokio. The ring thread spawned it with
`Handle::spawn`, which woke a parked worker. The worker ran the method to its end and queued
the reply, and that woke the ring thread through its eventfd. That is two cross-thread wakes
per request, plus whatever the wait itself costs.

E12 adds a task executor to each ring thread. `AsyncAdapter::resume_on(Resume::RingThread)`
keeps a method that waits on the ring thread that read its request. The ring thread polls it
again when it is woken, and the reply needs no wake at all.

## Design

### Options

| option | what runs where | why not |
|---|---|---|
| A. per-ring executor of `Send` futures, the runtime keeps the reactor (chosen) | the ring thread polls the method, inside `Handle::enter`; tokio's workers drive its timers and sockets and run what it spawns | |
| B. a current-thread tokio runtime on each ring thread, the io_uring fd in its reactor | the ring loop becomes `block_on`, its wait an epoll wait on the ring fd | the ring's wait becomes `epoll_wait` plus `io_uring_enter`, an extra system call per wake on the hot path; the ring loop that E6-E10 tuned would be rebuilt around tokio's park; with `with_runtime` the method no longer runs on the user's runtime |
| C. a tokio `LocalSet` per ring, polled by the ring loop | as A, with task ids and `JoinHandle`s | a `LocalSet` cannot hand its tasks to another thread, so a ring that stops would have to drop them. `destroy()` waits for releases and forgets, which are never dropped, so they would be lost |
| D. keep E11, coalesce the eventfd writes | as E11 | removes neither hop: the measured runs have one or two requests in flight per ring |

A keeps the ring loop as it is: one more step at the top of each pass and a non-blocking
submit when a task is runnable. It also keeps every task `Send`, so a task can always move
to the runtime when the ring cannot poll it any more.

### Data shape (`src/uring/tasks.rs`, `Ring::woken`)

- A thread-local task table on each ring thread: `HashMap<u64, Entry>` keyed by an id that is
  never reused. `Ring::serve` installs it for the length of its loop (`tasks::Serving`).
  Nothing else touches it, so there is no lock, and a task is out of the table while it is
  polled.
- `Ring::woken: Mutex<Vec<u64>>`, the ids of woken tasks. Any thread pushes, and the ring
  thread takes the whole list at the top of a pass.
- A waker per task: `Arc<TaskWaker { id, Weak<Ring>, queued: AtomicBool }>`. `queued` puts the
  id in the list at most once per poll. The `Weak` breaks the cycle in which a future holds its
  own waker and the ring holds the future.

The eventfd write:

- A wake from another thread that finds `woken` empty writes the eventfd once, as a foreign
  commit does.
- A wake that finds the list non-empty writes nothing. An earlier foreign wake has written
  already, and the ring has not drained it yet, or the ring thread itself filled the list and
  will check it before it waits.
- A wake on the ring thread (a method that yields, a reply that wakes another request on the
  same ring) never writes.
- When `woken` is non-empty after a pass, the ring submits without waiting
  (`io_uring_enter` with `min_complete` 0) and goes straight to the next pass.

The adapter's path (`executor::spawn`, tokio feature) is unchanged up to E11's inline poll. A
method still pending after it is wrapped in `OnRing { runtime, alive, task }` and given to
`tasks::spawn`. Each poll enters the runtime's context. Its `evict()` is `runtime.spawn(task)`.
A request over `/dev/fuse` has no ring thread, so `tasks::spawn` gives the task back and it is
evicted at once, which is E11's path.

The reactor stays where tokio puts it. A timer or socket that a method registers while the
ring thread polls it belongs to the runtime's driver, which the runtime's workers turn. The
driver wakes the method with the ring's waker, so the wake costs one eventfd write to the
ring. `spawn` and `spawn_blocking` from the method go to the runtime as usual.

### Shutdown, abort, panic

- **The ring stops** (connection ended, session shut down, ring error): when `serve` returns,
  after `live.exited` is set, `Serving::drop` evicts every task to the runtime. The tasks run
  on to their end there, as E11's tasks would. Their replies are dropped by `queue()` as for
  any reply after the ring exited. Then `destroy()` interrupts them and `finish()` waits for
  them, as before.
- **`FUSE_DESTROY` over a ring**: `destroy()` runs on that ring's thread and blocks in
  `finish()` until every method has ended. `finish()` first evicts the thread's tasks to the
  runtime (`tasks::evict_all`). Otherwise the methods parked there would wait for the thread
  that waits for them. Test: `a_destroy_over_a_ring_ends_the_methods_that_wait_on_it`.
- **Abort** (`/sys/fs/fuse/connections/N/abort`): the ring sees `ENOTCONN`/`ECONNABORTED` and
  exits even with requests outstanding, so its tasks are evicted as above, and the session ends.
  VM test: `a_ring_session_resumes_methods_on_its_ring_threads_and_ends_after_abort`.
- **A method that panics**: `run_woken` catches the panic and drops the task, also inside
  `catch_unwind`. The dropped reply answers `EIO`, as E11's inline poll and a tokio task do.
  The ring thread goes on and is not marked panicked. Test:
  `a_task_that_panics_is_dropped_and_its_ring_goes_on`.
- **The runtime shuts down** while a method waits on a ring: `OnRing` checks E11's watch flag
  on every poll and drops the method once it is next woken, which answers `EIO`. A method
  that is never woken waits until the ring stops, and is then evicted to the dead runtime,
  which drops it. Test: `a_method_on_a_ring_is_failed_once_its_runtime_shut_down`.

### What changes for a filesystem that opts in

- All of a method's work runs on its ring's thread. CPU work or a blocking call after an
  `.await` holds up that ring's other requests, where under E11 it held up a runtime worker.
  Long work belongs in `spawn_blocking` or `spawn`.
- The method is never in a task of the runtime: `tokio::task::id()` panics (the request is
  answered `EIO`), `try_id()` is `None`, and `block_in_place` panics. E11 already had this
  before the first wait.
- Requests of one ring are polled one at a time. Requests of different rings run in parallel
  as before.

These are why `Resume::RingThread` is opt-in. The default stays E11's `Resume::Runtime`.

## Tests

Ring level, host, fake ring (`src/uring/ring.rs`):

- `a_task_woken_from_another_thread_goes_on_on_its_ring_thread`: the method resumes on the ring
  thread, with one eventfd write. A wake after it ended is ignored.
- `a_task_woken_on_its_ring_thread_goes_on_without_the_eventfd`: a self-wake is polled in the
  next pass, with no eventfd write and no blocking wait.
- `wakes_that_find_tasks_queued_write_no_eventfd_and_poll_once`: three foreign wakes while the
  ring is busy make one write, and a task woken twice is polled once.
- `tasks_left_when_the_ring_stops_are_evicted`.
- `a_task_that_panics_is_dropped_and_its_ring_goes_on`.

Adapter level, host, fake ring (`src/session.rs` `uring_test`, tokio):

- `a_method_that_waits_goes_on_where_its_adapter_resumes_it`: a tokio timer wait resumes on the
  ring thread with `RingThread`, and on a runtime thread with `Runtime`.
- `a_destroy_over_a_ring_ends_the_methods_that_wait_on_it`.
- `a_method_on_a_ring_is_failed_once_its_runtime_shut_down`.
- `a_method_from_dev_fuse_goes_on_on_the_runtime_with_resume_ring_thread`
  (`src/asynchronous.rs`).

Mounted, VM: `a_ring_session_resumes_methods_on_its_ring_threads_and_ends_after_abort`.

## Numbers

### Method

All runs are on beast, a 48-CPU GCP VM, so the guest is nested KVM: Linux 7.3.9, 4 vCPUs,
5 GiB, pinned to host CPUs 8-15. `vm/guest/async_cost.sh` mounts every arm at once over one
1 GiB ext4 file on a virtio disk with a warm page cache. Each run is fio's sync engine with
O_DIRECT, 128 KiB, for 5 s. The arms run one after another within a row, and their order
rotates by one each repetition.

There are 7 repetitions per cell. A cell is the median with its min-max range. The ratio
column is the median of the within-repetition rate ratios, with the count of repetitions E12
won. The host's load1 peaked at 53 (the limit was 60), and its other CPU use had a median of
0% and a p90 of 18% (`host-load.tsv`). Every run completed every request: the errors column
is 0, and every read and write was zero-copied (the servers' exit lines in `main/guest.log`).
`meta.txt` names the builds.

Arms:
- **E11**: `async_zc_passthrough-e11`, which is master `d4e7397` with this branch's `--wait`
  (`async-dio[+WAIT]@e11`).
- **E12**: this branch with `--resume ring` (`async-dio+WAIT+ring`).
- **no wait**: `async-dio` on this branch's build, which runs E11's path.
- **sync**: `sync-dio`, i.e. `zc_passthrough --direct-io`.

Each method waits before it answers:
- **yield**: a wake that comes at once.
- **sleep**: `tokio::time::sleep(50 µs)`.
- **blocking**: an empty `spawn_blocking` job.
- **task**: a oneshot answered by a backend task over an mpsc.

### Pending path: E11 against E12 (`main/`)

`python3 summary.py main/async-cost.tsv`. clat is fio's mean completion latency in µs.

| row | wait | E11 clat | E12 clat | server csw/req E11 → E12 | server CPU µs/req E11 → E12 | E12/E11 rate (won) | sync clat |
|---|---|---|---|---|---|---|---|
| read x1 | yield | 280.3 (277-315) | 20.6 (19.1-20.9) | 3.99 → 1.00 | 256 → 15.4 | 13.8 (7/7) | 19.5 |
| read x1 | blocking | 269.8 (205-289) | 229.0 (223-253) | 5.04 → 3.10 | 245 → 185 | 1.14 (6/7) | 19.5 |
| read x1 | sleep | 1520 (1501-1593) | 1489 (1464-1537) | 5.06 → 3.96 | 440 → 325 | 1.03 (6/7) | 19.5 |
| read x1 | task | 284.1 (279-311) | 290.7 (276-311) | 4.03 → 3.99 | 265 → 263 | 1.00 (2/7) | 19.5 |
| read x4 | yield | 205.7 (203-214) | 21.5 (20.7-22.6) | 2.58 → 1.00 | 105 → 16.3 | 9.67 (7/7) | 20.5 |
| read x4 | blocking | 271.0 (262-281) | 225.6 (217-230) | 4.52 → 3.63 | 144 → 120 | 1.21 (7/7) | 20.5 |
| read x4 | sleep | 1498 (1470-1550) | 1471 (1461-1506) | 3.60 → 2.36 | 209 → 156 | 1.01 (7/7) | 20.5 |
| read x4 | task | 214.6 (206-220) | 235.9 (229-260) | 2.58 → 2.17 | 109 → 105 | 0.90 (0/7) | 20.5 |
| write x1 | yield | 327.1 (316-340) | 116.7 (115-121) | 6.39 → 3.34 | 292 → 89.9 | 2.75 (7/7) | 110.7 |
| write x1 | blocking | 317.9 (299-438) | 226.6 (214-257) | 7.48 → 5.86 | 304 → 187 | 1.42 (7/7) | 110.7 |
| write x1 | sleep | 1577 (1541-1627) | 1543 (1511-1558) | 7.50 → 6.45 | 474 → 359 | 1.02 (7/7) | 110.7 |
| write x1 | task | 319.4 (311-431) | 328.6 (315-437) | 6.42 → 6.40 | 292 → 291 | 0.99 (0/7) | 110.7 |
| write x4 | yield | 232.3 (226-239) | 54.5 (52.9-55.7) | 4.91 → 3.83 | 127 → 49.4 | 4.25 (7/7) | 53.8 |
| write x4 | blocking | 281.3 (274-330) | 221.8 (216-237) | 6.65 → 5.79 | 156 → 127 | 1.27 (7/7) | 53.8 |
| write x4 | sleep | 1552 (1518-1669) | 1518 (1496-1644) | 5.74 → 4.37 | 236 → 176 | 1.02 (7/7) | 53.8 |
| write x4 | task | 239.6 (231-265) | 250.6 (246-279) | 4.92 → 4.41 | 131 → 123 | 0.95 (0/7) | 53.8 |

What sets each row:

- **yield**: E12 removes both hops, and the request costs what a sync one costs: 1 context
  switch per read, and latency inside sync's range at x1 and x4. E11 pays two cross-CPU wakes,
  about 130 µs each on this nested-KVM host. The laptop paid about 15 µs each. The CPU per
  request (256 → 15 µs) is the vCPUs' halt and wake cost, counted against the server's
  threads.
- **blocking**: E11 makes four wakes (ring → worker → blocking thread → worker → ring) and E12
  makes two (ring → blocking thread → ring). The two left cost about 100 µs each, which is why
  E12 is 1.14-1.42x faster and not faster still. A sync method that did the same work inline
  would cost sync's latency.
- **sleep**: the latency is tokio's timer, not fuser. A 50 µs sleep takes about 1.5 ms because
  the timer wheel ticks in milliseconds. E12 removes a wake (one context switch less) and
  saves about 30 µs out of 1500, a 1.01-1.03x gain.
- **task**: no gain, and 0.90-0.95x at x4. The method sends to a task of the runtime, so a
  runtime worker must wake either way. Under E11 the method and the backend run on the same
  worker, and the backend's answer wakes the method locally. Under E12 the method sends from
  the ring thread, which wakes a worker from outside the runtime, and the answer then wakes
  the ring thread. The wake count is the same, and at x4 E11's worker batches better. A
  filesystem built around tasks of its own should keep `Resume::Runtime`.
- **no wait** (E11's inline path, unchanged by E12) is in the full table. Read x4 and both
  write rows are 1.00. Read x1 is 0.96 (0/7) with overlapping ranges. Rotating 11 arms by one
  kept `async-dio` right after `async-dio@e11` in every repetition, so the ready-path run
  below repeats the comparison with three arms whose order does vary.

### The ready path alone (`ready/`)

9 repetitions with three arms, which the rotation puts in every order:

| row | E11 clat µs | E12 build clat µs | E12/E11 rate (won) | sync clat µs |
|---|---|---|---|---|
| read x1 | 20.3 (19.5-21.4) | 20.3 (19.1-21.5) | 1.00 (4/9) | 20.0 |
| read x4 | 21.9 (21.2-23.5) | 21.6 (21.1-22.1) | 1.00 (7/9) | 21.1 |

There is no measurable difference, so the main run's 0.96 was an order effect. The only cost
that E12 adds to a ring pass is two uncontended lock operations, on an empty woken list.

### E10's 300 µs per request, rechecked on beast (`recheck/`)

`python3 ../e11/summary.py recheck/async-cost.tsv sync-dio async@e10 async-dio@e11 bench`

| row | bench (sync) | sync-dio | async@e10 | async-dio@e11 | e10 / sync rate | e11 / sync rate (won) |
|---|---|---|---|---|---|---|
| read x1 clat µs | 19.3 | 20.1 | 297.1 | 20.3 | 0.07 | 0.95 (2/7) |
| write x1 clat µs | 112.6 | 113.5 | 338.3 | 117.5 | 0.34 | 0.96 (0/7) |
| write x4 clat µs | 54.4 | 54.0 | 1610.8 | 54.4 | 0.03 | 1.00 (3/7) |

E10's adapter still pays about 280 µs per request on beast, at 4 context switches per read.
E11's adapter answers a method that is ready at once within 0.4-4 µs of sync. That closes the
300 µs gap for methods that don't wait. E12 closes it for methods whose wait is woken on the
ring thread, and narrows it for offloaded work.

## Opt-in or default

Opt-in. The numbers favour `RingThread` strongly for waits that the method or another request
on the ring wakes (yield: up to 13.8x), and moderately for `spawn_blocking`-style offload
(1.14-1.42x). They are flat for timers and up to 10% worse for a backend task at x4. Add the
change in where a method's work runs, and the default stays `Resume::Runtime`.

## What is left

- **Without the `tokio` feature**, a method that waits still blocks its ring thread. A ring
  executor could serve that build too, with tasks that outlive their ring handed to a thread of
  their own. That changes the documented one-at-a-time semantics of that build, so it was not
  built.
- **Backend-task pattern**: waking a runtime worker from a ring thread costs as much as E11's
  hop. It could be cheaper only if the backend ran on the ring thread too, which is the
  filesystem's choice (`tokio::task::spawn_local` has no home here).
- **tokio's timer resolution** (1 ms) bounds any sleep-based filesystem, whichever adapter runs
  it.
