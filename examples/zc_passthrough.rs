//! A view of one backing directory whose file reads and writes can be zero-copy.
//!
//! With `--zero-copy` (which implies `--io-uring`) the session asks for zero-copy queues
//! (`Config::io_uring_zero_copy`, Linux 7.3 and `CAP_SYS_ADMIN`) and every open asks for
//! `FOPEN_IO_URING_ZERO_COPY`. Reads are answered with `ReplyData::read_from`, so the ring
//! reads the backing file straight into the reader's pages, and zero-copied writes with
//! `ZeroCopyWrite::write_to`, so the ring writes the writer's pages straight to the backing
//! file. Without zero-copy queues the same calls copy through the reply buffer, so the
//! filesystem is correct in every mode. `--reply-data` answers reads with `ReplyData::data`
//! and `--bounce-writes` leaves zero-copied writes to the default `write_zero_copy`, which
//! copies them to `write`: both exercise the bounce paths. `Filesystem::zero_copy_writes` is
//! true unless `--no-zero-copy-writes`, so writable opens keep the flag; at startup the example prints whether io_uring does
//! buffered writes to the backing directory inline (`fuser::uring::buffered_writes_stay_inline`),
//! which decides how much zero-copied writes gain there.
//!
//! Every inode holds an `O_PATH` descriptor of its backing file, as libfuse's `passthrough_hp`
//! does, so renames and hard links in the backing directory need no path bookkeeping. Inode
//! numbers are the backing ones, so the backing directory must be one filesystem.
//!
//!   cargo run --features io-uring --example zc_passthrough -- --zero-copy --backing /b /mnt

#[cfg(target_os = "linux")]
mod common;

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!(
        "zc_passthrough needs Linux: FUSE-over-io_uring and the *at calls it uses are Linux's"
    );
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
    use std::path::Path;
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
    use fuser::Filesystem;
    use fuser::FopenFlags;
    use fuser::Generation;
    use fuser::INodeNo;
    use fuser::InitFlags;
    use fuser::IoctlFlags;
    use fuser::KernelConfig;
    use fuser::LockOwner;
    use fuser::MountOption;
    use fuser::OpenFlags;
    use fuser::Owner;
    use fuser::RenameFlags;
    use fuser::ReplyAttr;
    use fuser::ReplyCreate;
    use fuser::ReplyData;
    use fuser::ReplyDirectory;
    use fuser::ReplyEmpty;
    use fuser::ReplyEntry;
    use fuser::ReplyIoctl;
    use fuser::ReplyOpen;
    use fuser::ReplyStatfs;
    use fuser::ReplyWrite;
    use fuser::ReplyXattr;
    use fuser::Request;
    use fuser::Session;
    use fuser::TimeOrNow;
    use fuser::WriteFlags;
    use fuser::ZeroCopyWrite;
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
        /// Answer reads with `ReplyData::data` from a `pread` copy instead of `read_from`
        #[clap(long)]
        reply_data: bool,
        /// Leave zero-copied writes to the default `write_zero_copy`, which copies them to `write`
        #[clap(long)]
        bounce_writes: bool,
        /// Do not ask for zero-copied writes (`Filesystem::zero_copy_writes` false): writable
        /// opens lose `FOPEN_IO_URING_ZERO_COPY` and their writes are copied; reads stay
        /// zero-copied
        #[clap(long)]
        no_zero_copy_writes: bool,
        /// Let the kernel cache writes (`FUSE_WRITEBACK_CACHE`): buffered writes arrive as
        /// writeback of whole pages
        #[clap(long)]
        writeback: bool,
        /// Open O_DIRECT files with `FOPEN_DIRECT_IO | FOPEN_PARALLEL_DIRECT_WRITES`, as
        /// libfuse's passthrough_hp and bench_fs --cached do, so the kernel sends their reads
        /// and writes as they come and runs concurrent direct writes to one file in parallel
        #[clap(long)]
        direct_io: bool,
        /// Largest request the kernel may send, in bytes
        #[clap(long)]
        max_write: Option<u32>,
        /// The mount's source name (`fsname`)
        #[clap(long, default_value = "zc_passthrough")]
        fsname: String,
        /// The mount's type, `fuse.<subtype>`
        #[clap(long)]
        subtype: Option<String>,
        /// Allow set-user-ID and set-group-ID bits to take effect
        #[clap(long)]
        suid: bool,
        /// Allow device files to work
        #[clap(long)]
        dev: bool,
        /// Hold every read and write this many milliseconds on a thread of its own before
        /// answering it, so that requests are in flight in the filesystem when the session is
        /// torn down (`vm/guest/teardown.sh`)
        #[clap(long)]
        hold_ms: Option<u64>,
    }

    /// The backing directory changes only through the mount, so the kernel may cache a while.
    const TTL: Duration = Duration::from_secs(1);

    /// What every open asks for.
    const ZERO_COPY: FopenFlags = FopenFlags::FOPEN_IO_URING_ZERO_COPY;

    /// An inode the kernel knows: its backing file as an `O_PATH` descriptor, and how many
    /// lookups the kernel has not forgotten.
    struct Inode {
        fd: Arc<OwnedFd>,
        nlookup: u64,
    }

    struct ZcPassthrough {
        inodes: Mutex<HashMap<u64, Inode>>,
        /// The backing root's inode number, which the mount calls `INodeNo::ROOT`.
        root_ino: u64,
        /// Open files by handle; `read_from` and `write_to` keep their own reference.
        files: Mutex<HashMap<u64, Arc<File>>>,
        next_fh: AtomicU64,
        reply_data: bool,
        bounce_writes: bool,
        zero_copy_writes: bool,
        writeback: bool,
        direct_io: bool,
        max_write: Option<u32>,
        hold: Option<Duration>,
        /// Reads and writes served, and how many arrived zero-copied; printed at unmount.
        reads: AtomicU64,
        zero_copied_reads: AtomicU64,
        writes: AtomicU64,
        zero_copied_writes: AtomicU64,
    }

    /// `/proc/self/fd/N` of `fd`, through which calls that take no descriptor reach its file.
    fn proc_path(fd: BorrowedFd<'_>) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
    }

    fn errno(err: nix::errno::Errno) -> Errno {
        Errno::from_i32(err as i32)
    }

    fn io_errno(err: io::Error) -> Errno {
        Errno::from(err)
    }

    fn cstr(name: &OsStr) -> Result<CString, Errno> {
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
    fn stat_fd(fd: BorrowedFd<'_>) -> Result<FileStat, Errno> {
        nix::sys::stat::fstatat(
            fd,
            c"",
            AtFlags::AT_EMPTY_PATH | AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .map_err(errno)
    }

    impl ZcPassthrough {
        fn new(args: &Args) -> io::Result<Self> {
            let root = args.backing.canonicalize()?;
            let fd = nix::fcntl::open(&root, OFlag::O_PATH | OFlag::O_DIRECTORY, Mode::empty())
                .map_err(io::Error::from)?;
            let st = stat_fd(fd.as_fd()).map_err(|e| io::Error::from_raw_os_error(e.code()))?;
            if args.zero_copy {
                match fuser::uring::buffered_writes_stay_inline(&fd) {
                    Ok(inline) => eprintln!(
                        "zc_passthrough: buffered writes to {} {}",
                        root.display(),
                        if inline {
                            "stay inline"
                        } else {
                            "go to io-wq: zero-copied writes gain only when large"
                        }
                    ),
                    Err(err) => eprintln!(
                        "zc_passthrough: cannot probe buffered writes to {}: {err}",
                        root.display()
                    ),
                }
            }
            let mut inodes = HashMap::new();
            inodes.insert(
                INodeNo::ROOT.0,
                Inode {
                    fd: Arc::new(fd),
                    nlookup: 1,
                },
            );
            Ok(Self {
                inodes: Mutex::new(inodes),
                root_ino: st.st_ino,
                files: Mutex::default(),
                next_fh: AtomicU64::new(1),
                reply_data: args.reply_data,
                bounce_writes: args.bounce_writes,
                zero_copy_writes: !args.no_zero_copy_writes,
                writeback: args.writeback,
                direct_io: args.direct_io,
                max_write: args.max_write,
                hold: args.hold_ms.map(Duration::from_millis),
                reads: AtomicU64::new(0),
                zero_copied_reads: AtomicU64::new(0),
                writes: AtomicU64::new(0),
                zero_copied_writes: AtomicU64::new(0),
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

        fn fd(&self, ino: INodeNo) -> Result<Arc<OwnedFd>, Errno> {
            self.inodes
                .lock()
                .get(&ino.0)
                .map(|inode| Arc::clone(&inode.fd))
                .ok_or(Errno::ESTALE)
        }

        fn file(&self, fh: FileHandle) -> Result<Arc<File>, Errno> {
            self.files.lock().get(&fh.0).cloned().ok_or(Errno::EBADF)
        }

        fn add_file(&self, file: File) -> FileHandle {
            let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
            self.files.lock().insert(fh, Arc::new(file));
            FileHandle(fh)
        }

        /// Looks `name` up in `parent` and counts the lookup: the attributes the reply carries.
        fn lookup_at(&self, parent: INodeNo, name: &OsStr) -> Result<FileAttr, Errno> {
            let dir = self.fd(parent)?;
            let name = cstr(name)?;
            let fd = nix::fcntl::openat(
                dir.as_fd(),
                name.as_c_str(),
                OFlag::O_PATH | OFlag::O_NOFOLLOW,
                Mode::empty(),
            )
            .map_err(errno)?;
            let st = stat_fd(fd.as_fd())?;
            let attr = self.attr(&st);
            self.inodes
                .lock()
                .entry(attr.ino.0)
                .and_modify(|inode| inode.nlookup += 1)
                .or_insert(Inode {
                    fd: Arc::new(fd),
                    nlookup: 1,
                });
            Ok(attr)
        }

        fn entry(&self, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
            match self.lookup_at(parent, name) {
                Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
                Err(e) => reply.error(e),
            }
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

        fn xattr_path(&self, ino: INodeNo) -> Result<(Arc<OwnedFd>, CString), Errno> {
            let fd = self.fd(ino)?;
            let path = CString::new(proc_path(fd.as_fd()).into_os_string().into_vec())
                .map_err(|_| Errno::EINVAL)?;
            Ok((fd, path))
        }
    }

    /// A libc call's result: the value, or the errno it set.
    fn check(res: isize) -> Result<usize, Errno> {
        usize::try_from(res).map_err(|_| Errno::from(io::Error::last_os_error()))
    }

    impl ZcPassthrough {
        /// Runs `answer` now, or after `--hold-ms` on a thread of its own.
        fn answer(&self, answer: impl FnOnce() + Send + 'static) {
            match self.hold {
                None => answer(),
                Some(hold) => {
                    std::thread::spawn(move || {
                        std::thread::sleep(hold);
                        answer();
                    });
                }
            }
        }
    }

    /// Answers a READ with `read_from`, or with `data` from a `pread` copy when `reply_data`.
    fn answer_read(file: &Arc<File>, offset: u64, size: u32, reply_data: bool, reply: ReplyData) {
        if !reply_data {
            return reply.read_from(Arc::clone(file), offset, size);
        }
        let mut buf = vec![0; size as usize];
        let mut done = 0;
        while done < buf.len() {
            match file.read_at(&mut buf[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return reply.error(io_errno(err)),
            }
        }
        reply.data(&buf[..done]);
    }

    /// Answers a copied WRITE as `pwrite` would: the bytes written before a failure, the error
    /// only when none were.
    fn answer_write(file: &File, offset: u64, data: &[u8], reply: ReplyWrite) {
        let mut done = 0;
        while done < data.len() {
            match file.write_at(&data[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if done == 0 => return reply.error(io_errno(err)),
                Err(_) => break,
            }
        }
        reply.written(done as u32);
    }

    use std::os::unix::ffi::OsStringExt;

    impl Filesystem for ZcPassthrough {
        fn zero_copy_writes(&self) -> bool {
            self.zero_copy_writes
        }

        fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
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
            Ok(())
        }

        fn destroy(&self) {
            eprintln!(
                "zc_passthrough: {} reads, {} zero-copied; {} writes, {} zero-copied",
                self.reads.load(Ordering::Relaxed),
                self.zero_copied_reads.load(Ordering::Relaxed),
                self.writes.load(Ordering::Relaxed),
                self.zero_copied_writes.load(Ordering::Relaxed),
            );
        }

        fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
            self.entry(parent, name, reply);
        }

        fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
            if ino == INodeNo::ROOT {
                return;
            }
            let mut inodes = self.inodes.lock();
            if let Some(inode) = inodes.get_mut(&ino.0) {
                inode.nlookup = inode.nlookup.saturating_sub(nlookup);
                if inode.nlookup == 0 {
                    inodes.remove(&ino.0);
                }
            }
        }

        fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
            let st = match fh.map(|fh| self.file(fh)) {
                Some(Ok(file)) => nix::sys::stat::fstat(&file).map_err(errno),
                _ => self.fd(ino).and_then(|fd| stat_fd(fd.as_fd())),
            };
            match st {
                Ok(st) => reply.attr(&TTL, &self.attr(&st)),
                Err(e) => reply.error(e),
            }
        }

        fn setattr(
            &self,
            _req: &Request,
            ino: INodeNo,
            mode: Option<u32>,
            uid: Option<u32>,
            gid: Option<u32>,
            size: Option<u64>,
            atime: Option<TimeOrNow>,
            mtime: Option<TimeOrNow>,
            _ctime: Option<SystemTime>,
            fh: Option<FileHandle>,
            _crtime: Option<SystemTime>,
            _chgtime: Option<SystemTime>,
            _bkuptime: Option<SystemTime>,
            _flags: Option<fuser::BsdFileFlags>,
            _kill_suid_gid: bool,
            reply: ReplyAttr,
        ) {
            let result = (|| -> Result<FileStat, Errno> {
                let fd = self.fd(ino)?;
                let path = proc_path(fd.as_fd());
                let file = fh.map(|fh| self.file(fh)).transpose()?;
                if let Some(mode) = mode {
                    nix::sys::stat::fchmodat(
                        nix::fcntl::AT_FDCWD,
                        &path,
                        Mode::from_bits_truncate(mode),
                        nix::sys::stat::FchmodatFlags::FollowSymlink,
                    )
                    .map_err(errno)?;
                }
                if uid.is_some() || gid.is_some() {
                    nix::unistd::fchownat(
                        fd.as_fd(),
                        c"",
                        uid.map(nix::unistd::Uid::from_raw),
                        gid.map(nix::unistd::Gid::from_raw),
                        AtFlags::AT_EMPTY_PATH | AtFlags::AT_SYMLINK_NOFOLLOW,
                    )
                    .map_err(errno)?;
                }
                if let Some(size) = size {
                    let size = i64::try_from(size).map_err(|_| Errno::EFBIG)?;
                    match &file {
                        Some(file) => nix::unistd::ftruncate(file, size).map_err(errno)?,
                        None => nix::unistd::truncate(&path, size).map_err(errno)?,
                    }
                }
                if atime.is_some() || mtime.is_some() {
                    let spec = |t: Option<TimeOrNow>| match t {
                        None => nix::sys::time::TimeSpec::UTIME_OMIT,
                        Some(TimeOrNow::Now) => nix::sys::time::TimeSpec::UTIME_NOW,
                        Some(TimeOrNow::SpecificTime(t)) => {
                            let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
                            nix::sys::time::TimeSpec::from_duration(d)
                        }
                    };
                    nix::sys::stat::utimensat(
                        nix::fcntl::AT_FDCWD,
                        &path,
                        &spec(atime),
                        &spec(mtime),
                        nix::sys::stat::UtimensatFlags::FollowSymlink,
                    )
                    .map_err(errno)?;
                }
                stat_fd(fd.as_fd())
            })();
            match result {
                Ok(st) => reply.attr(&TTL, &self.attr(&st)),
                Err(e) => reply.error(e),
            }
        }

        fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
            let target = self
                .fd(ino)
                .and_then(|fd| nix::fcntl::readlinkat(fd.as_fd(), c"").map_err(errno));
            match target {
                Ok(target) => reply.data(target.as_bytes()),
                Err(e) => reply.error(e),
            }
        }

        fn mknod(
            &self,
            _req: &Request,
            parent: INodeNo,
            name: &OsStr,
            mode: u32,
            umask: u32,
            rdev: u32,
            _owner: Owner,
            reply: ReplyEntry,
        ) {
            let made = self.fd(parent).and_then(|dir| {
                let name = cstr(name)?;
                nix::sys::stat::mknodat(
                    dir.as_fd(),
                    name.as_c_str(),
                    nix::sys::stat::SFlag::from_bits_truncate(mode),
                    Mode::from_bits_truncate(mode & !umask),
                    u64::from(rdev),
                )
                .map_err(errno)
            });
            match made {
                Ok(()) => self.entry(parent, name, reply),
                Err(e) => reply.error(e),
            }
        }

        fn mkdir(
            &self,
            _req: &Request,
            parent: INodeNo,
            name: &OsStr,
            mode: u32,
            umask: u32,
            _owner: Owner,
            reply: ReplyEntry,
        ) {
            let made = self.fd(parent).and_then(|dir| {
                let name = cstr(name)?;
                nix::sys::stat::mkdirat(
                    dir.as_fd(),
                    name.as_c_str(),
                    Mode::from_bits_truncate(mode & !umask),
                )
                .map_err(errno)
            });
            match made {
                Ok(()) => self.entry(parent, name, reply),
                Err(e) => reply.error(e),
            }
        }

        fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
            let done = self.fd(parent).and_then(|dir| {
                let name = cstr(name)?;
                nix::unistd::unlinkat(
                    dir.as_fd(),
                    name.as_c_str(),
                    nix::unistd::UnlinkatFlags::NoRemoveDir,
                )
                .map_err(errno)
            });
            match done {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        }

        fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
            let done = self.fd(parent).and_then(|dir| {
                let name = cstr(name)?;
                nix::unistd::unlinkat(
                    dir.as_fd(),
                    name.as_c_str(),
                    nix::unistd::UnlinkatFlags::RemoveDir,
                )
                .map_err(errno)
            });
            match done {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        }

        fn symlink(
            &self,
            _req: &Request,
            parent: INodeNo,
            link_name: &OsStr,
            target: &Path,
            _owner: Owner,
            reply: ReplyEntry,
        ) {
            let made = self.fd(parent).and_then(|dir| {
                let name = cstr(link_name)?;
                nix::unistd::symlinkat(target, dir.as_fd(), name.as_c_str()).map_err(errno)
            });
            match made {
                Ok(()) => self.entry(parent, link_name, reply),
                Err(e) => reply.error(e),
            }
        }

        fn rename(
            &self,
            _req: &Request,
            parent: INodeNo,
            name: &OsStr,
            newparent: INodeNo,
            newname: &OsStr,
            flags: RenameFlags,
            _owner: Option<Owner>,
            reply: ReplyEmpty,
        ) {
            let done = (|| {
                let (from, to) = (self.fd(parent)?, self.fd(newparent)?);
                let (name, newname) = (cstr(name)?, cstr(newname)?);
                nix::fcntl::renameat2(
                    from.as_fd(),
                    name.as_c_str(),
                    to.as_fd(),
                    newname.as_c_str(),
                    nix::fcntl::RenameFlags::from_bits_truncate(flags.bits()),
                )
                .map_err(errno)
            })();
            match done {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        }

        fn link(
            &self,
            _req: &Request,
            ino: INodeNo,
            newparent: INodeNo,
            newname: &OsStr,
            reply: ReplyEntry,
        ) {
            let made = (|| {
                let (fd, dir) = (self.fd(ino)?, self.fd(newparent)?);
                let newname_c = cstr(newname)?;
                nix::unistd::linkat(
                    nix::fcntl::AT_FDCWD,
                    &proc_path(fd.as_fd()),
                    dir.as_fd(),
                    newname_c.as_c_str(),
                    AtFlags::AT_SYMLINK_FOLLOW,
                )
                .map_err(errno)
            })();
            match made {
                Ok(()) => self.entry(newparent, newname, reply),
                Err(e) => reply.error(e),
            }
        }

        fn open(
            &self,
            _req: &Request,
            ino: INodeNo,
            flags: OpenFlags,
            _kill_suid_gid: bool,
            reply: ReplyOpen,
        ) {
            let opened = self.fd(ino).and_then(|fd| {
                nix::fcntl::open(
                    &proc_path(fd.as_fd()),
                    self.backing_flags(flags.0),
                    Mode::empty(),
                )
                .map_err(errno)
            });
            match opened {
                Ok(file) => reply.opened(self.add_file(File::from(file)), self.open_flags(flags.0)),
                Err(e) => reply.error(e),
            }
        }

        fn create(
            &self,
            _req: &Request,
            parent: INodeNo,
            name: &OsStr,
            mode: u32,
            umask: u32,
            flags: i32,
            _kill_suid_gid: bool,
            _owner: Owner,
            reply: ReplyCreate,
        ) {
            let created = (|| {
                let dir = self.fd(parent)?;
                let name_c = cstr(name)?;
                let file = nix::fcntl::openat(
                    dir.as_fd(),
                    name_c.as_c_str(),
                    self.backing_flags(flags)
                        | OFlag::O_CREAT
                        | (OFlag::from_bits_truncate(flags) & OFlag::O_EXCL),
                    Mode::from_bits_truncate(mode & !umask),
                )
                .map_err(errno)?;
                let attr = self.lookup_at(parent, name)?;
                Ok((attr, file))
            })();
            match created {
                Ok((attr, file)) => {
                    let fh = self.add_file(File::from(file));
                    reply.created(&TTL, &attr, Generation(0), fh, self.open_flags(flags));
                }
                Err(e) => reply.error(e),
            }
        }

        fn read(
            &self,
            _req: &Request,
            _ino: INodeNo,
            fh: FileHandle,
            offset: u64,
            size: u32,
            _flags: OpenFlags,
            _lock_owner: Option<LockOwner>,
            reply: ReplyData,
        ) {
            let file = match self.file(fh) {
                Ok(file) => file,
                Err(e) => return reply.error(e),
            };
            self.reads.fetch_add(1, Ordering::Relaxed);
            if reply.is_zero_copy() {
                self.zero_copied_reads.fetch_add(1, Ordering::Relaxed);
            }
            let reply_data = self.reply_data;
            self.answer(move || answer_read(&file, offset, size, reply_data, reply));
        }

        fn write(
            &self,
            _req: &Request,
            _ino: INodeNo,
            fh: FileHandle,
            offset: u64,
            data: &[u8],
            _write_flags: WriteFlags,
            _flags: OpenFlags,
            _lock_owner: Option<LockOwner>,
            reply: ReplyWrite,
        ) {
            self.writes.fetch_add(1, Ordering::Relaxed);
            let file = match self.file(fh) {
                Ok(file) => file,
                Err(e) => return reply.error(e),
            };
            if self.hold.is_none() {
                return answer_write(&file, offset, data, reply);
            }
            let data = data.to_vec();
            self.answer(move || answer_write(&file, offset, &data, reply));
        }

        fn write_zero_copy(
            &self,
            _req: &Request,
            _ino: INodeNo,
            fh: FileHandle,
            offset: u64,
            data: ZeroCopyWrite,
            _write_flags: WriteFlags,
            _flags: OpenFlags,
            _lock_owner: Option<LockOwner>,
            reply: ReplyWrite,
        ) {
            self.zero_copied_writes.fetch_add(1, Ordering::Relaxed);
            if self.bounce_writes {
                // What the default `write_zero_copy` does: `write` gets the bytes
                return data.copy_to_write(reply);
            }
            match self.file(fh) {
                Ok(file) => self.answer(move || data.write_to(file, offset, reply)),
                Err(e) => reply.error(e),
            }
        }

        fn flush(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _fh: FileHandle,
            _lock_owner: LockOwner,
            reply: ReplyEmpty,
        ) {
            reply.ok();
        }

        fn release(
            &self,
            _req: &Request,
            _ino: INodeNo,
            fh: FileHandle,
            _flags: OpenFlags,
            _lock_owner: Option<LockOwner>,
            _flush: bool,
            reply: ReplyEmpty,
        ) {
            self.files.lock().remove(&fh.0);
            reply.ok();
        }

        fn fsync(
            &self,
            _req: &Request,
            _ino: INodeNo,
            fh: FileHandle,
            datasync: bool,
            reply: ReplyEmpty,
        ) {
            let synced = self.file(fh).and_then(|file| {
                if datasync {
                    file.sync_data()
                } else {
                    file.sync_all()
                }
                .map_err(io_errno)
            });
            match synced {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        }

        fn fallocate(
            &self,
            _req: &Request,
            _ino: INodeNo,
            fh: FileHandle,
            offset: u64,
            length: u64,
            mode: i32,
            reply: ReplyEmpty,
        ) {
            let done = self.file(fh).and_then(|file| {
                let (offset, length) = (
                    i64::try_from(offset).map_err(|_| Errno::EINVAL)?,
                    i64::try_from(length).map_err(|_| Errno::EINVAL)?,
                );
                nix::fcntl::fallocate(
                    &file,
                    nix::fcntl::FallocateFlags::from_bits_truncate(mode),
                    offset,
                    length,
                )
                .map_err(errno)
            });
            match done {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        }

        fn ioctl(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _fh: FileHandle,
            _flags: IoctlFlags,
            _cmd: u32,
            _in_data: &[u8],
            _out_size: u32,
            reply: ReplyIoctl,
        ) {
            reply.error(Errno::ENOTTY);
        }

        fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
            reply.opened(FileHandle(0), FopenFlags::empty());
        }

        fn readdir(
            &self,
            _req: &Request,
            ino: INodeNo,
            _fh: FileHandle,
            offset: u64,
            mut reply: ReplyDirectory,
        ) {
            let entries = match self
                .fd(ino)
                .and_then(|fd| std::fs::read_dir(proc_path(fd.as_fd())).map_err(io_errno))
            {
                Ok(entries) => entries,
                Err(e) => return reply.error(e),
            };
            let mut all = vec![
                (ino, FileType::Directory, OsStr::new(".").to_owned()),
                (ino, FileType::Directory, OsStr::new("..").to_owned()),
            ];
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let st_ino = std::os::unix::fs::MetadataExt::ino(&meta);
                let mode = std::os::unix::fs::MetadataExt::mode(&meta);
                all.push((self.ino(st_ino), kind(mode), entry.file_name()));
            }
            for (i, (ino, kind, name)) in all.into_iter().enumerate().skip(offset as usize) {
                // i + 1 is the offset of the next entry
                if reply.add(ino, (i + 1) as u64, kind, name) {
                    break;
                }
            }
            reply.ok();
        }

        fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
            let st = self
                .fd(INodeNo::ROOT)
                .and_then(|fd| nix::sys::statvfs::fstatvfs(&*fd).map_err(errno));
            match st {
                Ok(st) => reply.statfs(
                    st.blocks(),
                    st.blocks_free(),
                    st.blocks_available(),
                    st.files(),
                    st.files_free(),
                    st.block_size() as u32,
                    st.name_max() as u32,
                    st.fragment_size() as u32,
                ),
                Err(e) => reply.error(e),
            }
        }

        fn setxattr(
            &self,
            _req: &Request,
            ino: INodeNo,
            name: &OsStr,
            value: &[u8],
            flags: i32,
            _position: u32,
            reply: ReplyEmpty,
        ) {
            let done = self.xattr_path(ino).and_then(|(_fd, path)| {
                let name = cstr(name)?;
                // SAFETY: both strings are NUL-terminated and `value` is valid for its length.
                let res = unsafe {
                    libc::setxattr(
                        path.as_ptr(),
                        name.as_ptr(),
                        value.as_ptr().cast(),
                        value.len(),
                        flags,
                    )
                };
                check(res as isize).map(drop)
            });
            match done {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        }

        fn getxattr(
            &self,
            _req: &Request,
            ino: INodeNo,
            name: &OsStr,
            size: u32,
            reply: ReplyXattr,
        ) {
            let mut buf = vec![0u8; size as usize];
            let got = self.xattr_path(ino).and_then(|(_fd, path)| {
                let name = cstr(name)?;
                // SAFETY: both strings are NUL-terminated and `buf` is valid for its length (a
                // zero length asks for the size only).
                let res = unsafe {
                    libc::getxattr(
                        path.as_ptr(),
                        name.as_ptr(),
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                    )
                };
                check(res)
            });
            match got {
                Ok(n) if size == 0 => reply.size(n as u32),
                Ok(n) => reply.data(&buf[..n]),
                Err(e) => reply.error(e),
            }
        }

        fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
            let mut buf = vec![0u8; size as usize];
            let got = self.xattr_path(ino).and_then(|(_fd, path)| {
                // SAFETY: the path is NUL-terminated and `buf` is valid for its length.
                let res =
                    unsafe { libc::listxattr(path.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
                check(res)
            });
            match got {
                Ok(n) if size == 0 => reply.size(n as u32),
                Ok(n) => reply.data(&buf[..n]),
                Err(e) => reply.error(e),
            }
        }

        fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
            let done = self.xattr_path(ino).and_then(|(_fd, path)| {
                let name = cstr(name)?;
                // SAFETY: both strings are NUL-terminated.
                let res = unsafe { libc::removexattr(path.as_ptr(), name.as_ptr()) };
                check(res as isize).map(drop)
            });
            match done {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            }
        }
    }

    pub(crate) fn main() -> io::Result<()> {
        let args = Args::parse();
        env_logger::init();
        // Every inode the kernel has not forgotten holds a descriptor
        let (_, hard) = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE)
            .map_err(io::Error::from)?;
        nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE, hard, hard)
            .map_err(io::Error::from)?;
        let mut config = args.common_args.config();
        config
            .mount_options
            .push(MountOption::FSName(args.fsname.clone()));
        if let Some(subtype) = &args.subtype {
            config
                .mount_options
                .push(MountOption::Subtype(subtype.clone()));
        }
        if args.suid {
            config.mount_options.push(MountOption::Suid);
        }
        if args.dev {
            config.mount_options.push(MountOption::Dev);
        }
        if args.zero_copy {
            config.io_uring = true;
            config.io_uring_zero_copy = true;
        }
        let fs = ZcPassthrough::new(&args)?;
        let session = Session::new(fs, &args.common_args.mount_point, &config)?;
        eprintln!(
            "zc_passthrough: io_uring mode {:?} on {} rings",
            session.io_uring_mode(),
            session.io_uring_rings()
        );
        session.run()
    }
}
