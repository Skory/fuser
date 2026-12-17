//! A read-only view of one backing directory whose file reads can be zero-copy.
//!
//! With `--zero-copy` (which implies `--io-uring`) the session asks for zero-copy queues
//! (`Config::io_uring_zero_copy`, Linux 7.3 and `CAP_SYS_ADMIN`), every open asks for
//! `FOPEN_IO_URING_ZERO_COPY`, and reads are answered with `ReplyData::read_from`: the ring
//! reads the backing file straight into the reader's pages. Without zero-copy queues the same
//! calls copy through the reply buffer, so the filesystem is correct in every mode, and
//! `--reply-data` answers with `ReplyData::data` instead to exercise the bounce path.
//!
//!   cargo run --features io-uring --example zc_passthrough -- --zero-copy /backing /mnt

mod common;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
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
use fuser::IoctlFlags;
use fuser::KernelConfig;
use fuser::LockOwner;
use fuser::MountOption;
use fuser::OpenFlags;
use fuser::ReplyAttr;
use fuser::ReplyData;
use fuser::ReplyDirectory;
use fuser::ReplyEmpty;
use fuser::ReplyEntry;
use fuser::ReplyIoctl;
use fuser::ReplyOpen;
use fuser::Request;
use fuser::Session;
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
    /// Largest request the kernel may send, in bytes
    #[clap(long)]
    max_write: Option<u32>,
}

/// Backing files change only through the backing directory, so the kernel may cache a while.
const TTL: Duration = Duration::from_secs(1);

/// What every open asks for; the flag exists only where FUSE-over-io_uring does.
#[cfg(target_os = "linux")]
const ZERO_COPY: FopenFlags = FopenFlags::FOPEN_IO_URING_ZERO_COPY;
#[cfg(not(target_os = "linux"))]
const ZERO_COPY: FopenFlags = FopenFlags::empty();

/// Inode numbers of the backing tree, assigned on first lookup and never reused: the mount
/// stays valid for files the backing directory renames, and is not meant to see them move.
#[derive(Default)]
struct Inodes {
    paths: HashMap<u64, PathBuf>,
    by_key: HashMap<(u64, u64), u64>,
    next: u64,
}

impl Inodes {
    fn path(&self, ino: INodeNo) -> Result<PathBuf, Errno> {
        self.paths.get(&ino.0).cloned().ok_or(Errno::ENOENT)
    }

    fn assign(&mut self, path: PathBuf, meta: &std::fs::Metadata) -> INodeNo {
        let key = (meta.dev(), meta.ino());
        if let Some(&ino) = self.by_key.get(&key) {
            return INodeNo(ino);
        }
        self.next += 1;
        let ino = self.next;
        self.by_key.insert(key, ino);
        self.paths.insert(ino, path);
        INodeNo(ino)
    }
}

struct ZcPassthrough {
    inodes: Mutex<Inodes>,
    /// Open files by handle; `read_from` keeps its own reference for the ring's read.
    files: Mutex<HashMap<u64, Arc<File>>>,
    next_fh: Mutex<u64>,
    reply_data: bool,
    max_write: Option<u32>,
    /// Reads served, and how many of them arrived zero-copied; printed at unmount.
    reads: AtomicU64,
    zero_copied: AtomicU64,
}

impl ZcPassthrough {
    fn new(backing: &Path, reply_data: bool, max_write: Option<u32>) -> io::Result<Self> {
        let root = backing.canonicalize()?;
        let meta = std::fs::metadata(&root)?;
        let mut inodes = Inodes {
            next: INodeNo::ROOT.0,
            ..Inodes::default()
        };
        inodes
            .by_key
            .insert((meta.dev(), meta.ino()), INodeNo::ROOT.0);
        inodes.paths.insert(INodeNo::ROOT.0, root);
        Ok(Self {
            inodes: Mutex::new(inodes),
            files: Mutex::default(),
            next_fh: Mutex::new(0),
            reply_data,
            max_write,
            reads: AtomicU64::new(0),
            zero_copied: AtomicU64::new(0),
        })
    }

    fn attr(ino: INodeNo, meta: &std::fs::Metadata) -> FileAttr {
        let time = |secs: i64, nsecs: i64| {
            let at = Duration::new(secs.unsigned_abs(), nsecs as u32);
            if secs < 0 {
                UNIX_EPOCH - at
            } else {
                UNIX_EPOCH + at
            }
        };
        let kind = meta.file_type();
        let kind = if kind.is_dir() {
            FileType::Directory
        } else if kind.is_symlink() {
            FileType::Symlink
        } else if kind.is_block_device() {
            FileType::BlockDevice
        } else if kind.is_char_device() {
            FileType::CharDevice
        } else if kind.is_fifo() {
            FileType::NamedPipe
        } else if kind.is_socket() {
            FileType::Socket
        } else {
            FileType::RegularFile
        };
        FileAttr {
            ino,
            size: meta.size(),
            blocks: meta.blocks(),
            atime: time(meta.atime(), meta.atime_nsec()),
            mtime: time(meta.mtime(), meta.mtime_nsec()),
            ctime: time(meta.ctime(), meta.ctime_nsec()),
            crtime: SystemTime::UNIX_EPOCH,
            kind,
            perm: (meta.mode() & 0o7777) as u16,
            nlink: meta.nlink() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            rdev: meta.rdev() as u32,
            blksize: meta.blksize() as u32,
            flags: 0,
        }
    }

    fn file(&self, fh: FileHandle) -> Result<Arc<File>, Errno> {
        self.files.lock().get(&fh.0).cloned().ok_or(Errno::EBADF)
    }
}

impl Filesystem for ZcPassthrough {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        if let Some(max_write) = self.max_write {
            config.set_max_write(max_write).map_err(|limit| {
                io::Error::other(format!("max_write {max_write} out of range, limit {limit}"))
            })?;
        }
        Ok(())
    }

    fn destroy(&mut self) {
        eprintln!(
            "zc_passthrough: {} reads, {} zero-copied",
            self.reads.load(Ordering::Relaxed),
            self.zero_copied.load(Ordering::Relaxed)
        );
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let mut inodes = self.inodes.lock();
        let path = match inodes.path(parent) {
            Ok(dir) => dir.join(name),
            Err(errno) => return reply.error(errno),
        };
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                let ino = inodes.assign(path, &meta);
                reply.entry(&TTL, &Self::attr(ino, &meta), Generation(0));
            }
            Err(err) => reply.error(Errno::from(err)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let meta = match fh.map(|fh| self.file(fh)) {
            Some(Ok(file)) => file.metadata(),
            _ => match self.inodes.lock().path(ino) {
                Ok(path) => std::fs::symlink_metadata(path),
                Err(errno) => return reply.error(errno),
            },
        };
        match meta {
            Ok(meta) => reply.attr(&TTL, &Self::attr(ino, &meta)),
            Err(err) => reply.error(Errno::from(err)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let target = self
            .inodes
            .lock()
            .path(ino)
            .and_then(|path| std::fs::read_link(path).map_err(Errno::from));
        match target {
            Ok(target) => reply.data(std::os::unix::ffi::OsStrExt::as_bytes(target.as_os_str())),
            Err(errno) => reply.error(errno),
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
        if flags.0 & libc::O_ACCMODE != libc::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        let file = match self.inodes.lock().path(ino) {
            Ok(path) => File::open(path),
            Err(errno) => return reply.error(errno),
        };
        match file {
            Ok(file) => {
                let fh = {
                    let mut next = self.next_fh.lock();
                    *next += 1;
                    *next
                };
                self.files.lock().insert(fh, Arc::new(file));
                // Kept only on zero-copy queues; the session drops it everywhere else
                reply.opened(FileHandle(fh), ZERO_COPY);
            }
            Err(err) => reply.error(Errno::from(err)),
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
            Err(errno) => return reply.error(errno),
        };
        self.reads.fetch_add(1, Ordering::Relaxed);
        if reply.is_zero_copy() {
            self.zero_copied.fetch_add(1, Ordering::Relaxed);
        }
        if !self.reply_data {
            return reply.read_from(file, offset, size);
        }
        let mut buf = vec![0; size as usize];
        let mut done = 0;
        while done < buf.len() {
            match file.read_at(&mut buf[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return reply.error(Errno::from(err)),
            }
        }
        reply.data(&buf[..done]);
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
        let mut inodes = self.inodes.lock();
        let dir = match inodes.path(ino) {
            Ok(dir) => dir,
            Err(errno) => return reply.error(errno),
        };
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => return reply.error(Errno::from(err)),
        };
        let mut all = vec![
            (ino, FileType::Directory, OsStr::new(".").to_owned()),
            (ino, FileType::Directory, OsStr::new("..").to_owned()),
        ];
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let child = inodes.assign(entry.path(), &meta);
            let kind = Self::attr(child, &meta).kind;
            all.push((child, kind, entry.file_name()));
        }
        for (i, (ino, kind, name)) in all.into_iter().enumerate().skip(offset as usize) {
            // i + 1 is the offset of the next entry
            if reply.add(ino, (i + 1) as u64, kind, name) {
                break;
            }
        }
        reply.ok();
    }
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    env_logger::init();
    let mut config = args.common_args.config();
    config.mount_options.push(MountOption::RO);
    config
        .mount_options
        .push(MountOption::FSName("zc_passthrough".into()));
    if args.zero_copy {
        config.io_uring = true;
        config.io_uring_zero_copy = true;
    }
    let fs = ZcPassthrough::new(&args.backing, args.reply_data, args.max_write)?;
    let session = Session::new(fs, &args.common_args.mount_point, &config)?;
    eprintln!(
        "zc_passthrough: io_uring mode {:?} on {} rings",
        session.io_uring_mode(),
        session.io_uring_rings()
    );
    session.run()
}
