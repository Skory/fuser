//! A filesystem for measuring transport cost: a single file `data`. By default it is sparse and
//! in memory, and reads and writes do no work beyond touching the payload; with `--backing` it
//! is a view of a real file, read with `ReplyData::read_from` (a `pread` into the reply, or with
//! `--io-uring-zero-copy` a fixed read into the reader's pages) and written with `pwrite` (with
//! `--io-uring-zero-copy`, `ZeroCopyWrite::write_to`, a fixed write of the writer's pages).
//! Attributes have a zero TTL and the file is opened with `FOPEN_DIRECT_IO` unless `--cached`,
//! so every `stat` and `read` reaches the filesystem. `fuser-tests transport-bench` mounts it
//! over `/dev/fuse` and over io_uring.

mod common;

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::OpenOptionsExt;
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
use fuser::INodeNo;
use fuser::KernelConfig;
use fuser::LockOwner;
use fuser::OpenFlags;
use fuser::ReplyAttr;
use fuser::ReplyData;
use fuser::ReplyDirectory;
use fuser::ReplyEntry;
use fuser::ReplyOpen;
use fuser::ReplyWrite;
use fuser::Request;
use fuser::WriteFlags;
use fuser::ZeroCopyWrite;

use crate::common::args::CommonArgs;

#[derive(Parser)]
#[command(version, author = "Christopher Berner")]
struct Args {
    #[clap(flatten)]
    common_args: CommonArgs,
    /// Size of the `data` file in GiB
    #[clap(long, default_value_t = 4, value_parser = clap::value_parser!(u64).range(1..=1 << 33))]
    size_gib: u64,
    /// Serve reads with `reply.data()` from a heap buffer instead of `reply.fill()`
    #[clap(long)]
    reply_data: bool,
    /// Serve buffered opens through the page cache instead of `FOPEN_DIRECT_IO`, so they get
    /// readahead; `O_DIRECT` opens get `FOPEN_DIRECT_IO` with parallel direct writes
    #[clap(long)]
    cached: bool,
    /// Serve `data` from this file with pread/pwrite instead of from memory; `--size-gib`
    /// is then ignored
    #[clap(long)]
    backing: Option<PathBuf>,
    /// Open `--backing` with O_DIRECT, so reads and writes of it bypass its page cache. The
    /// server's buffers must then be aligned: the io_uring transports' are, but /dev/fuse's
    /// and `--reply-data`'s are not, and those fail with EINVAL
    #[clap(long, requires = "backing")]
    backing_direct: bool,
    /// Answer each `--backing` read with `ReplyData::read_from_extents` as this many extents
    /// of about equal length, consecutive in the backing file, instead of one
    #[clap(
        long,
        default_value_t = 1,
        requires = "backing",
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    extents: u32,
    /// Largest write request the kernel may send, in bytes
    #[clap(long)]
    max_write: Option<u32>,
    /// Answer zero-copied writes as a filesystem that implements only `write` does: copy the
    /// pages through the bounce file into `write` (`ZeroCopyWrite::copy_to_write`)
    #[clap(long)]
    bounce_writes: bool,
    /// Do not ask for zero-copied writes (`Filesystem::zero_copy_writes` false), as a
    /// filesystem without `write_zero_copy` does: writable opens lose the flag, reads keep it
    #[clap(long)]
    no_zero_copy_writes: bool,
}

const TTL: Duration = Duration::ZERO;
const DATA_INO: INodeNo = INodeNo(2);
const DATA_NAME: &str = "data";
const FILL_BYTE: u8 = 0x5a;

const DIR_ATTR: FileAttr = FileAttr {
    ino: INodeNo::ROOT,
    size: 0,
    blocks: 0,
    atime: UNIX_EPOCH,
    mtime: UNIX_EPOCH,
    ctime: UNIX_EPOCH,
    crtime: UNIX_EPOCH,
    kind: FileType::Directory,
    perm: 0o755,
    nlink: 2,
    uid: 0,
    gid: 0,
    rdev: 0,
    flags: 0,
    blksize: 4096,
};

fn data_attr(size: u64) -> FileAttr {
    FileAttr {
        ino: DATA_INO,
        size,
        blocks: size / 512,
        atime: UNIX_EPOCH,
        mtime: UNIX_EPOCH,
        ctime: UNIX_EPOCH,
        crtime: UNIX_EPOCH,
        kind: FileType::RegularFile,
        perm: 0o666,
        nlink: 1,
        uid: 0,
        gid: 0,
        rdev: 0,
        flags: 0,
        blksize: 4096,
    }
}

struct BenchFs {
    data: FileAttr,
    /// Where the bytes of `data` live; `None` serves `FILL_BYTE`s and discards writes.
    backing: Option<Arc<File>>,
    /// The extents each backing read is answered from.
    extents: u32,
    reply_data: bool,
    cached: bool,
    max_write: Option<u32>,
    /// Opens ask for `FOPEN_IO_URING_ZERO_COPY`, which only zero-copy queues keep.
    zero_copy: FopenFlags,
    /// With `zero_copy`: reads, and how many arrived zero-copied; printed at unmount.
    reads: AtomicU64,
    zero_copied: AtomicU64,
    /// Zero-copied writes, which `write_zero_copy` writes with `write_to`, or with
    /// `bounce_writes` hands to `write`.
    zero_copied_writes: AtomicU64,
    bounce_writes: bool,
    /// What `zero_copy_writes` answers.
    zero_copy_writes: bool,
}

impl Filesystem for BenchFs {
    fn zero_copy_writes(&self) -> bool {
        self.zero_copy_writes
    }

    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        if let Some(max_write) = self.max_write {
            config.set_max_write(max_write).map_err(|limit| {
                io::Error::other(format!("max_write {max_write} out of range, limit {limit}"))
            })?;
        }
        Ok(())
    }

    fn destroy(&self) {
        if !self.zero_copy.is_empty() {
            eprintln!(
                "bench_fs: {} reads, {} zero-copied; {} zero-copied writes",
                self.reads.load(Ordering::Relaxed),
                self.zero_copied.load(Ordering::Relaxed),
                self.zero_copied_writes.load(Ordering::Relaxed)
            );
        }
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if parent == INodeNo::ROOT && name.to_str() == Some(DATA_NAME) {
            reply.entry(&TTL, &self.data, fuser::Generation(0));
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match ino {
            INodeNo::ROOT => reply.attr(&TTL, &DIR_ATTR),
            DATA_INO => reply.attr(&TTL, &self.data),
            _ => reply.error(Errno::ENOENT),
        }
    }

    fn open(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        // macOS has no O_DIRECT
        #[cfg(not(target_os = "macos"))]
        let direct = _flags.0 & libc::O_DIRECT != 0;
        #[cfg(target_os = "macos")]
        let direct = false;
        let flags = if !self.cached {
            FopenFlags::FOPEN_DIRECT_IO
        } else if direct {
            // As libfuse's passthrough_hp does: the kernel serializes O_DIRECT writes to a
            // file unless it is opened FOPEN_DIRECT_IO with FOPEN_PARALLEL_DIRECT_WRITES
            FopenFlags::FOPEN_DIRECT_IO | FopenFlags::FOPEN_PARALLEL_DIRECT_WRITES
        } else {
            FopenFlags::empty()
        };
        reply.opened(FileHandle(1), flags | self.zero_copy);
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
        if ino != DATA_INO {
            return reply.error(Errno::ENOENT);
        }
        let n = self.data.size.saturating_sub(offset).min(u64::from(size)) as usize;
        if !self.zero_copy.is_empty() {
            self.reads.fetch_add(1, Ordering::Relaxed);
            if reply.is_zero_copy() {
                self.zero_copied.fetch_add(1, Ordering::Relaxed);
            }
        }
        match (&self.backing, self.reply_data) {
            (None, false) => reply.fill(n, |buf| {
                buf.fill(FILL_BYTE);
                Ok(n)
            }),
            (None, true) => reply.data(&vec![FILL_BYTE; n]),
            (Some(file), false) if self.extents == 1 => {
                reply.read_from(Arc::clone(file), offset, n as u32);
            }
            (Some(file), false) => {
                reply.read_from_extents(split(file, offset, n as u32, self.extents));
            }
            (Some(file), true) => {
                let mut buf = vec![0; n];
                match read_full(file, &mut buf, offset) {
                    Ok(len) => reply.data(&buf[..len]),
                    Err(errno) => reply.error(errno),
                }
            }
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let Some(file) = &self.backing else {
            return reply.written(data.len() as u32);
        };
        match file.write_all_at(data, offset) {
            Ok(()) => reply.written(data.len() as u32),
            Err(err) => reply.error(Errno::from(err)),
        }
    }

    fn write_zero_copy(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: ZeroCopyWrite,
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        self.zero_copied_writes.fetch_add(1, Ordering::Relaxed);
        if self.bounce_writes {
            return data.copy_to_write(reply);
        }
        match &self.backing {
            Some(file) => data.write_to(Arc::clone(file), offset, reply),
            None => reply.written(data.len()),
        }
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
            return reply.error(Errno::ENOENT);
        }
        let entries = [
            (INodeNo::ROOT, FileType::Directory, "."),
            (INodeNo::ROOT, FileType::Directory, ".."),
            (DATA_INO, FileType::RegularFile, DATA_NAME),
        ];
        for (i, (ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            // i + 1 is the offset of the next entry
            if reply.add(ino, (i + 1) as u64, kind, name) {
                break;
            }
        }
        reply.ok();
    }
}

/// `len` bytes of `file` at `offset` as `count` consecutive extents, the last taking the rest.
fn split(file: &Arc<File>, offset: u64, len: u32, count: u32) -> Vec<Extent> {
    let piece = len / count;
    (0..count)
        .map(|i| {
            let start = i * piece;
            let end = if i + 1 == count { len } else { start + piece };
            Extent::new(Arc::clone(file), offset + u64::from(start), end - start)
        })
        .collect()
}

/// Reads `buf.len()` bytes at `offset`, fewer only at the end of the file.
fn read_full(file: &File, buf: &mut [u8], offset: u64) -> Result<usize, Errno> {
    let mut done = 0;
    while done < buf.len() {
        match file.read_at(&mut buf[done..], offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(Errno::from(err)),
        }
    }
    Ok(done)
}

#[cfg(all(feature = "io-uring", target_os = "linux"))]
fn zero_copy_flag(zero_copy: bool) -> FopenFlags {
    if zero_copy {
        FopenFlags::FOPEN_IO_URING_ZERO_COPY
    } else {
        FopenFlags::empty()
    }
}

#[cfg(not(all(feature = "io-uring", target_os = "linux")))]
fn zero_copy_flag(_zero_copy: bool) -> FopenFlags {
    FopenFlags::empty()
}

fn main() -> io::Result<()> {
    let args = Args::parse();
    env_logger::init();

    let cfg = args.common_args.config();
    let (backing, size) = match &args.backing {
        Some(path) => {
            let mut options = File::options();
            options.read(true).write(true);
            if args.backing_direct {
                options.custom_flags(libc::O_DIRECT);
            }
            let file = options.open(path)?;
            let size = file.metadata()?.len();
            (Some(Arc::new(file)), size)
        }
        None => (None, args.size_gib << 30),
    };
    let fs = BenchFs {
        data: data_attr(size),
        backing,
        extents: args.extents,
        reply_data: args.reply_data,
        cached: args.cached,
        max_write: args.max_write,
        zero_copy: zero_copy_flag(args.common_args.io_uring_zero_copy),
        reads: AtomicU64::new(0),
        zero_copied: AtomicU64::new(0),
        zero_copied_writes: AtomicU64::new(0),
        bounce_writes: args.bounce_writes,
        zero_copy_writes: !args.no_zero_copy_writes,
    };
    fuser::mount(fs, &args.common_args.mount_point, &cfg)
}
