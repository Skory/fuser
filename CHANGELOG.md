# FUSE for Rust - Changelog

## Unreleased
* Add `Config::io_uring_zero_copy_adaptive` (off by default): on zero-copy queues, a
  zero-copied READ or WRITE whose file io_uring would hand to a worker thread (buffered writes
  on ext4 and tmpfs, reads on tmpfs, a buffered write to a file that has another
  in flight) moves its pages through a per-entry pipe and `splice`, inline, instead. The bytes
  moved are the same
* Over `/dev/fuse` on Linux, `ReplyData::read_from()` of two pages or more splices the file
  through a per-thread pipe to the device, as libfuse does, so the kernel copies the data once
  instead of `pread` and `writev` copying it twice. Replies that do not fit the pipe
  (`/proc/sys/fs/pipe-max-size`, 1 MiB by default, without `CAP_SYS_RESOURCE`) and files that
  cannot be spliced are read into a buffer as before
* `ReplyData::read_from()` on a copied request no longer zeroes the reply buffer before
  reading into it, on every transport: the zeroing pass was about a tenth of the server's CPU
  time per 1 MiB read. `fill()` still hands its closure a zeroed buffer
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
* `Config { n_threads: Some(0), .. }` is refused by `Session::new` and `Session::from_fd` with
  `InvalidInput`, instead of by `Session::run`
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
* A WRITE whose size disagrees with the data that follows it is refused as malformed instead of
  panicking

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
