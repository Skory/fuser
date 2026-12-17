//! A read-only filesystem whose files are each the concatenation of chunk files, read with
//! `ReplyData::read_from_extents`: a read that spans several chunks is answered from all of
//! them in one reply.
//!
//! Every open asks for `FOPEN_IO_URING_ZERO_COPY`, so in a zero-copy session
//! (`--io-uring-zero-copy`, Linux 7.3 and `CAP_SYS_ADMIN`) the ring reads each chunk straight
//! into the reader's pages; in every other mode the same call copies the chunks into the reply
//! buffer. At unmount the example prints how many reads it served and how many of them were
//! zero-copied.
//!
//! `--join NAME=CHUNK[:LEN],CHUNK[:LEN],...` adds the file `NAME`. A chunk's `LEN` is the
//! length the file gives it (its size at mount by default); a `LEN` beyond the chunk's end
//! makes reads that reach it come back short there. Such a file is opened with
//! `FOPEN_DIRECT_IO`, so every read reaches the filesystem and the kernel never fills the gap
//! from its page cache.
//!
//!   cargo run --example extents -- --join big=/b/c0,/b/c1,/b/c2 --io-uring-zero-copy /mnt

mod common;

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::UNIX_EPOCH;

use clap::Parser;
use fuser::Errno;
use fuser::Extent;
use fuser::FileAttr;
use fuser::FileHandle;
use fuser::FileType;
use fuser::Filesystem;
use fuser::FopenFlags;
use fuser::Generation;
use fuser::INodeNo;
use fuser::IoctlFlags;
use fuser::LockOwner;
use fuser::MountOption;
use fuser::OpenAccMode;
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

use crate::common::args::CommonArgs;

#[derive(Parser)]
#[command(version)]
struct Args {
    #[clap(flatten)]
    common_args: CommonArgs,
    /// A file of the mount: `NAME=CHUNK[:LEN],CHUNK[:LEN],...`, the chunks' bytes in order
    #[clap(long = "join", required = true)]
    joins: Vec<String>,
}

/// The chunks never change, so the kernel may cache for long.
const TTL: Duration = Duration::from_secs(3600);

/// What every open asks for: zero-copied reads, where the session has them.
#[cfg(all(feature = "io-uring", target_os = "linux"))]
const ZERO_COPY: FopenFlags = FopenFlags::FOPEN_IO_URING_ZERO_COPY;
#[cfg(not(all(feature = "io-uring", target_os = "linux")))]
const ZERO_COPY: FopenFlags = FopenFlags::empty();

/// One chunk of a joined file: the first `len` bytes of `file`, at `start` in the joined file.
struct Chunk {
    file: Arc<File>,
    start: u64,
    len: u64,
}

struct Joined {
    name: String,
    chunks: Vec<Chunk>,
    size: u64,
    /// A chunk ends before its length: reads that reach it come back short.
    gap: bool,
}

impl Joined {
    /// Parses `NAME=CHUNK[:LEN],...`, opening every chunk.
    fn parse(spec: &str) -> io::Result<Self> {
        let invalid =
            |what: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("{what}: {spec}"));
        let (name, chunks) = spec.split_once('=').ok_or_else(|| invalid("no `=`"))?;
        if name.is_empty() || name.contains('/') {
            return Err(invalid("not a file name"));
        }
        let mut joined = Self {
            name: name.to_owned(),
            chunks: Vec::new(),
            size: 0,
            gap: false,
        };
        for chunk in chunks.split(',') {
            let (path, len) = match chunk.rsplit_once(':') {
                Some((path, len)) => (path, Some(len.parse().map_err(|_| invalid("bad length"))?)),
                None => (chunk, None),
            };
            let file = File::open(PathBuf::from(path))?;
            let actual = file.metadata()?.len();
            let len = len.unwrap_or(actual);
            joined.gap |= len > actual;
            joined.chunks.push(Chunk {
                file: Arc::new(file),
                start: joined.size,
                len,
            });
            joined.size += len;
        }
        Ok(joined)
    }

    /// The extents of `size` bytes from `offset`, in order: the parts of the chunks the range
    /// covers.
    fn extents(&self, offset: u64, size: u32) -> Vec<Extent> {
        let end = offset.saturating_add(u64::from(size)).min(self.size);
        self.chunks
            .iter()
            .filter(|chunk| chunk.start < end && offset < chunk.start + chunk.len)
            .map(|chunk| {
                let from = offset.max(chunk.start);
                let to = end.min(chunk.start + chunk.len);
                // At most `size` bytes
                Extent::new(
                    Arc::clone(&chunk.file),
                    from - chunk.start,
                    (to - from) as u32,
                )
            })
            .collect()
    }
}

struct ExtentsFs {
    /// The file of inode `i + 2` is `files[i]`.
    files: Vec<Joined>,
    reads: AtomicU64,
    zero_copied_reads: AtomicU64,
}

impl ExtentsFs {
    fn file(&self, ino: INodeNo) -> Option<&Joined> {
        let index = u64::from(ino).checked_sub(2)?;
        self.files.get(usize::try_from(index).ok()?)
    }

    fn attr(&self, ino: INodeNo) -> Option<FileAttr> {
        let (kind, perm, size) = if ino == INodeNo::ROOT {
            (FileType::Directory, 0o555, 0)
        } else {
            (FileType::RegularFile, 0o444, self.file(ino)?.size)
        };
        Some(FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind,
            perm,
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            uid: 0,
            gid: 0,
            rdev: 0,
            flags: 0,
            blksize: 4096,
        })
    }
}

impl Filesystem for ExtentsFs {
    fn destroy(&self) {
        eprintln!(
            "extents: {} reads, {} zero-copied",
            self.reads.load(Ordering::Relaxed),
            self.zero_copied_reads.load(Ordering::Relaxed),
        );
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let found = (parent == INodeNo::ROOT)
            .then(|| self.files.iter().position(|f| OsStr::new(&f.name) == name))
            .flatten()
            .and_then(|i| self.attr(INodeNo(i as u64 + 2)));
        match found {
            Some(attr) => reply.entry(&TTL, &attr, Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.attr(ino) {
            Some(attr) => reply.attr(&TTL, &attr),
            None => reply.error(Errno::ENOENT),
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
        let Some(file) = self.file(ino) else {
            return reply.error(Errno::ENOENT);
        };
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        let mut open = ZERO_COPY;
        if file.gap {
            open |= FopenFlags::FOPEN_DIRECT_IO;
        }
        reply.opened(FileHandle(0), open);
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

    /// No ioctls; ENOTTY is what a reader's `isatty` check expects of a file.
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

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(file) = self.file(ino) else {
            return reply.error(Errno::ENOENT);
        };
        self.reads.fetch_add(1, Ordering::Relaxed);
        if reply.is_zero_copy() {
            self.zero_copied_reads.fetch_add(1, Ordering::Relaxed);
        }
        reply.read_from_extents(file.extents(offset, size));
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        if ino != INodeNo::ROOT {
            return reply.error(Errno::ENOTDIR);
        }
        let dots = [
            (INodeNo::ROOT, FileType::Directory, "."),
            (INodeNo::ROOT, FileType::Directory, ".."),
        ];
        let files = self.files.iter().enumerate().map(|(i, f)| {
            (
                INodeNo(i as u64 + 2),
                FileType::RegularFile,
                f.name.as_str(),
            )
        });
        for (i, (ino, kind, name)) in dots
            .into_iter()
            .chain(files)
            .enumerate()
            .skip(offset as usize)
        {
            if reply.add(ino, i as u64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    env_logger::init();
    let files = args
        .joins
        .iter()
        .map(|spec| Joined::parse(spec))
        .collect::<io::Result<Vec<_>>>()?;
    let mut config = args.common_args.config();
    config
        .mount_options
        .extend([MountOption::RO, MountOption::FSName("extents".to_owned())]);
    if config.io_uring_zero_copy {
        config.io_uring = true;
    }
    let fs = ExtentsFs {
        files,
        reads: AtomicU64::new(0),
        zero_copied_reads: AtomicU64::new(0),
    };
    let session = Session::new(fs, &args.common_args.mount_point, &config)?;
    eprintln!(
        "extents: io_uring mode {:?} on {} rings",
        session.io_uring_mode(),
        session.io_uring_rings()
    );
    session.run()
}
