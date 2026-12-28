# FUSE for Rust - Changelog

## Unreleased

Breaking changes:
* `Filesystem::copy_file_range()` takes a `ReplyCopy` instead of a `ReplyWrite`, and answers with
  `ReplyCopy::copied(u64)`. From Linux 6.18 a copy may be longer than 4 GiB, and a count cast
  down for `ReplyWrite::written(u32)` wrapped around: an exactly 4 GiB copy reported 0 bytes,
  which `cp` takes for the end of the file. Change `reply: ReplyWrite` to `reply: ReplyCopy` and
  `reply.written(n)` to `reply.copied(n)`, with `n` the full count
* The `experimental` feature is removed, and the async API is part of every build. Its module is
  renamed from `fuser::experimental` to `fuser::asynchronous`. Remove `"experimental"` from the
  features of a dependency on fuser
* `TokioAdapter` of the async API is renamed `AsyncAdapter`. It runs the methods of the
  filesystem as tasks of a tokio runtime only if fuser is built with the new `tokio` feature,
  which a filesystem that relies on that now turns on. Without the feature tokio is not a
  dependency, and each method runs on the session thread that read its request, so that
  requests are handled one at a time unless `Config::n_threads` asks for more threads
* `AsyncFilesystem::read()` of the experimental async API returns a `ReadResponse` instead of
  filling a `Vec<u8>`. `ReadResponse::new()` takes whatever holds the bytes and keeps it until the
  kernel is answered, so that bytes that exist already, as in a cache or in a buffer pool of the
  filesystem's own, are not copied
* `AsyncFilesystem` of the experimental async API is declared with the `async fn` of the language
  instead of the `async-trait` crate, which is no longer a dependency. An implementation drops its
  `#[async_trait]` attribute and is otherwise unchanged. No future is boxed per call any more, and
  the trait is no longer dyn compatible
* `LookupResponse::new()` of the experimental async API takes two TTLs instead of one, as
  `ReplyEntry::entry_with_ttls()` does: the first is for the attributes and the second for the
  entry. Pass the old TTL as both to keep the old behaviour
* `LookupResponse` of the experimental async API is renamed `EntryResponse`, as the methods that
  make an inode answer with it too
* `GetAttrResponse` of the experimental async API is renamed `AttrResponse`, as `setattr()`
  answers with it too
* `AsyncFilesystem::readdir()` of the experimental async API returns its entries as a
  `DirEntList`, which the new `DirEntListBuilder::build()` makes, instead of leaving them in the
  builder. An implementation ends with `Ok(builder.build())` in place of `Ok(())`.
  `DirEntListBuilder` no longer has a lifetime parameter
* `Config { n_threads: Some(0), .. }` is refused by `Session::new` and `Session::from_fd` with
  `InvalidInput`, instead of by `Session::run`

New features:
* Add `Config::io_uring_bufpool_resident` (`None` by default): with buffer pools, only the first
  that many buffers of each queue's pool keep their pages between requests. A buffer past them
  gives its pages back (`MADV_DONTNEED`) once its reply is committed and no request holds it,
  so a pool as deep as the queue, which never makes a request wait for a buffer, keeps about the
  memory of a pool of that many. Registered pools and zero-copy queues keep their pages
* Add `Config::io_uring_zero_copy_adaptive` (off by default): on zero-copy queues, a
  zero-copied READ or WRITE whose file io_uring would hand to a worker thread (buffered writes
  on ext4 and tmpfs, reads on tmpfs, a buffered write to a file that has another
  in flight) moves its pages through a per-entry pipe and `splice`, inline, instead. The bytes
  moved are the same. The pipes take two file descriptors per ring entry (2 x possible CPUs x
  queue depth), at most a quarter of the soft `RLIMIT_NOFILE`, spread over the rings and, within
  a ring, round-robin over its queues, so that each queue gets some while a ring has at least as
  many pipes as queues (up to 128 CPUs at the default soft limit of 1024)
* `FUSE_COPY_FILE_RANGE_64` (FUSE 7.45, Linux 6.18) is served by `Filesystem::copy_file_range()`
  and `AsyncFilesystem::copy_file_range()`, so a kernel that sends it can ask for more than 4 GiB
  in one request and no longer gets `ENOSYS` first. On a 32-bit reply a count too large for it is
  answered with `EIO` instead of being cut short
* Over `/dev/fuse` on Linux, `ReplyData::read_from()` of two pages or more splices the file
  through a per-thread pipe to the device, as libfuse does, so the kernel copies the data once
  instead of `pread` and `writev` copying it twice. Without `CAP_SYS_RESOURCE` the pipe grows
  only to `/proc/sys/fs/pipe-max-size` (1 MiB by default), so replies of 1 MiB, which need
  257 or 258 pipe pages, are read into a buffer as before, as are files that cannot be spliced
* `ReplyData::read_from()` on a copied request no longer zeroes the reply buffer before
  reading into it, on every transport: the zeroing pass was about a tenth of the server's CPU
  time per 1 MiB read. `fill()` still hands its closure a zeroed buffer
* Add `AsyncFilesystem::forget()` to the experimental async API. It is given single and batched
  forgets alike, as a slice of `Forget`
* Add `AsyncFilesystem::open()`, `release()`, `opendir()` and `releasedir()` to the experimental
  async API, so that an async filesystem can refuse an open, and choose its file handle and
  `FopenFlags`
* The experimental async API can open files in passthrough mode, in which the kernel reads and
  writes a backing file itself. `RequestContext::open_backing()` registers the backing file in
  `open()`, `create()` or `tmpfile()`, and `OpenResponse::passthrough()` answers with it
* The experimental async API interrupts requests: when the process waiting for a request is
  signalled, the future of the `AsyncFilesystem` method handling it is dropped, and the request
  answered `EINTR`, so that a process waiting on a slow filesystem can be killed.
  `RequestContext::uninterruptible()` runs what must not be dropped part way. Forgets, flushes
  and releases are never interrupted: the kernel asks for each only once, and it interrupts
  every flush of a process that is killed, which closes its files as it dies
* Add `AsyncFilesystem::init()` and `destroy()` to the experimental async API. `init()` can
  configure the connection through `KernelConfig`, and fail the mount. `destroy()` runs once no
  other method does: when the filesystem is unmounted, the methods of requests that still run are
  dropped, as when interrupted, and forgets, flushes, releases and what is uninterruptible are
  waited for
* Add `AsyncAdapter::with_runtime()` to the experimental async API, with the `tokio` feature,
  which runs the filesystem on a tokio runtime of the caller's instead of one that the adapter
  starts. An adapter can now be dropped in async code, where it used to panic
* `AsyncFilesystem::lookup()`, `getattr()`, `read()` and `readdir()` have defaults, which answer
  `ENOSYS` as those of `Filesystem` do, so that an async filesystem implements only the methods
  it needs
* Add `AsyncFilesystem::readlink()`, `statfs()` and `access()` to the experimental async API, with
  the defaults of `Filesystem`: `statfs()` describes an empty filesystem, and the other two answer
  `ENOSYS`
* Add `AsyncFilesystem::poll()`, `ioctl()`, `bmap()` and, on macOS, `setvolname()` to the
  experimental async API, with the defaults of `Filesystem`. `poll()` is given a `PollNotifier`
  only when something waits for the file, and `ioctl()` answers with an `IoctlResponse`
* Add `AsyncFilesystem::readdirplus()` to the experimental async API, with the default of
  `Filesystem`. It adds each entry to a `DirEntPlusListBuilder` as an `EntryResponse`, which is
  what `lookup()` answers with, and returns the `DirEntPlusList` that the builder makes. The
  async trait now has every operation of `Filesystem`
* Add `AsyncFilesystem::setxattr()`, `getxattr()`, `listxattr()` and `removexattr()` to the
  experimental async API. `getxattr()` returns the value and `listxattr()` the names, and the
  kernel is answered from them whether it asked for the data or only for its length.
  `setxattr()` is given its flags as the new `XattrFlags`, and always the whole value: a write at
  a position within an attribute, which only macOS asks for, is answered `EINVAL`
* Add `AsyncFilesystem::getlk()`, `setlk()` and `flock()` to the experimental async API, with the
  defaults of `Filesystem`. The type of a lock is given as the new `LockType`, and `getlk()`
  answers with the lock that conflicts, as a `LockResponse`, or with `None`
* Add `AsyncFilesystem::mknod()`, `mkdir()`, `symlink()` and `create()` to the experimental async
  API, with the defaults of `Filesystem`. Each answers with the `EntryResponse` of what it made,
  and `create()` with the `OpenResponse` of the open file as well. The permissions and the umask
  are given as the new `Mode`, and `mknod()` is given the type of file to make as a `FileType`
* Add `AsyncFilesystem::tmpfile()`, `statx()` and `syncfs()` to the experimental async API, with
  the defaults of `Filesystem`. `tmpfile()` answers as `create()` does, and `statx()` with a
  `StatxResponse`, which can report when a file was created
* Add `AsyncFilesystem::unlink()`, `rmdir()`, `rename()` and `link()` to the experimental async
  API, with the defaults of `Filesystem`. `rename()` is given the flags of both kinds of rename
  request, and `link()` answers with the `EntryResponse` of the link
* Add `AsyncFilesystem::fallocate()`, `lseek()` and `copy_file_range()` to the experimental
  async API, with the defaults of `Filesystem`. `fallocate()` is given its mode as the new
  `FallocateFlags`, and `lseek()` what it looks for as the new `Whence`
* Add `AsyncFilesystem::setattr()` to the experimental async API, with the default of
  `Filesystem`. The attributes to change are the fields of a `SetAttr` that are set, and it
  answers with the `AttrResponse` of the file
* Add `AsyncFilesystem::write()`, `flush()`, `fsync()` and `fsyncdir()` to the experimental async
  API, with the defaults of `Filesystem`. `write()` is given the data as a `WriteData`, which
  derefs to the bytes and is the filesystem's to keep, and answers with how many bytes it wrote
* Add `ReplyData::fill()`, which lets `read()` write its data straight into the reply buffer.
  Over io_uring that is the ring entry itself, saving the copy from the filesystem's buffer;
  over `/dev/fuse` it behaves like `data()`
* Add `Config::io_uring` and `Config::io_uring_queue_depth` (default 8), which serve the
  session over FUSE-over-io_uring instead of `/dev/fuse` reads and writes. This needs the
  `io-uring` cargo feature, Linux 6.14 or later and the fuse module parameter
  `enable_uring=Y`; when the kernel does not offer it, or the rings cannot be set up, the
  session logs a warning and uses `/dev/fuse` as before. Setting `io_uring` in a build without
  the feature, or on another OS, makes `Session::new` and `Session::from_fd` fail rather than
  silently ignore it. `clone_fd` has no effect in this mode
* With as many rings as CPUs (`io_uring_rings` or `n_threads` at least the possible CPU count),
  each ring's thread pins itself to its queue's CPU when that CPU is in the thread's allowed CPU
  mask (`sched_getaffinity`), leaving CPUs excluded by `taskset` or a cpuset unpinned. Add
  `Config::io_uring_rings` so ring count can be sized separately from `/dev/fuse` fallback
  `n_threads`, and `Session::io_uring_rings()`, the number of rings serving a session, 0 over
  `/dev/fuse`
* Add `InitFlags::FUSE_HAS_IO_URING_BUFPOOL` and, with the `io-uring` feature,
  `FopenFlags::FOPEN_IO_URING_ZERO_COPY` (FUSE ABI 7.46, Linux 7.3)
* Add `Config::io_uring_bufpool` (default true) and `Config::io_uring_bufpool_buffers`: on a
  kernel with `FUSE_HAS_IO_URING_BUFPOOL` (Linux 7.3), each io_uring queue shares a pool of
  payload buffers that the kernel lends to requests, instead of a buffer per entry, so a
  mostly idle mount touches less memory. With pools `max_write` is rounded down to whole pages
  and `max_pages` capped at `max_write`, since a pool's buffers must match the kernel's
  payload size exactly. Older kernels, and the option off, keep a buffer per entry. Add
  `Session::io_uring_mode()` and `IoUringMode`, which say which the session got
* Add `Config::io_uring_register_bufpool` (default false): the buffer pools are registered as
  io_uring fixed buffers, so the kernel copies payloads through their pinned pages. The pools
  are then pinned in full, against `RLIMIT_MEMLOCK` without `CAP_IPC_LOCK`; if registration
  is refused the session does not start, and the error names the limit
* Add zero-copy reads (Linux 7.3): with `Config::io_uring_zero_copy` the io_uring queues are
  created zero-copy, and a read of a file opened with `FOPEN_IO_URING_ZERO_COPY` arrives as
  the reader's own pages. `ReplyData::read_from(file, offset, len)` fills them straight from
  a file with `IORING_OP_READ_FIXED`, with no copy in userspace; on every other request and
  transport it `pread`s into the reply buffer. `data()` and `fill()` still work on a
  zero-copied read, through a slower bounce copy. Zero-copy needs `CAP_SYS_ADMIN`; without it
  the session warns and runs plain buffer pools (`IoUringMode::ZeroCopy` or `Bufpool`).
  Open and create replies drop `FOPEN_IO_URING_ZERO_COPY` unless the queue is zero-copy and
  the file is opened read-only or the filesystem asks for zero-copied writes, so a filesystem
  may set it on every open. Add `ReplyData::is_zero_copy()` and the `zc_passthrough` example
* Add zero-copy writes, for a filesystem that opts in with the new
  `Filesystem::zero_copy_writes` (false by default): on a zero-copy queue, a WRITE to a file
  opened with `FOPEN_IO_URING_ZERO_COPY` arrives as the writer's pages and goes to the new
  `Filesystem::write_zero_copy` with a `ZeroCopyWrite`. `ZeroCopyWrite::write_to(file, offset,
  reply)` writes the pages to a file with `IORING_OP_WRITE_FIXED`, with no copy in userspace;
  the default `write_zero_copy` copies them to `write` (`ZeroCopyWrite::copy_to_write`), one
  copy slower than a copied WRITE. A `ZeroCopyWrite` given another request's reply answers both
  `EIO`. Add `fuser::uring::buffered_writes_stay_inline(dir)`, which tells whether io_uring
  does buffered writes to a backing directory inline (xfs, btrfs) or through a worker thread
  (ext4, tmpfs), where zero-copied writes gain only when large
* Add `ReplyData::read_from_extents(extents)` and `Extent`, which answer a read with the bytes of
  several file ranges, one after another, such as a file stored as chunks. On a zero-copied read
  the ring reads the ranges at once, up to 17 in flight, each straight into the reader's pages
  (a 128 KiB read as 16 ranges of an `O_DIRECT` file runs at 72% of the speed of one range,
  where reading them one after another ran at 20%);
  elsewhere they are read with
  `pread` into the reply buffer. The reply ends at the first range that comes back short. Add
  the `extents` example. An empty range is skipped wherever its offset is, so a zero-copied
  `read_from(file, offset, 0)` with an offset past `i64::MAX` now gets an empty reply, as a copied
  one always did, instead of `EINVAL`
* Add zero-copy to the async API. `ReadResponse::from_file(file, offset, len)` answers a read
  from a file: on a zero-copied read the ring reads it straight into the reader's pages, as
  `ReplyData::read_from` does, and elsewhere it is read into the reply. A filesystem that
  returns true from the new `AsyncFilesystem::zero_copy_writes` gets zero-copied writes at the
  new `AsyncFilesystem::write_zero_copy`, whose `ZeroCopyWriteData` responds with `write_to(file,
  offset)` (a fixed write, no copy in userspace) or `copy_to_write()` (to `write`, the
  default). Add the `async_zc_passthrough` example
* An io_uring ring that has stayed idle for `Config::io_uring_idle_release` (10 s by default)
  gives the pages of its payload buffers back to the system with `MADV_DONTNEED`, so that a
  server's memory falls back after a burst of large requests; the next request faults them in
  again. `None` keeps them. Rings whose buffers are registered with the kernel (registered
  buffer pools, zero-copy queues) keep theirs. A busy ring decides from its counts whether it
  may be idle, and checks its entries one by one only when an idle wait has run out. The
  examples take `--io-uring-idle-release-ms`
* Add `RequestContext::is_zero_copy()` to the async API, the counterpart of
  `ReplyData::is_zero_copy()`: true in `AsyncFilesystem::read` when the read is zero-copied, so
  that a filesystem that holds bytes in memory can answer with them where they are copied anyway
  and with `ReadResponse::from_file` where they need not be. `async_zc_passthrough` counts its
  zero-copied reads with it
* With the `tokio` feature, `AsyncAdapter` polls each method once on the session thread that
  read its request, in the runtime's context, and hands it to the runtime only if it waits. A
  method with nothing to wait for is answered without waking a runtime thread and the ring
  thread after it: on io_uring zero-copy queues, 128 KiB reads of `async_zc_passthrough` run 2.7
  times as fast and cost one context switch per request instead of four, as fast as the sync
  `zc_passthrough`. Code before a method's first `.await` that is not ready now runs on the
  session's thread, in the runtime's context but not in a task: blocking there holds that
  thread, a method that blocks there until another request on the same thread is answered
  deadlocks, and `tokio::task::id()` panics there (the request is answered `EIO`) while
  `try_id()` returns `None`
* With the `tokio` feature, `AsyncAdapter::resume_on(Resume::RingThread)` keeps a method that
  waits on the io_uring ring thread that read its request: the ring thread polls it again when
  it is woken, in the runtime's context, instead of handing it to a runtime thread whose reply
  then wakes the ring. A method woken at once answers as fast as a sync one (13.8 times as
  fast as with `Resume::Runtime` for 128 KiB reads on a nested-KVM host), and one that waits
  for `spawn_blocking` is 1.14-1.42 times as fast. A method that waits for a task of the
  runtime gains nothing. The whole method then runs on the ring thread, so long work after an
  `.await` holds up that ring's other requests, and the method is never in a runtime task.
  The default stays `Resume::Runtime`
* The `zc_passthrough` and `async_zc_passthrough` examples take `--direct-io`, which answers
  `O_DIRECT` opens with `FOPEN_DIRECT_IO | FOPEN_PARALLEL_DIRECT_WRITES`. Without it the kernel
  sends one `O_DIRECT` write to a file at a time, so several writers of one file run no faster
  than one
* `async_zc_passthrough` takes `--wait`, which makes reads and writes wait before they answer, as
  a filesystem whose data arrives later does: for a wake that comes at once (`yield`), a tokio
  timer of `--wait-us` (`sleep`), a job on tokio's blocking pool (`blocking`) or an answer from a
  task of the runtime (`task`). It also takes `--runtime-workers N`, which runs it on a runtime of
  the program's own through `AsyncAdapter::with_runtime`
* Add `ReadResponse::fill(len, f)` to the async API, the counterpart of `ReplyData::fill`: `f`
  writes the bytes into the reply's own buffer, which over io_uring is the ring entry's, so they
  are not copied there from a buffer of the filesystem's as with `ReadResponse::new`. `f` runs
  once the method has returned, on a thread that may block: with the `tokio` feature one of the
  runtime's blocking pool, without it the session thread that runs the method

Bug fixes:
* Export the argument type of `Filesystem::batch_forget()`, so that it can be implemented outside
  the crate. It is renamed from `ForgetOne` to `Forget`, and its `nodeid()` to `ino()`
* `AsyncFilesystem::read()` may respond with more bytes than were asked for, such as all of the
  file from the offset on. The kernel is sent as many as it asked for. Such a read used to fail
  with `EIO`
* Android: `XattrFlags` and `FallocateFlags` have their named flags, as on Linux
* A WRITE whose size disagrees with the data that follows it is refused as malformed instead of
  panicking
* `Config::io_uring_register_bufpool`: a session refuses to start, before it pins anything, when
  its pools would pin more than `RLIMIT_MEMLOCK` (for a process without `CAP_IPC_LOCK`) or more
  than half of physical memory, and says how many bytes (queues x buffers x buffer size). With
  the defaults a 48-CPU machine would pin 6 GiB
* An `io::Error` without an OS error converts to the `Errno` of its kind (`InvalidInput` is
  `EINVAL`, `NotFound` is `ENOENT`, `Unsupported` is `EOPNOTSUPP`, ...) instead of always to
  `EIO`, and so does an `io::ErrorKind`; one with an OS error converts to that errno, as before.
  The kernel's INIT is answered with the errno of the error, its OS errno or else that of its
  kind, rather than always `EIO`, when `init()` fails, and when the io_uring setup is refused
  (registered pools past the pin budget, or `io_uring_setup`, the ring setup or the ring
  threads failing once pools are pinned)
* The `simple` example serves one request at a time with `--n-threads` above 1, as its async
  API mode does. Concurrent creates used to give files the same inode number, and could panic
  the server
* A mount through fusermount receives the `/dev/fuse` descriptor close-on-exec on Linux, Android
  and the BSDs. A process that another thread of the program started while fusermount ran used
  to inherit the device, and kept the connection open
* An unmount that fusermount refuses reports fusermount's reason, such as `failed to unmount
  <dir>: Permission denied`. It used to end in `fusermount failed to unmount (exit status: 1): `
  with nothing after it, as fusermount was told to be quiet

## 0.20.0 - 2026-12-13

Breaking changes:
* `Filesystem::destroy()` takes `&self`, and is called before `FUSE_DESTROY` is answered, as in
  libfuse. Requests that arrive after it fail with `EIO`
* macOS: filesystems are no longer case-insensitive by default. Request
  `InitFlags::FUSE_CASE_INSENSITIVE` to enable it
* macOS: `InitFlags` only contains flags supported by macFUSE. Linux-only flags previously enabled
  unrelated macFUSE flags
* macOS: require macFUSE 5.5.0 or later and its FSKit backend, on macOS 27 or later. The kernel
  extension is no longer supported, and libfuse is no longer linked
* macOS: `SessionACL::Owner` is enforced by fuser rather than by macFUSE, as
  `SessionACL::RootAndOwner` is: it allows root, and cannot refuse what macFUSE answers from its
  caches
* Remove the `macos-no-mount` feature flag
* macOS: remove `Filesystem::getxtimes()`, `Filesystem::exchange()` and `ReplyXTimes`, which the
  FSKit backend never sends

New features:
* Add the `experimental-macos-nfs` feature, which mounts via the macOS NFS client instead of
  macFUSE (macOS 27 or later). macOS drops such a mount once it has gone five minutes without an
  answer, as when its process has gone, losing writes not yet sent to the filesystem.
  `MountOption::CUSTOM("deadtimeout=0")` keeps it until `umount -f`. With
  `MountOption::AutoUnmount`, a process forked when mounting unmounts it by force once the mounting
  process has gone. Files that the mounting process had mapped into memory as it mounted stay in
  use until the mount goes. See `docs/macos-nfs.md`
* Add `Filesystem::interrupt()` for `FUSE_INTERRUPT`. As in libfuse, an interrupt reaches the
  filesystem only once its request has been passed to its handler, and one answered `EAGAIN` is
  passed on again later
* Add `Filesystem::flock()` for BSD `flock(2)` locks
* Add `ReplyCreate::created_with_ttls()` and `ReplyDirectoryPlus::add_with_ttls()`
* Add `ReplyData::data_vectored()`
* Add `KernelConfig::set_request_timeout()` for `FUSE_REQUEST_TIMEOUT` (Linux 6.14)
* Add `InitFlags::FUSE_ACCESS_EXTENDED` and `InitFlags::FUSE_NODE_RWLOCK` on macOS
* macOS: support `Config::n_threads`

Bug fixes:
* macOS: `spawn_mount()` and `Session::spawn()` wait for the mount to complete, and return an
  error if it fails
* macOS: fix a hang when dropping a session before its mount completed
* macOS: fix `mount()` and `Session::run()` returning `Ok(())` when the mount fails
* macOS: improve mount error messages
* Fix `SessionUnmounter::unmount()` and `Session::unmount()` so they can be retried after failing
* macOS: fix relative mount points
* macOS: fix unmounting an unrelated filesystem mounted at the same path
* macOS: force unmount a filesystem that is still in use when its session ends, instead of leaving
  it mounted with nothing to serve it
* macOS: close the macFUSE connection as soon as the session's event loop ends
* Fix a read of uninitialized memory when mounting through `fusermount`
* Fix "Failed to send FUSE reply" errors logged for interrupted requests with `clone_fd`
* Fix the kernel sending `FUSE_INTERRUPT` for every interrupted request on sessions not owned by
  root
* Fix a request hanging forever on NetBSD when its reply did not fit in perfused's socket buffer
* Fix building for Android without the `libfuse` feature
* Fix building for NetBSD, DragonFly and OpenBSD
* Raise the minimum versions of dependencies to ones that are tested
* Allow `MountOption::AutoUnmount` with `SessionACL::Owner` when running as root, or with
  fusermount3 3.15 or later
* Improve the error message when `MountOption::AutoUnmount` requires a missing mount helper
* macOS: refuse other users' requests with `SessionACL::Owner` and `SessionACL::RootAndOwner`
* macOS: ignore `MountOption::AutoUnmount`, `MountOption::Subtype` and `MountOption::DirSync`,
  which macFUSE does not support
* macOS: fix the INIT reply size and RENAME parsing to match the negotiated protocol
* macOS: fix a panic in `setattr()` with a `crtime`, `chgtime` or `bkuptime` before 1970
* Document that `SessionACL::RootAndOwner` is enforced in userspace, and does not protect data
  cached by the kernel
* Document that `Session::from_fd()` and `Session::as_fd()` are not supported on macOS
* Document that FUSE-T is not supported

## 0.19.0 - 2026-11-20

Breaking changes:
* `Request::uid()` and `Request::gid()` return `Option<u32>`, since an idmapped mount has no caller
  ids. `experimental::RequestContext::user_id()` and `group_id()` likewise return `Option<u32>`
* Add an `Owner` argument to `mknod()`, `mkdir()`, `symlink()`, `create()` and `tmpfile()`, and an
  `Option<Owner>` argument to `rename()`
* Add a `kill_suid_gid` argument to `setattr()`, `open()` and `create()`, for
  `FUSE_HANDLE_KILLPRIV_V2`
* `KernelConfig::add_capabilities()` refuses capabilities fuser cannot honor, such as
  `FUSE_SECURITY_CTX` and `FUSE_OVER_IO_URING`
* `KernelConfig::set_max_write()` rejects values below 4096
* `Session::new()` rejects `MountOption::Subtype` and `MountOption::CUSTOM` values containing a
  comma or backslash, and any mount option value containing a NUL
* Dropping a `BackgroundSession` now waits for the session to end, so that `Filesystem::destroy()`
  has run. The `guard` field is now private
* Unmount lazily as root on Linux, instead of failing with `EBUSY`.
  `BackgroundSession::umount_and_join()` returns `EBUSY` if the filesystem is still in use
* macOS: forward the `renamex_np(2)` flags to `rename()`. Filesystems must reply `EINVAL` to flags
  they do not support
* Remove the `macfuse-4-compat` feature flag

New features:
* Support idmapped mounts via `InitFlags::FUSE_ALLOW_IDMAP`, which requires `allow_other` and
  `default_permissions`
* Support `InitFlags::FUSE_HANDLE_KILLPRIV_V2`
* Support `InitFlags::FUSE_SETXATTR_EXT`
* Add `Filesystem::statx()` (ABI 7.39)
* Add `Filesystem::tmpfile()` for `O_TMPFILE`
* Add `Filesystem::syncfs()`
* Add `Notifier::inc_epoch()` to invalidate every cached directory entry at once
* Add `Notifier::expire_entry()`
* Add `remaining_capacity()` to `ReplyDirectory`, `ReplyDirectoryPlus` and the experimental
  `DirEntListBuilder`
* Add `TryFrom<&std::fs::Metadata>` for `FileAttr`
* Report ABI 7.44 to the kernel on non-macOS platforms, up from 7.40

Bug fixes:
* Fix unmounting with `MountOption::AutoUnmount` from within the mounting process
* Fix `Session::run()` returning an error after the connection was aborted with
  `FUSE_ABORT_ERROR`
* Fix meaningless errors, such as `Success (os error 0)`, when mounting fails inside libfuse
* Log which path could not be reached when a mount fails
* Fix teardown unmounting again after an external unmount, which could unmount an unrelated
  filesystem mounted at the same path
* Fix `MountOption::FSName` values containing a comma being parsed as further mount options
* Report `fusermount` unmount failures from the pure-rust and `libfuse2` backends
* Fix a per-mount memory leak in the `libfuse3` backend
* Fix corruption of pre-1970 timestamps with fractional seconds in `setattr()`
* macOS: fix garbled names in `rename()`

## 0.18.0 - 2026-07-22
* Remove deprecated feature flags `abi-*`
* Rename `mount2()` to `mount()`
* Rename `spawn_mount2()` to `spawn_mount()`
* Make `Session::run()` public, and check mount option conflicts in `Session::new()`
* Add `ReplyEntry::entry_with_ttls()` to reply with distinct entry and attribute TTLs
* Add support for raw marshalling of `BackingId`s across process boundaries via `BackingId::create_raw()`,
  `BackingId::into_raw()`, `ReplyOpen::wrap_backing()`, and `ReplyCreate::wrap_backing()`
* Fix missing `allow_other` mount option on FreeBSD, which caused `EPERM` for non-owner users

## 0.17.0 - 2026-02-14

Major changes:
* Change many integer-based public API parameters to strongly-typed newtypes and bitflags. 
  This breaking changes affects many of the methods on `Filesystem`
* Change `Filesystem` trait methods to use `&self`, and require mounted filesystems to be `Send + Sync + 'static`
* Improve typed error handling across request/reply APIs
* Replace `Vec<MountOption>` mount APIs with a structured `Config` API, including ACL option handling
* Feature flags `abi-7-xx` are now ignored and will be removed in 0.18, with compatibility checks moved to runtime behavior
* Remove the old ABI-specific feature-flag surface (`abi-7-9` through `abi-7-19`, plus tooling/docs/examples references)
* Add support for multiple event loops per session, which can be enabled via `Config::n_threads`
* Add experimental async API (`AsyncFilesystem`)

Minor changes:
* Rename `BackgroundSession::join` to `umount_and_join`, returning `io::Result<()>` instead of panicking
* Add `FUSE_DEV_IOC_CLONE` support and improve passthrough descriptor handling (`ReplyCreate`, `ReplyOpen`, `BackingId`)
* Improve passthrough descriptor handling (`ReplyCreate`, `ReplyOpen`, `BackingId`)
* Add `FileType` conversion from std `FileType`
* Add option to explicitly choose `libfuse2` or `libfuse3`, prefer `libfuse3` by default
* Support building without libfuse on BSD
* Remove remaining `osxfuse` support and improve `macfuse` compatibility
* The path to the `fusermount` binary can be specified with the `FUSERMOUNT_PATH` environment variable
* `allow_root` or `allow_other` must be enabled when using `auto_unmount`
* Remove deprecated `mount` and `spawn_mount` -- use `mount2` and `spawn_mount2` instead
* Update and expand documentation

Internal changes:
* Improve Linux/BSD/macOS test coverage by migrating mount tests to `fuser-tests` and expanding CI
* Rework session lifecycle internals (handshake/session startup, destroy ordering, and unmount error propagation)

## 0.16.0 - 2025-09-12
* Add support for passthrough file descriptors
* Change `KernelConfig` capabilities flags parameters to `u64`
* Remove feature flags `abi-7-9` through `abi-7-18`
* Remove `libfuse` feature flag from defaults. Linking with libfuse can be enabled with the `libfuse` feature flag
* Improve macfuse compatibility (note that macfuse remains untested)
* Fix unsound behavior when linking with libfuse3
* Performance optimizations
* Update documentation

## 0.15.1 - 2024-11-27
* Fix crtime related panic that could occur on MacOS. See PR #322 for details.

## 0.15.0 - 2024-10-25
* Add file handle argument to `getattr()`
* Change `poll()` to take a `PollHandle` instead of a `u64`
* Add low level API for manually mounting or wrapping a fuse file descriptor into a `Session`
* Fix compatibility with MacFUSE 4.x
* Performance optimizations

## 0.14.0 - 2023-11-04
* Add support for poll
* Add support for notifications
* ABI 7.11 support is now complete

## 0.13.0 - 2023-08-16
* Remove dependency on `users` crate
* Performance optimizations

## 0.12.0 - 2022-12-13
* Add method to `Session` to unmount non-`Send` `Filesystem`s

## 0.11.1 - 2022-08-24
* Improve an error message when using libfuse2

## 0.11.0 - 2022-03-05
* Add `spawn_mount2()`
* Deprecate `spawn_mount()`

## 0.10.0 - 2022-01-06
* Improve error messages
* Support compiling with musl
* Default `link()` & `symlink()` now return EPERM instead of ENOSYS

## 0.9.1 - 2021-09-07
* `forget` and `batch_forget` no longer require that `AllowRoot` be set

## 0.9.0 - 2021-08-31
* Ensure that `Filesystem::destroy` is always called, when the filesystem is unmounted
* Remove request parameter from `Filesystem::destroy`.
* Make `fuse_forget_one` public, so that `Filesystem::batch_forget` can be implemented by users.
* Fix `batch_forget`. Previously, it always received an empty list of inodes.
* Fix `MountOption::AllowRoot`. Previously, using it resulted in a crash.
* Fix `MountOption::AutoUnmount` so that it works when `AllowRoot` and `AllowOther` are both not set.
* Make log messages more verbose (now includes the operation)

## 0.8.0 - 2021-06-11
* Deprecate `mount()`
* Remove `FileAttr.padding`. This field was added by mistake, and does nothing
* Fix crash when receiving an unknown FUSE operation type
* Minor performance optimizations

## 0.7.0 - 2021-01-10
* Support building with MacFuse 4.x on OSX
* Support configuring max_write & max_readahead via `KernelConfig` during `init`
* Support configuring filesystem timestamp granularity via `KernelConfig.set_time_granularity` during `init`
* Support requesting additional capability flags via `KernelConfig.add_capabilities` during `init`

## 0.6.0 - 2020-11-22
* Make `spawn_mount()` safe
* Change `flags` parameter of `create()`, `open()`, `opendir()`, `release()`, `releasedir()` to be signed, so that it matches
  libfuse and the associated constants in libc
* Change `flags` parameter of `setxattr()` to be signed, so that it matches libfuse
* Change `mask` parameter of `access()` to be signed, so that it matches libfuse and the associated constants in libc
* Change lock type parameter of `getlk()` and `setlk()` to be signed, so that it matches libfuse and the associated constants in libc
* Change atime & atime_now and mtime & mtime_now parameters of `setattr()` to make their relationship more obvious
* Add `lock_owner` and file `flags` parameters to `read()` and `write()`
* Add `umask` parameter to `mknod()`, `mkdir()` and `create()`
* Add `KernelConfig` parameter to `init()` to allow `Filesystem` to configure the kernel connection attributes
* Add support for `fallocate()`, `ioctl()`, `copy_file_range()`, and `lseek()`
* Add support for FUSE_BATCH_FORGET
* Add support for FUSE_READDIRPLUS
* Add support for FUSE_RENAME2
* Add FUSE_WRITE_KILL_PRIV flag for `write()`
* Add FUSE_WRITEBACK_CACHE flag
* Add FUSE_NO_OPEN_SUPPORT flag
* Add FUSE_PARALLEL_DIROPS flag
* Add FUSE_HANDLE_KILLPRIV flag
* Add FUSE_POSIX_ACL flag
* Add FUSE_ABORT_ERROR flag
* Add FUSE_NO_OPENDIR_SUPPORT flag
* Add FUSE_CACHE_SYMLINKS flag
* Add FUSE_EXPLICIT_INVAL_DATA flag
* Add FUSE_IOCTL_COMPAT_X32 flag
* Add FOPEN_CACHE_DIR flag
* Add FOPEN_STREAM flag
* Add FUSE_MAX_PAGES flag
* Add max_pages, and time_gran support to init code path (these are not currently configurable)
* Add support for ctime in `setattr()`
* Add support for timestamps before the unix epoch in `getattr()` and `setattr()`

## 0.5.0 - 2020-10-17

* Enable FUSE_BIG_WRITES for ABI >= 7.10
* Add FUSE_AUTO_INVAL_DATA constant
* Add ABI 7.20 to 7.31 feature flags. Support for these are incomplete.
* Add support for building with libfuse3
* Add support for building without libfuse/libfuse3 on Linux (i.e. there's now a pure Rust implementation of all features)
* Add `mount2()` with improved option API

## 0.4.1 - 2020-10-12

* Added new feature `serializable` that will enable serde serialization/deserialization for `FileType`, `FileAttr`

## 0.4.0 - 2020-06-18

* Forked as `fuser` crate, at https://github.com/cberner/fuser
* Add ATIME_NOW and MTIME_NOW support
* Add stubs for ioctl, fallocate, and poll for ABI 7.11

## 0.3.1 - 2017-11-08

* Offsets to `read`, `write` and `readdir` methods are signed integers now (breaking change, sorry)
* Link `libosxfuse` on macOS, `libfuse` on all other systems

## 0.3.0 - 2017-01-06

* Fix extended attribute handling (`getxattr` and `listxattr` methods changed and `ReplyXattr` was added)
* `mount` now also returns a `Result` since it may fail if the session fails to run
* Filenames are now passed as `&OsStr` in the filesystem interface
* Removed publishing of documentation on GitHub pages. Docs are now available on https://docs.rs/fuse
* Add `FileType::Socket`

## 0.2.8 - 2016-07-31

* Documentation of releases is build by CI now and made available at https://zargony.github.io/rust-fuse
* Fix `unmount` on BSD systems
* Simplified `libfuse` detection with `pkg-config`
* `ReplyDirectory::sized` was removed since it was impossible to use it safely

## 0.2.7 - 2015-09-08

* Update to latest Rust stable - no longer needs nightly Rust
* A filesystem implementation doesn't need to be `Send` anymore to be mounted synchronously
* A filesystem implementation doesn't need to be 'static anymore to be mounted asynchronously
* CI tests are covering nightly, beta and stable Rust under OSX and Linux now

## 0.2.6 - 2015-04-23

* Update to latest Rust nightly
* Fix mounting of filesystems as non-root on Linux systems

## 0.2.5 - 2015-03-21

* Update to latest Rust nightly
* `unmount` returns a `Result` now since unmounting may fail internally
* Fix `unmount` on Linux systems
* Remove deprecated file types from interface (got rid of `std::old_io`)
* Introducing `FileType`

## 0.2.4 - 2015-02-22

* Update to latest Rust nightly
* `spawn_mount` returns a `Result` now since starting a new thread may fail
* Paths are now passed using `std::path::Path` (got rid of `std::old_path`)
* FUSE options are now passed as a slice of `OsStr` rather than a slice of bytes

## 0.2.3 - 2015-01-17

* Update to latest Rust nightly

## 0.2.2 - 2015-01-14

* Update to latest Rust nightly
* Ensure that `Reply` is `Send` to support asynchronous processing
* Add CI testing under Linux

## 0.2.1 - 2015-01-07

* Update to latest Rust nightly
* Use `build.rs` and `pkg-config` to discover `libfuse` / `libosxfuse`

## 0.2.0 - 2014-12-25

Initial release

## pre-0.2.0 - 2013-10-03

No versioning (based on make, cargo and crates.io didn't exist yet)
