//! `zc_passthrough` as an `AsyncFilesystem`: a view of one backing directory whose file reads
//! and writes can be zero-copy.
//!
//! With `--zero-copy` (which implies `--io-uring`) the session asks for zero-copy queues
//! (`Config::io_uring_zero_copy`, Linux 7.3 and `CAP_SYS_ADMIN`) and every open asks for
//! `FOPEN_IO_URING_ZERO_COPY`. Reads respond with `ReadResponse::from_file`, so the ring reads
//! the backing file straight into the reader's pages, and zero-copied writes with
//! `ZeroCopyWriteData::write_to`, so the ring writes the writer's pages straight to the backing
//! file. Without zero-copy queues the same responses copy through the reply buffer, so the
//! filesystem is correct in every mode. `--reply-data` responds to reads with
//! `ReadResponse::new` and `--bounce-writes` leaves zero-copied writes to the default
//! `write_zero_copy`, which copies them to `write`: both exercise the bounce paths.
//! `AsyncFilesystem::zero_copy_writes` is true unless `--no-zero-copy-writes`.
//!
//! Every inode holds an `O_PATH` descriptor of its backing file. Inode numbers are the backing
//! ones, so the backing directory must be one filesystem. The methods make plain system calls
//! on the backing files, which are short where the backing page cache holds the data; a
//! filesystem whose calls can block for long should move them off the runtime's threads.
//! It implements what reading and writing files needs: no links, renames, or extended
//! attributes.
//!
//!   cargo run --features io-uring --example async_zc_passthrough -- --zero-copy --backing /b /mnt

#[cfg(target_os = "linux")]
mod common;

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("async_zc_passthrough needs Linux: FUSE-over-io_uring is Linux's");
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::fd::AsFd;
    use std::os::fd::AsRawFd;
    use std::os::fd::BorrowedFd;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    use clap::Parser;
    use fuser::Errno;
    use fuser::FileAttr;
    use fuser::FileHandle;
    use fuser::FileType;
    use fuser::FopenFlags;
    use fuser::Forget;
    use fuser::Generation;
    use fuser::INodeNo;
    use fuser::InitFlags;
    use fuser::KernelConfig;
    use fuser::LockOwner;
    use fuser::MountOption;
    use fuser::OpenFlags;
    use fuser::Owner;
    use fuser::Session;
    use fuser::TimeOrNow;
    use fuser::WriteFlags;
    use fuser::asynchronous::AsyncAdapter;
    use fuser::asynchronous::AsyncFilesystem;
    use fuser::asynchronous::AttrResponse;
    use fuser::asynchronous::DirEntList;
    use fuser::asynchronous::DirEntListBuilder;
    use fuser::asynchronous::EntryResponse;
    use fuser::asynchronous::OpenResponse;
    use fuser::asynchronous::ReadResponse;
    use fuser::asynchronous::RequestContext;
    use fuser::asynchronous::Result;
    #[cfg(feature = "tokio")]
    use fuser::asynchronous::Resume;
    use fuser::asynchronous::SetAttr;
    use fuser::asynchronous::StatfsResponse;
    use fuser::asynchronous::WriteData;
    use fuser::asynchronous::ZeroCopyWriteData;
    use fuser::asynchronous::ZeroCopyWriteResponse;
    use nix::fcntl::AtFlags;
    use nix::fcntl::OFlag;
    use nix::sys::stat::FileStat;
    use nix::sys::stat::Mode;
    use parking_lot::Mutex;

    use crate::common::args::CommonArgs;

    #[derive(Parser)]
    #[command(version)]
    struct Args {
        #[clap(flatten)]
        common_args: CommonArgs,
        /// Directory whose tree the mount shows
        #[clap(long)]
        backing: PathBuf,
        /// Serve over io_uring with zero-copy queues (needs Linux 7.3 and CAP_SYS_ADMIN; degrades
        /// to buffer pools with a warning)
        #[clap(long)]
        zero_copy: bool,
        /// Respond to reads with `ReadResponse::new` from a `pread` copy instead of `from_file`
        #[clap(long)]
        reply_data: bool,
        /// Leave zero-copied writes to the default `write_zero_copy`, which copies them to `write`
        #[clap(long)]
        bounce_writes: bool,
        /// Do not ask for zero-copied writes (`zero_copy_writes` false): writable opens lose
        /// `FOPEN_IO_URING_ZERO_COPY` and their writes are copied; reads stay zero-copied
        #[clap(long)]
        no_zero_copy_writes: bool,
        /// Let the kernel cache writes (`FUSE_WRITEBACK_CACHE`)
        #[clap(long)]
        writeback: bool,
        /// What `read`, `write` and `write_zero_copy` wait for before they answer, as a
        /// filesystem whose data arrives later does: with the `tokio` feature, a method that
        /// waits then answers from where `--resume` says
        #[clap(long, value_enum, default_value_t = Wait::None)]
        wait: Wait,
        /// How long `--wait sleep` sleeps, in microseconds
        #[clap(long, default_value_t = 50)]
        wait_us: u64,
        /// Where a method that waited goes on: on a thread of the runtime, or on the ring
        /// thread that read its request (`AsyncAdapter::resume_on`)
        #[cfg(feature = "tokio")]
        #[clap(long, value_enum, default_value_t = ResumeArg::Runtime)]
        resume: ResumeArg,
        /// Run on a tokio runtime of this many worker threads, given to the adapter with
        /// `AsyncAdapter::with_runtime`, instead of the adapter's own (one per CPU)
        #[cfg(feature = "tokio")]
        #[clap(long)]
        runtime_workers: Option<usize>,
        /// Open O_DIRECT files with `FOPEN_DIRECT_IO | FOPEN_PARALLEL_DIRECT_WRITES`, as
        /// libfuse's passthrough_hp and bench_fs --cached do, so the kernel sends their reads
        /// and writes as they come and runs concurrent direct writes to one file in parallel
        #[clap(long)]
        direct_io: bool,
        /// Largest request the kernel may send, in bytes
        #[clap(long)]
        max_write: Option<u32>,
    }

    /// The backing directory changes only through the mount, so the kernel may cache a while.
    const TTL: Duration = Duration::from_secs(1);

    /// What every open asks for; the session drops it where it does not apply.
    const ZERO_COPY: FopenFlags = FopenFlags::FOPEN_IO_URING_ZERO_COPY;

    /// An inode the kernel knows: its backing file as an `O_PATH` descriptor, and how many
    /// lookups the kernel has not forgotten.
    struct Inode {
        fd: Arc<OwnedFd>,
        nlookup: u64,
    }

    /// Reads and writes served, and how many arrived zero-copied; printed at unmount.
    #[derive(Default)]
    struct Counts {
        reads: AtomicU64,
        zero_copied_reads: AtomicU64,
        writes: AtomicU64,
        zero_copied_writes: AtomicU64,
    }

    struct AsyncZcPassthrough {
        inodes: Mutex<HashMap<u64, Inode>>,
        /// The backing root's inode number, which the mount calls `INodeNo::ROOT`.
        root_ino: u64,
        /// Open files by handle; `from_file` and `write_to` keep their own reference.
        files: Mutex<HashMap<u64, Arc<File>>>,
        next_fh: AtomicU64,
        reply_data: bool,
        bounce_writes: bool,
        zero_copy_writes: bool,
        writeback: bool,
        direct_io: bool,
        wait: Wait,
        #[cfg(feature = "tokio")]
        wait_for: Duration,
        /// Answers each job of `Wait::Task`: a task of the runtime, started by `init`
        #[cfg(feature = "tokio")]
        backend: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<Job>>,
        max_write: Option<u32>,
        counts: Counts,
    }

    /// `--resume`, as `Resume`
    #[cfg(feature = "tokio")]
    #[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
    enum ResumeArg {
        Runtime,
        Ring,
    }

    /// What `--wait` makes reads and writes wait for
    #[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
    enum Wait {
        /// Nothing: they answer at once
        None,
        /// A wake that comes at once, from the method itself
        Yield,
        /// A tokio timer of `--wait-us` (tokio only)
        Sleep,
        /// An empty job on tokio's blocking pool, as `tokio::fs` runs each call (tokio only)
        Blocking,
        /// An answer over a channel from a task of the runtime, as from a backend's client
        /// (tokio only)
        Task,
    }

    /// A job for the backend of `Wait::Task`: the backend answers it at once
    #[cfg(feature = "tokio")]
    type Job = tokio::sync::oneshot::Sender<()>;

    /// `/proc/self/fd/N` of `fd`, through which calls that take no descriptor reach its file.
    fn proc_path(fd: BorrowedFd<'_>) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
    }

    fn errno(err: nix::errno::Errno) -> Errno {
        Errno::from_i32(err as i32)
    }

    fn cstr(name: &OsStr) -> Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| Errno::EINVAL)
    }

    fn time(secs: i64, nsecs: i64) -> SystemTime {
        let at = Duration::new(secs.unsigned_abs(), nsecs as u32);
        if secs < 0 {
            UNIX_EPOCH - at
        } else {
            UNIX_EPOCH + at
        }
    }

    fn kind(mode: u32) -> FileType {
        match mode & libc::S_IFMT {
            libc::S_IFDIR => FileType::Directory,
            libc::S_IFLNK => FileType::Symlink,
            libc::S_IFBLK => FileType::BlockDevice,
            libc::S_IFCHR => FileType::CharDevice,
            libc::S_IFIFO => FileType::NamedPipe,
            libc::S_IFSOCK => FileType::Socket,
            _ => FileType::RegularFile,
        }
    }

    /// `fstatat(fd, "", AT_EMPTY_PATH)`: the attributes of the file behind `fd`.
    fn stat_fd(fd: BorrowedFd<'_>) -> Result<FileStat> {
        nix::sys::stat::fstatat(
            fd,
            c"",
            AtFlags::AT_EMPTY_PATH | AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .map_err(errno)
    }

    impl AsyncZcPassthrough {
        fn new(args: &Args) -> io::Result<Self> {
            let root = args.backing.canonicalize()?;
            let fd = nix::fcntl::open(&root, OFlag::O_PATH | OFlag::O_DIRECTORY, Mode::empty())
                .map_err(io::Error::from)?;
            let st = stat_fd(fd.as_fd()).map_err(|e| io::Error::from_raw_os_error(e.code()))?;
            let root_inode = Inode {
                fd: Arc::new(fd),
                nlookup: 1,
            };
            Ok(Self {
                inodes: Mutex::new(HashMap::from([(INodeNo::ROOT.0, root_inode)])),
                root_ino: st.st_ino,
                files: Mutex::default(),
                next_fh: AtomicU64::new(1),
                reply_data: args.reply_data,
                bounce_writes: args.bounce_writes,
                zero_copy_writes: !args.no_zero_copy_writes,
                writeback: args.writeback,
                direct_io: args.direct_io,
                wait: args.wait,
                #[cfg(feature = "tokio")]
                wait_for: Duration::from_micros(args.wait_us),
                #[cfg(feature = "tokio")]
                backend: std::sync::OnceLock::new(),
                max_write: args.max_write,
                counts: Counts::default(),
            })
        }

        /// The mount's inode number for a backing one: the root is `ROOT`, and a backing file
        /// that happens to have the root's number takes the root's backing number instead.
        fn ino(&self, st_ino: u64) -> INodeNo {
            match st_ino {
                n if n == self.root_ino => INodeNo::ROOT,
                n if n == INodeNo::ROOT.0 => INodeNo(self.root_ino),
                n => INodeNo(n),
            }
        }

        fn attr(&self, st: &FileStat) -> FileAttr {
            FileAttr {
                ino: self.ino(st.st_ino),
                size: st.st_size as u64,
                blocks: st.st_blocks as u64,
                atime: time(st.st_atime, st.st_atime_nsec),
                mtime: time(st.st_mtime, st.st_mtime_nsec),
                ctime: time(st.st_ctime, st.st_ctime_nsec),
                crtime: UNIX_EPOCH,
                kind: kind(st.st_mode),
                perm: (st.st_mode & 0o7777) as u16,
                nlink: st.st_nlink as u32,
                uid: st.st_uid,
                gid: st.st_gid,
                rdev: st.st_rdev as u32,
                blksize: st.st_blksize as u32,
                flags: 0,
            }
        }

        fn fd(&self, ino: INodeNo) -> Result<Arc<OwnedFd>> {
            self.inodes
                .lock()
                .get(&ino.0)
                .map(|inode| Arc::clone(&inode.fd))
                .ok_or(Errno::ESTALE)
        }

        fn file(&self, fh: FileHandle) -> Result<Arc<File>> {
            self.files.lock().get(&fh.0).cloned().ok_or(Errno::EBADF)
        }

        fn add_file(&self, file: OwnedFd) -> FileHandle {
            let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
            self.files.lock().insert(fh, Arc::new(File::from(file)));
            FileHandle(fh)
        }

        /// Looks `name` up in `parent` and counts the lookup.
        fn lookup_at(&self, parent: INodeNo, name: &OsStr) -> Result<EntryResponse> {
            let dir = self.fd(parent)?;
            let fd = nix::fcntl::openat(
                dir.as_fd(),
                cstr(name)?.as_c_str(),
                OFlag::O_PATH | OFlag::O_NOFOLLOW,
                Mode::empty(),
            )
            .map_err(errno)?;
            let st = stat_fd(fd.as_fd())?;
            let ino = self.ino(st.st_ino);
            self.inodes
                .lock()
                .entry(ino.0)
                .and_modify(|inode| inode.nlookup += 1)
                .or_insert(Inode {
                    fd: Arc::new(fd),
                    nlookup: 1,
                });
            Ok(EntryResponse::new(TTL, TTL, self.attr(&st), Generation(0)))
        }

        /// What an open with the kernel's `flags` is answered: zero-copy, kept only on
        /// zero-copy queues (the session drops it everywhere else), and with `--direct-io`
        /// direct I/O with parallel writes for an `O_DIRECT` open.
        fn open_flags(&self, flags: i32) -> FopenFlags {
            if self.direct_io && flags & libc::O_DIRECT != 0 {
                ZERO_COPY | FopenFlags::FOPEN_DIRECT_IO | FopenFlags::FOPEN_PARALLEL_DIRECT_WRITES
            } else {
                ZERO_COPY
            }
        }

        /// The flags a backing file is opened with for the kernel's `flags`: no creation flags,
        /// no `O_DIRECT` (the backing page cache serves the mount), and with the writeback cache,
        /// write-only files readable and no `O_APPEND`, since the kernel reads and places partial
        /// pages itself.
        fn backing_flags(&self, flags: i32) -> OFlag {
            let mut flags = OFlag::from_bits_truncate(flags)
                & !(OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOCTTY | OFlag::O_DIRECT);
            if self.writeback {
                if flags & OFlag::O_ACCMODE == OFlag::O_WRONLY {
                    flags = (flags & !OFlag::O_ACCMODE) | OFlag::O_RDWR;
                }
                flags -= OFlag::O_APPEND;
            }
            flags | OFlag::O_CLOEXEC
        }

        /// Removes `name` from `parent`, a directory when `dir`.
        fn remove(&self, parent: INodeNo, name: &OsStr, dir: bool) -> Result<()> {
            let flags = if dir {
                nix::unistd::UnlinkatFlags::RemoveDir
            } else {
                nix::unistd::UnlinkatFlags::NoRemoveDir
            };
            let parent = self.fd(parent)?;
            nix::unistd::unlinkat(parent.as_fd(), cstr(name)?.as_c_str(), flags).map_err(errno)
        }
    }

    /// `mode` less `umask`, as `open(2)` and `mkdir(2)` take it.
    fn permissions(mode: fuser::Mode, umask: fuser::Mode) -> Mode {
        Mode::from_bits_truncate((mode - umask).bits().into())
    }

    /// `TimeOrNow` as `utimensat` takes it.
    fn timespec(t: Option<TimeOrNow>) -> nix::sys::time::TimeSpec {
        match t {
            None => nix::sys::time::TimeSpec::UTIME_OMIT,
            Some(TimeOrNow::Now) => nix::sys::time::TimeSpec::UTIME_NOW,
            Some(TimeOrNow::SpecificTime(t)) => nix::sys::time::TimeSpec::from_duration(
                t.duration_since(UNIX_EPOCH).unwrap_or_default(),
            ),
        }
    }

    /// Pending once, after waking its waker, then ready: the method that awaits it goes on
    /// where its executor polls it next.
    async fn yield_once() {
        let mut yielded = false;
        std::future::poll_fn(|cx| {
            if yielded {
                return std::task::Poll::Ready(());
            }
            yielded = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        })
        .await;
    }

    impl AsyncZcPassthrough {
        /// Waits for what `--wait` says
        async fn wait(&self) {
            match self.wait {
                Wait::None => {}
                Wait::Yield => yield_once().await,
                #[cfg(feature = "tokio")]
                Wait::Sleep => tokio::time::sleep(self.wait_for).await,
                #[cfg(feature = "tokio")]
                Wait::Blocking => {
                    let _ = tokio::task::spawn_blocking(|| {}).await;
                }
                #[cfg(feature = "tokio")]
                Wait::Task => {
                    let (job, done) = tokio::sync::oneshot::channel();
                    let backend = self.backend.get().expect("init starts the backend");
                    if backend.send(job).is_ok() {
                        let _ = done.await;
                    }
                }
                #[cfg(not(feature = "tokio"))]
                Wait::Sleep | Wait::Blocking | Wait::Task => {
                    unreachable!("main refuses the waits that need tokio")
                }
            }
        }
    }

    impl AsyncFilesystem for AsyncZcPassthrough {
        fn zero_copy_writes(&self) -> bool {
            self.zero_copy_writes
        }

        async fn init(&self, config: &mut KernelConfig) -> io::Result<()> {
            if let Some(max_write) = self.max_write {
                config.set_max_write(max_write).map_err(|limit| {
                    io::Error::other(format!("max_write {max_write} out of range, limit {limit}"))
                })?;
            }
            if self.writeback {
                config
                    .add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE)
                    .map_err(|_| io::Error::other("the kernel has no writeback cache"))?;
            }
            #[cfg(feature = "tokio")]
            if self.wait == Wait::Task {
                let (backend, mut jobs) = tokio::sync::mpsc::unbounded_channel::<Job>();
                tokio::spawn(async move {
                    while let Some(job) = jobs.recv().await {
                        let _ = job.send(());
                    }
                });
                let _ = self.backend.set(backend);
            }
            Ok(())
        }

        async fn destroy(&self) {
            let counts = &self.counts;
            // zc.sh's line format, zc_passthrough's
            eprintln!(
                "async_zc_passthrough: {} reads, {} zero-copied; {} writes, {} zero-copied",
                counts.reads.load(Ordering::Relaxed),
                counts.zero_copied_reads.load(Ordering::Relaxed),
                counts.writes.load(Ordering::Relaxed),
                counts.zero_copied_writes.load(Ordering::Relaxed),
            );
        }

        async fn lookup(
            &self,
            _context: &RequestContext,
            parent: INodeNo,
            name: &OsStr,
        ) -> Result<EntryResponse> {
            self.lookup_at(parent, name)
        }

        async fn forget(&self, forgets: &[Forget]) {
            let mut inodes = self.inodes.lock();
            for forget in forgets {
                let ino = forget.ino();
                if ino == INodeNo::ROOT {
                    continue;
                }
                if let Some(inode) = inodes.get_mut(&ino.0) {
                    inode.nlookup = inode.nlookup.saturating_sub(forget.nlookup());
                    if inode.nlookup == 0 {
                        inodes.remove(&ino.0);
                    }
                }
            }
        }

        async fn getattr(
            &self,
            _context: &RequestContext,
            ino: INodeNo,
            file_handle: Option<FileHandle>,
        ) -> Result<AttrResponse> {
            let st = match file_handle.map(|fh| self.file(fh)) {
                Some(Ok(file)) => nix::sys::stat::fstat(&file).map_err(errno)?,
                _ => stat_fd(self.fd(ino)?.as_fd())?,
            };
            Ok(AttrResponse::new(TTL, self.attr(&st)))
        }

        async fn setattr(
            &self,
            _context: &RequestContext,
            ino: INodeNo,
            changes: SetAttr,
            file_handle: Option<FileHandle>,
            _kill_suid_gid: bool,
        ) -> Result<AttrResponse> {
            let fd = self.fd(ino)?;
            let path = proc_path(fd.as_fd());
            if let Some(mode) = changes.mode {
                nix::sys::stat::fchmodat(
                    nix::fcntl::AT_FDCWD,
                    &path,
                    Mode::from_bits_truncate(mode.bits().into()),
                    nix::sys::stat::FchmodatFlags::FollowSymlink,
                )
                .map_err(errno)?;
            }
            if let Some(size) = changes.size {
                let size = i64::try_from(size).map_err(|_| Errno::EFBIG)?;
                match file_handle.map(|fh| self.file(fh)).transpose()? {
                    Some(file) => nix::unistd::ftruncate(&file, size).map_err(errno)?,
                    None => nix::unistd::truncate(&path, size).map_err(errno)?,
                }
            }
            if changes.atime.is_some() || changes.mtime.is_some() {
                nix::sys::stat::utimensat(
                    nix::fcntl::AT_FDCWD,
                    &path,
                    &timespec(changes.atime),
                    &timespec(changes.mtime),
                    nix::sys::stat::UtimensatFlags::FollowSymlink,
                )
                .map_err(errno)?;
            }
            Ok(AttrResponse::new(TTL, self.attr(&stat_fd(fd.as_fd())?)))
        }

        async fn mkdir(
            &self,
            _context: &RequestContext,
            parent: INodeNo,
            name: &OsStr,
            mode: fuser::Mode,
            umask: fuser::Mode,
            _owner: Owner,
        ) -> Result<EntryResponse> {
            let dir = self.fd(parent)?;
            nix::sys::stat::mkdirat(
                dir.as_fd(),
                cstr(name)?.as_c_str(),
                permissions(mode, umask),
            )
            .map_err(errno)?;
            self.lookup_at(parent, name)
        }

        async fn create(
            &self,
            _context: &RequestContext,
            parent: INodeNo,
            name: &OsStr,
            mode: fuser::Mode,
            umask: fuser::Mode,
            flags: OpenFlags,
            _kill_suid_gid: bool,
            _owner: Owner,
        ) -> Result<(EntryResponse, OpenResponse)> {
            let dir = self.fd(parent)?;
            let file = nix::fcntl::openat(
                dir.as_fd(),
                cstr(name)?.as_c_str(),
                self.backing_flags(flags.0)
                    | OFlag::O_CREAT
                    | (OFlag::from_bits_truncate(flags.0) & OFlag::O_EXCL),
                permissions(mode, umask),
            )
            .map_err(errno)?;
            let entry = self.lookup_at(parent, name)?;
            let opened = OpenResponse::new(self.add_file(file), self.open_flags(flags.0));
            Ok((entry, opened))
        }

        async fn unlink(
            &self,
            _context: &RequestContext,
            parent: INodeNo,
            name: &OsStr,
        ) -> Result<()> {
            self.remove(parent, name, false)
        }

        async fn rmdir(
            &self,
            _context: &RequestContext,
            parent: INodeNo,
            name: &OsStr,
        ) -> Result<()> {
            self.remove(parent, name, true)
        }

        async fn open(
            &self,
            _context: &RequestContext,
            ino: INodeNo,
            flags: OpenFlags,
            _kill_suid_gid: bool,
        ) -> Result<OpenResponse> {
            let fd = self.fd(ino)?;
            let file = nix::fcntl::open(
                &proc_path(fd.as_fd()),
                self.backing_flags(flags.0),
                Mode::empty(),
            )
            .map_err(errno)?;
            Ok(OpenResponse::new(
                self.add_file(file),
                self.open_flags(flags.0),
            ))
        }

        async fn release(
            &self,
            _ino: INodeNo,
            file_handle: FileHandle,
            _flags: OpenFlags,
            _lock_owner: Option<LockOwner>,
            _flush: bool,
        ) -> Result<()> {
            self.files.lock().remove(&file_handle.0);
            Ok(())
        }

        async fn read(
            &self,
            context: &RequestContext,
            _ino: INodeNo,
            file_handle: FileHandle,
            offset: u64,
            size: u32,
            _flags: OpenFlags,
            _lock: Option<LockOwner>,
        ) -> Result<ReadResponse> {
            self.wait().await;
            let file = self.file(file_handle)?;
            self.counts.reads.fetch_add(1, Ordering::Relaxed);
            if context.is_zero_copy() {
                self.counts
                    .zero_copied_reads
                    .fetch_add(1, Ordering::Relaxed);
            }
            if !self.reply_data {
                return Ok(ReadResponse::from_file(file, offset, size));
            }
            let mut buf = vec![0; size as usize];
            let mut done = 0;
            while done < buf.len() {
                match file.read_at(&mut buf[done..], offset + done as u64) {
                    Ok(0) => break,
                    Ok(n) => done += n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => return Err(Errno::from(err)),
                }
            }
            buf.truncate(done);
            Ok(ReadResponse::new(buf))
        }

        async fn write(
            &self,
            _context: &RequestContext,
            _ino: INodeNo,
            file_handle: FileHandle,
            offset: u64,
            data: WriteData,
            _write_flags: WriteFlags,
            _flags: OpenFlags,
            _lock_owner: Option<LockOwner>,
        ) -> Result<u32> {
            self.wait().await;
            self.counts.writes.fetch_add(1, Ordering::Relaxed);
            let file = self.file(file_handle)?;
            // As pwrite answers: the bytes written before a failure, the error only when none
            let mut done = 0;
            while done < data.len() {
                match file.write_at(&data[done..], offset + done as u64) {
                    Ok(0) => break,
                    Ok(n) => done += n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) if done == 0 => return Err(Errno::from(err)),
                    Err(_) => break,
                }
            }
            Ok(done as u32)
        }

        async fn write_zero_copy(
            &self,
            _context: &RequestContext,
            _ino: INodeNo,
            file_handle: FileHandle,
            offset: u64,
            data: ZeroCopyWriteData,
            _write_flags: WriteFlags,
            _flags: OpenFlags,
            _lock_owner: Option<LockOwner>,
        ) -> Result<ZeroCopyWriteResponse> {
            self.wait().await;
            self.counts
                .zero_copied_writes
                .fetch_add(1, Ordering::Relaxed);
            if self.bounce_writes {
                // What the default `write_zero_copy` does: `write` gets the bytes
                return Ok(data.copy_to_write());
            }
            Ok(data.write_to(self.file(file_handle)?, offset))
        }

        async fn flush(
            &self,
            _context: &RequestContext,
            _ino: INodeNo,
            _file_handle: FileHandle,
            _lock_owner: LockOwner,
        ) -> Result<()> {
            Ok(())
        }

        async fn fsync(
            &self,
            _context: &RequestContext,
            _ino: INodeNo,
            file_handle: FileHandle,
            datasync: bool,
        ) -> Result<()> {
            let file = self.file(file_handle)?;
            let synced = if datasync {
                file.sync_data()
            } else {
                file.sync_all()
            };
            synced.map_err(Errno::from)
        }

        async fn readdir(
            &self,
            _context: &RequestContext,
            ino: INodeNo,
            _file_handle: FileHandle,
            offset: u64,
            builder: DirEntListBuilder,
        ) -> Result<DirEntList> {
            let mut builder = builder;
            let fd = self.fd(ino)?;
            let entries = std::fs::read_dir(proc_path(fd.as_fd())).map_err(Errno::from)?;
            let mut all = vec![
                (ino, FileType::Directory, OsStr::new(".").to_owned()),
                (ino, FileType::Directory, OsStr::new("..").to_owned()),
            ];
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                all.push((self.ino(meta.ino()), kind(meta.mode()), entry.file_name()));
            }
            for (i, (ino, kind, name)) in all.into_iter().enumerate().skip(offset as usize) {
                // i + 1 is the offset of the next entry
                if builder.add(ino, (i + 1) as u64, kind, name) {
                    break;
                }
            }
            Ok(builder.build())
        }

        async fn statfs(&self, _context: &RequestContext, _ino: INodeNo) -> Result<StatfsResponse> {
            let root = self.fd(INodeNo::ROOT)?;
            let st = nix::sys::statvfs::fstatvfs(&*root).map_err(errno)?;
            Ok(StatfsResponse::new(
                st.blocks(),
                st.blocks_free(),
                st.blocks_available(),
                st.files(),
                st.files_free(),
                st.block_size() as u32,
                st.name_max() as u32,
                st.fragment_size() as u32,
            ))
        }
    }

    pub(crate) fn main() -> io::Result<()> {
        let args = Args::parse();
        env_logger::init();
        let mut config = args.common_args.config();
        config
            .mount_options
            .push(MountOption::FSName("async_zc_passthrough".to_owned()));
        if args.zero_copy {
            config.io_uring = true;
            config.io_uring_zero_copy = true;
        }
        if cfg!(not(feature = "tokio"))
            && matches!(args.wait, Wait::Sleep | Wait::Blocking | Wait::Task)
        {
            return Err(io::Error::other(format!(
                "--wait {:?} needs the tokio feature",
                args.wait
            )));
        }
        let fs = AsyncZcPassthrough::new(&args)?;
        #[cfg(feature = "tokio")]
        let runtime = args
            .runtime_workers
            .map(|workers| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(workers)
                    .enable_all()
                    .build()
            })
            .transpose()?;
        #[cfg(feature = "tokio")]
        let fs = match &runtime {
            Some(runtime) => AsyncAdapter::with_runtime(fs, runtime.handle().clone()),
            None => AsyncAdapter::new(fs),
        }
        .resume_on(match args.resume {
            ResumeArg::Runtime => Resume::Runtime,
            ResumeArg::Ring => Resume::RingThread,
        });
        #[cfg(not(feature = "tokio"))]
        let fs = AsyncAdapter::new(fs);
        let session = Session::new(fs, &args.common_args.mount_point, &config)?;
        eprintln!(
            "async_zc_passthrough: io_uring mode {:?} on {} rings",
            session.io_uring_mode(),
            session.io_uring_rings()
        );
        session.run()
    }
}
