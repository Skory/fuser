//! One ring: its entries, their state machine, the commit protocol and the ring thread's loop.
//!
//! Every SQE of a ring is pushed and submitted by the ring's own thread. Other threads reply by
//! writing the entry's buffers under the entry state machine, queueing the entry in
//! `Live::pending` and waking the ring thread through an eventfd. Lock order is an entry's
//! `state`, then `live`; neither is held while buffers are written or the io_uring is used.
//! The ring thread also runs the futures of methods that waited (`uring::tasks`), which are
//! woken the same way.
//!
//! On a zero-copy queue the kernel puts a reader's pages in the entry's slot of the ring's
//! fixed-buffer table instead of lending a buffer. A reply then reaches them only through a
//! `READ_FIXED` on this ring, from a file (or several at once) or from the ring's
//! bounce memfd, and the entry's COMMIT_AND_FETCH is pushed only after the last CQE of those
//! reads (`EntryState::Io`): the commit wakes the reader and releases the pages.

use std::fmt;
use std::fs::File;
use std::io;
use std::io::IoSlice;
use std::mem::ManuallyDrop;
use std::num::NonZeroUsize;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::BorrowedFd;
use std::os::fd::OwnedFd;
use std::os::fd::RawFd;
use std::ptr;
use std::ptr::NonNull;
use std::slice;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::thread::ThreadId;
use std::time::Duration;

use io_uring::IoUring;
use io_uring::cqueue;
use io_uring::opcode;
use io_uring::squeue;
use io_uring::types;
use log::debug;
use log::error;
use log::warn;
use nix::fcntl::OFlag;
use nix::sys::eventfd::EfdFlags;
use nix::sys::eventfd::EventFd;
use nix::sys::mman::MapFlags;
use nix::sys::mman::MmapAdvise;
use nix::sys::mman::ProtFlags;
use parking_lot::Mutex;
use smallvec::SmallVec;
use zerocopy::IntoBytes;

use crate::dev_fuse::DevFuse;
use crate::ll::Errno;
use crate::ll::fuse_abi as abi;
use crate::reply::Extent;
use crate::uring::NewError;
use crate::uring::fetch::FetchError;
use crate::uring::fetch::PayloadBuf;
use crate::uring::fetch::PayloadSource;
use crate::uring::fetch::Pool;
use crate::uring::fetch::SplitRequest;
use crate::uring::fetch::ZeroCopy;
use crate::uring::fetch::ZeroCopyRead;
use crate::uring::fetch::fetch;
use crate::uring::mem::FLAGS_OFFSET;
use crate::uring::mem::HEADER_SZ;
use crate::uring::mem::PAYLOAD_SZ_OFFSET;
use crate::uring::mem::RingMemory;
use crate::uring::policy::Pending;
use crate::uring::policy::Policy;
use crate::uring::policy::ReadRoute;
use crate::uring::policy::Route;
use crate::uring::tasks;

/// `user_data` of the eventfd poll. Entry `user_data` is `qid << 32 | idx`, so it never gets here.
pub(crate) const WAKE: u64 = u64::MAX;
/// `user_data` of a setup command (ADD_QUEUE, ADD_BUFPOOL), which runs alone on the ring.
const SETUP: u64 = u64::MAX - 1;
/// Set in the `user_data` of an entry's fixed-buffer read, beside its `qid << 32 | idx`; the
/// two constants above have it too and are matched first.
const FIXED_OP: u64 = 1 << 62;
/// How often in a row a fixed read answered `-EAGAIN` or `-EINTR` is resubmitted before it is
/// answered with what landed: io_uring punts or polls regular files, pipes and sockets instead
/// of returning `-EAGAIN`, so reaching this means a source that never makes progress.
const OP_RETRIES: u32 = 1000;
/// Extents of a zero-copied READ read at once beside its first (`Lanes`). Each is a CQE the
/// ring may owe, so a zero-copy ring's CQ is sized for `1 + LANES` per entry (`ring_sizes`),
/// and an entry of a ring too large for that gets fewer (`lane_window`).
const LANES: usize = 16;
/// Where a fixed operation's `user_data` carries its lane, between the `qid` and `FIXED_OP`:
/// 0 for the operation's own read or write, `slot + 1` for the lane in `Lanes::slots[slot]`.
const LANE_SHIFT: u32 = 48;
const LANE_MASK: u64 = (1 << 14) - 1;
/// Slots of an io_uring fixed-buffer table (`IORING_MAX_REG_BUFFERS`, `io_uring/rsrc.c`).
pub(crate) const IORING_MAX_REG_BUFFERS: usize = 1 << 14;
/// How often a setup command answered `-EAGAIN` is retried, 1 ms apart: the kernel says
/// that until it has processed the INIT reply, which it does before the reply's write returns.
const SETUP_RETRIES: u32 = 100;

/// `RingEntry::pool_buf` of an entry whose request holds no pool buffer.
const NO_BUF: u32 = u32::MAX;

/// `io_uring_sqe.len` is a `u32` at this byte offset in the uapi layout.
const SQE_LEN_OFFSET: usize = 24;
const OUT_HEADER_SZ: usize = size_of::<abi::fuse_out_header>();
/// Largest SQ io_uring accepts; the CQ may be twice that.
pub(crate) const IORING_MAX_ENTRIES: usize = 32768;

/// Called once per fetched request with the commit handle and the request. The request's
/// slices are valid only for the duration of the call.
pub(crate) trait FetchHandler: Send {
    fn handle(&mut self, commit: RingCommit, request: SplitRequest<'_>);
}

impl<F: FnMut(RingCommit, SplitRequest<'_>) + Send> FetchHandler for F {
    fn handle(&mut self, commit: RingCommit, request: SplitRequest<'_>) {
        self(commit, request)
    }
}

/// How a ring's queues receive request and reply payloads, decided once at setup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Payloads {
    /// Each entry registers its own buffer.
    PerEntry,
    /// Each queue registers a pool of `nr_bufs` buffers (Linux 7.3), and the kernel lends one
    /// to each request that needs it until the request is committed. A `registered` pool is
    /// an io_uring fixed buffer, so the kernel copies payloads through its pinned pages
    /// instead of mapping user memory per request; every SQE that imports a payload must then
    /// name the pool's slot in the ring's buffer table. With `zero_copy` the queues were
    /// created with `FUSE_URING_ZERO_COPY`, and reads of files opened with
    /// `FOPEN_IO_URING_ZERO_COPY` arrive as the reader's pages in the entry's zero-copy slot.
    Pool {
        nr_bufs: u32,
        registered: bool,
        zero_copy: bool,
    },
}

/// Why a ring thread did not register all its entries.
#[derive(Debug)]
pub(crate) enum SetupError {
    /// Setting the queues up, or a submit, failed.
    Failed(io::Error),
    /// The kernel refused the REGISTER of the ring's entry `idx`, the `entry`th (from 0) of
    /// queue `qid`'s; the ring submitted none after it.
    Refused {
        idx: u32,
        qid: u16,
        entry: u32,
        err: io::Error,
    },
}

/// What a ring thread sets up once released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Setup {
    /// Register the queues with these payloads.
    Use(Payloads),
    /// Try pools of `nr_bufs` buffers; the first `ADD_QUEUE` tells whether the kernel has them,
    /// and a kernel that refuses it with `EINVAL` gets per-entry buffers instead. With
    /// `zero_copy` that `ADD_QUEUE` asks for zero-copy too, and a refusal (`EPERM` without
    /// `CAP_SYS_ADMIN`) gets plain pools.
    Probe { nr_bufs: u32, zero_copy: bool },
}

/// Submission and completion queue sizes for a ring of `entries` entries. The kernel needs
/// `cq >= sq` when the CQ size is given explicitly. An entry owes at most one CQE at a time,
/// its command's or its fixed operation's, except on a `zero_copy` ring, where a READ's lanes
/// add up to `LANES` more: the CQ holds them all, up to the kernel's limit, past which
/// `lane_window` gives each entry fewer lanes.
pub(crate) fn ring_sizes(entries: usize, zero_copy: bool) -> (u32, u32) {
    let sq = entries.next_power_of_two().clamp(8, IORING_MAX_ENTRIES);
    let per_entry = if zero_copy { 1 + LANES } else { 2 };
    let cq = (per_entry * entries)
        .next_power_of_two()
        .clamp(sq, 2 * IORING_MAX_ENTRIES);
    if entries > IORING_MAX_ENTRIES {
        warn!(
            "io_uring: {entries} entries per ring exceed the completion queue; overflow handling \
             will be used"
        );
    }
    (sq as u32, cq as u32)
}

/// CQEs a ring may owe beside its entries' own ops and lanes: the multishot eventfd poll can
/// post several before the ring reaps them.
const CQ_RESERVE: usize = 8;

/// Lanes each entry of a zero-copy ring of `entries` entries may have in flight beside its own
/// read: what the CQ of `ring_sizes` holds after `CQ_RESERVE`, so that the ring never owes
/// more CQEs than fit, up to `LANES` and at least 1 (the CQ holds two per entry at the least).
fn lane_window(entries: usize) -> usize {
    let (_, cq) = ring_sizes(entries, true);
    ((cq as usize).saturating_sub(CQ_RESERVE) / entries.max(1))
        .saturating_sub(1)
        .clamp(1, LANES)
}

/// The io_uring instance, owned by the ring thread alone; nothing else may touch it.
pub(crate) struct RingIo {
    io: IoUring<squeue::Entry128, cqueue::Entry>,
    /// The batch `flush_pending` swaps with `Live::pending`, kept so that neither allocates
    /// per request.
    batch: Vec<u32>,
    /// `(user_data, result, flags)` of CQEs that `register_refusal` found besides the
    /// refusals it looks for, which `serve` handles first.
    early: Vec<(u64, i32, u32)>,
    /// Pool buffers past their queue's resident ones whose commits were pushed since the last
    /// `release_spent`, by the index `RingMemory::payload` takes.
    spent: Vec<u32>,
    #[cfg(test)]
    hooks: test::IoHooks,
}

impl RingIo {
    /// `io_uring_setup`; `EPERM` and `ENOSYS` here mean the environment forbids io_uring,
    /// `EINVAL` a kernel before 6.1 that lacks the setup flags.
    pub(crate) fn open(sq_entries: u32, cq_entries: u32) -> io::Result<Self> {
        let io = IoUring::<squeue::Entry128, cqueue::Entry>::builder()
            .dontfork()
            .setup_submit_all()
            .setup_cqsize(cq_entries)
            .setup_single_issuer()
            .setup_defer_taskrun()
            .setup_r_disabled()
            .build(sq_entries)?;
        Ok(Self {
            io,
            batch: Vec::new(),
            early: Vec::new(),
            spent: Vec::new(),
            #[cfg(test)]
            hooks: test::IoHooks::default(),
        })
    }

    /// The result of the REGISTER `ud` that the last submit carried, if the kernel refused it.
    /// A refused REGISTER completes inline, so its CQE is in the CQ once the submit returns;
    /// one the kernel took completes only when a request arrives, and then (`DEFER_TASKRUN`)
    /// as task work that runs when the ring thread waits in `serve`. Any other CQE is kept in
    /// `early` for `serve`.
    fn register_refusal(&mut self, ud: u64) -> Option<i32> {
        #[cfg(test)]
        if self.hooks.captured.is_some() || self.hooks.late_refusals {
            return self.hooks.captured_refusal();
        }
        let mut refused = None;
        for cqe in self.io.completion() {
            if cqe.user_data() == ud && cqe.result() < 0 {
                refused = Some(cqe.result());
            } else {
                self.early
                    .push((cqe.user_data(), cqe.result(), cqe.flags()));
            }
        }
        refused
    }

    /// Enables the ring and binds the calling thread as its issuer; every later
    /// `io_uring_enter` must come from that thread.
    fn enable(&mut self) -> io::Result<()> {
        #[cfg(test)]
        self.hooks.before_enable()?;
        self.io.submitter().register_enable_rings()
    }

    fn submit(&mut self) -> io::Result<usize> {
        #[cfg(test)]
        {
            self.hooks.before_submit()?;
            if self.hooks.captured.is_some() {
                return Ok(0);
            }
        }
        self.io.submit()
    }

    /// Runs one setup command alone on the ring and returns its CQE result. Before REGISTER
    /// nothing else is in flight, so the only CQE is the command's.
    fn run_setup(&mut self, sqe: &squeue::Entry128) -> io::Result<i32> {
        #[cfg(test)]
        if let Some(res) = self.hooks.setup_result() {
            self.hooks.setup_sqes.push(test::sqe_bytes(sqe.clone()));
            return Ok(res);
        }
        self.push_or_submit(sqe)?;
        loop {
            match self.io.submit_and_wait(1) {
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
                other => other?,
            };
            if let Some(cqe) = self.io.completion().next() {
                if cqe.user_data() != SETUP {
                    return Err(io::Error::other(format!(
                        "unexpected CQE {:#x} during setup",
                        cqe.user_data()
                    )));
                }
                return Ok(cqe.result());
            }
        }
    }

    /// The ring's buffer table, slot `k` holding `table[k]` (`{NULL, 0}` leaves a slot
    /// empty), registered all or nothing: `IORING_REGISTER_BUFFERS` unregisters every slot
    /// it filled when one fails (`io_sqe_buffers_register`). An update of a sparse table
    /// would not do: it stops at the first failure and reports the slots it filled as
    /// success.
    fn register_table(&mut self, table: &[libc::iovec]) -> io::Result<()> {
        // SAFETY: each non-empty iovec names a pool inside the ring's mapping. The kernel pins
        // those pages and holds them until the table goes, so it never writes into memory this
        // process has since unmapped and reused; the ring only names the pools in SQEs while
        // the mapping lives (`Drop for Ring`).
        unsafe { self.io.submitter().register_buffers(table) }
    }

    /// Drops the buffer table, unpinning what it holds.
    fn unregister_table(&mut self) -> io::Result<()> {
        self.io.submitter().unregister_buffers()
    }

    /// Submits the queue and waits for one CQE, for at most `timeout` when given (`ETIME`).
    fn submit_and_wait(&mut self, timeout: Option<Duration>) -> io::Result<usize> {
        if let Some(timeout) = timeout {
            let ts = types::Timespec::from(timeout);
            let args = types::SubmitArgs::new().timespec(&ts);
            self.io.submitter().submit_with_args(1, &args)
        } else {
            self.io.submit_and_wait(1)
        }
    }

    /// Whether the kernel has taken every pushed SQE and this thread has handled every CQE,
    /// those in the kernel's overflow list included.
    fn handled_all(&mut self) -> bool {
        let taken = {
            let sq = self.io.submission();
            sq.is_empty() && !sq.cq_overflow()
        };
        taken && self.io.completion().is_empty() && self.early.is_empty()
    }

    /// Pushes one SQE, making room with a `submit` when the queue is full. `Err` means the
    /// SQE was not pushed.
    fn push_or_submit(&mut self, sqe: &squeue::Entry128) -> io::Result<()> {
        #[cfg(test)]
        if let Some(captured) = &mut self.hooks.captured {
            captured.push(test::sqe_bytes(sqe.clone()));
            return Ok(());
        }
        // SAFETY: every buffer an SQE names lives in `Ring::mem`, which stays mapped while a
        // command is pending (`Drop for Ring`), or in a `RingEntry::iov` that lives as long.
        if unsafe { self.io.submission().push(sqe) }.is_ok() {
            return Ok(());
        }
        self.submit()?;
        // SAFETY: as above.
        unsafe { self.io.submission().push(sqe) }
            .map_err(|_| io::Error::other("submission queue still full after submit"))
    }
}

/// State shared between the ring thread and every `RingCommit`.
pub(crate) struct Ring {
    index: usize,
    /// Whether an unmount will end the connection when the session is dropped without
    /// running; `Session::from_fd` sessions have nothing that will.
    mounted: bool,
    /// The `/dev/fuse` descriptor named in every SQE.
    device: Arc<DevFuse>,
    /// Set at the top of `thread_main`; commits from that thread skip the eventfd because the
    /// thread drains `pending` itself before waiting.
    ring_thread: OnceLock<ThreadId>,
    wake: EventFd,
    live: Mutex<Live>,
    /// Ids of the ring thread's tasks that were woken since it last polled them
    /// (`uring::tasks`). Pushed by any thread; taken by the ring thread at the top of a pass
    woken: Mutex<Vec<tasks::TaskId>>,
    entries: Box<[RingEntry]>,
    /// Set by the ring thread before its first REGISTER.
    payloads: OnceLock<Payloads>,
    /// The queues' pools are in the ring's buffer table, at their queues' slots
    /// (`register_buffer_table`); only the pools' setup decides whether the queues use it.
    pools_registered: AtomicBool,
    /// The ring's buffer table has an empty zero-copy slot per entry after the pools' slots.
    zero_copy_slots: AtomicBool,
    /// How long the ring waits idle before it releases its payload buffers' pages
    /// (`Config::io_uring_idle_release`); unset, it never does.
    idle_release: OnceLock<Duration>,
    /// How many buffers of each pool keep their pages between requests
    /// (`Config::io_uring_bufpool_resident`); unset, all do.
    resident: OnceLock<u32>,
    /// Whether a fetched request holds pool buffer `b`, by the index `RingMemory::payload`
    /// takes. Written by the ring thread only.
    held: Box<[AtomicBool]>,
    /// Set by the ring thread before its first REGISTER when its queues are zero-copy.
    zero_copy: OnceLock<ZeroCopyRing>,
    /// `Config::io_uring_zero_copy_adaptive`: the session's route policy, set by `RingSet::new`
    /// before the ring thread sets up its queues, which then use it if they are zero-copy.
    pub(crate) policy_for_zero_copy: OnceLock<Arc<Policy>>,
    /// Queues this ring serves; slots `[0, queues)` of its buffer table are the pools'.
    queues: usize,
    /// Dropped only when `live.in_kernel` is zero; otherwise leaked, see `Drop`.
    mem: ManuallyDrop<RingMemory>,
    #[cfg(test)]
    hooks: test::RingHooks,
    /// Test-only: the entry whose REGISTER the kernel is made to refuse (`refuse_register_of`).
    #[cfg(any(test, feature = "test-hooks"))]
    refuse: OnceLock<u32>,
}

/// What a zero-copy ring adds to its queues: slot `queues + idx` of the ring's fixed-buffer
/// table is entry `idx`'s, where the kernel registers a zero-copied request's pages, and
/// the bounce file through which a zero-copied read answered with bytes reaches them.
#[derive(Debug)]
struct ZeroCopyRing {
    bounce: Bounce,
    /// A zero-copied read was answered through the bounce file; warned once.
    bounced: AtomicBool,
    /// A zero-copied write was copied through the bounce file to `Filesystem::write`; warned
    /// once.
    bounced_writes: AtomicBool,
    /// `Config::io_uring_zero_copy_adaptive`: the route policy and a pipe per entry.
    adaptive: Option<Adaptive>,
}

/// The pipe route of a zero-copy ring (`uring::policy`).
#[derive(Debug)]
struct Adaptive {
    policy: Arc<Policy>,
    /// Bytes each entry's pipe holds: the largest request (`largest_request`).
    pipe_bytes: usize,
    /// Entry `idx`'s pipe, made on its first use; `None` once making it failed, when the entry
    /// keeps the direct route.
    pipes: Box<[OnceLock<Option<EntryPipe>>]>,
}

/// The most bytes one request carries on a ring of `buf`-byte payloads: the kernel caps a
/// request at `max_pages`, which it clamps to `fs.fuse.max_pages_limit` (256 pages by
/// default), so with a 16 MiB `max_write` a request is still at most 1 MiB.
fn largest_request(buf: usize) -> usize {
    std::fs::read_to_string("/proc/sys/fs/fuse/max_pages_limit")
        .ok()
        .and_then(|limit| limit.trim().parse::<usize>().ok())
        .and_then(|pages| pages.checked_mul(page_size::get()))
        .map_or(buf, |limit| buf.min(limit))
}

/// A pipe that holds one request's bytes, `O_NONBLOCK` at both ends: it is only ever written
/// with what it has room for and read when it holds data, so a would-block is a bug answered
/// with `EIO`, never a wait.
#[derive(Debug)]
struct EntryPipe {
    read: OwnedFd,
    write: OwnedFd,
    /// Bytes the pipe holds, as the kernel sized it.
    capacity: usize,
}

impl EntryPipe {
    /// A pipe for `bytes`, plus a page: a splice from a file at an unaligned offset spans one
    /// more page than its length.
    fn new(bytes: usize) -> io::Result<Self> {
        let (read, write) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)?;
        let size = bytes
            .checked_add(page_size::get())
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        let capacity = nix::fcntl::fcntl(&read, nix::fcntl::FcntlArg::F_SETPIPE_SZ(size))?;
        let capacity = usize::try_from(capacity).map_err(|_| io::Error::other("pipe size"))?;
        Ok(Self {
            read,
            write,
            capacity,
        })
    }

    /// Whether a splice of `len` bytes of a file at `offset` fits: the pages it spans. A
    /// request larger than the pipe (`fs.fuse.max_pages_limit` raised after the pipe was
    /// sized, say) takes the direct route; a fill the pipe cut short would read as the end of
    /// the file.
    fn holds(&self, offset: u64, len: u32) -> bool {
        let page = page_size::get();
        let page64 = u64::try_from(page).expect("a page size fits in a u64");
        let start = usize::try_from(offset % page64).expect("an offset in a page fits a usize");
        usize::try_from(len)
            .ok()
            .and_then(|len| start.checked_add(len))
            .is_some_and(|end| end.div_ceil(page) * page <= self.capacity)
    }

    /// Splices up to `len` bytes of `file` at `offset` into the empty pipe; fewer at its end,
    /// and an error only when nothing moved.
    fn fill_from(&self, file: BorrowedFd<'_>, offset: u64, len: u32) -> Result<u32, Errno> {
        let mut at = i64::try_from(offset).map_err(|_| Errno::EINVAL)?;
        let mut done = 0u32;
        while done < len {
            let n = nix::fcntl::splice(
                file,
                Some(&mut at),
                &self.write,
                None,
                usize::try_from(len - done).unwrap_or(usize::MAX),
                nix::fcntl::SpliceFFlags::SPLICE_F_NONBLOCK,
            );
            match n {
                Ok(0) => break,
                // A splice moves at most the `len - done` asked for, which fits a u32
                Ok(n) => done += u32::try_from(n).unwrap_or(len - done),
                Err(nix::errno::Errno::EINTR) => {}
                Err(_) if done > 0 => break,
                Err(err) => return Err(Errno::from(io::Error::from(err))),
            }
        }
        Ok(done)
    }

    /// Splices the `len` bytes the pipe holds into `file` at `offset`. On an error the bytes
    /// that reached the file are the error's count, and the pipe is drained.
    fn drain_to(&self, file: BorrowedFd<'_>, offset: u64, len: u32) -> Result<(), (u32, Errno)> {
        let mut at = i64::try_from(offset).map_err(|_| (0, Errno::EINVAL))?;
        let mut done = 0u32;
        while done < len {
            match nix::fcntl::splice(
                &self.read,
                None,
                file,
                Some(&mut at),
                usize::try_from(len - done).unwrap_or(usize::MAX),
                nix::fcntl::SpliceFFlags::empty(),
            ) {
                Ok(0) => break,
                Ok(n) => done += u32::try_from(n).unwrap_or(len - done),
                Err(nix::errno::Errno::EINTR) => {}
                Err(err) => {
                    self.discard();
                    return Err((done, Errno::from(io::Error::from(err))));
                }
            }
        }
        if done < len {
            self.discard();
            return Err((done, Errno::EIO));
        }
        Ok(())
    }

    /// Empties the pipe after an operation that left bytes in it.
    fn discard(&self) {
        let mut sink = [0u8; 4096];
        while matches!(nix::unistd::read(&self.read, &mut sink), Ok(n) if n > 0) {}
    }
}

/// A memfd of one payload-sized region per entry, mapped once. A zero-copied read answered
/// with bytes has them written into the entry's region, then `READ_FIXED` from the memfd into
/// the reader's pages: no fixed-buffer operation copies memory to memory.
#[derive(Debug)]
struct Bounce {
    file: File,
    base: NonNull<u8>,
    len: usize,
    /// Bytes of one entry's region.
    region: usize,
}

// SAFETY: the mapping is plain shared memory owned by this value; entry `e`'s region is written
// only by the thread that holds entry `e` in `Committing`, and read by the kernel only through
// the entry's own fixed read.
unsafe impl Send for Bounce {}
unsafe impl Sync for Bounce {}

impl Bounce {
    /// `entries` regions of `region` bytes, sparse until written.
    fn new(entries: usize, region: usize) -> io::Result<Self> {
        let len = entries
            .checked_mul(region)
            .and_then(NonZeroUsize::new)
            .ok_or_else(|| io::Error::other("the bounce file size overflows"))?;
        let fd = nix::sys::memfd::memfd_create(
            c"fuser-zero-copy-bounce",
            nix::sys::memfd::MFdFlags::MFD_CLOEXEC,
        )
        .map_err(|err| io::Error::other(format!("memfd_create failed ({err})")))?;
        let file = File::from(fd);
        file.set_len(len.get() as u64)?;
        // SAFETY: a shared mapping of a file this value owns, at a kernel-chosen address,
        // aliases nothing.
        let base = unsafe {
            nix::sys::mman::mmap(
                None,
                len,
                ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
                MapFlags::MAP_SHARED,
                &file,
                0,
            )
        }
        .map_err(|err| io::Error::other(format!("mapping the bounce file failed ({err})")))?;
        let bounce = Self {
            file,
            base: base.cast(),
            len: len.get(),
            region,
        };
        // The regions hold earlier replies' file data, which a forked child has no business
        // seeing; the kernel reads the file, not this mapping, so the parent loses nothing
        // SAFETY: the range is the mapping just created.
        unsafe { nix::sys::mman::madvise(base, bounce.len, MmapAdvise::MADV_DONTFORK)? };
        Ok(bounce)
    }

    /// Entry `idx`'s region: its offset in the file, and its address.
    fn region(&self, idx: u32) -> (u64, NonNull<u8>) {
        let offset = idx as usize * self.region;
        assert!(offset + self.region <= self.len, "bounce region {idx}");
        // SAFETY: inside the mapping, checked above.
        (offset as u64, unsafe { self.base.add(offset) })
    }
}

impl Drop for Bounce {
    fn drop(&mut self) {
        // SAFETY: base/len describe the mapping created in `new`; a fixed read from the file
        // reads the file, not this mapping, so no kernel access depends on it.
        let _ = unsafe { nix::sys::mman::munmap(self.base.cast(), self.len) };
    }
}

/// Exit decision, in-kernel accounting and the commit queue, under one lock.
struct Live {
    /// Entries whose command is pending in the kernel or queued in `pending` to become so.
    in_kernel: usize,
    /// Entries fetched and not yet handed back: `Dispatching`, `Deferred`, `Dispatched` or
    /// `Committing`. Their kernel requests would hang if the ring left while they are held.
    outstanding: usize,
    /// Entries in state `Pending`, waiting for the ring thread to push their COMMIT_AND_FETCH.
    pending: Vec<u32>,
    /// An `-ENOTCONN` or `-ECONNABORTED` CQE was seen.
    conn_dead: bool,
    /// First unexpected CQE error or submit failure.
    fatal: Option<io::Error>,
    /// The session is tearing down. The kernel posts no CQE at unmount for an entry held in
    /// userspace, so a ring whose entries are all held would otherwise never see `conn_dead`.
    shutdown: bool,
    /// The session failed before it could serve, so the thread returns instead of draining.
    abandon: bool,
    /// Set in the same critical section that decides to exit, so a commit either finds it or
    /// is counted in `in_kernel` before the decision.
    exited: bool,
}

/// Decrements a `Live` count; a count already at zero means the accounting is wrong, which is
/// logged rather than wrapped so `Drop for Ring` keeps erring towards leaking.
fn dec(count: &mut usize, e: &RingEntry, what: &str) {
    match count.checked_sub(1) {
        Some(n) => *count = n,
        None => error!(
            "io_uring: qid {} entry {} left the {what} count while it was zero",
            e.qid, e.idx
        ),
    }
}

impl Live {
    /// Moves `state` to `Dead`, keeping `outstanding` in step with the state it leaves.
    fn kill(&mut self, e: &RingEntry, state: &mut EntryState) {
        if state.is_outstanding() {
            dec(&mut self.outstanding, e, "outstanding");
        }
        *state = EntryState::Dead;
    }
}

/// The `iovec[2]` of an entry's REGISTER: `own` names the header and the entry's own payload
/// buffer, `pooled` the header and `{NULL, 0}`, as a pool queue requires.
///
/// `libc::iovec` holds `*mut c_void`, so this type carries the `Send + Sync` impls.
/// Invariant: every iovec points into `Ring::mem`, which outlives every SQE naming them.
struct EntryIov {
    own: [libc::iovec; 2],
    pooled: [libc::iovec; 2],
}
// SAFETY: see the invariant above; the pointers are never dereferenced through this type.
unsafe impl Send for EntryIov {}
unsafe impl Sync for EntryIov {}

/// A location in `Ring::mem`.
struct EntryPtr(NonNull<u8>);
// SAFETY: the pointee is plain memory in `Ring::mem`, accessed only under the entry state
// machine, which serializes writers.
unsafe impl Send for EntryPtr {}
unsafe impl Sync for EntryPtr {}

pub(crate) struct RingEntry {
    idx: u32,
    qid: u16,
    /// The position of the entry's queue in the ring, which is its pool's slot in the ring's
    /// buffer table when the pools are registered.
    slot: u16,
    /// The entry's `fuse_uring_req_header`.
    header: EntryPtr,
    /// The entry's own payload buffer, for a queue without a pool.
    own: PayloadBuf,
    /// The block of the entry's queue, where its pool lives.
    block: EntryPtr,
    iov: EntryIov,
    state: Mutex<EntryState>,
    /// The pool buffer the entry's fetched request holds until its commit is pushed, by the
    /// index `RingMemory::payload` takes; `NO_BUF` when none. Used by the ring thread only.
    pool_buf: AtomicU32,
}

#[derive(Debug)]
enum EntryState {
    /// A REGISTER (`last == 0`) or COMMIT_AND_FETCH for `last` is pending in the kernel.
    InKernel { last: u64 },
    /// The handler is running; `direct_ok` means the request has no payload, so a reply may
    /// be written while the request slice is live.
    Dispatching {
        direct_ok: bool,
        reply_taken: bool,
        commit_id: u64,
    },
    /// A reply arrived during dispatch while the payload was borrowed; written after dispatch.
    Deferred { bytes: ReplyBytes, commit_id: u64 },
    /// Dispatch returned, reply still to come.
    Dispatched { commit_id: u64 },
    /// Buffers being written by exactly one thread.
    Committing,
    /// Buffers written, `idx` is in `live.pending`, awaiting the ring thread's push.
    Pending { commit_id: u64 },
    /// A fixed operation on a zero-copied request's pages, counted in `in_kernel`: queued in
    /// `live.pending` for the ring thread to push, or pushed and awaiting its CQE. The commit,
    /// or for a bounced WRITE the dispatch, follows the last CQE.
    Io {
        commit_id: u64,
        op: FixedOp,
        pushed: bool,
    },
    /// Not in the kernel and not coming back: before REGISTER, after ENOTCONN, a fatal
    /// error, or ring exit.
    Dead,
}

impl EntryState {
    /// Fetched and held by userspace, counted in `Live::outstanding`.
    fn is_outstanding(&self) -> bool {
        matches!(
            self,
            Self::Dispatching { .. }
                | Self::Deferred { .. }
                | Self::Dispatched { .. }
                | Self::Committing
        )
    }
}

/// A fixed-buffer operation on a zero-copied request's pages, `len` bytes of which `done`
/// moved so far: a `READ_FIXED` from `file` at `offset` into a READ's pages, or a
/// `WRITE_FIXED` of a WRITE's pages to `file` at `offset`. `then` says which, and what the
/// last CQE leads to.
///
/// A READ answered from several extents reads the first itself and the rest in `lanes`, all
/// at once; the commit follows the last CQE of all of them.
#[derive(Debug)]
struct FixedOp {
    file: OpFile,
    offset: u64,
    len: u32,
    done: u32,
    /// `-EAGAIN`/`-EINTR` results in a row, bounded by `OP_RETRIES`.
    retries: u32,
    then: Then,
    /// The extents of a READ after the one this operation reads.
    lanes: Lanes,
}

/// The extents of a zero-copied READ after its first, each read by a `READ_FIXED` of its own
/// into its place in the pages, up to `LANES` in flight beside the first extent's read. The
/// reply is the bytes up to the first extent that ended early (its file ended, or it failed),
/// so it is a contiguous prefix of the extents, as on the copied path; lanes after that one
/// are not pushed, and those already in flight are waited for, so a reply that ends early
/// still waits for a slow source (a pipe, a network file) behind it.
#[derive(Debug, Default)]
struct Lanes {
    lanes: Vec<Lane>,
    /// Lanes pushed so far, in order.
    next: usize,
    /// The lane in flight under each tag (`LANE_SHIFT`): the ring's `lane_window`, or one per
    /// lane when there are fewer.
    slots: Vec<Option<usize>>,
    /// The outcome of the first extent's read, once its last CQE came.
    lead: Option<Result<u32, Errno>>,
    /// Lanes from here on are not read: an extent before ended early (0 for the first).
    cut: usize,
}

/// One extent of `Lanes`.
#[derive(Debug)]
struct Lane {
    extent: Extent,
    /// Where its bytes land in the pages: the extents before it end there.
    at: u32,
    done: u32,
    /// `-EAGAIN`/`-EINTR` results in a row, bounded by `OP_RETRIES`.
    retries: u32,
    state: LaneState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaneState {
    Waiting,
    Reading,
    /// Read up to `done`: short of the extent's length where its file ended or a read
    /// failed. The first extent always moved bytes before a lane's count matters, so a
    /// lane's error never reaches the reply, only where its bytes end.
    Ended,
}

impl Lanes {
    /// `extents` in order, the first landing `at` bytes into the pages, at most `window` in
    /// flight.
    fn new(extents: impl IntoIterator<Item = Extent>, mut at: u32, window: usize) -> Self {
        let lanes: Vec<Lane> = extents
            .into_iter()
            .map(|extent| {
                let lane = Lane {
                    at,
                    done: 0,
                    retries: 0,
                    state: LaneState::Waiting,
                    extent,
                };
                at += lane.extent.len;
                lane
            })
            .collect();
        Self {
            cut: lanes.len(),
            slots: vec![None; lanes.len().min(window)],
            lanes,
            next: 0,
            lead: None,
        }
    }

    fn in_flight(&self) -> bool {
        self.slots.iter().any(Option::is_some)
    }

    /// The next lane to read and the slot it takes, now `Reading`; `None` when no lane is left
    /// to read or every slot is taken.
    fn start_next(&mut self) -> Option<(usize, &Lane)> {
        if self.next >= self.cut {
            return None;
        }
        let slot = self.slots.iter().position(Option::is_none)?;
        let idx = self.next;
        self.next += 1;
        self.slots[slot] = Some(idx);
        let lane = &mut self.lanes[idx];
        lane.state = LaneState::Reading;
        Some((slot, lane))
    }

    /// The lane in flight in `slot` ended, freeing the slot.
    fn end(&mut self, slot: usize) {
        let Some(idx) = self.slots[slot].take() else {
            return;
        };
        let lane = &mut self.lanes[idx];
        lane.state = LaneState::Ended;
        if lane.done < lane.extent.len {
            self.cut = self.cut.min(idx + 1);
        }
    }

    /// The reply, once the first extent's read and every lane in flight are done: the bytes
    /// up to the first extent that ended early, or the first extent's error when it moved
    /// nothing.
    fn outcome(&self) -> Option<Result<u32, Errno>> {
        let lead = self.lead?;
        if self.in_flight() {
            return None;
        }
        let Ok(mut total) = lead else {
            return Some(lead);
        };
        if self.cut == 0 {
            return Some(lead);
        }
        for lane in &self.lanes {
            total += lane.done;
            match lane.state {
                LaneState::Ended if lane.done == lane.extent.len => {}
                LaneState::Waiting | LaneState::Reading | LaneState::Ended => {
                    return Some(Ok(total));
                }
            }
        }
        Some(Ok(total))
    }
}

/// What a fixed operation reads from or writes to; it stays open until the last CQE.
enum OpFile {
    /// The filesystem's file.
    File(Box<dyn AsFd + Send>),
    /// The filesystem's file, read with `RWF_NOWAIT` (`policy::Policy::read_route`): a read
    /// io_uring cannot do inline fails instead of going to a worker, and is moved another way.
    TryInline(Box<dyn AsFd + Send>),
    /// The entry's region of the ring's bounce file.
    Bounce,
    /// The entry's pipe, then spliced into this file: a zero-copied WRITE on the pipe route.
    PipeTo(Box<dyn AsFd + Send>),
    /// The entry's pipe, already holding the bytes: a zero-copied READ on the pipe route.
    PipeFrom,
}

/// What a probe's result (`Ring::refused_inline`) leaves to do.
enum Probed {
    /// Not a probe, or one whose result is a plain read's: the caller handles it as such.
    Plain,
    /// The operation was changed (a plain read, or a read of the pipe): push it again.
    Again,
    /// Answer with this.
    Reply(Result<u32, Errno>),
}

/// What a pipe-route write's splice into its file (`Ring::splice_out`) leaves to do.
enum SplicedOut {
    /// Not a pipe-route write, or every byte reached the file.
    Done,
    /// The file took none: the operation is now a fixed write to the file, to push again.
    WriteDirect,
    /// Answer with this: the bytes that reached the file, or the error when none did.
    Reply(Result<u32, Errno>),
}

/// A file with what its write's route leaves to do when it is done (`policy::Pending`), done
/// when the operation holding it is dropped.
struct Tracked {
    file: Box<dyn AsFd + Send>,
    _pending: Pending,
}

impl AsFd for Tracked {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl fmt::Debug for OpFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(file) => write!(f, "File({})", file.as_fd().as_raw_fd()),
            Self::TryInline(file) => write!(f, "TryInline({})", file.as_fd().as_raw_fd()),
            Self::Bounce => f.write_str("Bounce"),
            Self::PipeTo(file) => write!(f, "PipeTo({})", file.as_fd().as_raw_fd()),
            Self::PipeFrom => f.write_str("PipeFrom"),
        }
    }
}

/// The end of a fixed operation.
#[derive(Clone)]
enum Then {
    /// A `READ_FIXED` into a READ's pages, answered with the count.
    ReadReply,
    /// A `WRITE_FIXED` of a WRITE's pages, answered with a `fuse_write_out` of the count in
    /// the fetch's buffer.
    WriteOut(PayloadBuf),
    /// A `WRITE_FIXED` of a WRITE's pages into the bounce region, after which `request`, the
    /// fetch's header, is dispatched again with them as its data; the reply goes into
    /// `payload`, the fetch's buffer.
    Dispatch {
        payload: PayloadBuf,
        request: Arc<abi::fuse_uring_req_header>,
    },
}

impl fmt::Debug for Then {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadReply => f.write_str("ReadReply"),
            Self::WriteOut(payload) => f.debug_tuple("WriteOut").field(payload).finish(),
            Self::Dispatch { payload, .. } => f.debug_tuple("Dispatch").field(payload).finish(),
        }
    }
}

impl FixedOp {
    /// `len` bytes of `file` at `offset`, nothing moved yet.
    fn new(file: OpFile, offset: u64, len: u32, then: Then) -> Self {
        Self {
            file,
            offset,
            len,
            done: 0,
            retries: 0,
            then,
            lanes: Lanes::default(),
        }
    }

    /// The `READ_FIXED`s of `extents`, in order, into a READ's pages, at most `window` lanes
    /// at once beside the first; `None` when none has a byte to read. Empty extents are dropped
    /// here, so a zero-byte result always means the file ended, never an extent with nothing
    /// to read.
    fn read(extents: impl IntoIterator<Item = Extent>, window: usize) -> Option<Self> {
        let mut extents = extents.into_iter().filter(|extent| extent.len > 0);
        let first = extents.next()?;
        Some(Self {
            lanes: Lanes::new(extents, first.len, window),
            ..Self::new(
                OpFile::File(first.file),
                first.offset,
                first.len,
                Then::ReadReply,
            )
        })
    }

    /// Whether the operation reads the request's pages (`WRITE_FIXED`) instead of filling
    /// them.
    fn writes(&self) -> bool {
        !matches!(self.then, Then::ReadReply)
    }

    /// This operation's own read or write ended with `outcome`: the reply, or `None` while
    /// lanes are still in flight.
    fn ended(&mut self, outcome: Result<u32, Errno>) -> Option<Result<u32, Errno>> {
        if !matches!(outcome, Ok(n) if n == self.len) {
            self.lanes.cut = 0;
        }
        self.lanes.lead = Some(outcome);
        self.lanes.outcome()
    }
}

/// What a fixed operation's CQE leads to.
enum OpStep {
    /// Move the rest: the operation came back short, or `EAGAIN`/`EINTR`.
    Again(squeue::Entry128),
    /// Reply with `done` bytes, or with the error when nothing moved.
    Reply {
        commit_id: u64,
        outcome: Result<u32, Errno>,
    },
    /// Nothing yet: lanes of the READ are in flight, and the last of them answers.
    Wait,
    /// The bounced WRITE's data is in the bounce region: dispatch it.
    Dispatch {
        commit_id: u64,
        payload: PayloadBuf,
        request: Arc<abi::fuse_uring_req_header>,
        len: u32,
    },
}

/// The pages of a zero-copied fetch, which its commit answers from.
#[derive(Clone)]
pub(crate) enum ZeroCopied {
    /// A READ's pages, which the reply fills.
    Read(ZeroCopyRead),
    /// A WRITE's `len` bytes of pages, and `request`, the fetch's header, kept so that
    /// `copy_to_write` can dispatch the WRITE again without reading the entry's header.
    Write {
        len: u32,
        request: Arc<abi::fuse_uring_req_header>,
    },
}

impl ZeroCopied {
    /// The pages `fetch` found, for the fetch of `header`.
    fn new(zero_copy: ZeroCopy, header: &abi::fuse_uring_req_header) -> Self {
        match zero_copy {
            ZeroCopy::Read(read) => Self::Read(read),
            ZeroCopy::Write { len } => Self::Write {
                len,
                request: Arc::new(*header),
            },
        }
    }
}

impl fmt::Debug for ZeroCopied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(read) => f.debug_tuple("Read").field(read).finish(),
            Self::Write { len, .. } => f.debug_struct("Write").field("len", len).finish(),
        }
    }
}

/// A stashed reply; `Debug` prints only its length because the bytes are file data.
struct ReplyBytes(Vec<u8>);

/// What a `fill` closure finds in its buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FillBuf {
    /// Zeros, so bytes it reports but does not write go out as zeros (`ReplyData::fill`).
    Zeroed,
    /// Whatever the buffer held, perhaps an earlier reply: for a closure that writes every
    /// byte it reports. Zeroing costs a pass over the buffer per reply, as much as the copy.
    Stale,
}

impl fmt::Debug for ReplyBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} bytes", self.0.len())
    }
}

/// The ring variant of a reply sender. `Clone` so the usual owned reply objects can be
/// handed out; a second commit for the same fetch is rejected by the state machine, never
/// written.
#[derive(Clone)]
pub(crate) struct RingCommit {
    ring: Arc<Ring>,
    idx: u32,
    commit_id: u64,
    /// The fetch's payload buffer, which the reply's payload goes into.
    payload: PayloadBuf,
    /// Set for a zero-copied request: a READ's reply goes into the reader's pages instead of
    /// `payload`, and a WRITE's data is in the entry's slot.
    zero_copy: Option<ZeroCopied>,
}

impl fmt::Debug for RingCommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingCommit")
            .field("ring", &self.ring.index)
            .field("idx", &self.idx)
            .field("commit_id", &self.commit_id)
            .field("payload_cap", &self.payload.cap())
            .field("zero_copy", &self.zero_copy)
            .finish()
    }
}

/// Outcome of `Ring::flush_pending`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flushed {
    /// The ring still serves. `quiet`: userspace holds no entry, none is queued, and every
    /// entry is counted in the kernel, which every `idle` ring is; the converse needs the
    /// entries' own states, which `idle` checks before anything is released.
    Serving { quiet: bool },
    /// The ring is done: nothing is in the kernel and the connection ended, the session shut
    /// down, or a fatal error left no request held.
    Drained,
}

/// Outcome of `RingCommit::begin`.
enum Begun {
    /// The entry is `Committing`; write the buffers and hand off.
    Direct,
    /// The payload is borrowed: a reply given to `begin` was stored in the entry for the ring
    /// thread to write after dispatch; without one, the caller commits later.
    Deferred,
    /// The ring exited; nothing to do.
    Dropped,
}

/// Answers `EIO` and re-arms a `Committing` entry if the `fill` closure unwinds, so the
/// request fails instead of hanging; disarmed with `mem::forget` once the closure returned.
struct FillGuard<'a>(&'a RingCommit);

impl Drop for FillGuard<'_> {
    fn drop(&mut self) {
        warn!(
            "io_uring: reply closure for unique {} panicked; replying EIO",
            self.0.commit_id
        );
        self.0.write_errno_and_hand_off(Errno::EIO);
    }
}

impl RingCommit {
    fn entry(&self) -> &RingEntry {
        &self.ring.entries[self.idx as usize]
    }

    /// The `/dev/fuse` descriptor of the connection, for passthrough ioctls.
    pub(crate) fn device(&self) -> &Arc<DevFuse> {
        &self.ring.device
    }

    /// `live` is released before the reply is copied; `hand_off` re-checks `exited` under both
    /// locks. A refused commit is `NotConnected` when the connection ended (expected after
    /// unmount) and `Other` for a duplicate (a filesystem bug). `iov` is stashed when the
    /// payload is borrowed; `None` leaves the state alone then.
    fn begin(&self, iov: Option<&[IoSlice<'_>]>) -> io::Result<Begun> {
        let e = self.entry();
        let mut state = e.state.lock();
        let (exited, conn_dead) = {
            let live = self.ring.live.lock();
            (live.exited, live.conn_dead)
        };
        if exited {
            self.ring.live.lock().kill(e, &mut state);
            drop(state);
            debug!(
                "io_uring: dropping reply for unique {} after ring {} exited",
                self.commit_id, self.ring.index
            );
            return Ok(Begun::Dropped);
        }
        match &*state {
            EntryState::Dispatching {
                direct_ok: true,
                commit_id,
                ..
            }
            | EntryState::Dispatched { commit_id }
                if *commit_id == self.commit_id =>
            {
                *state = EntryState::Committing;
                Ok(Begun::Direct)
            }
            EntryState::Dispatching {
                direct_ok: false,
                commit_id,
                ..
            } if *commit_id == self.commit_id => {
                if let Some(iov) = iov {
                    let mut bytes = Vec::with_capacity(iov.iter().map(|s| s.len()).sum());
                    iov.iter().for_each(|s| bytes.extend_from_slice(s));
                    *state = EntryState::Deferred {
                        bytes: ReplyBytes(bytes),
                        commit_id: self.commit_id,
                    };
                }
                Ok(Begun::Deferred)
            }
            _ if conn_dead => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "reply after the connection ended",
            )),
            _ => Err(io::Error::other("duplicate reply")),
        }
    }

    /// Commits a reply; `iov[0]` is the `fuse_out_header`, the rest the payload. Anything else
    /// in `iov[0]` is answered with `EINVAL`, whichever path the reply takes.
    pub(crate) fn commit(&self, iov: &[IoSlice<'_>]) -> io::Result<()> {
        if iov.first().is_none_or(|h| h.len() != OUT_HEADER_SZ) {
            error!(
                "io_uring: reply for unique {} does not start with a fuse_out_header; replying \
                 EINVAL",
                self.commit_id
            );
            let header = errno_header(self.commit_id, Errno::EINVAL);
            return self.commit(&[IoSlice::new(header.as_bytes())]);
        }
        if let Begun::Direct = self.begin(Some(iov))? {
            let has_payload = iov.iter().skip(1).any(|s| !s.is_empty());
            match self.zero_copy_read() {
                Some(zero_copy) if has_payload => self.bounce(zero_copy, iov),
                _ => {
                    // SAFETY: `Committing` makes this thread the only writer; a request slice
                    // can only be live if the request had no payload, and it never covers the
                    // header or the payload area.
                    unsafe { self.entry().write_reply(self.commit_id, self.payload, iov) };
                    self.ring.hand_off(self.entry(), self.commit_id);
                }
            }
        }
        Ok(())
    }

    /// The reader's pages, when this fetch is a zero-copied READ.
    fn zero_copy_read(&self) -> Option<ZeroCopyRead> {
        match self.zero_copy {
            Some(ZeroCopied::Read(read)) => Some(read),
            _ => None,
        }
    }

    /// Whether the kernel registered the reader's pages for this fetch.
    pub(crate) fn is_zero_copy(&self) -> bool {
        self.zero_copy_read().is_some()
    }

    /// The request's unique id.
    pub(crate) fn unique(&self) -> u64 {
        self.commit_id
    }

    /// Whether `other` commits the same fetch, so that a reply sent through it answers this
    /// request.
    pub(crate) fn same_fetch(&self, other: &RingCommit) -> bool {
        Arc::ptr_eq(&self.ring, &other.ring)
            && self.idx == other.idx
            && self.commit_id == other.commit_id
    }

    /// Bytes of a zero-copied WRITE's data, which are in the entry's slot.
    pub(crate) fn zero_copy_write_len(&self) -> Option<u32> {
        match self.zero_copy {
            Some(ZeroCopied::Write { len, .. }) => Some(len),
            _ => None,
        }
    }

    /// Answers a zero-copied WRITE by writing its pages to `file` at `offset` with
    /// `IORING_OP_WRITE_FIXED`, then replying with the count, on the ring thread. The file
    /// stays open until the write is done.
    ///
    /// # Errors
    ///
    /// As `read_from`; `InvalidInput` for a fetch that is not a zero-copied WRITE.
    pub(crate) fn write_to(&self, file: Box<dyn AsFd + Send>, offset: u64) -> io::Result<()> {
        let len = self.zero_copy_write_len().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "write_to on a request that is not a zero-copied write",
            )
        })?;
        // io_uring writes at the file position for an offset of -1, as pwrite never does
        if offset
            .checked_add(u64::from(len))
            .is_none_or(|end| end > i64::MAX as u64)
        {
            self.commit_errno(Errno::EINVAL);
            return Ok(());
        }
        let file = match self.ring.policy() {
            None => OpFile::File(file),
            Some(policy) => {
                let (route, pending) = policy.write_route(file.as_fd(), len);
                let file: Box<dyn AsFd + Send> = match pending {
                    Some(pending) => Box::new(Tracked {
                        file,
                        _pending: pending,
                    }),
                    None => file,
                };
                match route {
                    Route::Pipe if self.ring.entry_pipe(self.entry()).is_some() => {
                        OpFile::PipeTo(file)
                    }
                    _ => OpFile::File(file),
                }
            }
        };
        self.queue_write(file, offset, len, Then::WriteOut(self.payload))
    }

    /// Answers a zero-copied WRITE by copying its pages into the entry's bounce region with
    /// `WRITE_FIXED`, then dispatching the WRITE again with them as its data, on the ring
    /// thread: `Filesystem::write` sees a plain WRITE.
    ///
    /// # Errors
    ///
    /// As `write_to`.
    pub(crate) fn copy_to_write(&self) -> io::Result<()> {
        let Some(ZeroCopied::Write { len, request }) = &self.zero_copy else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "copy_to_write on a request that is not a zero-copied write",
            ));
        };
        let len = *len;
        let Some(zc) = self.ring.zero_copy.get() else {
            self.commit_errno(Errno::EIO);
            return Ok(());
        };
        // `fetch` bounded the write by a pool buffer, which is the region's size
        if len as usize > zc.bounce.region {
            self.commit_errno(Errno::EIO);
            return Ok(());
        }
        if !zc.bounced_writes.swap(true, Ordering::Relaxed) {
            warn!(
                "io_uring: a zero-copied write was answered without write_zero_copy writing it; \
                 its pages are copied through ring {}'s bounce file for Filesystem::write",
                self.ring.index
            );
        }
        let (offset, _) = zc.bounce.region(self.idx);
        let then = Then::Dispatch {
            payload: self.payload,
            request: Arc::clone(request),
        };
        self.queue_write(OpFile::Bounce, offset, len, then)
    }

    /// Queues the `WRITE_FIXED` of a zero-copied WRITE's `len` bytes to `file` at `offset`.
    fn queue_write(&self, file: OpFile, offset: u64, len: u32, then: Then) -> io::Result<()> {
        // The reply, a `fuse_write_out`, goes into the fetch's buffer, which the kernel gives
        // every WRITE
        if self.payload.cap() < size_of::<abi::fuse_write_out>() {
            self.commit_errno(Errno::EIO);
            return Ok(());
        }
        match self.begin(None)? {
            Begun::Dropped => {}
            // A zero-copied WRITE has no payload in its buffer, so it is never borrowed
            Begun::Deferred => {
                error!(
                    "io_uring: zero-copied write for unique {} has a borrowed payload; replying \
                     EIO",
                    self.commit_id
                );
                self.commit_errno(Errno::EIO);
            }
            Begun::Direct => self.ring.hand_off_io(
                self.entry(),
                self.commit_id,
                FixedOp::new(file, offset, len, then),
            ),
        }
        Ok(())
    }

    /// Whether the fetch came over a zero-copy queue.
    pub(crate) fn zero_copy_queue(&self) -> bool {
        self.ring.zero_copy.get().is_some()
    }

    /// Replies to a zero-copied READ with `extents`, which `ReplyData` cut to the read's size
    /// (the size of the reader's pages): the ring thread reads them all at once (up to
    /// `LANES` beside the first) straight into the reader's pages, then commits with the
    /// count, up to the first extent that comes back short. The files stay open until the
    /// reads are done.
    ///
    /// # Errors
    ///
    /// `NotConnected` when the connection ended, `Other` for a duplicate reply, as `commit`;
    /// `InvalidInput` for a fetch that is not zero-copied, which `ReplyData` never makes.
    pub(crate) fn read_from(&self, extents: Vec<Extent>) -> io::Result<()> {
        if !self.is_zero_copy() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read_from on a request that is not a zero-copied read",
            ));
        }
        // The copied path's pread refuses these ranges too (`rw_verify_area`)
        if !extents.iter().all(Extent::in_range) {
            self.commit_errno(Errno::EINVAL);
            return Ok(());
        }
        let Some(op) = FixedOp::read(extents, lane_window(self.ring.entries.len())) else {
            let header = success_header(self.commit_id, 0);
            return self.commit(&[IoSlice::new(header.as_bytes())]);
        };
        match self.begin(None)? {
            Begun::Dropped => {}
            // A zero-copied READ has no payload, so it is never borrowed
            Begun::Deferred => {
                error!(
                    "io_uring: zero-copied read for unique {} has a borrowed payload; replying \
                     EIO",
                    self.commit_id
                );
                self.commit_errno(Errno::EIO);
            }
            Begun::Direct => {
                let mut op = op;
                // The first extent takes the policy's route; any after it read direct
                let policy = self.ring.policy();
                if let Some(policy) = policy.filter(|_| matches!(op.file, OpFile::File(_))) {
                    let OpFile::File(file) = std::mem::replace(&mut op.file, OpFile::PipeFrom)
                    else {
                        unreachable!("checked just above");
                    };
                    let pipe = || self.ring.entry_pipe(self.entry());
                    match (policy.read_route(file.as_fd()), pipe()) {
                        (ReadRoute::Probe, _) => op.file = OpFile::TryInline(file),
                        (ReadRoute::Pipe, Some(pipe)) if pipe.holds(op.offset, op.len) => {
                            match pipe.fill_from(file.as_fd(), op.offset, op.len) {
                                Ok(0) => {
                                    let header = success_header(self.commit_id, 0);
                                    // SAFETY: `Committing`; an empty reply writes no payload.
                                    unsafe { self.entry().write_header(header.as_bytes(), 0) };
                                    self.ring.hand_off(self.entry(), self.commit_id);
                                    return Ok(());
                                }
                                Ok(n) => {
                                    // A short extent ends the read, as on the copied path
                                    if n < op.len {
                                        op.lanes.cut = 0;
                                    }
                                    op.len = n;
                                }
                                // Nothing moved: a file splice cannot read from (procfs,
                                // say) is read direct, now and from now on, as a refused
                                // write is written direct (`splice_out`)
                                Err(errno) => {
                                    debug!(
                                        "io_uring: splicing a zero-copied read failed \
                                         ({errno:?}); reading direct"
                                    );
                                    policy.read_verdict(file.as_fd(), ReadRoute::Direct);
                                    op.file = OpFile::File(file);
                                }
                            }
                        }
                        _ => op.file = OpFile::File(file),
                    }
                }
                self.ring.hand_off_io(self.entry(), self.commit_id, op)
            }
        }
        Ok(())
    }

    /// Entry `idx`'s bounce region for a zero-copied reply of `len` bytes, `None` (logged)
    /// when the reply is larger than the read, as the kernel would refuse it.
    fn bounce_region(&self, zero_copy: ZeroCopyRead, len: usize) -> Option<(u64, NonNull<u8>)> {
        let Some(zc) = self.ring.zero_copy.get() else {
            error!(
                "io_uring: zero-copied read for unique {} on a ring without zero-copy",
                self.commit_id
            );
            return None;
        };
        if len > zero_copy.len as usize || len > zc.bounce.region {
            error!(
                "io_uring: reply of {len} bytes for unique {} exceeds the {} byte read; \
                 replying EIO",
                self.commit_id, zero_copy.len
            );
            return None;
        }
        if !zc.bounced.swap(true, Ordering::Relaxed) {
            warn!(
                "io_uring: a zero-copied read was answered with bytes, not ReplyData::read_from; \
                 they are copied through ring {}'s bounce file",
                self.ring.index
            );
        }
        Some(zc.bounce.region(self.idx))
    }

    /// Writes a zero-copied READ's reply payload into the entry's bounce region and queues
    /// the fixed read that takes it to the reader. The entry is `Committing`.
    fn bounce(&self, zero_copy: ZeroCopyRead, iov: &[IoSlice<'_>]) {
        let len: usize = iov.iter().skip(1).map(|s| s.len()).sum();
        let Some((offset, at)) = self.bounce_region(zero_copy, len) else {
            return self.write_errno_and_hand_off(Errno::EIO);
        };
        // SAFETY: `Committing` makes this thread the only writer of the entry's region, which
        // `bounce_region` checked holds `len` bytes.
        unsafe {
            let mut at = at.as_ptr();
            for chunk in iov.iter().skip(1) {
                ptr::copy_nonoverlapping(chunk.as_ptr(), at, chunk.len());
                at = at.add(chunk.len());
            }
        }
        self.ring.hand_off_io(
            self.entry(),
            self.commit_id,
            // At most the read's `u32` size
            FixedOp::new(OpFile::Bounce, offset, len as u32, Then::ReadReply),
        );
    }

    /// Commits a reply whose payload `f` writes into the entry's payload buffer itself.
    /// `Ok(None)` means the reply is done (written, dropped, or answered `EINVAL`);
    /// `Ok(Some(f))` hands the closure back because the request's payload is borrowed, and
    /// the caller commits a heap buffer through `commit` instead.
    pub(crate) fn fill<F>(&self, max_len: usize, f: F) -> io::Result<Option<F>>
    where
        F: FnOnce(&mut [u8]) -> Result<usize, Errno>,
    {
        self.fill_as(max_len, FillBuf::Zeroed, f)
    }

    /// `fill` handing `f` the buffer as it is, which may hold an earlier reply's bytes: only
    /// for a closure that writes every byte it reports, as `read_from`'s `pread` does.
    pub(crate) fn fill_stale<F>(&self, max_len: usize, f: F) -> io::Result<Option<F>>
    where
        F: FnOnce(&mut [u8]) -> Result<usize, Errno>,
    {
        self.fill_as(max_len, FillBuf::Stale, f)
    }

    fn fill_as<F>(&self, max_len: usize, init: FillBuf, f: F) -> io::Result<Option<F>>
    where
        F: FnOnce(&mut [u8]) -> Result<usize, Errno>,
    {
        // A zero-copied READ's reply goes into the entry's bounce region, of the read's size
        let cap = self
            .zero_copy_read()
            .map_or(self.payload.cap(), |zc| zc.len as usize);
        if max_len > cap {
            error!(
                "io_uring: reply buffer of {max_len} bytes for unique {} exceeds the {cap} byte \
                 payload buffer; replying EINVAL",
                self.commit_id,
            );
            let header = errno_header(self.commit_id, Errno::EINVAL);
            return self
                .commit(&[IoSlice::new(header.as_bytes())])
                .map(|()| None);
        }
        match self.begin(None)? {
            Begun::Dropped => Ok(None),
            Begun::Deferred => Ok(Some(f)),
            Begun::Direct => {
                #[cfg(test)]
                self.ring
                    .hooks
                    .direct_fills
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                match self.zero_copy_read() {
                    Some(zero_copy) => self.fill_bounce(zero_copy, max_len, init, f),
                    None => self.fill_payload(max_len, init, f),
                }
                Ok(None)
            }
        }
    }

    /// `fill` into the fetch's payload buffer. The entry is `Committing`.
    fn fill_payload<F>(&self, max_len: usize, init: FillBuf, f: F)
    where
        F: FnOnce(&mut [u8]) -> Result<usize, Errno>,
    {
        let e = self.entry();
        // `fill` refused this already; checked again beside the write it guards
        if max_len > self.payload.cap() {
            return self.write_errno_and_hand_off(Errno::EINVAL);
        }
        let guard = FillGuard(self);
        // SAFETY: `Committing` makes this thread the only writer, and a request slice can only
        // be live if the request had no payload, so it does not cover the payload buffer;
        // `max_len <= cap` keeps the slice inside it.
        let res = unsafe { e.with_payload(self.payload, max_len, init, f) };
        std::mem::forget(guard);
        match self.checked(res, max_len) {
            Ok(n) => {
                let header = success_header(self.commit_id, n);
                // SAFETY: as above; `checked` bounded `n` by the payload.
                unsafe { e.write_header(header.as_bytes(), n) }
            }
            // SAFETY: as above.
            Err(errno) => unsafe { e.write_errno(self.commit_id, errno) },
        }
        self.ring.hand_off(e, self.commit_id);
    }

    /// `fill` of a zero-copied READ: `f` writes into the entry's bounce region, and a fixed
    /// read takes what it wrote to the reader. The entry is `Committing`.
    fn fill_bounce<F>(&self, zero_copy: ZeroCopyRead, max_len: usize, init: FillBuf, f: F)
    where
        F: FnOnce(&mut [u8]) -> Result<usize, Errno>,
    {
        let Some((offset, at)) = self.bounce_region(zero_copy, max_len) else {
            return self.write_errno_and_hand_off(Errno::EIO);
        };
        let guard = FillGuard(self);
        // SAFETY: `Committing` makes this thread the only writer of the entry's region, which
        // holds `max_len` bytes; nothing else references it.
        let res = unsafe {
            self.entry()
                .with_payload(PayloadBuf::new(at, max_len), max_len, init, f)
        };
        std::mem::forget(guard);
        match self.checked(res, max_len) {
            Ok(0) => {
                let header = success_header(self.commit_id, 0);
                // SAFETY: `Committing`; an empty reply writes no payload.
                unsafe { self.entry().write_header(header.as_bytes(), 0) };
                self.ring.hand_off(self.entry(), self.commit_id);
            }
            Ok(len) => self.ring.hand_off_io(
                self.entry(),
                self.commit_id,
                FixedOp::new(OpFile::Bounce, offset, len, Then::ReadReply),
            ),
            Err(errno) => self.write_errno_and_hand_off(errno),
        }
    }

    /// A `fill` closure's count as the trailer's `payload_sz`; one beyond the buffer, or
    /// beyond what `fuse_out_header.len` can name, is a caller bug answered with `EINVAL`.
    fn checked(&self, res: Result<usize, Errno>, len: usize) -> Result<u32, Errno> {
        let n = res?;
        u32::try_from(n)
            .ok()
            .filter(|sz| n <= len && sz.checked_add(OUT_HEADER_SZ as u32).is_some())
            .ok_or_else(|| {
                error!(
                    "io_uring: reply for unique {} claims {n} bytes in a {len} byte buffer; \
                     replying EINVAL",
                    self.commit_id
                );
                Errno::EINVAL
            })
    }

    /// Commits an errno reply. Only valid while the entry is `Dispatching` or `Dispatched`;
    /// anything else is logged and ignored.
    pub(crate) fn commit_errno(&self, errno: Errno) {
        let header = errno_header(self.commit_id, errno);
        match self.commit(&[IoSlice::new(header.as_bytes())]) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotConnected => {
                debug!("io_uring: {err} for unique {}", self.commit_id)
            }
            Err(err) => error!(
                "io_uring: {err} for unique {} on qid {}",
                self.commit_id,
                self.entry().qid
            ),
        }
    }

    /// Errno reply for an entry that is already `Committing`.
    fn write_errno_and_hand_off(&self, errno: Errno) {
        // SAFETY: the caller made the entry `Committing`, so this thread is its only writer.
        unsafe { self.entry().write_errno(self.commit_id, errno) };
        self.ring.hand_off(self.entry(), self.commit_id);
    }

    /// Records that a reply object exists for this fetch, so the ring thread does not answer
    /// with an empty reply when dispatch returns without one.
    pub(crate) fn reply_created(&self) {
        if let EntryState::Dispatching {
            reply_taken,
            commit_id,
            ..
        } = &mut *self.entry().state.lock()
        {
            if *commit_id == self.commit_id {
                *reply_taken = true;
            }
        }
    }
}

fn errno_header(unique: u64, errno: Errno) -> abi::fuse_out_header {
    abi::fuse_out_header {
        len: OUT_HEADER_SZ as u32,
        error: -errno.code(),
        unique,
    }
}

/// A read's reply once it stops: the `done` bytes that landed, as `pread(2)` reports a read
/// that failed after some, else `errno`.
fn partial_or(done: u32, errno: Errno) -> Result<u32, Errno> {
    if done > 0 { Ok(done) } else { Err(errno) }
}

/// The out header of a successful reply with `payload` bytes after it.
fn success_header(unique: u64, payload: u32) -> abi::fuse_out_header {
    abi::fuse_out_header {
        len: OUT_HEADER_SZ as u32 + payload,
        error: 0,
        unique,
    }
}

impl RingEntry {
    /// Writes a reply: header into `[0, 16)` of the entry's header, payload into `payload`,
    /// then the trailer. A payload larger than the buffer, or `iov[0]` that is not a
    /// `fuse_out_header`, becomes an `EINVAL` reply, as `/dev/fuse` would make an oversized
    /// one.
    ///
    /// # Safety
    ///
    /// The caller is the entry's only writer (state `Committing`, or the ring thread right
    /// after a CQE), `payload` is the buffer of the entry's current fetch, and no reference
    /// into the header or the payload buffer is live.
    unsafe fn write_reply(&self, commit_id: u64, payload: PayloadBuf, iov: &[IoSlice<'_>]) {
        let payload_len: usize = iov.iter().skip(1).map(|s| s.len()).sum();
        let header = iov.first().filter(|h| h.len() == OUT_HEADER_SZ);
        let payload_sz = u32::try_from(payload_len)
            .ok()
            .filter(|_| payload_len <= payload.cap());
        // `commit` already answered a malformed header, so only the payload can fail here
        let (Some(header), Some(payload_sz)) = (header, payload_sz) else {
            error!(
                "io_uring: reply of {payload_len} bytes exceeds the {} byte payload buffer; \
                 replying EINVAL",
                payload.cap()
            );
            // SAFETY: the caller's guarantee.
            unsafe { self.write_errno(commit_id, Errno::EINVAL) };
            return;
        };
        // SAFETY: the payload fits in the buffer, so every chunk lands inside it.
        unsafe {
            let mut at = payload.ptr().as_ptr();
            for chunk in iov.iter().skip(1) {
                ptr::copy_nonoverlapping(chunk.as_ptr(), at, chunk.len());
                at = at.add(chunk.len());
            }
            self.write_header(header, payload_sz);
        }
    }

    /// Writes the out header into `[0, 16)` and the trailer naming `payload_sz` bytes that
    /// are already in the payload buffer.
    ///
    /// # Safety
    ///
    /// As for `write_reply`, and `payload_sz` is at most the fetch's buffer.
    unsafe fn write_header(&self, header: &[u8], payload_sz: u32) {
        assert_eq!(header.len(), OUT_HEADER_SZ);
        let base = self.header.0.as_ptr();
        // SAFETY: the header and the trailer fields lie inside the entry's header area.
        unsafe {
            ptr::copy_nonoverlapping(header.as_ptr(), base, OUT_HEADER_SZ);
            ptr::write_unaligned(base.add(FLAGS_OFFSET).cast::<u64>(), 0);
            ptr::write_unaligned(base.add(PAYLOAD_SZ_OFFSET).cast::<u32>(), payload_sz);
        }
    }

    /// Runs `f` on the first `len` bytes of `payload`, zeroed first unless `init` is `Stale`.
    ///
    /// # Safety
    ///
    /// As for `write_reply`, `len <= payload.cap()`, and no other reference into the buffer
    /// exists while `f` runs.
    unsafe fn with_payload<R>(
        &self,
        payload: PayloadBuf,
        len: usize,
        init: FillBuf,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> R {
        // SAFETY: the first `len` bytes are inside the buffer, which is part of an anonymous
        // mapping and so always initialized, and by the caller's guarantee aliased by nothing
        // else while the slice is live.
        let buf = unsafe {
            let at = payload.ptr().as_ptr();
            if init == FillBuf::Zeroed {
                ptr::write_bytes(at, 0, len);
            }
            slice::from_raw_parts_mut(at, len)
        };
        f(buf)
    }

    /// # Safety
    ///
    /// The caller is the entry's only writer and no reference into its header is live.
    unsafe fn write_errno(&self, commit_id: u64, errno: Errno) {
        let header = errno_header(commit_id, errno);
        // SAFETY: the caller's guarantee; a header-only reply writes no payload buffer.
        unsafe {
            self.write_reply(
                commit_id,
                PayloadBuf::NONE,
                &[IoSlice::new(header.as_bytes())],
            );
        };
    }
}

/// `fuse_uring_cmd_req` at the front of the 80-byte area, the rest zero.
fn cmd_bytes(qid: u16, commit_id: u64, arg: abi::fuse_uring_cmd_arg) -> [u8; 80] {
    let req = abi::fuse_uring_cmd_req {
        flags: 0,
        commit_id,
        qid,
        padding: [0; 6],
        arg,
    };
    let mut cmd = [0u8; 80];
    cmd[..size_of::<abi::fuse_uring_cmd_req>()].copy_from_slice(req.as_bytes());
    cmd
}

/// `(qid, entry index)` to `user_data`; the index is the position in `Ring::entries`.
fn user_data(qid: u16, idx: u32) -> u64 {
    (u64::from(qid) << 32) | u64::from(idx)
}

fn decode(ud: u64) -> (u16, u32) {
    ((ud >> 32) as u16, ud as u32)
}

/// The `user_data` of lane `slot`'s read on entry `idx` of queue `qid`.
fn lane_user_data(qid: u16, idx: u32, slot: usize) -> u64 {
    user_data(qid, idx) | FIXED_OP | ((slot as u64 + 1) << LANE_SHIFT)
}

/// The lane slot a fixed operation's `user_data` names, `None` for the operation's own.
fn lane_slot(ud: u64) -> Option<usize> {
    let tag = (ud >> LANE_SHIFT) & LANE_MASK;
    tag.checked_sub(1).map(|slot| slot as usize)
}

/// `opcode::UringCmd80` has no `len` setter, and REGISTER needs `len == 2` (the iovec count).
fn set_sqe_len(sqe: squeue::Entry128, len: u32) -> squeue::Entry128 {
    // SAFETY: Entry128 is repr(C), 128 bytes, and every bit pattern of its integer fields is
    // valid, so a round trip through a byte array to patch one field is sound.
    let mut raw: [u8; 128] = unsafe { std::mem::transmute(sqe) };
    raw[SQE_LEN_OFFSET..SQE_LEN_OFFSET + 4].copy_from_slice(&len.to_ne_bytes());
    // SAFETY: as above.
    unsafe { std::mem::transmute(raw) }
}

/// A setup command's CQE result as an error naming the command.
fn check_setup(res: i32, what: &str, qid: u16) -> io::Result<()> {
    match res {
        0 => Ok(()),
        r if r < 0 => {
            let err = io::Error::from_raw_os_error(-r);
            Err(io::Error::new(
                err.kind(),
                format!("io_uring: {what} for qid {qid} failed ({err})"),
            ))
        }
        r => Err(io::Error::other(format!(
            "io_uring: {what} for qid {qid} returned {r}"
        ))),
    }
}

/// What to do about a failed buffer registration. The pinning counts against
/// `RLIMIT_MEMLOCK`, per user across processes, and the kernel gives `ENOMEM` past it (a
/// zero limit included). `EPERM` gets the same advice, as a refusal to pin; other errors
/// are not about the limit.
///
/// `option` names what to turn off for an error that is not about pinning. Only pools pin, so
/// the locked-memory advice names `io_uring_register_bufpool` alone: a table's empty zero-copy
/// slots never count against the limit.
fn registration_hint(err: &io::Error, pools: bool, option: &str) -> String {
    if !pools || !matches!(err.raw_os_error(), Some(libc::ENOMEM | libc::EPERM)) {
        return format!("the kernel refused the buffer table; turn off {option}");
    }
    let limit = match nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_MEMLOCK) {
        Ok((soft, _)) if soft == nix::sys::resource::RLIM_INFINITY => "unlimited".to_owned(),
        Ok((soft, _)) => format!("{soft} bytes"),
        Err(errno) => format!("unknown ({errno})"),
    };
    format!(
        "the pinned pages exceed the locked-memory limit or the memory available: \
         RLIMIT_MEMLOCK is {limit}, shared by all of the user's processes; raise it \
         (ulimit -l, LimitMEMLOCK=), grant CAP_IPC_LOCK, lower max_write or \
         io_uring_bufpool_buffers, or turn off io_uring_register_bufpool"
    )
}

/// `io_uring_enter` errors that mean the ring itself is unusable, as opposed to one SQE.
fn is_ring_failure(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EBADF | libc::ENXIO | libc::EFAULT)
    )
}

impl Ring {
    /// Reserves the buffers and the wake eventfd for `depth` entries on each of `qids`, with a
    /// payload buffer of `buf` bytes (rounded up to a page) per entry.
    pub(crate) fn new(
        index: usize,
        mounted: bool,
        device: Arc<DevFuse>,
        qids: &[u16],
        depth: u32,
        buf: usize,
    ) -> io::Result<Arc<Ring>> {
        qids.len()
            .checked_mul(depth as usize)
            .filter(|n| *n > 0 && u32::try_from(*n).is_ok())
            .ok_or_else(|| io::Error::other("io_uring: invalid entry count"))?;
        let mem = RingMemory::new(qids.len(), depth as usize, buf)?;
        let wake = EventFd::from_value_and_flags(0, EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK)
            .map_err(|err| io::Error::other(format!("creating the wake eventfd failed ({err})")))?;
        // Every queue of a ring may need a buffer-table slot, and slots are u16
        let slots = (0..qids.len())
            .map(u16::try_from)
            .collect::<Result<Vec<u16>, _>>()
            .map_err(|_| io::Error::other("io_uring: more queues than buffer-table slots"))?;
        let entries = slots
            .into_iter()
            .zip(qids)
            .flat_map(|(slot, &qid)| std::iter::repeat_n((slot, qid), depth as usize))
            .enumerate()
            .map(|(idx, (slot, qid))| {
                let header = libc::iovec {
                    iov_base: mem.header(idx).as_ptr().cast(),
                    iov_len: HEADER_SZ,
                };
                let own = PayloadBuf::new(mem.payload(idx), mem.buf_size());
                let iov = EntryIov {
                    own: [
                        header,
                        libc::iovec {
                            iov_base: own.ptr().as_ptr().cast(),
                            iov_len: own.cap(),
                        },
                    ],
                    pooled: [
                        header,
                        libc::iovec {
                            iov_base: ptr::null_mut(),
                            iov_len: 0,
                        },
                    ],
                };
                RingEntry {
                    idx: idx as u32,
                    qid,
                    slot,
                    header: EntryPtr(mem.header(idx)),
                    own,
                    block: EntryPtr(mem.queue_block(idx)),
                    iov,
                    state: Mutex::new(EntryState::Dead),
                    pool_buf: AtomicU32::new(NO_BUF),
                }
            })
            .collect::<Box<[RingEntry]>>();
        let held = entries.iter().map(|_| AtomicBool::new(false)).collect();
        Ok(Arc::new(Ring {
            index,
            mounted,
            device,
            ring_thread: OnceLock::new(),
            wake,
            woken: Mutex::default(),
            live: Mutex::new(Live {
                in_kernel: 0,
                outstanding: 0,
                pending: Vec::new(),
                conn_dead: false,
                fatal: None,
                shutdown: false,
                abandon: false,
                exited: false,
            }),
            entries,
            payloads: OnceLock::new(),
            pools_registered: AtomicBool::new(false),
            zero_copy_slots: AtomicBool::new(false),
            idle_release: OnceLock::new(),
            resident: OnceLock::new(),
            held,
            zero_copy: OnceLock::new(),
            policy_for_zero_copy: OnceLock::new(),
            queues: qids.len(),
            mem: ManuallyDrop::new(mem),
            #[cfg(test)]
            hooks: test::RingHooks::default(),
            #[cfg(any(test, feature = "test-hooks"))]
            refuse: OnceLock::new(),
        }))
    }

    /// How many entries the ring registers: its queues' depth each.
    pub(crate) fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Test-only: has the kernel refuse entry `idx`'s REGISTER. Its SQE names one iovec
    /// instead of two, which REGISTER refuses with `EINVAL` (`fuse_uring_get_iovec_from_sqe`),
    /// on the path a refused allocation takes too: the kernel then turns io_uring off for the
    /// connection.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn refuse_register_of(&self, idx: u32) {
        let _ = self.refuse.set(idx);
    }

    /// How the queues of this ring receive payloads; per entry until setup decides.
    pub(crate) fn payloads(&self) -> Payloads {
        self.payloads.get().copied().unwrap_or(Payloads::PerEntry)
    }

    /// Bytes of one payload buffer: a pool queue's buffers must be exactly the kernel's
    /// payload size.
    pub(crate) fn buf_size(&self) -> usize {
        self.mem.buf_size()
    }

    /// Where entry `e`'s next fetch finds its payload buffer.
    fn payload_source(&self, e: &RingEntry) -> PayloadSource {
        match self.payloads() {
            Payloads::PerEntry => PayloadSource::Own(e.own),
            Payloads::Pool {
                nr_bufs, zero_copy, ..
            } => PayloadSource::Pool(Pool {
                base: e.block.0,
                buf: self.mem.buf_size(),
                nr_bufs,
                zero_copy,
            }),
        }
    }

    /// Resident pages of queue `qid`'s pool buffers from `from` on, and how many of them
    /// `release_spent` gave back in all.
    #[cfg(test)]
    pub(crate) fn pool_pages_from(&self, qid: u16, from: u32) -> (usize, usize) {
        let released = self.hooks.released.load(Ordering::Relaxed);
        let Some(first) = self.entries.iter().position(|e| e.qid == qid) else {
            return (0, released);
        };
        let depth = self.entries.len() / self.queues;
        let bufs = first + from as usize..first + depth;
        (self.mem.resident_pages(bufs), released)
    }

    /// How many `fill` replies were written straight into an entry.
    #[cfg(test)]
    pub(crate) fn direct_fills(&self) -> usize {
        self.hooks
            .direct_fills
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Address space reserved for the entry buffers.
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.mem.len()
    }

    /// Tells the ring thread to leave once nothing is pending in the kernel, even while
    /// requests are still held by userspace; call after the connection ended.
    pub(crate) fn shutdown(&self) {
        self.live.lock().shutdown = true;
        if let Err(err) = self.wake.write(1) {
            error!("io_uring: eventfd write failed: {err}");
        }
    }

    /// Makes a thread still waiting for its handler return, as a dropped `from_fd` session's
    /// does, instead of serving until the connection ends. For a session that failed to start,
    /// mounted or not: a caller blocked in the mount keeps its unmount from ending the
    /// connection, so the registered commands must be cancelled for it to abort.
    pub(crate) fn abandon(&self) {
        self.live.lock().abandon = true;
    }

    /// For a session that falls back to `/dev/fuse` because the kernel refused a REGISTER
    /// before every queue had an entry: the kernel routes no request to the queues of a
    /// connection that never went live (`fuse_uring_ready`), and none of its entries can make
    /// it live after the refusal (Linux 7.3 refuses every later command; the rings submit no
    /// more REGISTERs), so no registered entry is ever handed a request or has its buffers
    /// written. They are cancelled when the ring's fd closes, and the mapping may go before.
    pub(crate) fn forget_unlive_registrations(&self) {
        self.live.lock().in_kernel = 0;
    }

    /// Slot `queues + idx` of the ring's buffer table, after the pools' slots, where the
    /// kernel registers the pages of entry `idx`'s zero-copied requests. Below the table size,
    /// which `RingSet::new` checked.
    fn zero_copy_slot(&self, e: &RingEntry) -> u16 {
        (self.queues + e.idx as usize) as u16
    }

    /// The route policy, on an adaptive zero-copy ring.
    fn policy(&self) -> Option<&Arc<Policy>> {
        Some(&self.zero_copy.get()?.adaptive.as_ref()?.policy)
    }

    /// Entry `e`'s pipe on an adaptive zero-copy ring, made on first use; `None` when it
    /// cannot be (the pipe size is refused without `CAP_SYS_RESOURCE`, say), logged once.
    fn entry_pipe(&self, e: &RingEntry) -> Option<&EntryPipe> {
        let adaptive = self.zero_copy.get()?.adaptive.as_ref()?;
        let idx = usize::try_from(e.idx).ok()?;
        adaptive
            .pipes
            .get(idx)?
            .get_or_init(|| self.new_entry_pipe(&adaptive.policy, idx, adaptive.pipe_bytes))
            .as_ref()
    }

    /// A pipe of `bytes` for an entry, `None` when it cannot be made or the session's pipes
    /// would exceed the ring's share of descriptors (`Policy::pipes_per_ring`); the session's
    /// first such entry is logged.
    fn new_entry_pipe(&self, policy: &Policy, idx: usize, bytes: usize) -> Option<EntryPipe> {
        let made = if self.pipe_rank(idx) < policy.pipes_per_ring() {
            EntryPipe::new(bytes)
        } else {
            Err(io::Error::other(
                "the ring's share of the entry pipes, a quarter of RLIMIT_NOFILE split evenly \
                 over the rings, is used up",
            ))
        };
        match made {
            Ok(pipe) => Some(pipe),
            Err(err) => {
                if policy.first_without_pipe() {
                    warn!(
                        "io_uring: no pipe of {bytes} bytes for an entry of ring {} ({err}); \
                         zero-copied requests of entries without one take the direct route \
                         (logged once)",
                        self.index
                    );
                }
                None
            }
        }
    }

    /// Entry `idx`'s place in its ring's order for pipes: the first entry of every queue, then
    /// the second of every queue, and so on. Entries are laid out queue by queue, so with too
    /// few pipes for all a share taken in that order would leave the last queues, which serve
    /// the highest CPUs, with none.
    fn pipe_rank(&self, idx: usize) -> usize {
        let queues = self.queues.max(1);
        let depth = (self.entries.len() / queues).max(1);
        (idx % depth) * queues + idx / depth
    }

    /// Slots of a zero-copy ring's buffer table: one per queue for its pool, registered or
    /// empty, then one per entry.
    fn zero_copy_table_len(&self) -> usize {
        self.queues + self.entries.len()
    }

    /// The buffer-table slot that REGISTER and COMMIT_AND_FETCH of `e` must name: the kernel
    /// imports a registered pool's payloads through the command's fixed buffer and refuses a
    /// command without it (`fuse_uring_cmd_index_ok`).
    fn pool_index(&self, e: &RingEntry) -> Option<u16> {
        match self.payloads() {
            Payloads::Pool {
                registered: true, ..
            } => Some(e.slot),
            Payloads::Pool { .. } | Payloads::PerEntry => None,
        }
    }

    fn register_sqe(&self, e: &RingEntry) -> squeue::Entry128 {
        let (iov, arg) = match self.payloads() {
            Payloads::PerEntry => (&e.iov.own, abi::fuse_uring_cmd_arg::NONE),
            Payloads::Pool {
                zero_copy: false, ..
            } => (&e.iov.pooled, abi::fuse_uring_cmd_arg::NONE),
            Payloads::Pool {
                zero_copy: true, ..
            } => (
                &e.iov.pooled,
                abi::fuse_uring_cmd_arg::ent_zero_copy_buf_index(self.zero_copy_slot(e)),
            ),
        };
        let sqe = opcode::UringCmd80::new(
            types::Fd(self.device.as_raw_fd()),
            abi::fuse_uring_cmd::FUSE_IO_URING_CMD_REGISTER as u32,
        )
        .cmd(cmd_bytes(e.qid, 0, arg))
        .addr(Some(iov.as_ptr() as u64))
        .buf_index(self.pool_index(e))
        .build()
        .user_data(user_data(e.qid, e.idx));
        #[cfg(any(test, feature = "test-hooks"))]
        if self.refuse.get() == Some(&e.idx) {
            warn!(
                "io_uring: test hook: having the kernel refuse the REGISTER of ring {} entry {} \
                 (queue {})",
                self.index, e.idx, e.qid
            );
            return set_sqe_len(sqe, 1);
        }
        set_sqe_len(sqe, 2)
    }

    fn commit_sqe(&self, e: &RingEntry, commit_id: u64) -> squeue::Entry128 {
        opcode::UringCmd80::new(
            types::Fd(self.device.as_raw_fd()),
            abi::fuse_uring_cmd::FUSE_IO_URING_CMD_COMMIT_AND_FETCH as u32,
        )
        .cmd(cmd_bytes(e.qid, commit_id, abi::fuse_uring_cmd_arg::NONE))
        .buf_index(self.pool_index(e))
        .build()
        .user_data(user_data(e.qid, e.idx))
    }

    fn add_queue_sqe(&self, qid: u16, zero_copy: bool) -> squeue::Entry128 {
        let mut cmd = cmd_bytes(qid, 0, abi::fuse_uring_cmd_arg::NONE);
        if zero_copy {
            cmd[..size_of::<u64>()].copy_from_slice(&abi::FUSE_URING_ZERO_COPY.to_ne_bytes());
        }
        opcode::UringCmd80::new(
            types::Fd(self.device.as_raw_fd()),
            abi::fuse_uring_cmd::FUSE_IO_URING_CMD_ADD_QUEUE as u32,
        )
        .cmd(cmd)
        .build()
        .user_data(SETUP)
    }

    /// The `READ_FIXED` or `WRITE_FIXED` of what is left of `op` on entry `e`'s slot. A kernel
    /// buffer's addresses are byte offsets into the registered pages (`io_import_kbuf`).
    fn op_sqe(&self, e: &RingEntry, op: &FixedOp) -> io::Result<squeue::Entry128> {
        let pipe = || {
            self.entry_pipe(e)
                .ok_or_else(|| io::Error::other("a pipe route without the entry's pipe"))
        };
        let fd: RawFd = match &op.file {
            OpFile::File(file) | OpFile::TryInline(file) => file.as_fd().as_raw_fd(),
            OpFile::Bounce => self
                .zero_copy
                .get()
                .ok_or_else(|| io::Error::other("a bounce on a ring without zero-copy"))?
                .bounce
                .file
                .as_raw_fd(),
            OpFile::PipeTo(_) => pipe()?.write.as_raw_fd(),
            OpFile::PipeFrom => pipe()?.read.as_raw_fd(),
        };
        // A pipe has no offset; the file's is the splice's
        let offset = match op.file {
            OpFile::PipeTo(_) | OpFile::PipeFrom => 0,
            _ => op
                .offset
                .checked_add(u64::from(op.done))
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?,
        };
        let addr = u64::from(op.done);
        #[cfg(test)]
        let addr = addr + self.hooks.slot_base.load(Ordering::SeqCst);
        let (len, slot) = (op.len - op.done, self.zero_copy_slot(e));
        let rw_flags = match op.file {
            OpFile::TryInline(_) => libc::RWF_NOWAIT,
            _ => 0,
        };
        let sqe = if op.writes() {
            opcode::WriteFixed::new(types::Fd(fd), addr as *const u8, len, slot)
                .offset(offset)
                .rw_flags(rw_flags)
                .build()
        } else {
            opcode::ReadFixed::new(types::Fd(fd), addr as *mut u8, len, slot)
                .offset(offset)
                .rw_flags(rw_flags)
                .build()
        };
        Ok(sqe.user_data(user_data(e.qid, e.idx) | FIXED_OP).into())
    }

    /// `ADD_BUFPOOL` of `e`'s queue's pool, the first `nr_bufs` buffers of its queue block.
    /// The pool's length is a `u32`, which `RingSet::new` sized `nr_bufs` for. A `registered`
    /// pool is the fixed buffer at the queue's slot, and the kernel takes the slot from this
    /// command (the `IORING_URING_CMD_FIXED` flag and `buf_index`) for good.
    fn add_bufpool_sqe(
        &self,
        e: &RingEntry,
        nr_bufs: u32,
        registered: bool,
    ) -> io::Result<squeue::Entry128> {
        let len = self.pool_len(nr_bufs)?;
        let arg = abi::fuse_uring_cmd_arg::bufpool(e.block.0.as_ptr() as u64, len);
        Ok(opcode::UringCmd80::new(
            types::Fd(self.device.as_raw_fd()),
            abi::fuse_uring_cmd::FUSE_IO_URING_CMD_ADD_BUFPOOL as u32,
        )
        .cmd(cmd_bytes(e.qid, 0, arg))
        .buf_index(registered.then_some(e.slot))
        .build()
        .user_data(SETUP))
    }

    /// Bytes of a pool of `nr_bufs` buffers, which must fit the `u32` of `ADD_BUFPOOL`.
    fn pool_len(&self, nr_bufs: u32) -> io::Result<u32> {
        (nr_bufs as usize)
            .checked_mul(self.mem.buf_size())
            .and_then(|len| u32::try_from(len).ok())
            .ok_or_else(|| {
                io::Error::other(format!(
                    "a pool of {nr_bufs} buffers of {} bytes exceeds 4 GiB",
                    self.mem.buf_size()
                ))
            })
    }

    /// Registers the ring's buffer table in one all-or-nothing call, before the ring is
    /// enabled (so on any thread). Slot `k < queues` holds queue `k`'s pool of `nr_bufs`
    /// buffers when `pools` is `Some(nr_bufs)`, and is empty otherwise; with `zero_copy` an
    /// empty slot per entry follows (`zero_copy_slot`), where the kernel registers zero-copied
    /// requests' pages. The kernel pins the pools' pages for as long as the io_uring exists, so
    /// the error names `RLIMIT_MEMLOCK`, which the pinning counts against for a process without
    /// `CAP_IPC_LOCK`; empty slots pin nothing.
    /// Returns the bytes pinned. A refusal keeps the kernel's errno for the INIT reply.
    pub(crate) fn register_buffer_table(
        &self,
        io: &mut RingIo,
        pools: Option<u32>,
        zero_copy: bool,
    ) -> Result<usize, NewError> {
        let len = match pools {
            Some(nr_bufs) => self.pool_len(nr_bufs).map_err(NewError::refused)? as usize,
            None => 0,
        };
        let empty = libc::iovec {
            iov_base: ptr::null_mut(),
            iov_len: 0,
        };
        let mut table: Vec<libc::iovec> = self
            .entries
            .chunk_by(|a, b| a.qid == b.qid)
            .map(|queue| match pools {
                Some(_) => libc::iovec {
                    iov_base: queue[0].block.0.as_ptr().cast(),
                    iov_len: len,
                },
                None => empty,
            })
            .collect();
        let queues = table.len();
        if zero_copy {
            table.resize(self.zero_copy_table_len(), empty);
        }
        let bytes = if pools.is_some() { queues * len } else { 0 };
        io.register_table(&table).map_err(|err| {
            let (what, option) = match (pools.is_some(), zero_copy) {
                (true, false) => (
                    format!("{queues} buffer pools ({bytes} bytes, pinned)"),
                    "io_uring_register_bufpool",
                ),
                (true, true) => (
                    format!(
                        "{queues} buffer pools ({bytes} bytes, pinned) and {} zero-copy slots",
                        table.len() - queues
                    ),
                    "io_uring_register_bufpool or io_uring_zero_copy",
                ),
                (false, _) => (
                    format!("{} zero-copy slots", table.len() - queues),
                    "io_uring_zero_copy",
                ),
            };
            NewError::Refused {
                errno: crate::Errno::of_io_error(&err).code(),
                err: io::Error::new(
                    err.kind(),
                    format!(
                        "io_uring: registering ring {}'s {what} failed ({err}); {}",
                        self.index,
                        registration_hint(&err, pools.is_some(), option)
                    ),
                ),
            }
        })?;
        self.pools_registered
            .store(pools.is_some(), Ordering::Release);
        self.zero_copy_slots.store(zero_copy, Ordering::Release);
        Ok(bytes)
    }

    /// Whether the ring's table has its zero-copy slots.
    #[cfg(test)]
    pub(crate) fn zero_copy_slots_registered(&self) -> bool {
        self.zero_copy_slots.load(Ordering::Acquire)
    }

    /// `register_buffer_table` with the pools alone.
    #[cfg(test)]
    pub(crate) fn register_pools(&self, io: &mut RingIo, nr_bufs: u32) -> Result<usize, NewError> {
        self.register_buffer_table(io, Some(nr_bufs), false)
    }

    fn wake_sqe(&self) -> squeue::Entry128 {
        opcode::PollAdd::new(types::Fd(self.wake.as_raw_fd()), libc::POLLIN as u32)
            .multi(true)
            .build()
            .user_data(WAKE)
            .into()
    }

    /// Body of `fuser-ring-{r}`. `go` is released once the INIT reply was written and says
    /// how to set the queues up, `registered` reports the payloads and the REGISTER submit
    /// result back, `handler_rx` delivers the handler once the session runs.
    pub(crate) fn thread_main(
        self: Arc<Ring>,
        mut io: RingIo,
        go: mpsc::Receiver<Setup>,
        registered: mpsc::Sender<Result<Payloads, SetupError>>,
        handler_rx: mpsc::Receiver<Box<dyn FetchHandler>>,
    ) -> io::Result<()> {
        self.ring_thread.set(thread::current().id()).ok();
        let Ok(setup) = go.recv() else {
            // Nothing was registered, so `in_kernel` is 0 and `Drop` unmaps
            return Ok(());
        };
        let reg = io
            .enable()
            .and_then(|()| self.set_up(&mut io, setup))
            .map_err(SetupError::Failed)
            .and_then(|payloads| {
                self.register_all(&mut io)?;
                Ok(payloads)
            });
        let ok = reg.is_ok();
        let _ = registered.send(reg);
        if !ok {
            // The session fails and its unmount completes whatever earlier batches submitted
            return Ok(());
        }
        debug!(
            "io_uring: ring {} registered {} entries",
            self.index,
            self.entries.len()
        );
        // Early fetches are deferred task work until the first io_uring_enter in `serve`
        let mut handler: Box<dyn FetchHandler> = match handler_rx.recv() {
            Ok(h) => h,
            Err(_) if self.live.lock().abandon => {
                debug!(
                    "io_uring: ring {} abandoning {} registered commands; the session failed \
                     to start",
                    self.index,
                    self.live.lock().in_kernel
                );
                return Ok(());
            }
            Err(_) if self.mounted => {
                error!(
                    "io_uring: ring {} serving EIO until the connection ends; the session was \
                     dropped before it was run",
                    self.index
                );
                Box::new(|c: RingCommit, _: SplitRequest<'_>| c.commit_errno(Errno::EIO))
            }
            Err(_) => {
                // Returning closes the ring fd, which cancels the commands and releases their
                // /dev/fuse references so the connection aborts as it does without a ring
                error!(
                    "io_uring: ring {} abandoning {} registered commands; the from_fd session \
                     was dropped before it was run",
                    self.index,
                    self.live.lock().in_kernel
                );
                return Ok(());
            }
        };
        debug!("io_uring: ring {} serving", self.index);
        let outcome = self.serve(&mut io, &mut *handler);
        let mut live = self.live.lock();
        debug!(
            "io_uring: ring {} exited, in_kernel={} outstanding={}",
            self.index, live.in_kernel, live.outstanding
        );
        match outcome {
            Err(e) => Err(e),
            Ok(()) => live.fatal.take().map_or(Ok(()), Err),
        }
    }

    /// Creates the ring's queues with their pools when `setup` asks for pools, and fixes the
    /// ring's payloads. A queue that exists may not get a pool any more, and a kernel that
    /// has pools refuses `ADD_QUEUE` only for a reason REGISTER would fail on too, so any
    /// failure but the probe's `EINVAL` is the session's.
    ///
    /// The pools are registered when `register_buffer_table` ran; ring 0's decision must agree,
    /// and zero-copy needs the table's zero-copy slots. The probe falls back to plain pools
    /// when the first zero-copy `ADD_QUEUE` is refused (`EPERM` without `CAP_SYS_ADMIN`),
    /// which leaves no queue behind, and keeps the table: its zero-copy slots stay empty.
    /// Later failures are the session's, as above.
    fn set_up(&self, io: &mut RingIo, setup: Setup) -> io::Result<Payloads> {
        let registered = self.pools_registered.load(Ordering::Acquire);
        let slots = self.zero_copy_slots.load(Ordering::Acquire);
        let (nr_bufs, mut zero_copy, probe) = match setup {
            Setup::Use(Payloads::PerEntry) => {
                self.drop_table(io);
                return Ok(self.fix_payloads(Payloads::PerEntry));
            }
            Setup::Use(Payloads::Pool {
                nr_bufs,
                registered: decided,
                zero_copy,
            }) if decided == registered && (slots || !zero_copy) => (nr_bufs, zero_copy, false),
            Setup::Use(payloads) => {
                return Err(io::Error::other(format!(
                    "io_uring: ring {} has registered={registered} pools and zero-copy \
                     slots={slots}, ring 0 set up {payloads:?}",
                    self.index
                )));
            }
            Setup::Probe { nr_bufs, zero_copy } => (nr_bufs, zero_copy && slots, true),
        };
        let mut bounce = None;
        if zero_copy {
            match self.set_up_zero_copy() {
                Ok(b) => bounce = Some(b),
                Err(err) if probe => {
                    warn!("io_uring: zero-copy is unavailable ({err}); using buffer pools");
                    zero_copy = false;
                }
                Err(err) => return Err(err),
            }
        }
        // Entries are numbered queue by queue
        for (n, queue) in self.entries.chunk_by(|a, b| a.qid == b.qid).enumerate() {
            let e = &queue[0];
            let mut res = self.setup_command(io, &self.add_queue_sqe(e.qid, zero_copy))?;
            if probe && n == 0 && zero_copy && matches!(-res, libc::EPERM | libc::EINVAL) {
                let why = if res == -libc::EPERM {
                    "needs CAP_SYS_ADMIN"
                } else {
                    "is refused by the kernel"
                };
                warn!("io_uring: zero-copy {why}; using buffer pools");
                zero_copy = false;
                bounce = None;
                // The table stays: its pool slots may be in use, its zero-copy slots pin nothing
                res = self.setup_command(io, &self.add_queue_sqe(e.qid, false))?;
            }
            if probe && n == 0 && res == -libc::EINVAL {
                debug!(
                    "io_uring: ring {} has no ADD_QUEUE (EINVAL); using a payload buffer per \
                     entry",
                    self.index
                );
                self.drop_table(io);
                return Ok(self.fix_payloads(Payloads::PerEntry));
            }
            check_setup(res, "ADD_QUEUE", e.qid)?;
            let res = self.setup_command(io, &self.add_bufpool_sqe(e, nr_bufs, registered)?)?;
            check_setup(res, "ADD_BUFPOOL", e.qid)?;
        }
        if let Some(bounce) = bounce {
            // Every entry's pipe now: one made on first use is an outlier in the crossover's
            // first costs
            let pipe_bytes = largest_request(self.mem.buf_size());
            let adaptive = self.policy_for_zero_copy.get().map(|policy| Adaptive {
                policy: Arc::clone(policy),
                pipe_bytes,
                pipes: (0..self.entries.len())
                    .map(|idx| OnceLock::from(self.new_entry_pipe(policy, idx, pipe_bytes)))
                    .collect(),
            });
            self.zero_copy
                .set(ZeroCopyRing {
                    bounce,
                    bounced: AtomicBool::new(false),
                    bounced_writes: AtomicBool::new(false),
                    adaptive,
                })
                .map_err(|_| io::Error::other("io_uring: zero-copy set up twice"))?;
        }
        Ok(self.fix_payloads(Payloads::Pool {
            nr_bufs,
            registered,
            zero_copy,
        }))
    }

    /// The bounce file of a zero-copy ring; its buffer table was registered before INIT.
    fn set_up_zero_copy(&self) -> io::Result<Bounce> {
        Bounce::new(self.entries.len(), self.mem.buf_size())
    }

    /// Unpins registered pools, and drops the zero-copy slots, that per-entry queues will not
    /// use. Best effort: a table left in place only costs the pinned memory.
    fn drop_table(&self, io: &mut RingIo) {
        let slots = self.zero_copy_slots.swap(false, Ordering::AcqRel);
        if self.pools_registered.swap(false, Ordering::AcqRel) || slots {
            if let Err(err) = io.unregister_table() {
                warn!(
                    "io_uring: ring {} keeps its unused pools pinned ({err})",
                    self.index
                );
            }
        }
    }

    fn fix_payloads(&self, payloads: Payloads) -> Payloads {
        *self.payloads.get_or_init(|| payloads)
    }

    /// `RingIo::run_setup`, retrying `-EAGAIN` and `-EINTR`.
    fn setup_command(&self, io: &mut RingIo, sqe: &squeue::Entry128) -> io::Result<i32> {
        let mut tries = 0;
        loop {
            let res = io.run_setup(sqe)?;
            if (res == -libc::EAGAIN || res == -libc::EINTR) && tries < SETUP_RETRIES {
                tries += 1;
                thread::sleep(std::time::Duration::from_millis(1));
                continue;
            }
            return Ok(res);
        }
    }

    /// Registers the entries queue by queue, one REGISTER per submit, then arms the eventfd
    /// poll. Stops at the first REGISTER the kernel refuses, which it reports at once
    /// (`register_refusal`), so that none after it reaches the kernel: Linux 7.0 would still
    /// take one, and with it could make the connection live after the refusal.
    fn register_all(&self, io: &mut RingIo) -> Result<(), SetupError> {
        let depth = self.entries.len() / self.queues.max(1);
        for e in &self.entries {
            *e.state.lock() = EntryState::InKernel { last: 0 };
            self.live.lock().in_kernel += 1;
            io.push_or_submit(&self.register_sqe(e))
                .and_then(|()| io.submit())
                .map_err(SetupError::Failed)?;
            if let Some(res) = io.register_refusal(user_data(e.qid, e.idx)) {
                *e.state.lock() = EntryState::Dead;
                self.live.lock().in_kernel -= 1;
                return Err(SetupError::Refused {
                    idx: e.idx,
                    qid: e.qid,
                    entry: e.idx % depth as u32,
                    err: io::Error::from_raw_os_error(-res),
                });
            }
        }
        self.arm_wake(io)
            .and_then(|()| io.submit())
            .map_err(SetupError::Failed)?;
        Ok(())
    }

    fn arm_wake(&self, io: &mut RingIo) -> io::Result<()> {
        io.push_or_submit(&self.wake_sqe())
    }

    fn drain_eventfd(&self) {
        match self.wake.read() {
            Ok(_) | Err(nix::errno::Errno::EAGAIN) => {}
            Err(err) => debug!("io_uring: ring {} eventfd read failed: {err}", self.index),
        }
    }

    /// Pushes the COMMIT_AND_FETCH of every `Pending` entry and the fixed read of every
    /// queued `Io` one, until none is left. `Err` only for a ring-level failure; a per-entry
    /// failure retires the entry, or answers its read, and continues.
    ///
    /// Under the lock that finds `pending` empty it also decides whether the ring is done (see
    /// `serve`), so a pass of `serve` takes `live` once: `Drained` has set `live.exited`.
    fn flush_pending(&self, io: &mut RingIo) -> io::Result<Flushed> {
        #[cfg(test)]
        self.hooks.inject(io)?;
        let mut batch = std::mem::take(&mut io.batch);
        loop {
            {
                let mut live = self.live.lock();
                // The emptied batch goes back as `pending`, its capacity with it
                std::mem::swap(&mut live.pending, &mut batch);
                if batch.is_empty() {
                    io.batch = batch;
                    let drained = live.conn_dead
                        || live.shutdown
                        || (live.fatal.is_some() && live.outstanding == 0);
                    if live.in_kernel == 0 && drained {
                        live.exited = true;
                        return Ok(Flushed::Drained);
                    }
                    let quiet = live.outstanding == 0 && live.in_kernel == self.entries.len();
                    return Ok(Flushed::Serving { quiet });
                }
            }
            for idx in batch.drain(..) {
                self.flush_one(io, idx)?;
            }
        }
    }

    fn flush_one(&self, io: &mut RingIo, idx: u32) -> io::Result<()> {
        let e = &self.entries[idx as usize];
        let commit_id = {
            let mut state = e.state.lock();
            match &mut *state {
                EntryState::Pending { commit_id } => {
                    let commit_id = *commit_id;
                    *state = EntryState::InKernel { last: commit_id };
                    commit_id
                }
                EntryState::Io {
                    commit_id,
                    op,
                    pushed: pushed @ false,
                } => {
                    let commit_id = *commit_id;
                    let sqe = self.op_sqe(e, op);
                    *pushed = true;
                    drop(state);
                    self.push_op(io, e, commit_id, sqe)?;
                    return self.push_lanes(io, e);
                }
                other => panic!(
                    "io_uring: entry {idx} queued in pending is {other:?}; every queued index is \
                     Pending or an unpushed Io (the ring thread stops; the mapping is leaked if \
                     any command is still counted)"
                ),
            }
        };
        if let Err(err) = io.push_or_submit(&self.commit_sqe(e, commit_id)) {
            if is_ring_failure(&err) {
                return Err(err);
            }
            error!(
                "io_uring: could not submit commit for unique {commit_id} on qid {}: {err}; the \
                 kernel request will not complete",
                e.qid
            );
            self.retire(e, Some(err));
            return Ok(());
        }
        self.spend(io, e);
        #[cfg(test)]
        self.hooks.flushed(idx);
        Ok(())
    }

    /// Pushes a fixed operation of entry `e`, which is `Io` and marked pushed. One that cannot
    /// be pushed is answered with what moved so far, or `EIO`.
    fn push_op(
        &self,
        io: &mut RingIo,
        e: &RingEntry,
        commit_id: u64,
        sqe: io::Result<squeue::Entry128>,
    ) -> io::Result<()> {
        #[cfg(test)]
        if let Ok(sqe) = &sqe {
            self.hooks.op_sqes.lock().push(test::sqe_bytes(sqe.clone()));
        }
        let err = match sqe.and_then(|sqe| io.push_or_submit(&sqe)) {
            Ok(()) => {
                #[cfg(test)]
                self.hooks.event(e.idx, test::Event::OpPushed);
                return Ok(());
            }
            Err(err) if is_ring_failure(&err) => return Err(err),
            Err(err) => err,
        };
        error!(
            "io_uring: could not submit the zero-copy operation for unique {commit_id} on qid \
             {}: {err}",
            e.qid
        );
        let (outcome, then) = match &mut *e.state.lock() {
            EntryState::Io { op, .. } => {
                (op.ended(partial_or(op.done, Errno::EIO)), op.then.clone())
            }
            _ => (Some(Err(Errno::EIO)), Then::ReadReply),
        };
        if let Some(outcome) = outcome {
            self.answer_op(e, commit_id, &then, outcome);
        }
        Ok(())
    }

    /// The `READ_FIXED` of what is left of `lane`, in `slot` of entry `e`'s READ.
    fn lane_sqe(&self, e: &RingEntry, slot: usize, lane: &Lane) -> io::Result<squeue::Entry128> {
        let offset = lane
            .extent
            .offset
            .checked_add(u64::from(lane.done))
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        let addr = u64::from(lane.at + lane.done);
        #[cfg(test)]
        let addr = addr + self.hooks.slot_base.load(Ordering::SeqCst);
        let fd = types::Fd(lane.extent.file.as_fd().as_raw_fd());
        let len = lane.extent.len - lane.done;
        let sqe = opcode::ReadFixed::new(fd, addr as *mut u8, len, self.zero_copy_slot(e))
            .offset(offset)
            .build();
        Ok(sqe.user_data(lane_user_data(e.qid, e.idx, slot)).into())
    }

    /// Pushes the read of the lane in `slot` of entry `e`'s READ; one that cannot be pushed
    /// ends the lane failed.
    fn push_lane(
        &self,
        io: &mut RingIo,
        e: &RingEntry,
        slot: usize,
        sqe: io::Result<squeue::Entry128>,
    ) -> io::Result<()> {
        #[cfg(test)]
        if let Ok(sqe) = &sqe {
            self.hooks.op_sqes.lock().push(test::sqe_bytes(sqe.clone()));
        }
        let err = match sqe.and_then(|sqe| io.push_or_submit(&sqe)) {
            Ok(()) => {
                #[cfg(test)]
                self.hooks.event(e.idx, test::Event::OpPushed);
                return Ok(());
            }
            Err(err) if is_ring_failure(&err) => return Err(err),
            Err(err) => err,
        };
        error!(
            "io_uring: could not submit an extent of a zero-copied read on qid {} entry {}: {err}",
            e.qid, e.idx
        );
        if let EntryState::Io { op, .. } = &mut *e.state.lock() {
            op.lanes.end(slot);
        }
        Ok(())
    }

    /// Pushes the lanes of entry `e`'s READ that wait, into the free slots, then answers the
    /// READ if its own read and every lane are done.
    fn push_lanes(&self, io: &mut RingIo, e: &RingEntry) -> io::Result<()> {
        loop {
            let (slot, sqe) = {
                let mut state = e.state.lock();
                let EntryState::Io {
                    op, pushed: true, ..
                } = &mut *state
                else {
                    return Ok(());
                };
                let Some((slot, lane)) = op.lanes.start_next() else {
                    break;
                };
                (slot, self.lane_sqe(e, slot, lane))
            };
            self.push_lane(io, e, slot, sqe)?;
        }
        let (commit_id, outcome, then) = match &*e.state.lock() {
            EntryState::Io {
                commit_id,
                op,
                pushed: true,
            } => (*commit_id, op.lanes.outcome(), op.then.clone()),
            _ => return Ok(()),
        };
        if let Some(outcome) = outcome {
            self.answer_op(e, commit_id, &then, outcome);
        }
        Ok(())
    }

    /// The CQE of the lane in `slot` of entry `e`'s READ: reads on until the extent is done,
    /// its file ends or it fails, then pushes the lanes that wait, or answers after the last.
    fn lane_done(&self, io: &mut RingIo, e: &RingEntry, slot: usize, res: i32) -> io::Result<()> {
        #[cfg(test)]
        self.hooks.event(e.idx, test::Event::OpDone(res));
        let again = {
            let mut state = e.state.lock();
            let EntryState::Io {
                commit_id,
                op,
                pushed: true,
            } = &mut *state
            else {
                error!(
                    "io_uring: extent CQE for qid {} entry {} which is {:?}",
                    e.qid, e.idx, *state
                );
                return Ok(());
            };
            let commit_id = *commit_id;
            let Some(idx) = op.lanes.slots.get(slot).copied().flatten() else {
                error!(
                    "io_uring: CQE for extent slot {slot} of unique {commit_id}, which has none \
                     in flight"
                );
                return Ok(());
            };
            let lane = &mut op.lanes.lanes[idx];
            let ended = match res {
                n if n > 0 => {
                    lane.retries = 0;
                    // The kernel never moves more than asked; a larger count is clamped
                    lane.done = lane
                        .done
                        .saturating_add(n.unsigned_abs())
                        .min(lane.extent.len);
                    lane.done == lane.extent.len
                }
                // The end of the file: the extents after this one are not read
                0 => true,
                r if (r == -libc::EAGAIN || r == -libc::EINTR) && lane.retries < OP_RETRIES => {
                    lane.retries += 1;
                    false
                }
                r => {
                    let errno = Errno::from_i32(-r);
                    debug!("io_uring: an extent of unique {commit_id} failed: {errno:?}");
                    true
                }
            };
            if ended {
                op.lanes.end(slot);
                None
            } else {
                Some(self.lane_sqe(e, slot, lane))
            }
        };
        if let Some(sqe) = again {
            self.push_lane(io, e, slot, sqe)?;
        }
        self.push_lanes(io, e)
    }

    /// The CQE of entry `e`'s fixed operation: moves on until the request's bytes are done, the
    /// file ends or fails, then queues the commit, or dispatches a bounced WRITE through
    /// `handler`.
    fn op_done(
        self: &Arc<Self>,
        io: &mut RingIo,
        e: &RingEntry,
        res: i32,
        handler: &mut dyn FetchHandler,
    ) -> io::Result<()> {
        #[cfg(test)]
        self.hooks.event(e.idx, test::Event::OpDone(res));
        let (step, then) = {
            let mut state = e.state.lock();
            let EntryState::Io {
                commit_id,
                op,
                pushed: true,
            } = &mut *state
            else {
                error!(
                    "io_uring: fixed-operation CQE for qid {} entry {} which is {:?}",
                    e.qid, e.idx, *state
                );
                return Ok(());
            };
            let commit_id = *commit_id;
            let reply = |outcome| OpStep::Reply { commit_id, outcome };
            let spliced = match u32::try_from(res) {
                Ok(n) if n > 0 => self.splice_out(e, op, n),
                _ => SplicedOut::Done,
            };
            let probed = self.refused_inline(e, op, res);
            let again = |op: &FixedOp| match self.op_sqe(e, op) {
                Ok(sqe) => OpStep::Again(sqe),
                Err(_) => reply(partial_or(op.done, Errno::EIO)),
            };
            let step = match (probed, spliced) {
                (Probed::Again, _) | (_, SplicedOut::WriteDirect) => again(op),
                (Probed::Reply(outcome), _) | (_, SplicedOut::Reply(outcome)) => reply(outcome),
                (Probed::Plain, SplicedOut::Done) => match res {
                    n if n > 0 => {
                        op.retries = 0;
                        // The kernel never moves more than asked; a larger count is clamped
                        op.done = op.done.saturating_add(n.unsigned_abs()).min(op.len);
                        if op.done < op.len {
                            match self.op_sqe(e, op) {
                                Ok(sqe) => OpStep::Again(sqe),
                                Err(err) => {
                                    error!(
                                        "io_uring: zero-copy operation for unique {commit_id}: {err}"
                                    );
                                    reply(Ok(op.done))
                                }
                            }
                        } else {
                            reply(Ok(op.done))
                        }
                    }
                    // The end of the file, or a write that made no progress; the extents after a
                    // short one are not read, so the reply is the bytes before the gap
                    0 => reply(Ok(op.done)),
                    r if (r == -libc::EAGAIN || r == -libc::EINTR) && op.retries < OP_RETRIES => {
                        op.retries += 1;
                        match self.op_sqe(e, op) {
                            Ok(sqe) => OpStep::Again(sqe),
                            Err(_) => reply(partial_or(op.done, Errno::EIO)),
                        }
                    }
                    r if r == -libc::EAGAIN || r == -libc::EINTR => {
                        error!(
                            "io_uring: zero-copy operation for unique {commit_id} made no progress in \
                         {OP_RETRIES} retries; replying with what moved"
                        );
                        reply(partial_or(op.done, Errno::EIO))
                    }
                    r => {
                        let errno = Errno::from_i32(-r);
                        debug!(
                            "io_uring: zero-copy operation for unique {commit_id} failed: {errno:?}"
                        );
                        reply(partial_or(op.done, errno))
                    }
                },
            };
            // A READ's reply waits for its lanes
            let step = match step {
                OpStep::Reply { commit_id, outcome } => match op.ended(outcome) {
                    Some(outcome) => OpStep::Reply { commit_id, outcome },
                    None => OpStep::Wait,
                },
                step => step,
            };
            // A bounced WRITE is dispatched only with all of its bytes
            let step = match (step, &op.then) {
                (OpStep::Reply { commit_id, outcome }, Then::Dispatch { payload, request }) => {
                    match outcome {
                        Ok(n) if n == op.len => OpStep::Dispatch {
                            commit_id,
                            payload: *payload,
                            request: Arc::clone(request),
                            len: n,
                        },
                        Ok(n) => {
                            error!(
                                "io_uring: bouncing the zero-copied write for unique {commit_id} moved \
                             {n} of {} bytes; replying EIO",
                                op.len
                            );
                            reply(Err(Errno::EIO))
                        }
                        Err(errno) => reply(Err(errno)),
                    }
                }
                (step, _) => step,
            };
            (step, op.then.clone())
        };
        match step {
            OpStep::Again(sqe) => {
                let commit_id = match &*e.state.lock() {
                    EntryState::Io { commit_id, .. } => *commit_id,
                    _ => return Ok(()),
                };
                self.push_op(io, e, commit_id, Ok(sqe))
            }
            OpStep::Reply { commit_id, outcome } => {
                self.answer_op(e, commit_id, &then, outcome);
                Ok(())
            }
            OpStep::Wait => Ok(()),
            OpStep::Dispatch {
                commit_id,
                payload,
                request,
                len,
            } => {
                self.dispatch_bounced(e, commit_id, payload, &request, len, handler);
                Ok(())
            }
        }
    }

    /// The result of a `TryInline` read, a probe of how its descriptor reads: it becomes a
    /// plain read, and the verdict is recorded (`Policy::read_verdict`). `EAGAIN` (pages not
    /// cached) goes again as a plain read, which io_uring waits for without a worker where the
    /// file can; `EOPNOTSUPP` (no nonblocking reads at all, as on tmpfs) splices the rest into
    /// the entry's pipe, read from there, or without a pipe (or where the file cannot be
    /// spliced) goes again plain.
    fn refused_inline(&self, e: &RingEntry, op: &mut FixedOp, res: i32) -> Probed {
        if !matches!(op.file, OpFile::TryInline(_)) {
            return Probed::Plain;
        }
        let OpFile::TryInline(file) = std::mem::replace(&mut op.file, OpFile::PipeFrom) else {
            return Probed::Plain;
        };
        let refused = res == -libc::EOPNOTSUPP;
        if let Some(policy) = self.policy() {
            let verdict = if refused {
                ReadRoute::Pipe
            } else {
                ReadRoute::Direct
            };
            policy.read_verdict(file.as_fd(), verdict);
        }
        let at = op.offset + u64::from(op.done);
        let want = op.len - op.done;
        let pipe = refused
            .then(|| self.entry_pipe(e))
            .flatten()
            .filter(|pipe| pipe.holds(at, want));
        let Some(pipe) = pipe else {
            op.file = OpFile::File(file);
            return if res == -libc::EAGAIN || refused {
                Probed::Again
            } else {
                Probed::Plain
            };
        };
        match pipe.fill_from(file.as_fd(), at, want) {
            Ok(0) => Probed::Reply(Ok(op.done)),
            Ok(n) => {
                // The pipe holds the rest of the extent, up to where the file ends, and an
                // extent that ends early ends the read
                if n < want {
                    op.lanes.cut = 0;
                }
                op.len = op.done + n;
                Probed::Again
            }
            // Nothing moved: read direct instead, now and from now on, as `read_from` does
            Err(errno) => {
                debug!("io_uring: splicing a zero-copied read failed ({errno:?}); reading direct");
                if let Some(policy) = self.policy() {
                    policy.read_verdict(file.as_fd(), ReadRoute::Direct);
                }
                op.file = OpFile::File(file);
                Probed::Again
            }
        }
    }

    /// On the pipe route of a WRITE, splices the `n` bytes its fixed write just put into the
    /// entry's pipe on into the file, before they count as done; nothing for other operations.
    /// Where the file took none of them (it cannot be spliced into, say) the pipe is emptied and
    /// the operation becomes a fixed write of the same pages to the file.
    fn splice_out(&self, e: &RingEntry, op: &mut FixedOp, n: u32) -> SplicedOut {
        let OpFile::PipeTo(file) = &op.file else {
            return SplicedOut::Done;
        };
        let n = n.min(op.len - op.done);
        let Some(pipe) = self.entry_pipe(e) else {
            return SplicedOut::Reply(partial_or(op.done, Errno::EIO));
        };
        let at = op.offset + u64::from(op.done);
        match pipe.drain_to(file.as_fd(), at, n) {
            Ok(()) => SplicedOut::Done,
            Err((0, errno)) => {
                debug!("io_uring: splicing a zero-copied write failed ({errno:?}); writing direct");
                if let OpFile::PipeTo(file) = std::mem::replace(&mut op.file, OpFile::PipeFrom) {
                    op.file = OpFile::File(file);
                }
                SplicedOut::WriteDirect
            }
            Err((moved, errno)) => {
                op.done += moved;
                SplicedOut::Reply(partial_or(op.done, errno))
            }
        }
    }

    /// Writes the reply of entry `e`'s finished fixed operation and queues its commit; the
    /// operation's file is closed here. Only the ring thread writes an `Io` entry.
    fn answer_op(&self, e: &RingEntry, commit_id: u64, then: &Then, outcome: Result<u32, Errno>) {
        // SAFETY: the entry is `Io` and its operation is not in flight, so the ring thread is
        // its only writer and nothing references its header or its fetch's buffer.
        unsafe {
            match (outcome, then) {
                (Ok(n), Then::ReadReply) => {
                    e.write_header(success_header(commit_id, n).as_bytes(), n);
                }
                (Ok(n), Then::WriteOut(payload) | Then::Dispatch { payload, .. }) => {
                    let out = abi::fuse_write_out {
                        size: n,
                        padding: 0,
                    };
                    let header = success_header(commit_id, size_of::<abi::fuse_write_out>() as u32);
                    e.write_reply(
                        commit_id,
                        *payload,
                        &[
                            IoSlice::new(header.as_bytes()),
                            IoSlice::new(out.as_bytes()),
                        ],
                    );
                }
                (Err(errno), _) => e.write_errno(commit_id, errno),
            }
        }
        let op = {
            let mut state = e.state.lock();
            let op = std::mem::replace(&mut *state, EntryState::Pending { commit_id });
            // Still counted in `in_kernel`, as `Io` was
            self.live.lock().pending.push(e.idx);
            op
        };
        // A pipe route that ended early may have left bytes in the pipe, which the entry's
        // next request must not find
        if let EntryState::Io { op: fixed, .. } = &op {
            // The operation's own bytes: a READ's outcome counts its lanes too
            let whole = fixed.done == fixed.len;
            if !whole && matches!(fixed.file, OpFile::PipeTo(_) | OpFile::PipeFrom) {
                if let Some(pipe) = self.entry_pipe(e) {
                    pipe.discard();
                }
            }
        }
        #[cfg(test)]
        self.hooks.queued(e);
        drop(op);
    }

    /// Dispatches `request`, a zero-copied WRITE as fetched, again, its `len` bytes now in
    /// entry `e`'s bounce region, as a plain WRITE whose reply goes into `payload`, the fetch's
    /// buffer.
    fn dispatch_bounced(
        self: &Arc<Self>,
        e: &RingEntry,
        commit_id: u64,
        payload: PayloadBuf,
        request: &abi::fuse_uring_req_header,
        len: u32,
        handler: &mut dyn FetchHandler,
    ) {
        let Some(zc) = self.zero_copy.get() else {
            return self.answer_op(e, commit_id, &Then::WriteOut(payload), Err(Errno::EIO));
        };
        let (_, at) = zc.bounce.region(e.idx);
        let old = {
            let mut state = e.state.lock();
            let old = std::mem::replace(
                &mut *state,
                EntryState::Dispatching {
                    // The reply goes into the fetch's buffer, which the data is not in
                    direct_ok: true,
                    reply_taken: false,
                    commit_id,
                },
            );
            let mut live = self.live.lock();
            dec(&mut live.in_kernel, e, "in-kernel");
            live.outstanding += 1;
            old
        };
        drop(old);
        {
            // SAFETY: the `WRITE_FIXED` into the region completed, and the entry's region is
            // written by nothing else until the entry's next fetch, after its commit; the slice
            // ends with this block, before the entry is touched again. `len` fits the region,
            // which `copy_to_write` checked.
            let data = unsafe { slice::from_raw_parts(at.as_ptr(), len as usize) };
            let split = SplitRequest {
                in_out: &request.in_out,
                op_in: &request.op_in,
                payload: data,
                zero_copy_write: None,
            };
            let commit = RingCommit {
                ring: Arc::clone(self),
                idx: e.idx,
                commit_id,
                payload,
                zero_copy: None,
            };
            handler.handle(commit, split);
        }
        self.finish_dispatch(e, commit_id, payload);
    }

    /// The command an `InKernel` entry has pending: `Some(0)` for REGISTER, else the
    /// commit id; `None` when the entry is not in the kernel, so its CQE is not ours to count.
    fn last_command(e: &RingEntry) -> Option<u64> {
        match *e.state.lock() {
            EntryState::InKernel { last } => Some(last),
            ref other => {
                error!(
                    "io_uring: CQE for qid {} entry {} which is {other:?}, not in the kernel",
                    e.qid, e.idx
                );
                None
            }
        }
    }

    /// Re-pushes the last command of an entry after `-EAGAIN` or `-EINTR`.
    fn resubmit(&self, io: &mut RingIo, e: &RingEntry, last: u64) -> io::Result<()> {
        #[cfg(test)]
        self.hooks.resubmitted.lock().push((e.idx, last));
        let sqe = match last {
            0 => self.register_sqe(e),
            commit_id => self.commit_sqe(e, commit_id),
        };
        io.push_or_submit(&sqe)
    }

    /// The entry leaves the kernel for good.
    fn retire(&self, e: &RingEntry, err: Option<io::Error>) {
        let mut state = e.state.lock();
        let mut live = self.live.lock();
        live.kill(e, &mut state);
        dec(&mut live.in_kernel, e, "in-kernel");
        if let Some(err) = err {
            live.fatal.get_or_insert(err);
        }
    }

    /// The buffers are written; queues the entry for the ring thread.
    fn hand_off(&self, e: &RingEntry, commit_id: u64) {
        self.queue(e, commit_id, EntryState::Pending { commit_id });
    }

    /// Queues a fixed operation on a zero-copied request's pages for the ring thread, which
    /// commits or dispatches after it. The entry is `Committing`.
    fn hand_off_io(&self, e: &RingEntry, commit_id: u64, op: FixedOp) {
        let io = EntryState::Io {
            commit_id,
            op,
            pushed: false,
        };
        self.queue(e, commit_id, io);
    }

    /// Moves a `Committing` entry to `next`, counted in `in_kernel` and queued in `pending`.
    fn queue(&self, e: &RingEntry, commit_id: u64, next: EntryState) {
        {
            let mut state = e.state.lock();
            let mut live = self.live.lock();
            if live.exited {
                live.kill(e, &mut state);
                drop(live);
                drop(state);
                debug!(
                    "io_uring: dropping reply for unique {commit_id} after ring {} exited",
                    self.index
                );
                return;
            }
            dec(&mut live.outstanding, e, "outstanding");
            *state = next;
            live.in_kernel += 1;
            live.pending.push(e.idx);
        }
        #[cfg(test)]
        self.hooks.queued(e);
        if self.ring_thread.get() != Some(&thread::current().id()) {
            if let Err(err) = self.wake.write(1) {
                // The commit stays queued; the next CQE-driven pass picks it up
                error!("io_uring: eventfd write failed: {err}");
            }
        }
    }

    /// Queues task `id` for the ring thread to poll. Only the wake that finds the list empty
    /// writes the eventfd: a later one finds the list as an earlier foreign wake left it, whose
    /// write is still to be drained, or as the ring thread filled it, which checks the list
    /// before it waits.
    pub(super) fn wake_task(&self, id: tasks::TaskId) {
        let first = {
            let mut woken = self.woken.lock();
            woken.push(id);
            woken.len() == 1
        };
        if first && self.ring_thread.get() != Some(&thread::current().id()) {
            #[cfg(test)]
            self.hooks
                .task_wake_writes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Err(err) = self.wake.write(1) {
                error!("io_uring: eventfd write failed: {err}");
            }
        }
    }

    /// The ids queued by `wake_task` since the last call
    pub(super) fn take_woken(&self) -> Vec<tasks::TaskId> {
        std::mem::take(&mut *self.woken.lock())
    }

    /// Releases the payload buffers' pages once the ring has waited `after` with nothing to
    /// do; set before the ring serves.
    pub(crate) fn release_idle_after(&self, after: Duration) {
        let _ = self.idle_release.set(after);
    }

    /// The idle time after which `serve` releases the payload buffers' pages, `None` when
    /// unset or the buffers are in the ring's buffer table: a registered buffer's pages are
    /// pinned, and a release would only part the mapping from the pages the kernel writes.
    fn idle_release(&self) -> Option<Duration> {
        let registered = self.pools_registered.load(Ordering::Relaxed)
            || self.zero_copy_slots.load(Ordering::Relaxed);
        self.idle_release.get().copied().filter(|_| !registered)
    }

    /// Keeps the pages of only the first `buffers` buffers of each pool between requests; set
    /// before the ring serves.
    pub(crate) fn keep_resident(&self, buffers: u32) {
        let _ = self.resident.set(buffers);
    }

    /// The buffers of each pool that keep their pages, when the rest give theirs back after
    /// each reply: `None` without pools, when unset or no fewer than the pool, or for a
    /// registered pool, whose pages are pinned for the kernel, and a zero-copy queue.
    fn resident(&self) -> Option<u32> {
        let Payloads::Pool {
            nr_bufs,
            registered: false,
            zero_copy: false,
        } = self.payloads()
        else {
            return None;
        };
        let resident = *self.resident.get()?;
        (resident < nr_bufs).then_some(resident)
    }

    /// Records that entry `e`'s fetched request holds `payload`, when its pool keeps only
    /// some buffers resident.
    fn hold(&self, e: &RingEntry, payload: PayloadBuf) {
        if payload.cap() == 0 || self.resident().is_none() {
            return;
        }
        let offset = payload.ptr().as_ptr() as usize - self.mem.payload(0).as_ptr() as usize;
        let b = offset / self.mem.buf_size();
        self.held[b].store(true, Ordering::Relaxed);
        e.pool_buf.store(b as u32, Ordering::Relaxed);
    }

    /// Entry `e`'s commit was pushed: its request no longer holds its pool buffer, which goes
    /// in `spent` if it is past its queue's resident ones.
    fn spend(&self, io: &mut RingIo, e: &RingEntry) {
        let b = e.pool_buf.swap(NO_BUF, Ordering::Relaxed);
        if b == NO_BUF {
            return;
        }
        self.held[b as usize].store(false, Ordering::Relaxed);
        let depth = self.entries.len() / self.queues;
        if self
            .resident()
            .is_some_and(|resident| b as usize % depth >= resident as usize)
        {
            io.spent.push(b);
        }
    }

    /// Gives back the pages of the spent pool buffers that no fetched request holds now.
    fn release_spent(&self, io: &mut RingIo) {
        // With DEFER_TASKRUN the kernel copies a request into a buffer or a reply out of one
        // only inside this thread's io_uring_enter, during the submit of a commit or the task
        // work of a dispatch, and the CQEs of those enters have all been handled: a buffer no
        // fetched request holds has no request still to be read. With the SQ empty, every
        // pushed commit was taken, so none has a reply still to be read either. A buffer the
        // kernel picked for a request it has yet to copy gets fresh pages when it copies. A CQE
        // the kernel could not post to a full CQ waits in its overflow list, unhandled.
        if !io.handled_all() {
            return;
        }
        let mut spent = std::mem::take(&mut io.spent);
        spent.sort_unstable();
        spent.dedup();
        spent.retain(|&b| !self.held[b as usize].load(Ordering::Relaxed));
        for run in spent.chunk_by(|a, b| a + 1 == *b) {
            let bufs = run[0] as usize..run[run.len() - 1] as usize + 1;
            #[cfg(test)]
            self.hooks.released.fetch_add(bufs.len(), Ordering::Relaxed);
            // SAFETY: as above, nothing reads or writes these buffers until this thread enters
            // the kernel again, and none holds a byte still wanted; `resident` is set only for
            // pools that are not registered, whose pages are not pinned for the kernel.
            if let Err(err) = unsafe { self.mem.release_bufs(bufs) } {
                warn!("io_uring: ring {} madvise failed: {err}", self.index);
            }
        }
        spent.clear();
        io.spent = spent;
    }

    /// Whether every entry waits in the kernel for a request: none is held by userspace, has
    /// a reply or a fixed operation queued, or is in a fixed operation.
    fn idle(&self) -> bool {
        {
            let live = self.live.lock();
            if live.outstanding != 0 || !live.pending.is_empty() {
                return false;
            }
        }
        // Each state is locked with `live` released, as the lock order wants: a late or
        // duplicate commit holds an entry's state while it waits for `live`. Only the ring
        // thread, which is here, moves an entry out of `InKernel`, so an entry found there
        // stays there until this returns
        self.entries
            .iter()
            .all(|e| matches!(*e.state.lock(), EntryState::InKernel { .. }))
    }

    /// Releases the payload buffers' pages after an idle wait of `serve` timed out, if the ring
    /// is still idle; returns whether it released them.
    fn release_if_idle(&self, io: &mut RingIo) -> bool {
        // With DEFER_TASKRUN the kernel copies a request into a buffer only inside this
        // thread's io_uring_enter, and posts its CQE there: an empty CQ now means no buffer
        // holds an unread request until the next enter, and `idle` that userspace holds none.
        // `idle` counts an entry whose COMMIT was pushed as in the kernel, but an enter can
        // submit only part of the SQ (a request it cannot allocate) and return at once: an
        // SQE still in the SQ is a reply in its buffer that the kernel has yet to read, and a
        // CQE the kernel kept in its overflow list for a full CQ a request still to be read
        if !(io.handled_all() && self.idle()) {
            return false;
        }
        // SAFETY: as above, nothing reads or writes a payload buffer until this returns, and
        // none holds a reply still to be sent (the SQ is empty); the pools are not registered (`idle_release` is unset for this ring otherwise)
        if let Err(err) = unsafe { self.mem.release_payloads() } {
            warn!("io_uring: ring {} madvise failed: {err}", self.index);
        }
        true
    }

    /// Returns `Ok` on a clean drain with `live.exited` set, `Err` when the ring is unusable.
    ///
    /// The ring leaves once nothing is pending in the kernel and either the connection ended
    /// or the session shut down (requests still held by userspace are stranded by the kernel
    /// anyway), or a fatal error was recorded and no fetched request is still held, since
    /// leaving earlier would drop the replies of those requests and hang the applications
    /// behind them.
    ///
    /// The thread runs the ring's tasks meanwhile (`uring::tasks`), and evicts those left once
    /// it leaves, after the ring has exited.
    fn serve(self: &Arc<Self>, io: &mut RingIo, handler: &mut dyn FetchHandler) -> io::Result<()> {
        let _serving = tasks::Serving::new(self);
        let outcome = self.serve_passes(io, handler);
        if outcome.is_err() {
            self.live.lock().exited = true;
        }
        outcome
    }

    fn serve_passes(
        self: &Arc<Self>,
        io: &mut RingIo,
        handler: &mut dyn FetchHandler,
    ) -> io::Result<()> {
        let (mut wake_retried, mut wake_dead) = (false, false);
        let idle_release = self.idle_release();
        // Whether the payloads were released since the last CQE
        let mut released = false;
        loop {
            tasks::run_woken(self);
            let Flushed::Serving { quiet } = self.flush_pending(io)? else {
                return Ok(());
            };
            // The commits that spent pool buffers go to the kernel first, so that the buffers'
            // pages go back before the ring waits for its next request; a failed submit is
            // retried below
            if !io.spent.is_empty() && io.submit().is_ok() {
                self.release_spent(io);
            }
            #[cfg(test)]
            self.hooks
                .exit_checks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // A task woken since `run_woken` is polled in the next pass, which must not wait,
            // nor must one with CQEs left from the registration
            let woken = !self.woken.lock().is_empty() || !io.early.is_empty();
            // Once the eventfd poll is dead foreign commits cannot wake this thread, so the
            // wait is bounded and flush_pending runs on every pass; the idle wait is then off
            let idle_wait = idle_release.filter(|_| !woken && !wake_dead && !released && quiet);
            let timeout = if wake_dead {
                Some(Duration::from_millis(10))
            } else {
                idle_wait
            };
            let entered = if woken {
                io.submit()
            } else {
                io.submit_and_wait(timeout)
            };
            match entered {
                // An enter that submitted SQEs returns their count even when its wait then
                // timed out, so an idle wait that ends with an empty CQ timed out too
                Ok(_) if idle_wait.is_some() && io.io.completion().is_empty() => {
                    released = self.release_if_idle(io);
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
                Err(e) if timeout.is_some() && e.raw_os_error() == Some(libc::ETIME) => {
                    if idle_wait.is_some() {
                        released = self.release_if_idle(io);
                    }
                    continue;
                }
                // The SQ was not consumed; reap what the CQ holds so it can be retried, and
                // give the kernel a moment since the CQ is usually empty on EAGAIN
                Err(e) if matches!(e.raw_os_error(), Some(libc::EBUSY | libc::EAGAIN)) => {
                    debug!("io_uring: ring {} enter failed ({e}); retrying", self.index);
                    thread::yield_now();
                }
                Err(e) => return Err(e),
            }
            let mut cqes: SmallVec<[(u64, i32, u32); 64]> = io.early.drain(..).collect();
            cqes.extend(
                io.io
                    .completion()
                    .map(|c| (c.user_data(), c.result(), c.flags())),
            );
            released &= cqes.is_empty();
            for (ud, res, flags) in cqes {
                if ud == WAKE {
                    let failed = if res < 0 {
                        #[cfg(test)]
                        self.hooks
                            .poll_failed
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let err = io::Error::from_raw_os_error(-res);
                        if !wake_retried && self.arm_wake(io).is_ok() {
                            wake_retried = true;
                            warn!(
                                "io_uring: ring {} eventfd poll failed ({err}); re-armed once",
                                self.index
                            );
                            None
                        } else {
                            Some(err)
                        }
                    } else {
                        self.drain_eventfd();
                        if cqueue::more(flags) {
                            None
                        } else {
                            // The multishot poll ended; a failed re-arm degrades like a
                            // failed poll rather than ending the ring
                            match self.arm_wake(io) {
                                Ok(()) => None,
                                Err(e) if is_ring_failure(&e) => return Err(e),
                                Err(e) => Some(e),
                            }
                        }
                    };
                    if let Some(err) = failed {
                        error!(
                            "io_uring: ring {} eventfd poll failed ({err}); polling pending \
                             commits every 10 ms until the ring exits",
                            self.index
                        );
                        self.live.lock().fatal.get_or_insert(err);
                        wake_dead = true;
                    }
                    continue;
                }
                let (qid, idx) = decode(ud & !FIXED_OP);
                let Some(e) = self.entries.get(idx as usize).filter(|e| e.qid == qid) else {
                    error!("io_uring: CQE for unknown entry qid={qid} idx={idx}");
                    #[cfg(test)]
                    self.hooks
                        .ignored
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                };
                if ud & FIXED_OP != 0 {
                    match lane_slot(ud) {
                        None => self.op_done(io, e, res, handler)?,
                        Some(slot) => self.lane_done(io, e, slot, res)?,
                    }
                    continue;
                }
                let Some(last) = Self::last_command(e) else {
                    #[cfg(test)]
                    self.hooks
                        .ignored
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    continue;
                };
                match res {
                    0 => self.handle_fetch(e, handler),
                    r if r == -libc::EAGAIN || r == -libc::EINTR => {
                        thread::yield_now();
                        if let Err(err) = self.resubmit(io, e, last) {
                            if is_ring_failure(&err) {
                                return Err(err);
                            }
                            self.retire(e, Some(err));
                        }
                    }
                    r if r == -libc::ENOTCONN || r == -libc::ECONNABORTED => {
                        self.live.lock().conn_dead = true;
                        self.retire(e, None);
                    }
                    r => self.fail_entry(e, r, last),
                }
            }
            if !io.spent.is_empty() {
                self.release_spent(io);
            }
        }
    }

    /// A CQE that ends the entry: log what it means and retire it as fatal. `last` is the
    /// command that failed, 0 for REGISTER.
    fn fail_entry(&self, e: &RingEntry, res: i32, last: u64) {
        let err = if res > 0 {
            io::Error::other(format!("unexpected result {res}"))
        } else {
            io::Error::from_raw_os_error(-res)
        };
        match -res {
            libc::ENOENT => error!(
                "io_uring: commit for unknown commit_id {last} on qid {}; that queue has \
                 permanently lost one kernel entry",
                e.qid
            ),
            libc::ECANCELED => error!(
                "io_uring: qid {} entry {} cancelled; its submitting thread exited",
                e.qid, e.idx
            ),
            _ => error!("io_uring: qid {} entry {} failed: {err}", e.qid, e.idx),
        }
        let register_rejected =
            last == 0 && matches!(-res, libc::EINVAL | libc::EOPNOTSUPP | libc::EFAULT);
        if register_rejected && self.live.lock().fatal.is_none() {
            error!(
                "io_uring: the kernel rejected the registration of ring {} ({err}); the \
                 session ends once the ring's entries are back",
                self.index
            );
        }
        self.retire(e, Some(err));
    }

    /// A CQE with `res == 0`: check the fetch, dispatch it, and finish whatever dispatch left
    /// behind.
    fn handle_fetch(self: &Arc<Self>, e: &RingEntry, handler: &mut dyn FetchHandler) {
        // The header is copied out, so that a reply written into the ring's header while the
        // request is dispatched never aliases it
        // SAFETY: the CQE for this entry just arrived, so the kernel is done writing the
        // header, which is aligned and no reference into which exists.
        let header: abi::fuse_uring_req_header = unsafe { e.header.0.cast().read() };
        let fetched = match fetch(&header, self.payload_source(e)) {
            Ok(fetched) => fetched,
            Err(FetchError::ZeroCommitId) => {
                error!("io_uring: fetched entry with commit_id 0 on qid {}", e.qid);
                self.retire(e, Some(io::Error::other("fetched entry with commit_id 0")));
                return;
            }
            Err(FetchError::Malformed {
                commit_id,
                payload_sz,
                offset,
                flags,
            }) => {
                error!(
                    "io_uring: malformed fetch on qid {} (payload_sz {payload_sz}, offset \
                     {offset}, flags {flags:#x}); replying EIO",
                    e.qid
                );
                // SAFETY: as above, the ring thread is the entry's only writer right now.
                unsafe { e.write_errno(commit_id, Errno::EIO) };
                // The entry stays counted in `in_kernel`; it goes straight back
                *e.state.lock() = EntryState::Pending { commit_id };
                self.live.lock().pending.push(e.idx);
                return;
            }
        };
        let commit_id = fetched.commit_id;
        self.hold(e, fetched.payload);
        {
            let mut state = e.state.lock();
            *state = EntryState::Dispatching {
                direct_ok: fetched.payload_sz == 0,
                reply_taken: false,
                commit_id,
            };
            let mut live = self.live.lock();
            dec(&mut live.in_kernel, e, "in-kernel");
            live.outstanding += 1;
        }
        {
            // SAFETY: a reply while the request is live is written straight into the payload
            // buffer only if `direct_ok`, when the request's part of it is empty; the request
            // ends with this block, before the entry is touched again.
            let request = unsafe { fetched.request(&header) };
            let commit = RingCommit {
                ring: Arc::clone(self),
                idx: e.idx,
                commit_id,
                payload: fetched.payload,
                zero_copy: fetched
                    .zero_copy
                    .map(|pages| ZeroCopied::new(pages, &header)),
            };
            handler.handle(commit, request);
        }
        self.finish_dispatch(e, commit_id, fetched.payload);
    }

    /// Finishes whatever dispatch of entry `e` left behind: a reply deferred while the payload
    /// was borrowed, or none at all, goes into `payload`, the fetch's buffer.
    fn finish_dispatch(&self, e: &RingEntry, commit_id: u64, payload: PayloadBuf) {
        let reply: Option<(Vec<u8>, u64)> = {
            let mut state = e.state.lock();
            match &mut *state {
                EntryState::Deferred { bytes, commit_id } => {
                    let reply = (std::mem::take(&mut bytes.0), *commit_id);
                    *state = EntryState::Committing;
                    Some(reply)
                }
                EntryState::Dispatching {
                    reply_taken: false, ..
                } => {
                    *state = EntryState::Committing;
                    let header = abi::fuse_out_header {
                        len: OUT_HEADER_SZ as u32,
                        error: 0,
                        unique: commit_id,
                    };
                    Some((header.as_bytes().to_vec(), commit_id))
                }
                EntryState::Dispatching {
                    reply_taken: true, ..
                } => {
                    *state = EntryState::Dispatched { commit_id };
                    None
                }
                // A reply already happened, is being read into the reader's pages, or another
                // thread is writing one right now
                EntryState::Pending { .. } | EntryState::Io { .. } | EntryState::Committing => None,
                other @ (EntryState::InKernel { .. }
                | EntryState::Dispatched { .. }
                | EntryState::Dead) => panic!(
                    "io_uring: entry {} is {other:?} right after dispatch; only the ring thread \
                     pushes SQEs, marks entries dispatched and marks them dead (the ring thread \
                     stops; the mapping is leaked if any command is still counted)",
                    e.idx
                ),
            }
        };
        if let Some((bytes, commit_id)) = reply {
            let (header, data) = bytes.split_at(bytes.len().min(OUT_HEADER_SZ));
            // SAFETY: `Committing`, and the request slice is gone.
            unsafe {
                e.write_reply(
                    commit_id,
                    payload,
                    &[IoSlice::new(header), IoSlice::new(data)],
                );
            };
            self.hand_off(e, commit_id);
        }
    }
}

impl Drop for Ring {
    /// Unmapping memory the kernel may still write into would corrupt whatever the allocator
    /// places there, so the mapping is only released once every command has completed.
    fn drop(&mut self) {
        let in_kernel = self.live.get_mut().in_kernel;
        if in_kernel == 0 {
            // SAFETY: dropped exactly once, here, and never used afterwards.
            unsafe { ManuallyDrop::drop(&mut self.mem) };
        } else {
            error!(
                "io_uring: leaking {} bytes of ring buffers because {in_kernel} commands are \
                 still pending in the kernel",
                self.mem.len()
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod test {
    use std::fs::File;
    use std::pin::Pin;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::Sender;
    use std::task::Poll;
    use std::time::Duration;
    use std::time::Instant;

    use super::*;
    use crate::ll::Operation;
    use crate::ll::fuse_abi::fuse_opcode;
    use crate::uring::fetch::test::fetch_header;
    use crate::uring::mem::test::UNMAP_CHECK;
    use crate::uring::mem::test::Watched;

    /// Test-only observation and fault injection on the io_uring.
    #[derive(Default)]
    pub(super) struct IoHooks {
        /// Errno the next `submit` fails with instead of entering the kernel.
        fail_submit: Option<i32>,
        submits: usize,
        /// Errno `enable` fails with instead of enabling the ring.
        fail_enable: Option<i32>,
        /// When set, setup commands complete with these results in turn instead of entering
        /// the kernel, standing in for a kernel with buffer pools; each records its SQE.
        fake_setup: Option<std::collections::VecDeque<i32>>,
        pub(super) setup_sqes: Vec<[u8; 128]>,
        /// When set, pushed SQEs are recorded here instead of queued, and `submit` enters
        /// nothing.
        pub(super) captured: Option<Vec<[u8; 128]>>,
        /// With `captured`, the REGISTER (from 1) that `register_refusal` reports refused.
        pub(super) refuse_captured: Option<usize>,
        /// REGISTERs `register_refusal` looked at instead of the CQ.
        registers: usize,
        /// `register_refusal` reads nothing, leaving the CQEs of refused REGISTERs for
        /// `serve`, as for a refusal that completes late (one punted to io-wq).
        pub(super) late_refusals: bool,
    }

    impl IoHooks {
        /// The faked result of the next setup command, `None` to run it for real.
        pub(super) fn setup_result(&mut self) -> Option<i32> {
            let res = self.fake_setup.as_mut()?.pop_front();
            Some(res.expect("a faked setup result for every command"))
        }

        pub(super) fn before_submit(&mut self) -> io::Result<()> {
            self.submits += 1;
            match self.fail_submit.take() {
                Some(errno) => Err(io::Error::from_raw_os_error(errno)),
                None => Ok(()),
            }
        }

        /// What `register_refusal` reports without reading the CQ: `-EINVAL` for the
        /// `refuse_captured`th REGISTER, else nothing.
        pub(super) fn captured_refusal(&mut self) -> Option<i32> {
            self.registers += 1;
            (self.refuse_captured == Some(self.registers)).then_some(-libc::EINVAL)
        }

        pub(super) fn before_enable(&mut self) -> io::Result<()> {
            self.fail_enable
                .take()
                .map_or(Ok(()), |errno| Err(io::Error::from_raw_os_error(errno)))
        }
    }

    /// Test-only hooks into the ring thread's loop.
    #[derive(Default)]
    pub(super) struct RingHooks {
        /// Receives the index of every entry whose COMMIT_AND_FETCH `flush_pending` pushed.
        flushed: Mutex<Option<Sender<u32>>>,
        /// Runs on the replying thread as soon as an entry's commit is queued in `pending`:
        /// the first instant the ring thread may push it and the kernel may read the reply.
        queued: Mutex<Option<QueuedHook>>,
        /// SQEs the ring thread pushes at the top of its next pass.
        inject: Mutex<Vec<squeue::Entry128>>,
        /// `WAKE` CQEs with a negative result seen so far.
        pub(super) poll_failed: AtomicUsize,
        /// `(idx, last command)` of every `resubmit`.
        pub(super) resubmitted: Mutex<Vec<(u32, u64)>>,
        /// CQEs dropped because they named no counted command.
        pub(super) ignored: AtomicUsize,
        /// Passes of `serve` that evaluated the exit test and stayed.
        pub(super) exit_checks: AtomicUsize,
        /// `fill` replies written straight into an entry, as opposed to handed back.
        pub(super) direct_fills: AtomicUsize,
        /// Added to the address of every fixed read: a test registers a user buffer in an
        /// entry's slot, whose addresses are pointers, where the kernel's pages take offsets.
        pub(super) slot_base: std::sync::atomic::AtomicU64,
        /// What happened to each entry's fixed reads and commits, in order.
        pub(super) events: Mutex<Vec<(u32, Event)>>,
        /// Every fixed-read SQE pushed, as bytes.
        pub(super) op_sqes: Mutex<Vec<[u8; 128]>>,
        /// Eventfd writes of `wake_task`.
        pub(crate) task_wake_writes: AtomicUsize,
        /// Pool buffers `release_spent` gave back.
        pub(crate) released: AtomicUsize,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Event {
        OpPushed,
        OpDone(i32),
        CommitPushed,
    }

    type QueuedHook = Box<dyn Fn(&RingEntry) + Send>;

    impl RingHooks {
        pub(super) fn queued(&self, e: &RingEntry) {
            if let Some(hook) = &*self.queued.lock() {
                hook(e);
            }
        }

        pub(super) fn flushed(&self, idx: u32) {
            self.event(idx, Event::CommitPushed);
            if let Some(tx) = &*self.flushed.lock() {
                tx.send(idx).unwrap();
            }
        }

        pub(super) fn event(&self, idx: u32, event: Event) {
            self.events.lock().push((idx, event));
        }

        pub(super) fn inject(&self, io: &mut RingIo) -> io::Result<()> {
            for sqe in std::mem::take(&mut *self.inject.lock()) {
                io.push_or_submit(&sqe)?;
            }
            Ok(())
        }
    }

    pub(super) fn sqe_bytes(sqe: squeue::Entry128) -> [u8; 128] {
        // SAFETY: as in `set_sqe_len`.
        unsafe { std::mem::transmute(sqe) }
    }

    fn sqe_from_bytes(raw: [u8; 128]) -> squeue::Entry128 {
        // SAFETY: as in `set_sqe_len`.
        unsafe { std::mem::transmute(raw) }
    }

    fn u16_at(b: &[u8], off: usize) -> u16 {
        u16::from_ne_bytes(b[off..off + 2].try_into().unwrap())
    }

    fn u32_at(b: &[u8], off: usize) -> u32 {
        u32::from_ne_bytes(b[off..off + 4].try_into().unwrap())
    }

    fn u64_at(b: &[u8], off: usize) -> u64 {
        u64::from_ne_bytes(b[off..off + 8].try_into().unwrap())
    }

    /// A device without a `uring_cmd` operation, so every command fails with `-EOPNOTSUPP`.
    /// Not `/dev/null`: since Linux 7.0 it answers `uring_cmd` with 0
    const NOT_FUSE: &str = "/dev/zero";

    fn not_fuse() -> Arc<DevFuse> {
        Arc::new(DevFuse::new(File::open(NOT_FUSE).unwrap()))
    }

    /// A ring of `n` entries on a non-FUSE device, one queue per entry
    fn fake_ring(n: u16, mounted: bool) -> Arc<Ring> {
        let qids: Vec<u16> = (0..n).collect();
        Ring::new(7, mounted, not_fuse(), &qids, 1, 8192).unwrap()
    }

    /// For tests that assert the mapping is gone after drop: a 1 GiB stride keeps the small
    /// mappings of other tests away from `base`. `None` when the host refuses the reservation
    fn big_ring(n: u16, mounted: bool) -> Option<Arc<Ring>> {
        let qids: Vec<u16> = (0..n).collect();
        match Ring::new(7, mounted, not_fuse(), &qids, 1, 1 << 30) {
            Ok(ring) => Some(ring),
            Err(e) if e.raw_os_error() == Some(libc::ENOMEM) => {
                eprintln!("skipping: cannot reserve {n} GiB of address space: {e}");
                None
            }
            Err(e) => panic!("Ring::new: {e}"),
        }
    }

    /// `None` when the environment forbids io_uring or the kernel predates the setup flags
    fn try_ring_io(sq: u32, cq: u32) -> Option<RingIo> {
        match RingIo::open(sq, cq) {
            Ok(io) => Some(io),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::ENOSYS)) => {
                eprintln!("skipping: io_uring_setup failed with {e}");
                None
            }
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) && flags_unsupported() => {
                eprintln!(
                    "skipping: io_uring_setup failed with {e}; SINGLE_ISSUER and DEFER_TASKRUN \
                     need Linux 6.1"
                );
                None
            }
            Err(e) => panic!("io_uring_setup: {e}"),
        }
    }

    /// Whether `io_uring_setup` refuses known-good sizes too, which tells a kernel without the
    /// setup flags apart from an `EINVAL` for the sizes under test
    fn flags_unsupported() -> bool {
        static PROBE: OnceLock<bool> = OnceLock::new();
        *PROBE.get_or_init(
            || matches!(RingIo::open(8, 16), Err(e) if e.raw_os_error() == Some(libc::EINVAL)),
        )
    }

    fn state_name(e: &RingEntry) -> &'static str {
        match &*e.state.lock() {
            EntryState::InKernel { .. } => "InKernel",
            EntryState::Dispatching { .. } => "Dispatching",
            EntryState::Deferred { .. } => "Deferred",
            EntryState::Dispatched { .. } => "Dispatched",
            EntryState::Committing => "Committing",
            EntryState::Pending { .. } => "Pending",
            EntryState::Io { pushed: false, .. } => "IoQueued",
            EntryState::Io { pushed: true, .. } => "Io",
            EntryState::Dead => "Dead",
        }
    }

    fn last_command(e: &RingEntry) -> Option<u64> {
        match *e.state.lock() {
            EntryState::InKernel { last } => Some(last),
            _ => None,
        }
    }

    fn errno_of(err: &io::Error) -> Option<i32> {
        err.raw_os_error()
    }

    /// What `uring_cmd` on a file without that operation returns; kernels differ
    fn is_rejection(err: &io::Error) -> bool {
        matches!(
            errno_of(err),
            Some(libc::EOPNOTSUPP | libc::EINVAL | libc::ENOTTY)
        )
    }

    fn header_bytes(e: &RingEntry) -> [u8; HEADER_SZ] {
        // SAFETY: test-owned entry with no command pending.
        unsafe { ptr::read_unaligned(e.header.0.as_ptr().cast()) }
    }

    /// Writes what the kernel writes on fetch into a real entry with its own buffer
    fn fake_fetch(e: &RingEntry, unique: u64, opcode: fuse_opcode, op_in: &[u8], payload: &[u8]) {
        fake_fetch_at(e, unique, opcode as u32, op_in, payload, e.own.ptr(), 0);
    }

    /// Writes what the kernel writes on fetch for a pool queue: the payload into the buffer
    /// `offset` bytes into the entry's queue block
    fn fake_fetch_pooled(
        e: &RingEntry,
        unique: u64,
        opcode: fuse_opcode,
        op_in: &[u8],
        payload: &[u8],
        offset: u32,
    ) {
        // SAFETY: test offsets stay inside the block.
        let at = unsafe { e.block.0.add(offset as usize) };
        fake_fetch_at(e, unique, opcode as u32, op_in, payload, at, offset);
    }

    fn fake_fetch_at(
        e: &RingEntry,
        unique: u64,
        opcode: u32,
        op_in: &[u8],
        payload: &[u8],
        at: NonNull<u8>,
        offset: u32,
    ) {
        let header = fetch_header(unique, opcode, op_in, payload.len(), offset);
        // SAFETY: test-owned entry with no command pending and no reference live; the
        // payload fits the buffer at `at`.
        unsafe {
            e.header.0.cast().write(header);
            ptr::copy_nonoverlapping(payload.as_ptr(), at.as_ptr(), payload.len());
        }
    }

    fn set_in_kernel(ring: &Ring, idx: usize, last: u64) {
        *ring.entries[idx].state.lock() = EntryState::InKernel { last };
        ring.live.lock().in_kernel += 1;
    }

    fn fake_dispatched(ring: &Arc<Ring>, idx: usize, commit_id: u64) -> RingCommit {
        *ring.entries[idx].state.lock() = EntryState::Dispatched { commit_id };
        ring.live.lock().outstanding += 1;
        RingCommit {
            ring: Arc::clone(ring),
            idx: idx as u32,
            commit_id,
            payload: ring.entries[idx].own,
            zero_copy: None,
        }
    }

    fn ok_header(unique: u64) -> abi::fuse_out_header {
        abi::fuse_out_header {
            len: 16,
            error: 0,
            unique,
        }
    }

    /// A handle whose commit is refused: `NotConnected` when `conn_dead`, else a duplicate
    pub(crate) fn refused_commit(conn_dead: bool) -> RingCommit {
        let ring = fake_ring(1, true);
        ring.live.lock().conn_dead = conn_dead;
        RingCommit {
            ring,
            idx: 0,
            commit_id: 7,
            payload: PayloadBuf::NONE,
            zero_copy: None,
        }
    }

    /// A handle for a fetch over a pool queue, a zero-copy one when `zero_copy`, whose
    /// request was zero-copied when `zero_copied`
    pub(crate) fn pool_commit(zero_copy: bool, zero_copied: bool) -> RingCommit {
        let ring = if zero_copy {
            zero_copy_ring(1, 1, 1, 8192)
        } else {
            pool_ring(1, 1, 1)
        };
        RingCommit {
            ring,
            idx: 0,
            commit_id: 7,
            payload: PayloadBuf::NONE,
            zero_copy: zero_copied.then_some(ZeroCopied::Read(ZeroCopyRead { len: 4096 })),
        }
    }

    /// A zero-copy ring whose entry 0 holds a zero-copied WRITE of `len` bytes at `offset`, as
    /// fetched and dispatched, and that WRITE's commit handle; `entry_state` follows the entry
    pub(crate) fn zero_copied_write_commit(unique: u64, offset: u64, len: u32) -> RingCommit {
        zero_copied_write_on(&zero_copy_ring(1, 1, 1, 8192), 0, unique, offset, len)
    }

    /// One zero-copy ring whose entries 0 and 1 hold zero-copied WRITEs of `len` bytes at
    /// offset 0 with `uniques`, as fetched and dispatched, and their commit handles
    pub(crate) fn zero_copied_write_pair(uniques: [u64; 2], len: u32) -> [RingCommit; 2] {
        let ring = zero_copy_ring(1, 2, 2, 8192);
        [0, 1].map(|idx| zero_copied_write_on(&ring, idx, uniques[idx], 0, len))
    }

    /// `ring`'s entry `idx` holding a zero-copied WRITE, and its commit handle
    fn zero_copied_write_on(
        ring: &Arc<Ring>,
        idx: usize,
        unique: u64,
        offset: u64,
        len: u32,
    ) -> RingCommit {
        let e = &ring.entries[idx];
        fake_zero_copied_write(e, unique, offset, len, 0);
        RingCommit {
            zero_copy: Some(ZeroCopied::Write {
                len,
                request: Arc::new(header_struct(e)),
            }),
            payload: PayloadBuf::new(e.own.ptr(), 8192),
            ..fake_dispatched(ring, idx, unique)
        }
    }

    /// A zero-copy ring whose entry 0 holds a copied request of `opcode` with `op_in` and no
    /// payload, as fetched and dispatched, and its commit handle, whose reply payload goes into
    /// the entry's buffer (`reply_payload`)
    pub(crate) fn zero_copy_queue_commit(unique: u64, opcode: u32, op_in: &[u8]) -> RingCommit {
        let ring = zero_copy_ring(1, 1, 1, 8192);
        let header = fetch_header(unique, opcode, op_in, 0, 0);
        // SAFETY: test-owned entry with no command pending and no reference live.
        unsafe { ring.entries[0].header.0.cast().write(header) };
        RingCommit {
            payload: PayloadBuf::new(ring.entries[0].own.ptr(), 8192),
            ..fake_dispatched(&ring, 0, unique)
        }
    }

    /// As `zero_copy_queue_commit`, for a READ of `op_in` whose reader's `len` bytes of pages
    /// the kernel registered: the fetch is zero-copied
    pub(crate) fn zero_copied_read_commit(unique: u64, op_in: &[u8], len: u32) -> RingCommit {
        RingCommit {
            payload: PayloadBuf::NONE,
            zero_copy: Some(ZeroCopied::Read(ZeroCopyRead { len })),
            ..zero_copy_queue_commit(unique, fuse_opcode::FUSE_READ as u32, op_in)
        }
    }

    /// Where the fixed operation queued on `commit`'s entry goes: `"File"` for the
    /// filesystem's file (on any adaptive route but a read already in the pipe), `"Bounce"`
    /// for the ring's bounce file, `"Pipe"` for the entry's pipe
    pub(crate) fn queued_op_file(commit: &RingCommit) -> &'static str {
        match &*commit.entry().state.lock() {
            EntryState::Io { op, .. } => match op.file {
                OpFile::File(_) | OpFile::TryInline(_) | OpFile::PipeTo(_) => "File",
                OpFile::Bounce => "Bounce",
                OpFile::PipeFrom => "Pipe",
            },
            _ => panic!("no fixed operation is queued"),
        }
    }

    /// The first `len` bytes of the reply payload committed for `commit`
    pub(crate) fn reply_payload(commit: &RingCommit, len: usize) -> Vec<u8> {
        assert_eq!(
            state_name(commit.entry()),
            "Pending",
            "a reply was committed"
        );
        bytes_at(addr(commit.payload.ptr()), len)
    }

    pub(crate) fn committed_payload(commit: &RingCommit) -> Vec<u8> {
        let len = u32_at(&header_bytes(commit.entry()), PAYLOAD_SZ_OFFSET);
        reply_payload(commit, len as usize)
    }

    pub(crate) fn direct_fills(commit: &RingCommit) -> usize {
        commit.ring.direct_fills()
    }

    /// The state of `commit`'s entry, by name
    pub(crate) fn entry_state(commit: &RingCommit) -> &'static str {
        state_name(commit.entry())
    }

    /// The request `commit`'s entry holds, as a fetch would split it
    pub(crate) fn fetched_header(commit: &RingCommit) -> abi::fuse_uring_req_header {
        header_struct(commit.entry())
    }

    /// The errno of the reply in `commit`'s entry, 0 for a success
    pub(crate) fn reply_error(commit: &RingCommit) -> i32 {
        let bytes = header_bytes(commit.entry());
        assert_eq!(u64_at(&bytes, 8), commit.commit_id, "the reply's unique");
        u32_at(&bytes, 4) as i32
    }

    /// Leaves `commit`'s ring with nothing counted, so it unmaps when dropped
    pub(crate) fn release(commit: &RingCommit) {
        *commit.entry().state.lock() = EntryState::Dead;
        let mut live = commit.ring.live.lock();
        live.in_kernel = 0;
        live.outstanding = 0;
        live.pending.clear();
    }

    fn header_struct(e: &RingEntry) -> abi::fuse_uring_req_header {
        // SAFETY: test-owned entry with no command pending; the header is aligned.
        unsafe { e.header.0.cast().read() }
    }

    /// A ring whose every entry waits in the kernel releases its payload buffers' pages once
    /// it waited `release_idle_after` with no CQE, and keeps them when the option is unset or
    /// the buffers are registered. Connection-ended CQEs on both entries, 600 ms on, end the
    /// ring. The first wait also submits those SQEs, so the kernel reports the submission and
    /// not its timeout: a release that waited for an ETIME would come only at 700 ms.
    #[test]
    fn an_idle_ring_releases_its_payloads_only_when_asked_and_unregistered() {
        for (case, after, registered, released) in [
            ("asked", Some(Duration::from_millis(350)), false, true),
            ("unset", None, false, false),
            ("registered", Some(Duration::from_millis(350)), true, false),
        ] {
            let Some(mut io) = try_ring_io(16, 32) else {
                return;
            };
            io.enable().unwrap();
            if !nop_results_supported(&mut io) {
                return;
            }
            let ring = fake_ring(2, true);
            for idx in 0..2 {
                set_in_kernel(&ring, idx, 0);
                // SAFETY: test-owned buffer of `buf_size` bytes, no command pending on it.
                unsafe {
                    ring.mem
                        .payload(idx)
                        .as_ptr()
                        .write_bytes(0xcd, ring.buf_size())
                };
            }
            if let Some(after) = after {
                ring.release_idle_after(after);
            }
            ring.pools_registered.store(registered, Ordering::Relaxed);
            // 600 ms on, both entries see the connection end: an expired timeout keeps its
            // link, and its own CQE names no entry
            let ts = types::Timespec::new().nsec(600_000_000);
            let wait: squeue::Entry128 = opcode::Timeout::new(&ts)
                .build()
                .user_data(user_data(u16::MAX, 0))
                .flags(squeue::Flags::IO_LINK)
                .into();
            io.push_or_submit(&wait).unwrap();
            let mut abort = sqe_bytes(nop_with_result(user_data(0, 0), -libc::ECONNABORTED));
            abort[1] |= squeue::Flags::IO_LINK.bits();
            io.push_or_submit(&sqe_from_bytes(abort)).unwrap();
            io.push_or_submit(&nop_with_result(user_data(1, 1), -libc::ECONNABORTED))
                .unwrap();
            let mut handler = |_: RingCommit, _: SplitRequest<'_>| panic!("nothing was fetched");
            ring.ring_thread.set(thread::current().id()).ok();
            ring.serve(&mut io, &mut handler).unwrap();
            // SAFETY: the ring has exited; nothing else touches entry 1's buffer.
            let byte = unsafe { ring.mem.payload(1).as_ptr().read() };
            assert_eq!(byte == 0, released, "{case}: payload byte {byte:#x}");
        }
    }

    /// A commit that waits for `live` while holding an entry's state, as a late or duplicate
    /// one does in `begin`, does not deadlock with the ring thread checking whether it is idle
    #[test]
    fn an_idle_check_takes_no_entry_lock_under_live() {
        let ring = fake_ring(2, true);
        for idx in 0..2 {
            set_in_kernel(&ring, idx, 0);
        }
        let (held_tx, held) = mpsc::channel();
        let committer = thread::spawn({
            let ring = Arc::clone(&ring);
            move || {
                let _state = ring.entries[0].state.lock();
                held_tx.send(()).unwrap();
                // Long enough for the idle check to be waiting for this state
                thread::sleep(Duration::from_millis(100));
                let _live = ring.live.lock();
            }
        });
        held.recv().unwrap();
        let (idle_tx, idle) = mpsc::channel();
        thread::spawn({
            let ring = Arc::clone(&ring);
            move || idle_tx.send(ring.idle()).unwrap()
        });
        assert_eq!(
            idle.recv_timeout(Duration::from_secs(10)),
            Ok(true),
            "the idle check and a commit holding an entry's state deadlocked"
        );
        committer.join().unwrap();
        for idx in 0..2 {
            *ring.entries[idx].state.lock() = EntryState::Dead;
        }
        ring.live.lock().in_kernel = 0;
    }

    /// The counts can say idle while an entry is not waiting in the kernel: one in a fixed
    /// operation is counted in `in_kernel`. A ring releases its payloads only when every
    /// entry's own state says it waits there
    #[test]
    fn an_idle_ring_keeps_its_payloads_while_an_entry_is_in_a_fixed_operation() {
        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        io.enable().unwrap();
        let ring = fake_ring(2, true);
        ring.release_idle_after(Duration::from_millis(1));
        set_in_kernel(&ring, 0, 0);
        for idx in 0..2 {
            // SAFETY: test-owned buffer of `buf_size` bytes, no command pending on it.
            unsafe {
                ring.mem
                    .payload(idx)
                    .as_ptr()
                    .write_bytes(0xcd, ring.buf_size())
            };
        }
        *ring.entries[1].state.lock() = EntryState::Io {
            commit_id: 5,
            op: FixedOp::new(OpFile::Bounce, 0, 4096, Then::ReadReply),
            pushed: true,
        };
        ring.live.lock().in_kernel += 1;
        {
            let live = ring.live.lock();
            assert!(live.outstanding == 0 && live.pending.is_empty());
            assert_eq!(live.in_kernel, ring.entries.len(), "the counts say idle");
        }
        assert!(
            !ring.release_if_idle(&mut io),
            "released with an entry in a fixed operation"
        );
        // SAFETY: nothing else touches entry 1's buffer.
        let byte = unsafe { ring.mem.payload(1).as_ptr().read() };
        assert_eq!(byte, 0xcd);
        for idx in 0..2 {
            *ring.entries[idx].state.lock() = EntryState::Dead;
        }
        ring.live.lock().in_kernel = 0;
    }

    /// A ring with an entry held by userspace is not idle: it does not release its payloads,
    /// and the held entry's bytes stay
    #[test]
    fn an_idle_ring_keeps_its_payloads_while_an_entry_is_out() {
        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        io.enable().unwrap();
        let ring = fake_ring(2, true);
        ring.release_idle_after(Duration::from_millis(1));
        set_in_kernel(&ring, 0, 0);
        for idx in 0..2 {
            // SAFETY: test-owned buffer of `buf_size` bytes, no command pending on it.
            unsafe {
                ring.mem
                    .payload(idx)
                    .as_ptr()
                    .write_bytes(0xcd, ring.buf_size())
            };
        }
        let _held = fake_dispatched(&ring, 1, 5);
        assert!(
            !ring.release_if_idle(&mut io),
            "released with an entry Dispatched"
        );
        // SAFETY: nothing else touches entry 1's buffer.
        let byte = unsafe { ring.mem.payload(1).as_ptr().read() };
        assert_eq!(byte, 0xcd);
    }

    /// A commit pushed but not yet submitted (its entry already counts as in the kernel) names
    /// a reply in its payload buffer that the kernel has yet to read. `io_uring_enter` returns
    /// a short count at once, with an empty CQ, when it cannot allocate a request: a ring
    /// with SQEs still in its SQ does not release its payloads
    #[test]
    fn an_idle_ring_keeps_its_payloads_while_sqes_wait_to_be_submitted() {
        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        io.enable().unwrap();
        let ring = fake_ring(2, true);
        ring.release_idle_after(Duration::from_millis(1));
        for idx in 0..2 {
            set_in_kernel(&ring, idx, 0);
            // SAFETY: test-owned buffer of `buf_size` bytes, no command pending on it.
            unsafe {
                ring.mem
                    .payload(idx)
                    .as_ptr()
                    .write_bytes(0xcd, ring.buf_size())
            };
        }
        // Stands for entry 1's COMMIT_AND_FETCH, pushed by flush_one and not yet submitted
        let nop: squeue::Entry128 = opcode::Nop::new().build().user_data(user_data(1, 1)).into();
        // SAFETY: a Nop names no buffers.
        unsafe { io.io.submission().push(&nop) }.unwrap();
        assert!(io.io.completion().is_empty());
        let released = ring.release_if_idle(&mut io);
        // SAFETY: nothing else touches entry 1's buffer.
        let byte = unsafe { ring.mem.payload(1).as_ptr().read() };
        assert!(
            !released && byte == 0xcd,
            "released {released} with an unsubmitted SQE; reply byte now {byte:#x}"
        );
    }

    /// A `Nop` whose CQE carries `res` (`IORING_NOP_INJECT_RESULT`, Linux 6.10+): `nop_flags`
    /// at byte 28, the result in `len` at byte 24. Older kernels ignore both fields
    fn nop_with_result(user_data: u64, res: i32) -> squeue::Entry128 {
        let nop: squeue::Entry128 = opcode::Nop::new().build().user_data(user_data).into();
        let mut raw = sqe_bytes(nop);
        raw[24..28].copy_from_slice(&(res as u32).to_ne_bytes());
        raw[28..32].copy_from_slice(&1u32.to_ne_bytes());
        sqe_from_bytes(raw)
    }

    /// Whether this kernel honours `IORING_NOP_INJECT_RESULT`; before 6.10 the Nop completes
    /// with 0 as if the flag were not there
    fn nop_results_supported(io: &mut RingIo) -> bool {
        io.push_or_submit(&nop_with_result(WAKE - 1, -42)).unwrap();
        io.io.submit_and_wait(1).unwrap();
        let res = io.io.completion().next().unwrap().result();
        match res {
            -42 => true,
            0 => {
                eprintln!("skipping: the kernel does not support IORING_NOP_INJECT_RESULT");
                false
            }
            r => panic!("nop result {r}"),
        }
    }

    /// Spawns `thread_main` on `ring` and drives it to the registered state
    struct Started {
        thread: thread::JoinHandle<io::Result<()>>,
        handler_tx: mpsc::Sender<Box<dyn FetchHandler>>,
        registered: mpsc::Receiver<Result<Payloads, SetupError>>,
        go: mpsc::Sender<Setup>,
    }

    fn start(ring: &Arc<Ring>, io: RingIo) -> Started {
        let (go, go_rx) = mpsc::channel();
        let (reg_tx, registered) = mpsc::channel();
        let (handler_tx, handler_rx) = mpsc::channel::<Box<dyn FetchHandler>>();
        let thread = {
            let ring = Arc::clone(ring);
            thread::spawn(move || ring.thread_main(io, go_rx, reg_tx, handler_rx))
        };
        Started {
            thread,
            handler_tx,
            registered,
            go,
        }
    }

    impl Started {
        fn registered(&self) {
            self.go.send(Setup::Use(Payloads::PerEntry)).unwrap();
            self.registered
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
        }
    }

    #[test]
    fn entry128_layout_and_len_patch() {
        assert_eq!(size_of::<squeue::Entry128>(), 128);
        let sqe = opcode::UringCmd80::new(types::Fd(5), 1)
            .cmd([0xAB; 80])
            .addr(Some(0x1122_3344_5566_7788))
            .build()
            .user_data(0x0102_0304_0506_0708);
        let before = sqe_bytes(sqe.clone());
        assert_eq!(u32_at(&before, SQE_LEN_OFFSET), 0);
        let after = sqe_bytes(set_sqe_len(sqe, 2));
        assert_eq!(u32_at(&after, SQE_LEN_OFFSET), 2);
        for (i, (a, b)) in before.iter().zip(after.iter()).enumerate() {
            if !(SQE_LEN_OFFSET..SQE_LEN_OFFSET + 4).contains(&i) {
                assert_eq!(a, b, "byte {i}");
            }
        }
        assert_eq!(after[0], 46, "IORING_OP_URING_CMD");
        assert_eq!(u32_at(&after, 4), 5, "fd");
        assert_eq!(u32_at(&after, 8), 1, "cmd_op");
        assert_eq!(u64_at(&after, 16), 0x1122_3344_5566_7788, "addr");
        assert_eq!(u64_at(&after, 32), 0x0102_0304_0506_0708, "user_data");
        assert_eq!(&after[48..128], &[0xAB; 80][..], "cmd");
    }

    #[test]
    fn user_data_round_trips_and_never_collides_with_wake() {
        for (qid, idx) in [(0, 0), (447, 3583), (u16::MAX, u32::MAX), (1, u32::MAX)] {
            let ud = user_data(qid, idx);
            assert_eq!(decode(ud), (qid, idx));
            assert_ne!(ud, WAKE);
        }
    }

    #[test]
    fn register_and_commit_sqe_encoding() {
        let ring = fake_ring(3, true);
        let e = &ring.entries[2];
        assert_eq!((e.qid, e.idx), (2, 2));
        let fd = ring.device.as_raw_fd() as u32;

        let reg = sqe_bytes(ring.register_sqe(e));
        assert_eq!(reg[0], 46);
        assert_eq!(reg[1], 0, "no IOSQE flags");
        assert_eq!(u32_at(&reg, 4), fd);
        assert_eq!(u32_at(&reg, 8), 1, "REGISTER");
        assert_eq!(u64_at(&reg, 16), e.iov.own.as_ptr() as u64);
        assert_eq!(u32_at(&reg, 24), 2, "len is the iovec count");
        assert_eq!(u64_at(&reg, 32), user_data(2, 2));
        // cmd: fuse_uring_cmd_req { flags 0, commit_id 0, qid 2 }, rest zero
        assert_eq!(u64_at(&reg, 48), 0);
        assert_eq!(u64_at(&reg, 56), 0);
        assert_eq!(u16_at(&reg, 64), 2);
        assert!(reg[66..128].iter().all(|b| *b == 0));
        assert_eq!(e.iov.own[0].iov_base, e.header.0.as_ptr().cast());
        assert_eq!(e.iov.own[0].iov_len, 288);
        assert_eq!(e.iov.own[1].iov_base, e.own.ptr().as_ptr().cast());
        assert_eq!(e.iov.own[1].iov_len, ring.buf_size());
        assert!(ring.buf_size() >= 8192);
        assert_eq!(ring.reserved_bytes(), ring.mem.len());

        let commit = sqe_bytes(ring.commit_sqe(e, 0xDEAD_BEEF_0000_0042));
        assert_eq!(commit[0], 46);
        assert_eq!(u32_at(&commit, 4), fd);
        assert_eq!(u32_at(&commit, 8), 2, "COMMIT_AND_FETCH");
        assert_eq!(u64_at(&commit, 16), 0, "no addr");
        assert_eq!(u32_at(&commit, 24), 0, "no len");
        assert_eq!(u64_at(&commit, 32), user_data(2, 2));
        assert_eq!(u64_at(&commit, 48), 0);
        assert_eq!(u64_at(&commit, 56), 0xDEAD_BEEF_0000_0042);
        assert_eq!(u16_at(&commit, 64), 2);
        assert!(commit[66..128].iter().all(|b| *b == 0));

        let wake = sqe_bytes(ring.wake_sqe());
        assert_eq!(wake[0], 6, "IORING_OP_POLL_ADD");
        assert_eq!(u32_at(&wake, 4), ring.wake.as_raw_fd() as u32);
        assert_eq!(u32_at(&wake, 24) & 1, 1, "IORING_POLL_ADD_MULTI");
        assert_eq!(u32_at(&wake, 28), libc::POLLIN as u32, "poll32_events");
        assert_eq!(u64_at(&wake, 32), WAKE);
    }

    #[test]
    fn ring_new_rejects_empty_and_oversized_rings() {
        assert!(Ring::new(0, true, not_fuse(), &[], 1, 8192).is_err());
        assert!(Ring::new(0, true, not_fuse(), &[0, 1], 0, 8192).is_err());
        let all: Vec<u16> = (0..=u16::MAX).collect();
        assert!(Ring::new(0, true, not_fuse(), &all, u32::MAX, 8192).is_err());
    }

    #[test]
    fn sizes_follow_the_kernel_limits() {
        for zero_copy in [false, true] {
            for entries in [1, 2, 3, 8, 9, 3584, 32768, 40_000, 100_000] {
                let (sq, cq) = ring_sizes(entries, zero_copy);
                assert!(sq.is_power_of_two(), "{entries}");
                assert!((8..=32768).contains(&sq), "{entries}");
                assert!(cq >= sq, "{entries}: cq {cq} < sq {sq}");
                assert!(cq <= 65536, "{entries}");
                assert!(cq as usize >= (2 * entries).min(65536), "{entries}");
            }
        }
        assert_eq!(ring_sizes(2, false), (8, 8));
        assert_eq!(ring_sizes(3584, false), (4096, 8192));
        assert_eq!(ring_sizes(100_000, false), (32768, 65536));
        // A zero-copy ring's CQ holds every lane of every entry
        assert_eq!(ring_sizes(2, true), (8, 64));
        assert_eq!(ring_sizes(64, true), (64, 2048));
    }

    /// An entry's own read and its lanes, with the eventfd poll's reserve, never owe more CQEs
    /// than the CQ holds, at any ring size: all `LANES` where the CQ has room for them, fewer
    /// on the largest rings
    #[test]
    fn lanes_fit_the_completion_queue() {
        for entries in (1..=IORING_MAX_ENTRIES).step_by(97).chain([
            15,
            3855,
            4096,
            4369,
            8192,
            13107,
            IORING_MAX_ENTRIES,
        ]) {
            let (_, cq) = ring_sizes(entries, true);
            let window = lane_window(entries);
            assert!((1..=LANES).contains(&window), "{entries}: {window}");
            // The one-lane floor is the CQ of a ring without zero-copy, two per entry
            if window > 1 {
                assert!(
                    entries * (1 + window) + CQ_RESERVE <= cq as usize,
                    "{entries} entries of {window} lanes and the reserve overflow a CQ of {cq}"
                );
            }
        }
        assert_eq!(lane_window(64), LANES);
        assert_eq!(lane_window(IORING_MAX_ENTRIES), 1);
    }

    /// Two entries each read 17 extents at once on a ring of the size `ring_sizes` gives two
    /// entries: every CQE fits the CQ. With the CQ of a ring without zero-copy (two CQEs per
    /// entry), the same reads overflow it, so the check bites
    #[test]
    fn lanes_never_overflow_the_completion_queue() {
        let overflows = |(sq, cq): (u32, u32)| -> Option<bool> {
            let mut io = try_ring_io(sq, cq)?;
            io.enable().unwrap();
            let ring = zero_copy_ring(1, 2, 2, 8192);
            let file = Arc::new(tempfile::tempfile().unwrap());
            let window = lane_window(ring.entries.len());
            for e in &ring.entries {
                ring.live.lock().in_kernel += 1;
                let extents = (0..17u64).map(|i| Extent::new(Arc::clone(&file), i * 100, 10));
                *e.state.lock() = EntryState::Io {
                    commit_id: 7,
                    op: FixedOp::read(extents, window).expect("extents"),
                    pushed: false,
                };
                ring.flush_one(&mut io, e.idx).unwrap();
            }
            io.submit().unwrap();
            let _ = io.io.submitter().submit_and_wait(1);
            let overflow = io.io.submission().cq_overflow();
            drop(io);
            for e in &ring.entries {
                *e.state.lock() = EntryState::Dead;
            }
            ring.live.lock().in_kernel = 0;
            ring.live.lock().pending.clear();
            Some(overflow)
        };
        let Some(overflow) = overflows(ring_sizes(2, true)) else {
            return;
        };
        assert!(!overflow, "the lanes overflowed the CQ");
        assert_eq!(overflows(ring_sizes(2, false)), Some(true));
    }

    /// The one test that fails rather than skips when io_uring is unavailable
    #[test]
    fn io_uring_is_available() {
        RingIo::open(8, 16).expect(
            "io_uring_setup failed (needs Linux 6.1 and no seccomp/sysctl ban); the other ring \
             tests are skipping",
        );
    }

    #[test]
    fn small_rings_open() {
        for entries in [1, 2, 3] {
            let (sq, cq) = ring_sizes(entries, true);
            if try_ring_io(sq, cq).is_none() {
                return;
            }
        }
    }

    #[test]
    fn enabled_ring_submits_only_for_the_enabling_thread() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        io.enable().unwrap();
        let (err, mut io) = thread::spawn(move || {
            let nop: squeue::Entry128 = opcode::Nop::new().build().user_data(WAKE - 1).into();
            io.push_or_submit(&nop).unwrap();
            (io.io.submit().unwrap_err(), io)
        })
        .join()
        .unwrap();
        assert_eq!(errno_of(&err), Some(libc::EEXIST), "{err}");
        assert_eq!(io.io.submit_and_wait(1).unwrap(), 1);
        let cqe = io.io.completion().next().unwrap();
        assert_eq!((cqe.user_data(), cqe.result()), (WAKE - 1, 0));
    }

    #[test]
    fn ring_rejects_submission_until_enabled() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let nop: squeue::Entry128 = opcode::Nop::new().build().user_data(WAKE - 1).into();
        io.push_or_submit(&nop).unwrap();
        let err = io.io.submit().unwrap_err();
        assert_eq!(errno_of(&err), Some(libc::EBADFD), "{err}");
    }

    #[test]
    fn ring_mechanics_against_a_non_fuse_device() {
        let _serial = UNMAP_CHECK.lock();
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        // The non-FUSE device refuses every REGISTER; serve is to see it, as a late refusal
        io.hooks.late_refusals = true;
        let Some(ring) = big_ring(2, true) else {
            return;
        };
        let mapping = Watched::new(&ring.mem);
        let started = start(&ring, io);
        started.registered();
        started
            .handler_tx
            .send(Box::new(|_: RingCommit, _: SplitRequest<'_>| {
                panic!("nothing is fetched from {NOT_FUSE}")
            }))
            .unwrap();
        let err = started.thread.join().unwrap().unwrap_err();
        assert!(is_rejection(&err), "{err}");
        let live = ring.live.lock();
        assert!(live.exited);
        assert_eq!(live.in_kernel, 0);
        assert_eq!(live.outstanding, 0);
        assert!(live.pending.is_empty());
        assert!(live.fatal.is_none(), "taken by thread_main");
        assert!(!live.conn_dead);
        drop(live);
        for e in &ring.entries {
            assert_eq!(state_name(e), "Dead");
        }
        assert!(ring.ring_thread.get().is_some());
        assert!(mapping.is_mapped());
        drop(ring);
        assert!(!mapping.is_mapped());
    }

    #[test]
    fn dropped_go_registers_nothing() {
        let _serial = UNMAP_CHECK.lock();
        let Some(io) = try_ring_io(8, 16) else { return };
        let Some(ring) = big_ring(2, true) else {
            return;
        };
        let mapping = Watched::new(&ring.mem);
        let started = start(&ring, io);
        drop(started.go);
        started.thread.join().unwrap().unwrap();
        assert!(
            started.registered.try_recv().is_err(),
            "nothing was registered"
        );
        assert_eq!(ring.live.lock().in_kernel, 0);
        drop(ring);
        assert!(!mapping.is_mapped());
    }

    #[test]
    fn failed_enable_registers_nothing() {
        let _serial = UNMAP_CHECK.lock();
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let Some(ring) = big_ring(2, true) else {
            return;
        };
        let mapping = Watched::new(&ring.mem);
        io.hooks.fail_enable = Some(libc::EBADFD);
        let started = start(&ring, io);
        started.go.send(Setup::Use(Payloads::PerEntry)).unwrap();
        let err = started
            .registered
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap_err();
        let SetupError::Failed(err) = err else {
            panic!("{err:?}")
        };
        assert_eq!(errno_of(&err), Some(libc::EBADFD));
        started.thread.join().unwrap().unwrap();
        assert_eq!(ring.live.lock().in_kernel, 0);
        for e in &ring.entries {
            assert_eq!(state_name(e), "Dead", "register_all never ran");
        }
        drop(ring);
        assert!(!mapping.is_mapped());
    }

    /// The commands stay counted, so the mapping is leaked on purpose
    #[test]
    fn dropped_from_fd_session_abandons_the_ring() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        // The non-FUSE device refuses every REGISTER; serve is to see it, as a late refusal
        io.hooks.late_refusals = true;
        let ring = fake_ring(2, false);
        let mapping = Watched::new(&ring.mem);
        let started = start(&ring, io);
        started.registered();
        drop(started.handler_tx);
        started.thread.join().unwrap().unwrap();
        assert_eq!(ring.live.lock().in_kernel, 2);
        drop(ring);
        assert!(mapping.is_mapped(), "leaked on purpose");
    }

    /// The commands stay counted, so the mapping is leaked on purpose
    #[test]
    fn failed_start_abandons_a_registered_ring() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        // The non-FUSE device refuses every REGISTER; serve is to see it, as a late refusal
        io.hooks.late_refusals = true;
        let ring = fake_ring(2, true);
        let mapping = Watched::new(&ring.mem);
        let started = start(&ring, io);
        started.registered();
        ring.abandon();
        drop(started.handler_tx);
        started.thread.join().unwrap().unwrap();
        assert!(!ring.live.lock().exited, "serve never ran");
        assert_eq!(ring.live.lock().in_kernel, 2);
        drop(ring);
        assert!(mapping.is_mapped(), "leaked on purpose");
    }

    /// A `Session::new` session dropped before `run` serves EIO until the connection ends
    #[test]
    fn dropped_mounted_session_drains() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        // The non-FUSE device refuses every REGISTER; serve is to see it, as a late refusal
        io.hooks.late_refusals = true;
        let ring = fake_ring(2, true);
        let started = start(&ring, io);
        started.registered();
        drop(started.handler_tx);
        let err = started.thread.join().unwrap().unwrap_err();
        assert!(is_rejection(&err), "{err}");
        assert!(ring.live.lock().exited);
        assert_eq!(ring.live.lock().in_kernel, 0);
    }

    #[test]
    fn push_or_submit_batches_when_the_queue_is_full() {
        let Some(mut io) = try_ring_io(8, 64) else {
            return;
        };
        io.enable().unwrap();
        for n in 0..20 {
            let nop: squeue::Entry128 = opcode::Nop::new().build().user_data(WAKE - 1 - n).into();
            io.push_or_submit(&nop).unwrap();
        }
        // The queue fills after 8 and 16
        assert_eq!(io.hooks.submits, 2);
        assert_eq!(io.io.submission().len(), 4);
    }

    /// One REGISTER per submit, queue by queue, then the eventfd poll; the non-FUSE device's
    /// refusals are left for `serve` here (`late_refusals`)
    #[test]
    fn register_all_submits_one_register_at_a_time() {
        let Some(mut io) = try_ring_io(8, 64) else {
            return;
        };
        io.enable().unwrap();
        io.hooks.late_refusals = true;
        let ring = fake_ring(20, true);
        ring.register_all(&mut io).unwrap();
        assert_eq!(io.hooks.submits, 21);
        assert_eq!(io.io.submission().len(), 0);
        assert_eq!(ring.live.lock().in_kernel, 20);
        for e in &ring.entries {
            assert_eq!(last_command(e), Some(0));
        }
    }

    /// The kernel refusing a REGISTER inline stops the registration there: the refused entry
    /// is dead, none after it was submitted, and the refusal names its queue and place
    #[test]
    fn a_refused_register_stops_the_registration() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        io.enable().unwrap();
        let qids: Vec<u16> = (0..3).collect();
        let ring = Ring::new(7, true, not_fuse(), &qids, 4, 8192).unwrap();
        let err = ring.register_all(&mut io).unwrap_err();
        let SetupError::Refused {
            idx,
            qid,
            entry,
            err,
        } = err
        else {
            panic!("{err:?}")
        };
        assert_eq!((idx, qid, entry), (0, 0, 0));
        assert!(is_rejection(&err), "{err}");
        assert_eq!(io.hooks.submits, 1, "nothing after the refused one");
        assert_eq!(ring.live.lock().in_kernel, 0);
        for e in &ring.entries {
            assert_eq!(state_name(e), "Dead");
        }

        // Captured: the 7th of 12 is the 3rd entry (from 0, the 2nd) of queue 1
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        io.hooks.captured = Some(Vec::new());
        io.hooks.refuse_captured = Some(7);
        let ring = Ring::new(7, true, not_fuse(), &qids, 4, 8192).unwrap();
        let err = ring.register_all(&mut io).unwrap_err();
        assert!(
            matches!(
                err,
                SetupError::Refused {
                    idx: 6,
                    qid: 1,
                    entry: 2,
                    ..
                }
            ),
            "{err:?}"
        );
        let pushed = io.hooks.captured.take().unwrap();
        assert_eq!(pushed.len(), 7);
        let order: Vec<(u16, u32)> = pushed.iter().map(|sqe| decode(u64_at(sqe, 32))).collect();
        assert_eq!(
            order,
            (0..7).map(|i| ((i / 4) as u16, i)).collect::<Vec<_>>()
        );
        assert_eq!(ring.live.lock().in_kernel, 6);
        assert_eq!(state_name(&ring.entries[6]), "Dead");
        assert_eq!(state_name(&ring.entries[7]), "Dead", "never submitted");
        assert_eq!(last_command(&ring.entries[5]), Some(0));
    }

    /// The test hook has the kernel refuse its entry: the SQE names one iovec, not two
    #[test]
    fn the_refusal_hook_halves_the_iovec_count_of_its_entry_alone() {
        let qids: Vec<u16> = (0..2).collect();
        let ring = Ring::new(7, true, not_fuse(), &qids, 2, 8192).unwrap();
        ring.refuse_register_of(3);
        for e in ring.entries.iter() {
            let sqe = sqe_bytes(ring.register_sqe(e));
            let len = u32_at(&sqe, SQE_LEN_OFFSET);
            assert_eq!(len, if e.idx == 3 { 1 } else { 2 }, "entry {}", e.idx);
        }
    }

    /// Runs `serve` on its own thread with `in_kernel` inflated by one so the ring never
    /// exits on its own; the test ends it by zeroing the count and waking the thread
    struct Served {
        ring: Arc<Ring>,
        thread: thread::JoinHandle<(io::Result<()>, RingIo)>,
        flushed: mpsc::Receiver<u32>,
    }

    impl Served {
        fn start(io: RingIo, ring: Arc<Ring>, poll_multishot: bool) -> Self {
            let handler = |_: RingCommit, _: SplitRequest<'_>| panic!("nothing is fetched");
            Self::start_with(io, ring, poll_multishot, Box::new(handler))
        }

        /// `start` with `handler` for what the ring thread dispatches itself (a bounced write)
        fn start_with(
            mut io: RingIo,
            ring: Arc<Ring>,
            poll_multishot: bool,
            mut handler: Box<dyn FetchHandler>,
        ) -> Self {
            let (tx, flushed) = mpsc::channel();
            *ring.hooks.flushed.lock() = Some(tx);
            ring.live.lock().in_kernel = 1;
            let sqe: squeue::Entry128 =
                opcode::PollAdd::new(types::Fd(ring.wake.as_raw_fd()), libc::POLLIN as u32)
                    .multi(poll_multishot)
                    .build()
                    .user_data(WAKE)
                    .into();
            io.push_or_submit(&sqe).unwrap();
            let thread = {
                let ring = Arc::clone(&ring);
                thread::spawn(move || {
                    ring.ring_thread.set(thread::current().id()).ok();
                    io.enable().unwrap();
                    let outcome = ring.serve(&mut io, &mut *handler);
                    (outcome, io)
                })
            };
            Self {
                ring,
                thread,
                flushed,
            }
        }

        /// Commits from a foreign thread and waits for the ring thread to flush it
        fn foreign_commit(&self, commit: RingCommit) {
            let header = ok_header(commit.commit_id);
            let expected = commit.idx;
            thread::spawn(move || commit.commit(&[IoSlice::new(header.as_bytes())]))
                .join()
                .unwrap()
                .unwrap();
            let idx = self.flushed.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(idx, expected);
        }

        fn wait_retired(&self, idx: usize) {
            let deadline = Instant::now() + Duration::from_secs(2);
            while state_name(&self.ring.entries[idx]) != "Dead" {
                assert!(Instant::now() < deadline, "entry {idx} never retired");
                thread::sleep(Duration::from_millis(1));
            }
        }

        fn wake(&self) {
            self.ring.wake.write(1).unwrap();
        }

        fn finish(self) -> (io::Result<()>, RingIo) {
            {
                let mut live = self.ring.live.lock();
                live.in_kernel = 0;
                live.fatal.get_or_insert(io::Error::other("test over"));
            }
            self.wake();
            let (outcome, io) = self.thread.join().unwrap();
            assert!(self.ring.live.lock().exited);
            assert!(self.ring.live.lock().pending.is_empty());
            (outcome, io)
        }
    }

    #[test]
    fn eventfd_wakes_the_ring_thread() {
        let Some(io) = try_ring_io(8, 16) else { return };
        let ring = fake_ring(3, true);
        // A one-shot poll: its CQE lacks IORING_CQE_F_MORE, so the loop must re-arm
        let served = Served::start(io, ring, false);

        served.foreign_commit(fake_dispatched(&served.ring, 0, 41));
        assert!(
            served.flushed.try_recv().is_err(),
            "exactly one commit pushed"
        );
        served.wait_retired(0);
        // The commit went to a non-FUSE device, so it was rejected and the count is back to one
        assert_eq!(served.ring.live.lock().in_kernel, 1);
        assert_eq!(served.ring.live.lock().outstanding, 0);
        assert!(is_rejection(
            served.ring.live.lock().fatal.as_ref().unwrap()
        ));

        // The poll was re-armed (now multishot): a second foreign commit still wakes it
        served.foreign_commit(fake_dispatched(&served.ring, 1, 42));
        served.wait_retired(1);

        let bytes = header_bytes(&served.ring.entries[1]);
        assert_eq!(u32_at(&bytes, 0), 16);
        assert_eq!(u32_at(&bytes, 4), 0);
        assert_eq!(u64_at(&bytes, 8), 42);
        assert_eq!(u64_at(&bytes, FLAGS_OFFSET), 0);
        assert_eq!(u32_at(&bytes, PAYLOAD_SZ_OFFSET), 0);

        let (outcome, mut io) = served.finish();
        outcome.unwrap();
        assert!(io.io.submission().is_empty());
    }

    #[test]
    fn cancelled_wake_poll_degrades_to_timed_waits() {
        let Some(io) = try_ring_io(8, 16) else { return };
        let ring = fake_ring(3, true);
        let served = Served::start(io, ring, true);
        // The cancel's own CQE must not look like an entry
        let cancel = || -> squeue::Entry128 {
            opcode::AsyncCancel::new(WAKE)
                .build()
                .user_data(user_data(u16::MAX, u32::MAX - 1))
                .into()
        };
        let poll_failures = |n: usize| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while served.ring.hooks.poll_failed.load(Ordering::Relaxed) < n {
                assert!(Instant::now() < deadline, "poll failure {n} never arrived");
                thread::sleep(Duration::from_millis(1));
            }
        };

        // The poll is re-armed once; a foreign commit still wakes
        served.ring.hooks.inject.lock().push(cancel());
        served.wake();
        poll_failures(1);
        assert!(
            served.ring.live.lock().fatal.is_none(),
            "one re-arm is not fatal"
        );
        served.foreign_commit(fake_dispatched(&served.ring, 0, 51));
        served.wait_retired(0);

        // The poll is now dead; the wait is timed and commits still flush
        served.ring.hooks.inject.lock().push(cancel());
        served.wake();
        poll_failures(2);
        served.foreign_commit(fake_dispatched(&served.ring, 1, 52));
        served.wait_retired(1);

        let (outcome, _io) = served.finish();
        outcome.unwrap();
    }

    /// Leaving earlier would drop the held reply
    #[test]
    fn fatal_does_not_exit_while_a_request_is_outstanding() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let ring = fake_ring(1, true);
        let commit = fake_dispatched(&ring, 0, 61);
        ring.live.lock().fatal = Some(io::Error::other("preset"));
        io.push_or_submit(&ring.wake_sqe()).unwrap();
        let (tx, flushed) = mpsc::channel();
        *ring.hooks.flushed.lock() = Some(tx);
        let server = {
            let ring = Arc::clone(&ring);
            thread::spawn(move || {
                ring.ring_thread.set(thread::current().id()).ok();
                io.enable().unwrap();
                let mut handler = |_: RingCommit, _: SplitRequest<'_>| {};
                ring.serve(&mut io, &mut handler)
            })
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while ring.hooks.exit_checks.load(Ordering::Relaxed) == 0 {
            assert!(
                Instant::now() < deadline,
                "serve never reached the exit test"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!server.is_finished(), "exited with a request outstanding");
        assert!(!ring.live.lock().exited);

        let header = ok_header(61);
        commit.commit(&[IoSlice::new(header.as_bytes())]).unwrap();
        assert_eq!(flushed.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
        server.join().unwrap().unwrap();
        let live = ring.live.lock();
        assert!(live.exited);
        assert_eq!((live.in_kernel, live.outstanding), (0, 0));
        drop(live);
        assert_eq!(state_name(&ring.entries[0]), "Dead");
    }

    /// With every entry held by userspace nothing in the kernel can ever complete
    #[test]
    fn shutdown_ends_a_ring_whose_entries_are_all_held() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let ring = fake_ring(2, true);
        let held = [fake_dispatched(&ring, 0, 61), fake_dispatched(&ring, 1, 62)];
        io.push_or_submit(&ring.wake_sqe()).unwrap();
        let server = {
            let ring = Arc::clone(&ring);
            thread::spawn(move || {
                ring.ring_thread.set(thread::current().id()).ok();
                io.enable().unwrap();
                let mut handler = |_: RingCommit, _: SplitRequest<'_>| {};
                ring.serve(&mut io, &mut handler)
            })
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while ring.hooks.exit_checks.load(Ordering::Relaxed) == 0 {
            assert!(
                Instant::now() < deadline,
                "serve never reached the exit test"
            );
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!server.is_finished(), "exited with requests outstanding");

        let asked = Instant::now();
        ring.shutdown();
        while !server.is_finished() {
            assert!(
                asked.elapsed() < Duration::from_secs(2),
                "exit was not prompt"
            );
            thread::sleep(Duration::from_millis(1));
        }
        server.join().unwrap().unwrap();
        let live = ring.live.lock();
        assert!(live.exited && live.shutdown && !live.conn_dead);
        assert_eq!((live.in_kernel, live.outstanding), (0, 2));
        drop(live);
        // Late replies to the stranded requests are dropped without touching the buffers
        for commit in &held {
            let header = ok_header(commit.commit_id);
            commit.commit(&[IoSlice::new(header.as_bytes())]).unwrap();
        }
        assert_eq!(ring.live.lock().outstanding, 0);
        assert!(ring.live.lock().pending.is_empty());
        for e in &ring.entries {
            assert_eq!(state_name(e), "Dead");
            assert!(header_bytes(e).iter().all(|b| *b == 0));
        }
    }

    /// CQE results injected with `IORING_NOP_INJECT_RESULT`
    #[test]
    fn cqe_classification() {
        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        io.enable().unwrap();
        if !nop_results_supported(&mut io) {
            return;
        }
        let ring = fake_ring(6, true);
        for (idx, last) in [(0, 0), (1, 5), (2, 0), (3, 9), (4, 0), (5, 0)] {
            set_in_kernel(&ring, idx, last);
        }
        // Entries 0 and 5 hold a parseable request, so a wrongly accepted unknown CQE with
        // `res == 0` would reach the panicking handler instead of failing to stage
        fake_fetch(
            &ring.entries[0],
            100,
            fuse_opcode::FUSE_GETATTR,
            &[0; 16],
            &[],
        );
        fake_fetch(
            &ring.entries[5],
            105,
            fuse_opcode::FUSE_GETATTR,
            &[0; 16],
            &[],
        );
        io.push_or_submit(&ring.wake_sqe()).unwrap();
        let cqes = [
            (user_data(0, 0), -libc::EAGAIN),
            (user_data(1, 1), -libc::EINTR),
            (user_data(2, 2), -libc::ENOENT),
            (user_data(3, 3), -libc::ECANCELED),
            (user_data(4, 4), 7),
            // Unknown entries: index out of range, and valid indexes under the wrong qid
            (user_data(0, 6), 0),
            (user_data(u16::MAX, 0), 0),
            (user_data(0, 5), 0),
            (user_data(5, 5), -libc::ECONNABORTED),
        ];
        for (ud, res) in cqes {
            io.push_or_submit(&nop_with_result(ud, res)).unwrap();
        }
        let mut handler = |_: RingCommit, _: SplitRequest<'_>| panic!("no entry was fetched");
        ring.ring_thread.set(thread::current().id()).ok();
        ring.serve(&mut io, &mut handler).unwrap();
        let live = ring.live.lock();
        assert!(live.exited);
        assert!(live.conn_dead);
        assert_eq!((live.in_kernel, live.outstanding), (0, 0));
        let fatal = live.fatal.as_ref().unwrap();
        assert!(
            is_rejection(fatal)
                || matches!(errno_of(fatal), Some(libc::ENOENT | libc::ECANCELED))
                || fatal.to_string() == "unexpected result 7",
            "{fatal}"
        );
        drop(live);
        for e in &ring.entries {
            assert_eq!(state_name(e), "Dead");
        }
        let mut resubmitted = ring.hooks.resubmitted.lock().clone();
        resubmitted.sort_unstable();
        assert_eq!(
            resubmitted,
            [(0, 0), (1, 5)],
            "REGISTER for 0, COMMIT_AND_FETCH for 1"
        );
        assert_eq!(
            ring.hooks.ignored.load(Ordering::Relaxed),
            3,
            "unknown CQEs dropped"
        );
    }

    #[test]
    fn cqe_for_an_entry_not_in_the_kernel_is_ignored() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        io.enable().unwrap();
        if !nop_results_supported(&mut io) {
            return;
        }
        let ring = fake_ring(2, true);
        set_in_kernel(&ring, 1, 0);
        // Entry 0 is Dispatched (held by the filesystem), with a parseable request in place
        let _held = fake_dispatched(&ring, 0, 200);
        fake_fetch(
            &ring.entries[0],
            200,
            fuse_opcode::FUSE_GETATTR,
            &[0; 16],
            &[],
        );
        io.push_or_submit(&ring.wake_sqe()).unwrap();
        io.push_or_submit(&nop_with_result(user_data(0, 0), 0))
            .unwrap();
        io.push_or_submit(&nop_with_result(user_data(0, 0), -libc::ENOENT))
            .unwrap();
        io.push_or_submit(&nop_with_result(user_data(1, 1), -libc::ENOTCONN))
            .unwrap();
        let mut handler =
            |_: RingCommit, _: SplitRequest<'_>| panic!("no counted entry was fetched");
        ring.ring_thread.set(thread::current().id()).ok();
        ring.serve(&mut io, &mut handler).unwrap();
        let live = ring.live.lock();
        assert!(live.exited && live.conn_dead);
        assert_eq!((live.in_kernel, live.outstanding), (0, 1));
        assert!(live.fatal.is_none(), "the stray ENOENT was not classified");
        drop(live);
        assert_eq!(state_name(&ring.entries[0]), "Dispatched");
        assert_eq!(ring.hooks.ignored.load(Ordering::Relaxed), 2);
        ring.live.lock().outstanding = 0;
    }

    #[test]
    fn enotconn_is_a_clean_end() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        io.enable().unwrap();
        if !nop_results_supported(&mut io) {
            return;
        }
        let ring = fake_ring(2, true);
        set_in_kernel(&ring, 0, 0);
        set_in_kernel(&ring, 1, 3);
        io.push_or_submit(&ring.wake_sqe()).unwrap();
        io.push_or_submit(&nop_with_result(user_data(0, 0), -libc::ENOTCONN))
            .unwrap();
        io.push_or_submit(&nop_with_result(user_data(1, 1), -libc::ENOTCONN))
            .unwrap();
        let mut handler = |_: RingCommit, _: SplitRequest<'_>| panic!("no entry was fetched");
        ring.ring_thread.set(thread::current().id()).ok();
        ring.serve(&mut io, &mut handler).unwrap();
        let live = ring.live.lock();
        assert!(live.exited && live.conn_dead);
        assert!(live.fatal.is_none());
        assert_eq!(live.in_kernel, 0);
    }

    #[test]
    fn fail_entry_keeps_the_first_error() {
        let ring = fake_ring(4, true);
        for idx in 0..4 {
            set_in_kernel(&ring, idx, 0);
        }
        ring.fail_entry(&ring.entries[0], -libc::ENOENT, 0);
        assert_eq!(state_name(&ring.entries[0]), "Dead");
        assert_eq!(ring.live.lock().in_kernel, 3);
        assert_eq!(
            errno_of(ring.live.lock().fatal.as_ref().unwrap()),
            Some(libc::ENOENT)
        );
        ring.fail_entry(&ring.entries[1], -libc::ECANCELED, 0);
        ring.fail_entry(&ring.entries[2], -libc::EINVAL, 0);
        ring.fail_entry(&ring.entries[3], 12, 0);
        assert_eq!(ring.live.lock().in_kernel, 0);
        assert_eq!(
            errno_of(ring.live.lock().fatal.as_ref().unwrap()),
            Some(libc::ENOENT)
        );
        for e in &ring.entries {
            assert_eq!(state_name(e), "Dead");
        }
        let ring = fake_ring(1, true);
        set_in_kernel(&ring, 0, 0);
        ring.fail_entry(&ring.entries[0], 12, 4);
        assert_eq!(
            ring.live.lock().fatal.as_ref().unwrap().to_string(),
            "unexpected result 12"
        );
        // A CQE for an entry that is not counted does not underflow the count
        ring.retire(&ring.entries[0], None);
        assert_eq!(ring.live.lock().in_kernel, 0);
    }

    /// Not a check but a measurement: nanoseconds per 4 KiB READ of the ring's own path, with
    /// no kernel and no filesystem: `handle_fetch` (the header copy, the request's parse), a
    /// `fill_stale` reply, and `flush_pending` of its commit, whose SQE is captured instead of
    /// submitted. It is what fuser spends per request that libfuse may not.
    ///
    /// `cargo test --release --features io-uring --lib -- --ignored ring_path_cost --nocapture`
    #[test]
    #[ignore = "a measurement; run it with --ignored"]
    fn ring_path_cost() {
        let Some(mut io) = try_ring_io(64, 128) else {
            return;
        };
        io.hooks.captured = Some(Vec::new());
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        let read_in = abi::fuse_read_in {
            fh: 1,
            offset: 0,
            size: 4096,
            read_flags: 0,
            lock_owner: 0,
            flags: 0,
            padding: 0,
        };
        let mut handler = |commit: RingCommit, request: SplitRequest<'_>| {
            let request = request.parse().unwrap();
            std::hint::black_box(request.operation().unwrap());
            commit.fill_stale(4096, |buf| Ok(buf.len())).unwrap();
        };
        set_in_kernel(&ring, 0, 0);
        let n = 200_000u64;
        for round in 0..5 {
            let start = Instant::now();
            for i in 0..n {
                let unique = round * n + i + 1;
                fake_fetch(e, unique, fuse_opcode::FUSE_READ, read_in.as_bytes(), &[]);
                ring.handle_fetch(e, &mut handler);
                ring.flush_pending(&mut io).unwrap();
                io.hooks.captured.as_mut().unwrap().clear();
            }
            let ns = start.elapsed().as_nanos() as f64 / n as f64;
            eprintln!("ring path: {ns:.0} ns per 4 KiB READ (round {round})");
        }
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    /// The commit from inside the handler must not self-deadlock
    #[test]
    fn deferred_reply_is_written_after_dispatch() {
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let ring = fake_ring(1, true);
            ring.ring_thread.set(thread::current().id()).ok();
            let e = &ring.entries[0];
            fake_fetch(e, 9, fuse_opcode::FUSE_LOOKUP, &[], b"hello\0");
            set_in_kernel(&ring, 0, 0);

            let mut handler = |commit: RingCommit, request: SplitRequest<'_>| {
                let req = request.parse().unwrap();
                assert_eq!(req.unique().0, 9);
                match req.operation().unwrap() {
                    Operation::Lookup(l) => assert_eq!(l.name().to_str().unwrap(), "hello"),
                    other => panic!("{other:?}"),
                }
                // Dispatching { direct_ok: false } while the name is borrowed
                assert_eq!(state_name(&commit.ring.entries[0]), "Dispatching");
                assert_eq!(commit.ring.live.lock().in_kernel, 0);
                assert_eq!(commit.ring.live.lock().outstanding, 1);
                let header = abi::fuse_out_header {
                    len: 16 + 8,
                    error: 0,
                    unique: 9,
                };
                commit
                    .commit(&[
                        IoSlice::new(header.as_bytes()),
                        IoSlice::new(b"abcd"),
                        IoSlice::new(b"efgh"),
                    ])
                    .unwrap();
                assert_eq!(state_name(&commit.ring.entries[0]), "Deferred");
                // Nothing was written yet: the request bytes are intact
                assert_eq!(request.payload, b"hello\0");
            };
            ring.handle_fetch(e, &mut handler);

            assert_eq!(state_name(e), "Pending");
            let live = ring.live.lock();
            assert_eq!((live.in_kernel, live.outstanding), (1, 0));
            assert_eq!(live.pending, [0]);
            drop(live);
            let bytes = header_bytes(e);
            assert_eq!(u32_at(&bytes, 0), 24);
            assert_eq!(u32_at(&bytes, 4), 0);
            assert_eq!(u64_at(&bytes, 8), 9);
            assert_eq!(u32_at(&bytes, PAYLOAD_SZ_OFFSET), 8);
            // SAFETY: test-owned entry, no command pending.
            let payload = unsafe { slice::from_raw_parts(e.own.ptr().as_ptr(), 8) };
            assert_eq!(payload, b"abcdefgh");
            ring.live.lock().in_kernel = 0;
            done_tx.send(()).unwrap();
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("handle_fetch deadlocked or panicked");
    }

    #[test]
    fn direct_reply_and_reply_taken() {
        let ring = fake_ring(2, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let getattr_in = [0u8; 16];

        let e = &ring.entries[0];
        fake_fetch(e, 21, fuse_opcode::FUSE_GETATTR, &getattr_in, &[]);
        set_in_kernel(&ring, 0, 0);
        set_in_kernel(&ring, 1, 0);
        let mut handler = |commit: RingCommit, _: SplitRequest<'_>| {
            let header = ok_header(21);
            commit.commit(&[IoSlice::new(header.as_bytes())]).unwrap();
            assert_eq!(state_name(&commit.ring.entries[0]), "Pending");
            // A second reply for the same fetch is refused
            let err = commit
                .commit(&[IoSlice::new(header.as_bytes())])
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Other);
            // A reply object for a fetch that is over changes nothing
            commit.reply_created();
            assert_eq!(state_name(&commit.ring.entries[0]), "Pending");
        };
        ring.handle_fetch(e, &mut handler);
        assert_eq!(state_name(e), "Pending");
        assert_eq!(ring.live.lock().pending, [0]);
        assert_eq!(ring.live.lock().in_kernel, 2);
        assert_eq!(ring.live.lock().outstanding, 0);
        // The ring thread's own commit did not touch the eventfd
        assert_eq!(ring.wake.read(), Err(nix::errno::Errno::EAGAIN));

        let e = &ring.entries[1];
        fake_fetch(e, 22, fuse_opcode::FUSE_GETATTR, &getattr_in, &[]);
        let (tx, rx) = mpsc::channel();
        let mut handler = |commit: RingCommit, _: SplitRequest<'_>| {
            // A stale handle for an earlier fetch of this entry must not flip reply_taken
            RingCommit {
                ring: Arc::clone(&commit.ring),
                idx: commit.idx,
                commit_id: 2,
                payload: commit.ring.entries[commit.idx as usize].own,
                zero_copy: None,
            }
            .reply_created();
            assert!(matches!(
                *commit.ring.entries[1].state.lock(),
                EntryState::Dispatching {
                    reply_taken: false,
                    ..
                }
            ));
            commit.reply_created();
            tx.send(commit).unwrap();
        };
        ring.handle_fetch(e, &mut handler);
        assert_eq!(state_name(e), "Dispatched");
        assert_eq!(ring.live.lock().in_kernel, 1);
        assert_eq!(ring.live.lock().outstanding, 1);
        // The retained reply object commits later, directly, from a foreign thread
        let commit = rx.recv().unwrap();
        thread::spawn(move || {
            let header = abi::fuse_out_header {
                len: 16,
                error: -5,
                unique: 22,
            };
            commit.commit(&[IoSlice::new(header.as_bytes())]).unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(state_name(e), "Pending");
        assert_eq!(ring.live.lock().pending, [0, 1]);
        assert_eq!(ring.live.lock().in_kernel, 2);
        assert_eq!(ring.live.lock().outstanding, 0);
        assert_eq!(
            ring.wake.read(),
            Ok(1),
            "a foreign commit wakes the ring thread"
        );

        // Without a reply object the ring thread answers with an empty OK
        let e = &ring.entries[0];
        fake_fetch(e, 23, fuse_opcode::FUSE_GETATTR, &getattr_in, &[]);
        *e.state.lock() = EntryState::InKernel { last: 21 };
        ring.live.lock().pending.clear();
        let mut handler = |_: RingCommit, _: SplitRequest<'_>| {};
        ring.handle_fetch(e, &mut handler);
        assert_eq!(state_name(e), "Pending");
        let bytes = header_bytes(e);
        assert_eq!(
            (u32_at(&bytes, 0), u32_at(&bytes, 4), u64_at(&bytes, 8)),
            (16, 0, 23)
        );
        ring.live.lock().in_kernel = 0;
    }

    #[test]
    fn committing_entry_is_left_to_its_committer() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        fake_fetch(e, 71, fuse_opcode::FUSE_GETATTR, &[0; 16], &[]);
        set_in_kernel(&ring, 0, 0);
        let mut handler = |commit: RingCommit, _: SplitRequest<'_>| {
            *commit.ring.entries[0].state.lock() = EntryState::Committing;
        };
        ring.handle_fetch(e, &mut handler);
        assert_eq!(state_name(e), "Committing");
        let live = ring.live.lock();
        assert!(live.pending.is_empty());
        assert_eq!((live.in_kernel, live.outstanding), (0, 1));
        drop(live);
        // The header still holds the request, not a reply
        assert_eq!(u64_at(&header_bytes(e), 8), 71);
        ring.live.lock().outstanding = 0;
    }

    #[test]
    #[should_panic(expected = "right after dispatch")]
    fn dead_entry_after_dispatch_is_a_bug() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        fake_fetch(e, 72, fuse_opcode::FUSE_GETATTR, &[0; 16], &[]);
        set_in_kernel(&ring, 0, 0);
        let mut handler = |commit: RingCommit, _: SplitRequest<'_>| {
            *commit.ring.entries[0].state.lock() = EntryState::Dead;
        };
        ring.handle_fetch(e, &mut handler);
    }

    #[test]
    fn oversized_or_malformed_reply_becomes_einval() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        let commit = fake_dispatched(&ring, 0, 31);
        let too_big = vec![1u8; e.own.cap() + 1];
        let header = abi::fuse_out_header {
            len: 16 + too_big.len() as u32,
            error: 0,
            unique: 31,
        };
        commit
            .commit(&[IoSlice::new(header.as_bytes()), IoSlice::new(&too_big)])
            .unwrap();
        let bytes = header_bytes(e);
        assert_eq!(u32_at(&bytes, 4) as i32, -libc::EINVAL);
        assert_eq!(u64_at(&bytes, 8), 31);
        assert_eq!(u32_at(&bytes, PAYLOAD_SZ_OFFSET), 0);
        assert_eq!(state_name(e), "Pending");

        // iov[0] that is not a fuse_out_header, direct
        let commit = fake_dispatched(&ring, 0, 32);
        commit.commit(&[IoSlice::new(b"short")]).unwrap();
        let bytes = header_bytes(e);
        assert_eq!(u32_at(&bytes, 4) as i32, -libc::EINVAL);
        assert_eq!(u64_at(&bytes, 8), 32);

        // The same during dispatch of a payload-bearing request: stashed as EINVAL, not as
        // sixteen bytes of header plus payload
        *e.state.lock() = EntryState::Dispatching {
            direct_ok: false,
            reply_taken: true,
            commit_id: 33,
        };
        let commit = RingCommit {
            ring: Arc::clone(&ring),
            idx: 0,
            commit_id: 33,
            payload: ring.entries[0].own,
            zero_copy: None,
        };
        commit
            .commit(&[IoSlice::new(b"short"), IoSlice::new(&[0; 64])])
            .unwrap();
        match &*e.state.lock() {
            EntryState::Deferred {
                bytes,
                commit_id: 33,
            } => {
                assert_eq!(bytes.0.len(), 16);
                assert_eq!(bytes.0, errno_header(33, Errno::EINVAL).as_bytes());
            }
            other => panic!("{other:?}"),
        }
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    /// Writes a fetch header whose trailer the test sets, without any payload bytes
    fn fake_trailer(e: &RingEntry, header: abi::fuse_uring_req_header) {
        // SAFETY: test-owned entry with no command pending and no reference live.
        unsafe { e.header.0.cast().write(header) };
    }

    #[test]
    fn malformed_fetch_is_answered_with_eio() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        let mut handler =
            |_: RingCommit, _: SplitRequest<'_>| panic!("malformed requests are not dispatched");
        let write = fuse_opcode::FUSE_WRITE as u32;
        let mut zero_copied = fetch_header(62, write, &[0; 40], 8, 0);
        zero_copied.ring_ent_in_out.flags = abi::FUSE_URING_ENT_ZERO_COPY;
        // A payload larger than the buffer, and a flag only a zero-copy queue gets
        for (unique, header) in [
            (61, fetch_header(61, write, &[0; 40], e.own.cap() + 1, 0)),
            (62, zero_copied),
        ] {
            fake_trailer(e, header);
            set_in_kernel(&ring, 0, 0);
            ring.handle_fetch(e, &mut handler);
            assert_eq!(state_name(e), "Pending");
            assert_eq!(ring.live.lock().in_kernel, 1, "stays counted");
            assert_eq!(std::mem::take(&mut ring.live.lock().pending), [0]);
            let bytes = header_bytes(e);
            assert_eq!(u32_at(&bytes, 4) as i32, -libc::EIO);
            assert_eq!(u64_at(&bytes, 8), unique);
            assert_eq!(u32_at(&bytes, PAYLOAD_SZ_OFFSET), 0);
            ring.live.lock().in_kernel = 0;
        }

        // commit_id 0 retires the entry instead
        fake_fetch(e, 0, fuse_opcode::FUSE_GETATTR, &[0; 16], &[]);
        set_in_kernel(&ring, 0, 0);
        ring.handle_fetch(e, &mut handler);
        assert_eq!(state_name(e), "Dead");
        assert_eq!(ring.live.lock().in_kernel, 0);
        assert!(ring.live.lock().fatal.is_some());
    }

    /// Lengths the trailer cannot check (an `in_args[0]` that is not a multiple of 8) reach
    /// the handler, whose parse refuses them; the session then answers `EIO`
    #[test]
    fn unparsable_fetch_is_dispatched_and_refused_by_the_parser() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        fake_fetch(e, 63, fuse_opcode::FUSE_GETATTR, &[0; 12], &[]);
        set_in_kernel(&ring, 0, 0);
        let mut handler = |commit: RingCommit, request: SplitRequest<'_>| {
            assert!(request.parse().is_err());
            let header = errno_header(commit.commit_id, Errno::EIO);
            commit.commit(&[IoSlice::new(header.as_bytes())]).unwrap();
        };
        ring.handle_fetch(e, &mut handler);
        assert_eq!(state_name(e), "Pending");
        let bytes = header_bytes(e);
        assert_eq!(u32_at(&bytes, 4) as i32, -libc::EIO);
        assert_eq!(u64_at(&bytes, 8), 63);
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    /// A ring of `queues` queues of `depth` entries whose payloads come from pools of
    /// `nr_bufs` 8 KiB buffers, as if setup had added them, owned by the calling thread
    fn pool_ring(queues: u16, depth: u32, nr_bufs: u32) -> Arc<Ring> {
        let qids: Vec<u16> = (0..queues).collect();
        let ring = Ring::new(7, true, not_fuse(), &qids, depth, 8192).unwrap();
        ring.fix_payloads(Payloads::Pool {
            nr_bufs,
            registered: false,
            zero_copy: false,
        });
        ring.ring_thread.set(thread::current().id()).ok();
        ring
    }

    fn bytes_at(addr: usize, len: usize) -> Vec<u8> {
        // SAFETY: test-owned buffer with no command pending.
        unsafe { std::slice::from_raw_parts(addr as *const u8, len) }.to_vec()
    }

    fn addr(p: NonNull<u8>) -> usize {
        p.as_ptr() as usize
    }

    /// With two of four buffers resident, a pooled buffer past them gives its pages back once
    /// its commit was pushed and the SQ is empty, unless a request holds it again; the first
    /// two keep theirs
    #[test]
    fn pool_buffers_past_the_resident_give_their_pages_back_after_their_reply() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        io.enable().unwrap();
        io.hooks.captured = Some(Vec::new());
        let ring = pool_ring(1, 4, 4);
        ring.keep_resident(2);
        let buf = ring.buf_size();
        let base = addr(ring.entries[0].block.0);
        let filled_with = |b: usize| {
            let bytes = bytes_at(base + b * buf, buf);
            let byte = bytes[0];
            bytes.iter().all(|&x| x == byte).then_some(byte)
        };
        let fetch = |idx: usize, b: usize, reply: Option<u8>| {
            let e = &ring.entries[idx];
            fake_fetch_pooled(
                e,
                40 + b as u64,
                fuse_opcode::FUSE_READ,
                &[0; 40],
                &[],
                (b * buf) as u32,
            );
            set_in_kernel(&ring, idx, 0);
            let mut handler = move |commit: RingCommit, _: SplitRequest<'_>| {
                if let Some(byte) = reply {
                    let fill = commit.fill(buf, |out: &mut [u8]| {
                        out.fill(byte);
                        Ok(out.len())
                    });
                    assert!(fill.unwrap().is_none(), "written in place");
                } else {
                    std::mem::forget(commit);
                }
            };
            ring.handle_fetch(e, &mut handler);
        };

        // Each entry's READ gets the buffer of its index and a reply of its own byte
        for b in 0..4 {
            fetch(b, b, Some(b as u8 + 1));
        }
        ring.flush_pending(&mut io).unwrap();
        assert_eq!(io.spent, [2, 3]);
        // The kernel lends buffer 3 to entry 1's next request, which is still held
        fetch(1, 3, None);
        // A commit still in the SQ keeps every buffer
        io.hooks.captured = None;
        // SAFETY: a NOP names no buffer.
        unsafe { io.io.submission().push(&nop_with_result(WAKE - 1, 0)) }.unwrap();
        ring.release_spent(&mut io);
        assert_eq!(filled_with(2), Some(3));
        assert_eq!(io.spent, [2, 3], "kept for a later pass");
        io.submit().unwrap();
        // ...and so does a CQE not yet handled
        ring.release_spent(&mut io);
        assert_eq!(filled_with(2), Some(3));
        io.io.completion().for_each(drop);

        ring.release_spent(&mut io);
        assert!(io.spent.is_empty());
        assert_eq!(
            (0..4).map(filled_with).collect::<Vec<_>>(),
            [Some(1), Some(2), Some(0), Some(4)],
            "buffer 2 released, buffer 3 held by entry 1"
        );
        for idx in 0..4 {
            *ring.entries[idx].state.lock() = EntryState::Dead;
        }
        let mut live = ring.live.lock();
        (live.in_kernel, live.outstanding) = (0, 0);
    }

    /// No buffer is spent without `keep_resident`, for a registered or zero-copy pool, or when
    /// the pool is no larger than the resident buffers; a plain pool next to a buffer table
    /// with zero-copy slots, as one that fell back from zero-copy has, spends them
    #[test]
    fn pools_keep_every_buffer_unless_told_and_unpinned() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        io.hooks.captured = Some(Vec::new());
        for (resident, registered, zero_copy, spent) in [
            (None, false, false, false),
            (Some(1), true, false, false),
            (Some(1), false, true, false),
            (Some(4), false, false, false),
            (Some(1), false, false, true),
        ] {
            let ring = Ring::new(7, true, not_fuse(), &[0], 4, 8192).unwrap();
            ring.fix_payloads(Payloads::Pool {
                nr_bufs: 4,
                registered,
                zero_copy,
            });
            ring.ring_thread.set(thread::current().id()).ok();
            ring.zero_copy_slots.store(true, Ordering::Relaxed);
            if let Some(resident) = resident {
                ring.keep_resident(resident);
            }
            let buf = ring.buf_size();
            for idx in 0..4 {
                let e = &ring.entries[idx];
                fake_fetch_pooled(
                    e,
                    50,
                    fuse_opcode::FUSE_READ,
                    &[0; 40],
                    &[],
                    (idx * buf) as u32,
                );
                set_in_kernel(&ring, idx, 0);
                let mut handler = |commit: RingCommit, _: SplitRequest<'_>| {
                    let _ = commit.fill(8, |out: &mut [u8]| Ok(out.len()));
                };
                ring.handle_fetch(e, &mut handler);
            }
            ring.flush_pending(&mut io).unwrap();
            let what = format!("{resident:?} registered {registered} zero-copy {zero_copy}");
            assert_eq!(!io.spent.is_empty(), spent, "{what}");
            io.spent.clear();
            for idx in 0..4 {
                *ring.entries[idx].state.lock() = EntryState::Dead;
            }
            ring.live.lock().in_kernel = 0;
        }
    }

    /// Spent buffers are counted queue by queue, each queue's pool at its own block, also for a
    /// pool smaller than its queue, and are released in runs of adjacent buffers
    #[test]
    fn buffers_past_the_resident_of_each_queue_are_released_in_runs() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        io.hooks.captured = Some(Vec::new());
        let ring = pool_ring(2, 4, 3);
        ring.keep_resident(1);
        let buf = ring.buf_size();
        // (entry, its pool buffer): queue 0's buffers 0 and 2, queue 1's 0, 1 and 2
        let fetches = [(0, 0), (1, 2), (4, 0), (5, 1), (6, 2)];
        for (idx, b) in fetches {
            let e = &ring.entries[idx];
            fake_fetch_pooled(
                e,
                60,
                fuse_opcode::FUSE_READ,
                &[0; 40],
                &[],
                (b * buf) as u32,
            );
            set_in_kernel(&ring, idx, 0);
            let mut handler = move |commit: RingCommit, _: SplitRequest<'_>| {
                let fill = commit.fill(buf, |out: &mut [u8]| {
                    out.fill(0x5a);
                    Ok(out.len())
                });
                assert!(fill.unwrap().is_none(), "written in place");
            };
            ring.handle_fetch(e, &mut handler);
        }
        ring.flush_pending(&mut io).unwrap();
        assert_eq!(
            io.spent,
            [2, 5, 6],
            "by the index RingMemory::payload takes"
        );
        ring.release_spent(&mut io);
        let base = addr(ring.mem.payload(0));
        for (slot, kept) in [(0, true), (2, false), (4, true), (5, false), (6, false)] {
            let bytes = bytes_at(base + slot * buf, buf);
            let want = if kept { 0x5a } else { 0 };
            assert!(bytes.iter().all(|&b| b == want), "buffer {slot}");
        }
        assert_eq!(ring.hooks.released.load(Ordering::Relaxed), 3);
        for (idx, _) in fetches {
            *ring.entries[idx].state.lock() = EntryState::Dead;
        }
        ring.live.lock().in_kernel = 0;
    }

    /// A CQE the kernel kept in its overflow list for a full CQ, as a fetch's could be, keeps
    /// every spent buffer until it is handled
    #[test]
    fn a_cqe_in_the_kernels_overflow_list_keeps_every_spent_buffer() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        io.enable().unwrap();
        io.hooks.captured = Some(Vec::new());
        let ring = pool_ring(1, 4, 4);
        ring.keep_resident(2);
        let buf = ring.buf_size();
        let e = &ring.entries[0];
        fake_fetch_pooled(
            e,
            70,
            fuse_opcode::FUSE_READ,
            &[0; 40],
            &[],
            (2 * buf) as u32,
        );
        set_in_kernel(&ring, 0, 0);
        let mut handler = move |commit: RingCommit, _: SplitRequest<'_>| {
            let fill = commit.fill(buf, |out: &mut [u8]| {
                out.fill(0x77);
                Ok(out.len())
            });
            assert!(fill.unwrap().is_none(), "written in place");
        };
        ring.handle_fetch(e, &mut handler);
        ring.flush_pending(&mut io).unwrap();
        assert_eq!(io.spent, [2]);
        io.hooks.captured = None;
        // One more NOP than the CQ holds: the last CQE goes to the overflow list
        for _ in 0..17 {
            io.push_or_submit(&nop_with_result(WAKE - 1, 0)).unwrap();
        }
        io.submit().unwrap();
        io.io.completion().for_each(drop);
        assert!(
            io.io.submission().cq_overflow(),
            "a CQE in the overflow list"
        );
        ring.release_spent(&mut io);
        let kept = bytes_at(addr(e.block.0) + 2 * buf, buf);
        assert!(
            kept.iter().all(|&b| b == 0x77),
            "released under an overflow"
        );
        io.io.submit_and_wait(1).unwrap();
        io.io.completion().for_each(drop);
        assert!(!io.io.submission().cq_overflow());
        ring.release_spent(&mut io);
        let released = bytes_at(addr(e.block.0) + 2 * buf, buf);
        assert!(
            released.iter().all(|&b| b == 0),
            "kept once the overflow was handled"
        );
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    #[test]
    fn pooled_fetch_reads_and_replies_through_its_buffer() {
        let ring = pool_ring(2, 4, 3);
        let buf = ring.buf_size();
        assert_eq!(buf, 8192);
        // Queue 1's pool starts at its first entry's buffer
        let block = ring.entries[4].own.ptr();
        let base = addr(block);
        // Addresses, not pointers, so the handlers stay `Send`
        let in_pool = move |offset: usize| base + offset;

        // A WRITE's data in buffer 2, and the reply written over it after dispatch
        let e = &ring.entries[5];
        assert_eq!((e.qid, e.block.0), (1, block));
        let data: Vec<u8> = (0..100u8).collect();
        fake_fetch_pooled(
            e,
            31,
            fuse_opcode::FUSE_WRITE,
            &[0; 40],
            &data,
            2 * buf as u32,
        );
        set_in_kernel(&ring, 5, 0);
        let mut handler = |commit: RingCommit, request: SplitRequest<'_>| {
            assert_eq!(request.payload, data);
            assert_eq!(request.payload.as_ptr() as usize, in_pool(2 * buf));
            assert_eq!(addr(commit.payload.ptr()), in_pool(2 * buf));
            let header = abi::fuse_out_header {
                len: 24,
                error: 0,
                unique: 31,
            };
            commit
                .commit(&[IoSlice::new(header.as_bytes()), IoSlice::new(&[9; 8])])
                .unwrap();
        };
        ring.handle_fetch(e, &mut handler);
        assert_eq!(state_name(e), "Pending");
        assert_eq!(u32_at(&header_bytes(e), PAYLOAD_SZ_OFFSET), 8);
        assert_eq!(bytes_at(in_pool(2 * buf), 8), [9; 8]);

        // A READ has no payload but its reply gets buffer 1
        let e = &ring.entries[6];
        fake_fetch_pooled(e, 32, fuse_opcode::FUSE_READ, &[0; 40], &[], buf as u32);
        set_in_kernel(&ring, 6, 0);
        let mut handler = |commit: RingCommit, request: SplitRequest<'_>| {
            assert!(request.payload.is_empty());
            assert_eq!(addr(commit.payload.ptr()), in_pool(buf));
            assert_eq!(commit.payload.cap(), buf);
            let fill = commit
                .fill(100, |out: &mut [u8]| {
                    out.fill(7);
                    Ok(100)
                })
                .unwrap();
            assert!(fill.is_none(), "written in place");
        };
        ring.handle_fetch(e, &mut handler);
        assert_eq!(state_name(e), "Pending");
        assert_eq!(ring.direct_fills(), 1);
        assert_eq!(u32_at(&header_bytes(e), PAYLOAD_SZ_OFFSET), 100);
        assert_eq!(bytes_at(in_pool(buf), 100), [7; 100]);

        // A RELEASE gets no buffer, so a reply payload is refused instead of landing in
        // buffer 0, which another request may own
        let e = &ring.entries[7];
        fake_fetch_pooled(e, 33, fuse_opcode::FUSE_RELEASE, &[0; 24], &[], 0);
        set_in_kernel(&ring, 7, 0);
        let before = bytes_at(base, 16);
        let mut handler = |commit: RingCommit, _: SplitRequest<'_>| {
            assert_eq!(commit.payload.cap(), 0);
            let header = abi::fuse_out_header {
                len: 20,
                error: 0,
                unique: 33,
            };
            commit
                .commit(&[IoSlice::new(header.as_bytes()), IoSlice::new(&[1; 4])])
                .unwrap();
        };
        ring.handle_fetch(e, &mut handler);
        let bytes = header_bytes(e);
        assert_eq!(u32_at(&bytes, 4) as i32, -libc::EINVAL);
        assert_eq!(u32_at(&bytes, PAYLOAD_SZ_OFFSET), 0);
        assert_eq!(bytes_at(base, 16), before);
        for idx in [5, 6, 7] {
            *ring.entries[idx].state.lock() = EntryState::Dead;
        }
        ring.live.lock().in_kernel = 0;
    }

    /// The kernel may read a reply as soon as its commit is queued, since the ring thread can
    /// push it at any moment from then on (and E4's zero-copy reads the payload in place). So
    /// the header, trailer and payload must be final by then, on every path that writes them:
    /// a direct commit from the handler or from another thread, a direct `fill`, and a reply
    /// deferred while the request's payload was borrowed
    #[test]
    fn a_reply_is_written_before_its_commit_is_queued() {
        const REPLY_LEN: usize = 100;
        let ring = pool_ring(1, 4, 4);
        let buf = ring.buf_size();
        let base = addr(ring.entries[0].own.ptr());
        // What the kernel would read at the instant each commit was queued
        let seen = Arc::new(Mutex::new(Vec::new()));
        *ring.hooks.queued.lock() = Some(Box::new({
            let seen = Arc::clone(&seen);
            move |e: &RingEntry| {
                let at = base + e.idx as usize * buf;
                seen.lock()
                    .push((e.idx, header_bytes(e), bytes_at(at, REPLY_LEN)));
            }
        }));
        let reply = move |unique: u64, byte: u8| {
            let header = abi::fuse_out_header {
                len: (OUT_HEADER_SZ + REPLY_LEN) as u32,
                error: 0,
                unique,
            };
            (header, [byte; REPLY_LEN])
        };

        // Entry i fetches into buffer i, so the hook knows where each reply lands
        let fetch = |idx: usize, unique: u64, opcode: fuse_opcode, payload: &[u8]| {
            let e = &ring.entries[idx];
            fake_fetch_pooled(e, unique, opcode, &[0; 40], payload, (idx * buf) as u32);
            set_in_kernel(&ring, idx, 0);
            e
        };

        // A READ answered from its handler: direct
        let e = fetch(0, 40, fuse_opcode::FUSE_READ, &[]);
        ring.handle_fetch(e, &mut |commit: RingCommit, _: SplitRequest<'_>| {
            let (h, data) = reply(40, 1);
            commit
                .commit(&[IoSlice::new(h.as_bytes()), IoSlice::new(&data)])
                .unwrap();
        });
        // A READ answered later from another thread: direct
        let e = fetch(1, 41, fuse_opcode::FUSE_READ, &[]);
        let mut held = None;
        ring.handle_fetch(e, &mut |commit: RingCommit, _: SplitRequest<'_>| {
            commit.reply_created();
            held = Some(commit);
        });
        let commit = held.unwrap();
        thread::spawn(move || {
            let (h, data) = reply(41, 2);
            commit.commit(&[IoSlice::new(h.as_bytes()), IoSlice::new(&data)])
        })
        .join()
        .unwrap()
        .unwrap();
        // A READ filled in place: direct
        let e = fetch(2, 42, fuse_opcode::FUSE_READ, &[]);
        ring.handle_fetch(e, &mut |commit: RingCommit, _: SplitRequest<'_>| {
            let fill = commit.fill(REPLY_LEN, |out: &mut [u8]| {
                out.fill(3);
                Ok(REPLY_LEN)
            });
            assert!(fill.unwrap().is_none(), "written in place");
        });
        // A WRITE answered while its payload is borrowed: deferred to the ring thread
        let e = fetch(3, 43, fuse_opcode::FUSE_WRITE, &[9; 64]);
        ring.handle_fetch(e, &mut |commit: RingCommit, _: SplitRequest<'_>| {
            let (h, data) = reply(43, 4);
            commit
                .commit(&[IoSlice::new(h.as_bytes()), IoSlice::new(&data)])
                .unwrap();
        });

        let seen = std::mem::take(&mut *seen.lock());
        assert_eq!(seen.iter().map(|s| s.0).collect::<Vec<_>>(), [0, 1, 2, 3]);
        for (idx, at_queue, payload) in seen {
            let e = &ring.entries[idx as usize];
            assert_eq!(state_name(e), "Pending");
            let (h, data) = reply(40 + u64::from(idx), idx as u8 + 1);
            let bytes = header_bytes(e);
            assert_eq!(
                &at_queue[..OUT_HEADER_SZ],
                h.as_bytes(),
                "entry {idx}: header"
            );
            assert_eq!(
                u32_at(&at_queue, PAYLOAD_SZ_OFFSET) as usize,
                REPLY_LEN,
                "entry {idx}: trailer"
            );
            assert_eq!(payload, data, "entry {idx}: payload");
            assert_eq!(
                at_queue, bytes,
                "entry {idx}: header area changed after queuing"
            );
            *e.state.lock() = EntryState::Dead;
        }
        ring.live.lock().in_kernel = 0;
    }

    #[test]
    fn pooled_fetch_outside_its_pool_is_answered_with_eio() {
        let ring = pool_ring(1, 4, 2);
        let buf = ring.buf_size() as u32;
        let e = &ring.entries[1];
        let mut handler =
            |_: RingCommit, _: SplitRequest<'_>| panic!("malformed requests are not dispatched");
        let write = fuse_opcode::FUSE_WRITE as u32;
        let getattr = fuse_opcode::FUSE_GETATTR as u32;
        for (unique, opcode, op_in, payload_sz, offset) in [
            (41, write, 40, 8, 100),
            (42, write, 40, 8, 2 * buf),
            (43, write, 40, 8, u32::MAX),
            (44, getattr, 16, 0, buf + 1),
        ] {
            fake_trailer(
                e,
                fetch_header(unique, opcode, &vec![0; op_in], payload_sz, offset),
            );
            set_in_kernel(&ring, 1, 0);
            ring.handle_fetch(e, &mut handler);
            assert_eq!(state_name(e), "Pending", "offset {offset}");
            let bytes = header_bytes(e);
            assert_eq!(u32_at(&bytes, 4) as i32, -libc::EIO, "offset {offset}");
            assert_eq!(u64_at(&bytes, 8), unique);
            std::mem::take(&mut ring.live.lock().pending);
            ring.live.lock().in_kernel = 0;
        }
        *e.state.lock() = EntryState::Dead;
    }

    /// Runs `set_up` with setup commands that complete with `results` in turn; every result
    /// must be used. Returns the outcome and the commands' SQEs.
    fn fake_set_up(
        io: &mut RingIo,
        ring: &Ring,
        setup: Setup,
        results: &[i32],
    ) -> (io::Result<Payloads>, Vec<[u8; 128]>) {
        io.hooks.fake_setup = Some(results.iter().copied().collect());
        io.hooks.setup_sqes.clear();
        let res = ring.set_up(io, setup);
        let left = io.hooks.fake_setup.take().unwrap();
        assert!(left.is_empty(), "{} results unused", left.len());
        (res, std::mem::take(&mut io.hooks.setup_sqes))
    }

    fn two_queue_ring() -> Arc<Ring> {
        Ring::new(7, true, not_fuse(), &[0, 1], 2, 8192).unwrap()
    }

    #[test]
    fn set_up_adds_a_queue_and_a_pool_per_queue() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let ring = two_queue_ring();
        let fd = ring.device.as_raw_fd() as u32;
        let (res, sqes) = fake_set_up(
            &mut io,
            &ring,
            Setup::Probe {
                nr_bufs: 3,
                zero_copy: false,
            },
            &[0; 4],
        );
        let pool = Payloads::Pool {
            nr_bufs: 3,
            registered: false,
            zero_copy: false,
        };
        assert_eq!(res.unwrap(), pool);
        assert_eq!(ring.payloads(), pool);
        assert_eq!(sqes.len(), 4);
        for (sqe, (cmd, qid)) in sqes.iter().zip([(3, 0), (4, 0), (3, 1), (4, 1)]) {
            assert_eq!(sqe[0], 46, "IORING_OP_URING_CMD128");
            assert_eq!(u32_at(sqe, 4), fd);
            assert_eq!(u32_at(sqe, 8), cmd, "ADD_QUEUE is 3, ADD_BUFPOOL 4");
            assert_eq!(u64_at(sqe, 16), 0, "no addr");
            assert_eq!(u32_at(sqe, 24), 0, "no len");
            assert_eq!(u64_at(sqe, 32), SETUP);
            assert_eq!(u64_at(sqe, 48), 0, "no flags: no zero copy");
            assert_eq!(u64_at(sqe, 56), 0, "no commit_id");
            assert_eq!(u16_at(sqe, 64), qid);
        }
        // fuse_uring_bufpool { uaddr, len, reserved } after the request's 24 bytes
        for (sqe, first) in [(&sqes[1], 0), (&sqes[3], 2)] {
            let block = ring.entries[first].block.0;
            assert_eq!(block, ring.entries[first].own.ptr());
            assert_eq!(u64_at(sqe, 72), block.as_ptr() as u64);
            assert_eq!(u32_at(sqe, 80), 3 * 8192);
            assert!(sqe[84..128].iter().all(|b| *b == 0));
        }
        assert!(sqes[0][66..128].iter().all(|b| *b == 0));
        // REGISTER then hands the kernel the header only
        for e in &ring.entries {
            let reg = sqe_bytes(ring.register_sqe(e));
            assert_eq!(u64_at(&reg, 16), e.iov.pooled.as_ptr() as u64);
            assert_eq!(u32_at(&reg, 24), 2);
            assert_eq!(e.iov.pooled[0].iov_base, e.header.0.as_ptr().cast());
            assert_eq!(e.iov.pooled[0].iov_len, HEADER_SZ);
            assert!(e.iov.pooled[1].iov_base.is_null());
            assert_eq!(e.iov.pooled[1].iov_len, 0);
        }
    }

    #[test]
    fn set_up_probe_and_refusals() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let probe = Setup::Probe {
            nr_bufs: 2,
            zero_copy: false,
        };
        let pool = Payloads::Pool {
            nr_bufs: 2,
            registered: false,
            zero_copy: false,
        };
        let (eagain, eintr, einval) = (-libc::EAGAIN, -libc::EINTR, -libc::EINVAL);

        // A kernel without ADD_QUEUE refuses the first with EINVAL
        let ring = two_queue_ring();
        let (res, sqes) = fake_set_up(&mut io, &ring, probe, &[einval]);
        assert_eq!(res.unwrap(), Payloads::PerEntry);
        assert_eq!(sqes.len(), 1);
        assert_eq!(ring.payloads(), Payloads::PerEntry);
        let e = &ring.entries[0];
        assert_eq!(
            u64_at(&sqe_bytes(ring.register_sqe(e)), 16),
            e.iov.own.as_ptr() as u64
        );

        // Not before INIT finished, or interrupted: retried
        let ring = two_queue_ring();
        let results = [eagain, eintr, 0, eagain, 0, 0, 0];
        let (res, sqes) = fake_set_up(&mut io, &ring, probe, &results);
        assert_eq!(res.unwrap(), pool);
        assert_eq!(sqes.len(), results.len());

        // PerEntry rings send nothing
        let ring = two_queue_ring();
        let (res, sqes) = fake_set_up(&mut io, &ring, Setup::Use(Payloads::PerEntry), &[]);
        assert_eq!(res.unwrap(), Payloads::PerEntry);
        assert!(sqes.is_empty());

        // Everything else ends the session, with the ring's payloads still open
        use io::ErrorKind::{AlreadyExists, InvalidInput, Other, PermissionDenied, WouldBlock};
        for (setup, results, kind) in [
            (probe, vec![-libc::EPERM], PermissionDenied),
            // Only the probe may find a kernel without queues
            (Setup::Use(pool), vec![einval], InvalidInput),
            (probe, vec![0, einval], InvalidInput),
            (probe, vec![0, 0, einval], InvalidInput),
            (probe, vec![0, -libc::EEXIST], AlreadyExists),
            (probe, vec![1], Other),
            (probe, vec![eagain; SETUP_RETRIES as usize + 1], WouldBlock),
        ] {
            let ring = two_queue_ring();
            let (res, _) = fake_set_up(&mut io, &ring, setup, &results);
            let err = res.unwrap_err();
            assert_eq!(err.kind(), kind, "{results:?}: {err}");
            assert!(err.to_string().starts_with("io_uring: ADD_"), "{err}");
            assert!(ring.payloads.get().is_none());
        }
    }

    #[test]
    fn a_pool_must_fit_in_u32() {
        let ring = two_queue_ring();
        let e = &ring.entries[0];
        let most = u32::MAX / 8192;
        assert!(ring.add_bufpool_sqe(e, most, false).is_ok());
        assert!(ring.add_bufpool_sqe(e, most + 1, false).is_err());
        assert!(ring.pool_len(u32::MAX).is_err());
    }

    /// `IORING_URING_CMD_FIXED` in `uring_cmd_flags`, and `buf_index`, in the uapi layout.
    const SQE_CMD_FLAGS_OFFSET: usize = 28;
    const SQE_BUF_INDEX_OFFSET: usize = 40;
    const IORING_URING_CMD_FIXED: u32 = 1;

    /// The fixed buffer an SQE names, `None` without `IORING_URING_CMD_FIXED`.
    fn fixed_index(sqe: &[u8; 128]) -> Option<u16> {
        (u32_at(sqe, SQE_CMD_FLAGS_OFFSET) & IORING_URING_CMD_FIXED != 0)
            .then(|| u16_at(sqe, SQE_BUF_INDEX_OFFSET))
    }

    /// A ring of three queues whose ids are not their slots, its pools registered for real
    /// (Linux 5.19), set up with faked ADD_QUEUE and ADD_BUFPOOL results.
    fn registered_ring(io: &mut RingIo) -> Arc<Ring> {
        let ring = Ring::new(7, true, not_fuse(), &[5, 9, 11], 2, 8192).unwrap();
        ring.register_pools(io, 2).unwrap();
        ring
    }

    /// Every command a registered queue sends that the kernel checks, ADD_BUFPOOL, REGISTER,
    /// COMMIT_AND_FETCH and their resubmissions, carries `IORING_URING_CMD_FIXED` and the
    /// queue's slot; ADD_QUEUE carries none, and an unregistered pool ring's commands none.
    #[test]
    fn registered_pools_name_their_slot_on_every_command() {
        for registered in [true, false] {
            let Some(mut io) = try_ring_io(16, 32) else {
                return;
            };
            let ring = if registered {
                registered_ring(&mut io)
            } else {
                Ring::new(7, true, not_fuse(), &[5, 9, 11], 2, 8192).unwrap()
            };
            let slot_of = |idx: u32| ring.entries[idx as usize].slot;
            assert_eq!(
                ring.entries.iter().map(|e| e.slot).collect::<Vec<_>>(),
                [0, 0, 1, 1, 2, 2]
            );
            let (res, setup) = fake_set_up(
                &mut io,
                &ring,
                Setup::Probe {
                    nr_bufs: 2,
                    zero_copy: false,
                },
                &[0; 6],
            );
            assert_eq!(
                res.unwrap(),
                Payloads::Pool {
                    nr_bufs: 2,
                    registered,
                    zero_copy: false
                }
            );
            assert_eq!(setup.len(), 6);
            for (n, sqe) in setup.iter().enumerate() {
                let (cmd, slot) = (u32_at(sqe, 8), (n / 2) as u16);
                match cmd {
                    3 => assert_eq!(fixed_index(sqe), None, "ADD_QUEUE {n}"),
                    4 => assert_eq!(fixed_index(sqe), registered.then_some(slot), "pool {n}"),
                    other => panic!("setup command {other}"),
                }
            }

            io.hooks.captured = Some(Vec::new());
            ring.register_all(&mut io).unwrap();
            {
                let mut live = ring.live.lock();
                for e in ring.entries.iter() {
                    *e.state.lock() = EntryState::Pending {
                        commit_id: 100 + u64::from(e.idx),
                    };
                    live.pending.push(e.idx);
                }
            }
            ring.flush_pending(&mut io).unwrap();
            ring.resubmit(&mut io, &ring.entries[3], 0).unwrap();
            ring.resubmit(&mut io, &ring.entries[4], 104).unwrap();
            let pushed = io.hooks.captured.take().unwrap();
            let commands: Vec<_> = pushed.iter().filter(|sqe| sqe[0] == 46).collect();
            assert_eq!(commands.len(), 6 + 6 + 2);
            for &sqe in &commands {
                let (_, idx) = decode(u64_at(sqe, 32));
                let what = (u32_at(sqe, 8), idx);
                assert!(matches!(what.0, 1 | 2), "{what:?}");
                assert_eq!(
                    fixed_index(sqe),
                    registered.then_some(slot_of(idx)),
                    "{what:?}"
                );
            }
            // The rest is the wake poll, whose op flags are its poll events
            assert_eq!(pushed.len(), commands.len() + 1);
            assert_eq!(pushed.iter().filter(|sqe| sqe[0] == 6).count(), 1);
            for e in ring.entries.iter() {
                *e.state.lock() = EntryState::Dead;
            }
            ring.live.lock().in_kernel = 0;
        }
    }

    /// Ring 0's decision must match what each ring registered, and a ring that ends with a
    /// buffer per entry unpins its table
    #[test]
    fn registration_must_match_the_decision() {
        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        let registered = Payloads::Pool {
            nr_bufs: 2,
            registered: true,
            zero_copy: false,
        };
        let plain = Payloads::Pool {
            nr_bufs: 2,
            registered: false,
            zero_copy: false,
        };
        let ring = registered_ring(&mut io);
        let (res, _) = fake_set_up(&mut io, &ring, Setup::Use(plain), &[]);
        assert!(res.unwrap_err().to_string().contains("registered=true"));
        let ring = two_queue_ring();
        let (res, _) = fake_set_up(&mut io, &ring, Setup::Use(registered), &[]);
        assert!(res.unwrap_err().to_string().contains("registered=false"));

        // The probe finds no pools: the table goes, so a new one can be registered
        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        let ring = registered_ring(&mut io);
        let (res, _) = fake_set_up(
            &mut io,
            &ring,
            Setup::Probe {
                nr_bufs: 2,
                zero_copy: false,
            },
            &[-libc::EINVAL],
        );
        assert_eq!(res.unwrap(), Payloads::PerEntry);
        assert!(!ring.pools_registered.load(Ordering::Acquire));
        assert_eq!(ring.pool_index(&ring.entries[0]), None);
        ring.register_pools(&mut io, 2).unwrap();
        // ... which a second table would not be
        let err = ring.register_pools(&mut io, 2).unwrap_err();
        let NewError::Refused { errno, err } = err else {
            panic!("not a refusal: {err}")
        };
        assert_eq!(errno, libc::EBUSY);
        // Not a memlock matter, so no memlock advice
        assert!(
            err.to_string().contains("refused the buffer table"),
            "{err}"
        );
        assert!(!err.to_string().contains("RLIMIT_MEMLOCK"), "{err}");

        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        let ring = registered_ring(&mut io);
        let (res, _) = fake_set_up(&mut io, &ring, Setup::Use(Payloads::PerEntry), &[]);
        assert_eq!(res.unwrap(), Payloads::PerEntry);
        assert!(!ring.pools_registered.load(Ordering::Acquire));
    }

    /// Set in the child of `memlock_limit_refuses_registration_by_name`.
    const MEMLOCK_CHILD: &str = "FUSER_TEST_MEMLOCK_CHILD";

    /// Pinning a pool beyond `RLIMIT_MEMLOCK` fails with an error that names the limit. The
    /// limit is lowered in a child process, as an unprivileged user when run as root, since
    /// it is process-wide and `CAP_IPC_LOCK` ignores it.
    #[test]
    fn memlock_limit_refuses_registration_by_name() {
        if std::env::var_os(MEMLOCK_CHILD).is_some() {
            memlock_child();
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "uring::ring::test::memlock_limit_refuses_registration_by_name",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(MEMLOCK_CHILD, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "child failed:\n{stdout}\n{stderr}");
        assert!(
            stderr.contains("memlock: refused") || stderr.contains("skipping"),
            "{stderr}"
        );
    }

    /// `VmPin` of this process in kB: the pages its io_urings hold pinned.
    fn vm_pin_kb() -> u64 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status
            .lines()
            .find_map(|l| l.strip_prefix("VmPin:"))
            .and_then(|v| v.trim().strip_suffix("kB"))
            .map(|v| v.trim().parse().unwrap())
            .unwrap()
    }

    /// A memlock refusal: `ENOMEM`, a message naming the limit, nothing pinned.
    fn assert_memlock_refusal(err: NewError, limit: u64) -> String {
        let NewError::Refused { errno, err } = err else {
            panic!("not a refusal: {err}")
        };
        assert_eq!(errno, libc::ENOMEM, "{err}");
        assert_eq!(err.kind(), io::ErrorKind::OutOfMemory, "{err}");
        let text = err.to_string();
        assert!(
            text.contains(&format!("RLIMIT_MEMLOCK is {limit} bytes")),
            "{text}"
        );
        assert!(text.contains("io_uring_register_bufpool"), "{text}");
        assert_eq!(vm_pin_kb(), 0, "pages stayed pinned after: {text}");
        text
    }

    fn memlock_child() {
        use nix::sys::resource::Resource;
        use nix::sys::resource::setrlimit;
        if nix::unistd::geteuid().is_root() {
            // CAP_IPC_LOCK is checked when the io_uring is created; nobody has none
            let nobody = nix::unistd::Uid::from_raw(65534);
            nix::unistd::setgid(nix::unistd::Gid::from_raw(65534)).unwrap();
            nix::unistd::setuid(nobody).unwrap();
        }
        const KIB64: usize = 64 << 10;
        // Only the soft limit moves, so it can be raised again below
        let (_, hard) = nix::sys::resource::getrlimit(Resource::RLIMIT_MEMLOCK).unwrap();
        if hard < 3 << 20 {
            eprintln!("skipping: the hard RLIMIT_MEMLOCK is {hard} bytes");
            return;
        }
        setrlimit(Resource::RLIMIT_MEMLOCK, 64 << 10, hard).unwrap();
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        // Below the first pool: one queue, 8 buffers of 64 KiB, 512 KiB against 64 KiB
        let ring = Ring::new(7, true, not_fuse(), &[0], 8, KIB64).unwrap();
        let text = assert_memlock_refusal(ring.register_pools(&mut io, 8).unwrap_err(), 64 << 10);
        assert!(
            text.starts_with("io_uring: registering ring 7's 1 buffer pools (524288 bytes"),
            "{text}"
        );
        assert!(!ring.pools_registered.load(Ordering::Acquire));
        eprintln!("memlock: refused: {text}");

        // Between one pool and the ring: 4 pools of 2 MiB against 3 MiB. The first fits and
        // the second does not; the whole table must go, not just the slots that failed. The
        // limit counts the user's pins in every process, so it leaves 1 MiB for the other
        // tests', and a single pool registered afterwards shows the first one did fit
        const MIB: usize = 1 << 20;
        let limit = 3u64 << 20;
        setrlimit(Resource::RLIMIT_MEMLOCK, limit, hard).unwrap();
        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        let ring = Ring::new(7, true, not_fuse(), &[0, 1, 2, 3], 2, MIB).unwrap();
        let text = assert_memlock_refusal(ring.register_pools(&mut io, 2).unwrap_err(), limit);
        assert!(!ring.pools_registered.load(Ordering::Acquire));
        assert_eq!(ring.payloads(), Payloads::PerEntry, "nothing decided");
        eprintln!("memlock: partial refused: {text}");
        let Some(mut one_io) = try_ring_io(8, 16) else {
            return;
        };
        let one = Ring::new(8, true, not_fuse(), &[0], 2, MIB).unwrap();
        assert_eq!(
            one.register_pools(&mut one_io, 2).unwrap(),
            2 * MIB,
            "one pool fits"
        );
        assert_eq!(vm_pin_kb(), 2048);
        drop(one_io);
        // io_uring unpins a closed ring's table in its exit work, a little later
        let deadline = Instant::now() + Duration::from_secs(5);
        while vm_pin_kb() != 0 {
            assert!(
                Instant::now() < deadline,
                "the closed ring's pool stays pinned"
            );
            thread::sleep(Duration::from_millis(10));
        }

        // The same through the session's entry point: a refusal, never a fallback
        let queues = crate::uring::possible_cpus().unwrap();
        if queues < 2 {
            eprintln!("skipping the RingSet case: one possible CPU, one pool");
            return;
        }
        match crate::uring::RingSet::new(
            not_fuse(),
            false,
            1,
            2,
            MIB,
            Some(crate::uring::Pools {
                register: true,
                ..crate::uring::Pools::plain(2)
            }),
        ) {
            Err(err) => {
                assert_memlock_refusal(err, limit);
            }
            Ok(set) => panic!("{queues} pools of 2 MiB registered under 3 MiB: {set:?}"),
        }
        eprintln!("memlock: RingSet refused");
    }

    /// Slot k of a registered ring's table holds queue k's pool. A one-byte READ_FIXED from
    /// `/dev/zero` into the last byte of each pool succeeds through the queue's slot and fails
    /// with `EFAULT` through another queue's (`validate_fixed_range`), so pools in the wrong
    /// slots, or one buffer short, fail here and not only against a FUSE kernel
    #[test]
    fn each_slot_holds_its_queues_pool() {
        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        let ring = registered_ring(&mut io);
        io.enable().unwrap();
        let zero = File::open("/dev/zero").unwrap();
        let firsts: Vec<&RingEntry> = ring
            .entries
            .chunk_by(|a, b| a.qid == b.qid)
            .map(|queue| &queue[0])
            .collect();
        assert_eq!(firsts.len(), 3);
        let pool_len = 2 * ring.buf_size();
        for (k, e) in firsts.iter().enumerate() {
            assert_eq!(usize::from(e.slot), k);
            // SAFETY: inside queue k's pool, in the ring's mapping; no command is pending.
            let last = unsafe { e.block.0.as_ptr().add(pool_len - 1) };
            for (slot, want) in [
                (k, 1),
                ((k + 1) % 3, -libc::EFAULT),
                ((k + 2) % 3, -libc::EFAULT),
            ] {
                // SAFETY: as above.
                unsafe { last.write(0xA5) };
                let sqe = opcode::ReadFixed::new(types::Fd(zero.as_raw_fd()), last, 1, slot as u16)
                    .build()
                    .user_data(77)
                    .into();
                // SAFETY: the buffer is the pool's last byte, alive for the whole test.
                unsafe { io.io.submission().push(&sqe) }.unwrap();
                io.io.submit_and_wait(1).unwrap();
                let cqe = io.io.completion().next().unwrap();
                assert_eq!(cqe.result(), want, "queue {k} through slot {slot}");
                // SAFETY: as above; the read completed.
                let byte = unsafe { last.read() };
                assert_eq!(
                    byte,
                    if want == 1 { 0 } else { 0xA5 },
                    "queue {k} slot {slot}"
                );
            }
        }
    }

    /// The locked-memory advice names only `io_uring_register_bufpool`, since zero-copy slots
    /// pin nothing; other refusals name every option that put something in the table
    #[test]
    fn registration_hints_name_what_helps() {
        let both = "io_uring_register_bufpool or io_uring_zero_copy";
        for errno in [libc::ENOMEM, libc::EPERM] {
            let hint = registration_hint(&io::Error::from_raw_os_error(errno), true, both);
            assert!(hint.contains("RLIMIT_MEMLOCK"), "{hint}");
            assert!(
                hint.ends_with("turn off io_uring_register_bufpool"),
                "{hint}"
            );
            assert!(!hint.contains("zero_copy"), "{hint}");
        }
        let hint = registration_hint(&io::Error::from_raw_os_error(libc::EINVAL), true, both);
        assert_eq!(
            hint,
            format!("the kernel refused the buffer table; turn off {both}")
        );
        // A table of zero-copy slots alone pins nothing, so no limit is to blame
        let hint = registration_hint(
            &io::Error::from_raw_os_error(libc::ENOMEM),
            false,
            "io_uring_zero_copy",
        );
        assert!(!hint.contains("RLIMIT_MEMLOCK"), "{hint}");
    }

    /// `cmd` bytes of an SQE128 start at byte 48: `fuse_uring_cmd_req.flags`, then
    /// `commit_id` at 56, `qid` at 64 and the union at 72
    const CMD: usize = 48;

    /// Whether `slot` exists in `io`'s fixed-buffer table: an update past its end is refused
    ///
    /// The probe is an update with an empty iovec, which pins nothing, so it holds under any
    /// `RLIMIT_MEMLOCK`; it empties the slot, so callers probe only slots that are empty
    fn slot_exists(io: &mut RingIo, slot: u32) -> bool {
        let empty = libc::iovec {
            iov_base: ptr::null_mut(),
            iov_len: 0,
        };
        // SAFETY: an empty iovec names no memory.
        unsafe {
            io.io
                .submitter()
                .register_buffers_update(slot, &[empty], None)
        }
        .is_ok()
    }

    #[test]
    fn zero_copy_set_up_registers_slots_and_asks_every_queue() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let ring = two_queue_ring();
        // No pools pinned: two empty pool slots, then one slot per entry, 2 queues of 2
        assert_eq!(ring.register_buffer_table(&mut io, None, true).unwrap(), 0);
        assert!(!ring.pools_registered.load(Ordering::Acquire));
        assert!(ring.zero_copy_slots.load(Ordering::Acquire));
        assert_eq!(ring.zero_copy_table_len(), 6);
        assert!(slot_exists(&mut io, 0) && slot_exists(&mut io, 5));
        assert!(!slot_exists(&mut io, 6));
        let probe = Setup::Probe {
            nr_bufs: 2,
            zero_copy: true,
        };
        let (res, sqes) = fake_set_up(&mut io, &ring, probe, &[0; 4]);
        let zero_copy = Payloads::Pool {
            nr_bufs: 2,
            registered: false,
            zero_copy: true,
        };
        assert_eq!(res.unwrap(), zero_copy);
        assert_eq!(ring.payloads(), zero_copy);
        assert!(ring.zero_copy.get().is_some());
        assert_eq!(sqes.len(), 4);
        for (sqe, cmd) in sqes.iter().zip([3, 4, 3, 4]) {
            assert_eq!(u32_at(sqe, 8), cmd);
            let flags = if cmd == 3 {
                abi::FUSE_URING_ZERO_COPY
            } else {
                0
            };
            assert_eq!(u64_at(sqe, CMD), flags, "only ADD_QUEUE carries the flag");
            assert_eq!(fixed_index(sqe), None, "unregistered pools");
        }
        for e in &ring.entries {
            let reg = sqe_bytes(ring.register_sqe(e));
            assert_eq!(u64_at(&reg, 16), e.iov.pooled.as_ptr() as u64);
            assert_eq!(
                u16_at(&reg, CMD + 24),
                2 + e.idx as u16,
                "ent_zero_copy_buf_index"
            );
            assert!(reg[CMD + 26..].iter().all(|b| *b == 0));
            assert_eq!(u64_at(&reg, CMD), 0, "REGISTER has no flags");
            assert_eq!(fixed_index(&reg), None);
        }
        // The bounce file has one region per entry, of one payload buffer
        let bounce = &ring.zero_copy.get().unwrap().bounce;
        assert_eq!(bounce.region, ring.buf_size());
        assert_eq!(bounce.file.metadata().unwrap().len(), 4 * 8192);
        let (offset, _) = bounce.region(3);
        assert_eq!(offset, 3 * 8192);
        let flags = crate::uring::mem::test::vm_flags(bounce.base.as_ptr() as usize);
        assert!(
            flags.split(' ').any(|f| f == "dc"),
            "MADV_DONTFORK: {flags}"
        );
    }

    /// Without CAP_SYS_ADMIN the probe's ADD_QUEUE gets EPERM before the queue exists, so it is
    /// retried without the flag and the session runs plain pools, keeping the table, whose
    /// zero-copy slots stay empty; only the probe may do that
    #[test]
    fn zero_copy_probe_falls_back_to_pools() {
        let (eperm, einval) = (-libc::EPERM, -libc::EINVAL);
        let probe = Setup::Probe {
            nr_bufs: 2,
            zero_copy: true,
        };
        let pools = Payloads::Pool {
            nr_bufs: 2,
            registered: false,
            zero_copy: false,
        };
        for (first, results, want) in [
            (eperm, vec![eperm, 0, 0, 0, 0], pools),
            (einval, vec![einval, 0, 0, 0, 0], pools),
            // A kernel without ADD_QUEUE refuses it both ways
            (einval, vec![einval, einval], Payloads::PerEntry),
        ] {
            let Some(mut io) = try_ring_io(8, 16) else {
                return;
            };
            let ring = two_queue_ring();
            ring.register_buffer_table(&mut io, None, true).unwrap();
            let (res, sqes) = fake_set_up(&mut io, &ring, probe, &results);
            assert_eq!(res.unwrap(), want, "{first}");
            assert!(ring.zero_copy.get().is_none());
            assert_eq!(u64_at(&sqes[0], CMD), abi::FUSE_URING_ZERO_COPY);
            assert!(
                sqes[1..].iter().all(|sqe| u64_at(sqe, CMD) == 0),
                "the retry and the rest ask for no zero-copy"
            );
            // Pool queues keep the table; per-entry queues drop it
            let kept = want == pools;
            assert_eq!(slot_exists(&mut io, 5), kept, "{first}");
            let reg = sqe_bytes(ring.register_sqe(&ring.entries[3]));
            assert_eq!(u16_at(&reg, CMD + 24), 0, "no slot index on a plain queue");
        }

        // A ring whose table has no zero-copy slots (RingSet gave up on them) asks for none
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let ring = two_queue_ring();
        let (res, sqes) = fake_set_up(&mut io, &ring, probe, &[0; 4]);
        assert_eq!(res.unwrap(), pools);
        assert!(sqes.iter().all(|sqe| u64_at(sqe, CMD) == 0));

        // Rings after the probe follow it: any refusal ends the session, and so does a
        // zero-copy decision on a ring without the slots
        let zero_copy = Setup::Use(Payloads::Pool {
            nr_bufs: 2,
            registered: false,
            zero_copy: true,
        });
        for results in [vec![eperm], vec![0, 0, eperm]] {
            let Some(mut io) = try_ring_io(8, 16) else {
                return;
            };
            let ring = two_queue_ring();
            ring.register_buffer_table(&mut io, None, true).unwrap();
            let (res, _) = fake_set_up(&mut io, &ring, zero_copy, &results);
            assert!(res.is_err(), "{results:?}");
        }
        let ring = two_queue_ring();
        let (res, sqes) = fake_set_up(&mut io, &ring, zero_copy, &[]);
        assert!(
            res.unwrap_err()
                .to_string()
                .contains("zero-copy slots=false"),
        );
        assert!(sqes.is_empty());
    }

    /// One ring's table holds registered pools and zero-copy slots side by side: slot k is
    /// queue k's pool and slot `queues + idx` entry idx's zero-copy slot, with no overlap.
    /// REGISTER names both (the pool as its fixed buffer, the slot in the command), and the
    /// kernel finds each pool at its slot and nothing in the zero-copy slots
    #[test]
    fn registered_pools_and_zero_copy_slots_share_one_table() {
        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        let ring = Ring::new(7, true, not_fuse(), &[5, 9, 11], 2, 8192).unwrap();
        let pool_len = 2 * ring.buf_size();
        assert_eq!(
            ring.register_buffer_table(&mut io, Some(2), true).unwrap(),
            3 * pool_len
        );
        assert!(ring.pools_registered.load(Ordering::Acquire));
        assert!(ring.zero_copy_slots.load(Ordering::Acquire));
        assert_eq!(ring.zero_copy_table_len(), 9);
        let pool_slots: Vec<u16> = ring.entries.iter().map(|e| e.slot).collect();
        let zero_copy_slots: Vec<u16> = ring
            .entries
            .iter()
            .map(|e| ring.zero_copy_slot(e))
            .collect();
        assert_eq!(pool_slots, [0, 0, 1, 1, 2, 2]);
        assert_eq!(zero_copy_slots, [3, 4, 5, 6, 7, 8]);
        assert!(slot_exists(&mut io, 8) && !slot_exists(&mut io, 9));

        let probe = Setup::Probe {
            nr_bufs: 2,
            zero_copy: true,
        };
        let (res, setup) = fake_set_up(&mut io, &ring, probe, &[0; 6]);
        assert_eq!(
            res.unwrap(),
            Payloads::Pool {
                nr_bufs: 2,
                registered: true,
                zero_copy: true,
            }
        );
        for (n, sqe) in setup.iter().enumerate() {
            let slot = (n / 2) as u16;
            match u32_at(sqe, 8) {
                3 => {
                    assert_eq!(u64_at(sqe, CMD), abi::FUSE_URING_ZERO_COPY, "ADD_QUEUE {n}");
                    assert_eq!(fixed_index(sqe), None, "ADD_QUEUE {n}");
                }
                4 => assert_eq!(fixed_index(sqe), Some(slot), "ADD_BUFPOOL {n}"),
                other => panic!("setup command {other}"),
            }
        }
        for e in ring.entries.iter() {
            let reg = sqe_bytes(ring.register_sqe(e));
            assert_eq!(fixed_index(&reg), Some(e.slot), "entry {}", e.idx);
            assert_eq!(
                u16_at(&reg, CMD + 24),
                ring.zero_copy_slot(e),
                "entry {}",
                e.idx
            );
            let commit = sqe_bytes(ring.commit_sqe(e, 9));
            assert_eq!(fixed_index(&commit), Some(e.slot));
            assert_eq!(
                u16_at(&commit, CMD + 24),
                0,
                "COMMIT names no zero-copy slot"
            );
        }

        // Through the kernel: one-byte READ_FIXEDs from /dev/zero
        io.enable().unwrap();
        let zero = File::open("/dev/zero").unwrap();
        let mut read_fixed = |at: *mut u8, slot: u16| -> i32 {
            let sqe = opcode::ReadFixed::new(types::Fd(zero.as_raw_fd()), at, 1, slot)
                .build()
                .user_data(77)
                .into();
            // SAFETY: `at` is a byte that stays alive for the whole test.
            unsafe { io.io.submission().push(&sqe) }.unwrap();
            io.io.submit_and_wait(1).unwrap();
            io.io.completion().next().unwrap().result()
        };
        for (k, e) in ring.entries.chunks(2).map(|q| &q[0]).enumerate() {
            // SAFETY: inside queue k's pool, in the ring's mapping; no command is pending.
            let last = unsafe { e.block.0.as_ptr().add(pool_len - 1) };
            assert_eq!(read_fixed(last, k as u16), 1, "pool {k} at slot {k}");
            for slot in 3..9 {
                assert_eq!(
                    read_fixed(last, slot),
                    -libc::EFAULT,
                    "zero-copy slot {slot} is empty"
                );
            }
        }
    }

    /// A ring of `queues` queues of `depth` entries on zero-copy pool queues of `nr_bufs`
    /// buffers of `buf` bytes, as if setup had made them, owned by the calling thread
    fn zero_copy_ring(queues: u16, depth: u32, nr_bufs: u32, buf: usize) -> Arc<Ring> {
        let qids: Vec<u16> = (0..queues).collect();
        let ring = Ring::new(7, true, not_fuse(), &qids, depth, buf).unwrap();
        ring.fix_payloads(Payloads::Pool {
            nr_bufs,
            registered: false,
            zero_copy: true,
        });
        ring.ring_thread.set(thread::current().id()).ok();
        let bounce = Bounce::new(ring.entries.len(), ring.buf_size()).unwrap();
        ring.zero_copy
            .set(ZeroCopyRing {
                bounce,
                bounced: AtomicBool::new(false),
                bounced_writes: AtomicBool::new(false),
                adaptive: None,
            })
            .unwrap();
        ring
    }

    /// What the kernel writes for a zero-copied READ of `size` bytes: no payload, no buffer
    fn fake_zero_copied_read(e: &RingEntry, unique: u64, size: u32) {
        let op_in = crate::uring::fetch::test::read_in(0, size);
        fake_fetch_pooled(e, unique, fuse_opcode::FUSE_READ, &op_in, &[], 0);
        // SAFETY: test-owned entry with no command pending.
        unsafe {
            ptr::write_unaligned(
                e.header.0.as_ptr().add(FLAGS_OFFSET).cast::<u64>(),
                abi::FUSE_URING_ENT_ZERO_COPY,
            );
        }
    }

    fn queued_read(e: &RingEntry) -> Option<(String, u64, u32)> {
        match &*e.state.lock() {
            EntryState::Io {
                op: read,
                pushed: false,
                ..
            } => Some((format!("{:?}", read.file), read.offset, read.len)),
            _ => None,
        }
    }

    /// Every reply to a zero-copied READ ends in the reader's pages or in a header-only commit:
    /// `read_from` and bytes queue a fixed read, errors and empty replies commit at once, and
    /// nothing is written into the pool, whose buffer 0 another entry may hold
    #[test]
    fn zero_copied_read_replies_queue_a_fixed_read() {
        let ring = zero_copy_ring(1, 4, 4, 8192);
        let buf = ring.buf_size();
        let pool0 = ring.entries[0].own.ptr();
        // SAFETY: test-owned pool buffer with no command pending.
        unsafe { ptr::write_bytes(pool0.as_ptr(), 0xEE, buf) };
        let file = Arc::new(tempfile::tempfile().unwrap());
        let reply_with =
            |idx: usize, unique: u64, size: u32, f: &mut (dyn FnMut(RingCommit) + Send)| {
                let e = &ring.entries[idx];
                fake_zero_copied_read(e, unique, size);
                set_in_kernel(&ring, idx, 0);
                ring.handle_fetch(e, &mut |commit: RingCommit, request: SplitRequest<'_>| {
                    assert!(commit.is_zero_copy());
                    assert!(commit.zero_copy_queue());
                    assert_eq!(commit.payload.cap(), 0, "no buffer");
                    assert!(request.payload.is_empty());
                    f(commit);
                });
                e
            };

        // Several extents, in order, without the empty one in the middle; `ReplyData` cut them
        // to the read's size
        let e = reply_with(0, 69, 4096, &mut |commit| {
            let extent = |offset, len| Extent::new(Arc::clone(&file), offset, len);
            commit
                .read_from(vec![
                    extent(0, 3000),
                    extent(0, 0),
                    extent(5000, 1000),
                    extent(0, 9),
                ])
                .unwrap();
        });
        match &*e.state.lock() {
            EntryState::Io {
                op, pushed: false, ..
            } => {
                let lanes: Vec<(u64, u32, u32)> = op
                    .lanes
                    .lanes
                    .iter()
                    .map(|lane| (lane.extent.offset, lane.extent.len, lane.at))
                    .collect();
                assert_eq!(
                    (op.offset, op.len, lanes),
                    (0, 3000, vec![(5000, 1000, 3000), (0, 9, 4000)])
                );
            }
            other => panic!("not a queued read: {other:?}"),
        }
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel -= 1;
        std::mem::take(&mut ring.live.lock().pending);

        // read_from: the file, at the offset and length asked for
        let e = reply_with(0, 70, 4096, &mut |commit| {
            let file: Box<dyn AsFd + Send> = Box::new(Arc::clone(&file));
            commit
                .read_from(vec![Extent::new(file, 12288, 4096)])
                .unwrap();
        });
        let (source, offset, len) = queued_read(e).unwrap();
        assert!(source.starts_with("File("), "{source}");
        assert_eq!((offset, len), (12288, 4096));
        assert_eq!(ring.live.lock().pending, [0]);

        // Bytes from data(): into the entry's bounce region, then a fixed read from there
        let e = reply_with(1, 71, 4096, &mut |commit| {
            let header = success_header(71, 100);
            let data = [7u8; 100];
            commit
                .commit(&[IoSlice::new(header.as_bytes()), IoSlice::new(&data)])
                .unwrap();
        });
        let (source, offset, len) = queued_read(e).unwrap();
        assert_eq!((source.as_str(), offset, len), ("Bounce", 8192, 100));
        let (_, at) = ring.zero_copy.get().unwrap().bounce.region(1);
        assert_eq!(bytes_at(addr(at), 100), [7; 100]);
        assert!(
            ring.zero_copy
                .get()
                .unwrap()
                .bounced
                .load(Ordering::Relaxed)
        );

        // fill(): the closure writes the bounce region, and only its count is read
        let e = reply_with(2, 72, 4096, &mut |commit| {
            let fill = commit.fill(4096, |out: &mut [u8]| {
                assert_eq!(out.len(), 4096);
                out[..300].fill(9);
                Ok(300)
            });
            assert!(fill.unwrap().is_none());
        });
        let (source, offset, len) = queued_read(e).unwrap();
        assert_eq!((source.as_str(), offset, len), ("Bounce", 2 * 8192, 300));
        let (_, at) = ring.zero_copy.get().unwrap().bounce.region(2);
        assert_eq!(bytes_at(addr(at), 300), [9; 300]);

        // Header-only replies are committed at once: an error, an empty fill, read_from of 0
        let header_only = |idx: usize, f: &mut (dyn FnMut(RingCommit) + Send), error: i32| {
            for (n, idx) in [idx].into_iter().enumerate() {
                std::mem::take(&mut ring.live.lock().pending);
                let e = reply_with(idx, 80 + n as u64, 4096, f);
                assert_eq!(state_name(e), "Pending");
                let bytes = header_bytes(e);
                assert_eq!(u32_at(&bytes, 0), 16);
                assert_eq!(u32_at(&bytes, 4) as i32, error);
                assert_eq!(u32_at(&bytes, PAYLOAD_SZ_OFFSET), 0);
                *e.state.lock() = EntryState::Dead;
                ring.live.lock().in_kernel -= 1;
            }
        };
        header_only(
            3,
            &mut |commit| commit.commit_errno(Errno::ENOENT),
            -libc::ENOENT,
        );
        header_only(
            3,
            &mut |commit| {
                assert!(commit.fill(10, |_| Ok(0)).unwrap().is_none());
            },
            0,
        );
        header_only(
            3,
            &mut |commit| {
                let file: Box<dyn AsFd + Send> = Box::new(Arc::clone(&file));
                commit.read_from(vec![Extent::new(file, 0, 0)]).unwrap();
            },
            0,
        );
        // An offset io_uring would take as "the file position", or past the largest offset
        for offset in [u64::MAX, i64::MAX as u64] {
            header_only(
                3,
                &mut |commit| {
                    let file: Box<dyn AsFd + Send> = Box::new(Arc::clone(&file));
                    commit
                        .read_from(vec![Extent::new(file, offset, 10)])
                        .unwrap();
                },
                -libc::EINVAL,
            );
        }
        // More bytes than the read asked for, or a fill larger than it: refused
        header_only(
            3,
            &mut |commit| {
                let header = success_header(80, 4097);
                let data = vec![1u8; 4097];
                commit
                    .commit(&[IoSlice::new(header.as_bytes()), IoSlice::new(&data)])
                    .unwrap();
            },
            -libc::EIO,
        );
        header_only(
            3,
            &mut |commit| {
                assert!(commit.fill(4097, |_| Ok(1)).unwrap().is_none());
            },
            -libc::EINVAL,
        );
        header_only(
            3,
            &mut |commit| {
                assert!(commit.fill(4096, |_| Err(Errno::EROFS)).unwrap().is_none());
            },
            -libc::EROFS,
        );

        // A second reply finds the fixed read queued
        let commit = RingCommit {
            ring: Arc::clone(&ring),
            idx: 0,
            commit_id: 70,
            payload: PayloadBuf::NONE,
            zero_copy: Some(ZeroCopied::Read(ZeroCopyRead { len: 4096 })),
        };
        let file2: Box<dyn AsFd + Send> = Box::new(Arc::clone(&file));
        assert!(
            commit.read_from(vec![Extent::new(file2, 0, 1)]).is_err(),
            "duplicate"
        );
        assert!(queued_read(&ring.entries[0]).is_some());

        // The pool was never written, and the entries were counted in the kernel
        assert_eq!(bytes_at(addr(pool0), buf), vec![0xEE; buf]);
        {
            let live = ring.live.lock();
            assert_eq!(live.outstanding, 0);
            assert_eq!(live.in_kernel, 3);
        }
        for e in ring.entries.iter() {
            *e.state.lock() = EntryState::Dead;
        }
        let mut live = ring.live.lock();
        live.in_kernel = 0;
        live.pending.clear();
    }

    /// A handler for fixed-operation CQEs that must not dispatch anything
    fn no_dispatch() -> impl FnMut(RingCommit, SplitRequest<'_>) + Send {
        |_: RingCommit, _: SplitRequest<'_>| panic!("nothing is dispatched")
    }

    /// Bytes of a fixed-read SQE: `off` at 8, `addr` at 16, `len` at 24, `user_data` at 32 and
    /// `buf_index` at 40
    fn op_sqe_fields(sqe: &[u8; 128]) -> (u8, u64, u64, u32, u64, u16) {
        (
            sqe[0],
            u64_at(sqe, 8),
            u64_at(sqe, 16),
            u32_at(sqe, 24),
            u64_at(sqe, 32),
            u16_at(sqe, 40),
        )
    }

    /// Made-up fixed-read results through `read_done`: a short read continues at `done` in
    /// both the pages and the source, an error after some bytes replies with them, `-EAGAIN`
    /// and `-EINTR` resubmit the same range a bounded number of times, and only the final
    /// result queues the commit
    #[test]
    fn fixed_read_results_drive_the_continuation() {
        let Some(mut io) = try_ring_io(2048, 4096) else {
            return;
        };
        let ring = zero_copy_ring(1, 2, 2, 8192);
        let file = Arc::new(tempfile::tempfile().unwrap());
        let e = &ring.entries[1];
        let slot = ring.zero_copy_slot(e);
        let in_io = |commit_id: u64, len: u32| {
            std::mem::take(&mut *ring.hooks.op_sqes.lock());
            std::mem::take(&mut ring.live.lock().pending);
            ring.live.lock().in_kernel = 1;
            let file: Box<dyn AsFd + Send> = Box::new(Arc::clone(&file));
            *e.state.lock() = EntryState::Io {
                commit_id,
                op: FixedOp::new(OpFile::File(file), 1000, len, Then::ReadReply),
                pushed: true,
            };
        };
        let last_sqe = || *ring.hooks.op_sqes.lock().last().expect("a read was pushed");
        let replied = |unique: u64| -> (i32, u32) {
            assert_eq!(state_name(e), "Pending");
            assert_eq!(ring.live.lock().pending, [e.idx]);
            assert_eq!(
                ring.live.lock().in_kernel,
                1,
                "still counted until its commit"
            );
            let bytes = header_bytes(e);
            assert_eq!(u64_at(&bytes, 8), unique);
            let n = u32_at(&bytes, PAYLOAD_SZ_OFFSET);
            assert_eq!(u32_at(&bytes, 0), 16 + n);
            (u32_at(&bytes, 4) as i32, n)
        };
        let ud = user_data(e.qid, e.idx) | FIXED_OP;

        // Short, then the rest: the continuation lands at byte 100 of the pages and reads
        // the source from offset 1100
        in_io(81, 300);
        ring.op_done(&mut io, e, 100, &mut no_dispatch()).unwrap();
        assert_eq!(state_name(e), "Io");
        assert_eq!(op_sqe_fields(&last_sqe()), (4, 1100, 100, 200, ud, slot));
        ring.op_done(&mut io, e, 150, &mut no_dispatch()).unwrap();
        assert_eq!(op_sqe_fields(&last_sqe()), (4, 1250, 250, 50, ud, slot));
        ring.op_done(&mut io, e, 50, &mut no_dispatch()).unwrap();
        assert_eq!(replied(81), (0, 300));
        assert_eq!(ring.hooks.op_sqes.lock().len(), 2);

        // An error after some bytes replies with those bytes
        in_io(82, 300);
        ring.op_done(&mut io, e, 100, &mut no_dispatch()).unwrap();
        ring.op_done(&mut io, e, -libc::EIO, &mut no_dispatch())
            .unwrap();
        assert_eq!(replied(82), (0, 100));

        // An error before any byte is the reply
        in_io(83, 300);
        ring.op_done(&mut io, e, -libc::EBADF, &mut no_dispatch())
            .unwrap();
        assert_eq!(replied(83), (-libc::EBADF, 0));

        // EAGAIN and EINTR resubmit the same range, before and after a short read
        in_io(84, 300);
        ring.op_done(&mut io, e, -libc::EAGAIN, &mut no_dispatch())
            .unwrap();
        assert_eq!(op_sqe_fields(&last_sqe()), (4, 1000, 0, 300, ud, slot));
        ring.op_done(&mut io, e, 120, &mut no_dispatch()).unwrap();
        ring.op_done(&mut io, e, -libc::EINTR, &mut no_dispatch())
            .unwrap();
        assert_eq!(op_sqe_fields(&last_sqe()), (4, 1120, 120, 180, ud, slot));
        ring.op_done(&mut io, e, 180, &mut no_dispatch()).unwrap();
        assert_eq!(replied(84), (0, 300));

        // A source that never makes progress is given up on, with what landed
        // A fresh ring each time, since the pushed SQEs are never submitted
        let mut io = try_ring_io(2048, 4096).unwrap();
        in_io(85, 300);
        ring.op_done(&mut io, e, 10, &mut no_dispatch()).unwrap();
        for _ in 0..OP_RETRIES {
            ring.op_done(&mut io, e, -libc::EAGAIN, &mut no_dispatch())
                .unwrap();
            assert_eq!(state_name(e), "Io");
        }
        ring.op_done(&mut io, e, -libc::EAGAIN, &mut no_dispatch())
            .unwrap();
        assert_eq!(replied(85), (0, 10));
        // A fresh ring each time, since the pushed SQEs are never submitted
        let mut io = try_ring_io(2048, 4096).unwrap();
        in_io(86, 300);
        for _ in 0..=OP_RETRIES {
            ring.op_done(&mut io, e, -libc::EINTR, &mut no_dispatch())
                .unwrap();
        }
        assert_eq!(replied(86), (-libc::EIO, 0));
        // Progress resets the count
        // A fresh ring each time, since the pushed SQEs are never submitted
        let mut io = try_ring_io(2048, 4096).unwrap();
        in_io(87, 3000);
        for _ in 0..OP_RETRIES {
            ring.op_done(&mut io, e, -libc::EAGAIN, &mut no_dispatch())
                .unwrap();
        }
        ring.op_done(&mut io, e, 1, &mut no_dispatch()).unwrap();
        for _ in 0..OP_RETRIES {
            ring.op_done(&mut io, e, -libc::EAGAIN, &mut no_dispatch())
                .unwrap();
        }
        assert_eq!(state_name(e), "Io", "the count started over after the byte");

        // A CQE for an entry that is not reading is ignored
        *e.state.lock() = EntryState::Dead;
        ring.op_done(&mut io, e, 5, &mut no_dispatch()).unwrap();
        assert_eq!(state_name(e), "Dead");
        ring.live.lock().in_kernel = 0;
        ring.live.lock().pending.clear();
    }

    /// Made-up fixed-read results for a reply of three extents: all three reads are pushed at
    /// once, each into its place in the pages, a short read within one continues it, CQEs
    /// come in any order, the reply is the bytes up to the first extent that ends early (or
    /// fails after earlier bytes), and only the last CQE queues the commit
    #[test]
    fn extents_are_read_at_once_into_the_pages() {
        let Some(mut io) = try_ring_io(2048, 4096) else {
            return;
        };
        let ring = zero_copy_ring(1, 2, 2, 8192);
        let files: Vec<Arc<File>> = (0..3)
            .map(|_| Arc::new(tempfile::tempfile().unwrap()))
            .collect();
        let fds: Vec<u32> = files.iter().map(|f| f.as_raw_fd() as u32).collect();
        let e = &ring.entries[1];
        let slot = ring.zero_copy_slot(e);
        let ud = user_data(e.qid, e.idx) | FIXED_OP;
        // Extents of 300 bytes at 1000, 200 at 50 and 100 at 7, of files 0, 1 and 2, queued
        // and flushed as `read_from` and the ring thread do
        let in_io = |io: &mut RingIo, commit_id: u64| {
            std::mem::take(&mut *ring.hooks.op_sqes.lock());
            ring.live.lock().in_kernel = 1;
            let extent = |i: usize, offset, len| Extent::new(Arc::clone(&files[i]), offset, len);
            *e.state.lock() = EntryState::Io {
                commit_id,
                op: FixedOp::read(
                    [extent(0, 1000, 300), extent(1, 50, 200), extent(2, 7, 100)],
                    LANES,
                )
                .expect("extents with bytes to read"),
                pushed: false,
            };
            ring.flush_one(io, e.idx).unwrap();
        };
        // (fd, file offset, page address, length, user_data) of the pushed reads
        let reads = || -> Vec<(u32, u64, u64, u32, u64)> {
            ring.hooks
                .op_sqes
                .lock()
                .iter()
                .map(|sqe| {
                    let (opcode, offset, addr, len, user_data, buf_index) = op_sqe_fields(sqe);
                    assert_eq!((opcode, buf_index), (4, slot));
                    (u32_at(sqe, 4), offset, addr, len, user_data)
                })
                .collect()
        };
        let lane = |n: u64| ud | (n << LANE_SHIFT);
        let lead = |io: &mut RingIo, res: i32| {
            ring.op_done(io, e, res, &mut no_dispatch()).unwrap();
        };
        let lane_done = |io: &mut RingIo, slot: usize, res: i32| {
            ring.lane_done(io, e, slot, res).unwrap();
        };
        let replied = |unique: u64| -> (i32, u32) {
            assert_eq!(state_name(e), "Pending");
            assert_eq!(ring.live.lock().pending, [e.idx]);
            assert_eq!(ring.live.lock().in_kernel, 1, "counted until its commit");
            let bytes = header_bytes(e);
            assert_eq!(u64_at(&bytes, 8), unique);
            let n = u32_at(&bytes, PAYLOAD_SZ_OFFSET);
            assert_eq!(u32_at(&bytes, 0), 16 + n);
            std::mem::take(&mut ring.live.lock().pending);
            (u32_at(&bytes, 4) as i32, n)
        };

        // Every extent whole, the last first and the middle one in two reads
        in_io(&mut io, 90);
        assert_eq!(
            reads(),
            [
                (fds[0], 1000, 0, 300, ud),
                (fds[1], 50, 300, 200, lane(1)),
                (fds[2], 7, 500, 100, lane(2)),
            ],
            "all three in flight at once"
        );
        lane_done(&mut io, 1, 100);
        lead(&mut io, 300);
        lane_done(&mut io, 0, 120);
        assert_eq!(reads()[3], (fds[1], 170, 420, 80, lane(1)));
        assert_eq!(state_name(e), "Io", "no commit before the last extent");
        lane_done(&mut io, 0, 80);
        assert_eq!(replied(90), (0, 600));
        assert_eq!(reads().len(), 4);

        // The middle extent's file ends after 50 bytes: the reply is the first 350 bytes,
        // although the third extent's bytes landed, and it waits for the third's CQE
        in_io(&mut io, 91);
        lead(&mut io, 300);
        lane_done(&mut io, 0, 50);
        lane_done(&mut io, 0, 0);
        assert_eq!(state_name(e), "Io", "the third extent is still in flight");
        lane_done(&mut io, 1, 100);
        assert_eq!(replied(91), (0, 350));

        // An error at the first byte of the middle extent, or in the last one, replies with
        // the bytes before it
        in_io(&mut io, 92);
        lane_done(&mut io, 0, -libc::EBADF);
        lane_done(&mut io, 1, 100);
        lead(&mut io, 300);
        assert_eq!(replied(92), (0, 300));
        in_io(&mut io, 93);
        lead(&mut io, 300);
        lane_done(&mut io, 0, 200);
        lane_done(&mut io, 1, -libc::EIO);
        assert_eq!(replied(93), (0, 500));

        // An error before any byte is the reply, once the extents in flight are done; so is
        // a first extent that ends early, whatever the others read
        in_io(&mut io, 95);
        lead(&mut io, -libc::EBADF);
        assert_eq!(state_name(e), "Io", "the other extents are still in flight");
        lane_done(&mut io, 0, 200);
        lane_done(&mut io, 1, 100);
        assert_eq!(replied(95), (-libc::EBADF, 0));
        in_io(&mut io, 96);
        lane_done(&mut io, 0, 200);
        lane_done(&mut io, 1, 100);
        lead(&mut io, 30);
        lead(&mut io, 0);
        assert_eq!(replied(96), (0, 30));

        // A connection that ends mid-read cancels what is in flight: the reply is still the
        // bytes before the first cancelled extent, after the last CQE
        in_io(&mut io, 97);
        lead(&mut io, 300);
        lane_done(&mut io, 1, -libc::ECANCELED);
        assert_eq!(state_name(e), "Io");
        lane_done(&mut io, 0, -libc::ECANCELED);
        assert_eq!(replied(97), (0, 300));

        // EAGAIN or EINTR in the middle extent resubmits it where it stands
        // A fresh ring, since the pushed SQEs are never submitted
        let mut io = try_ring_io(2048, 4096).unwrap();
        in_io(&mut io, 98);
        lane_done(&mut io, 0, 10);
        lane_done(&mut io, 0, -libc::EAGAIN);
        assert_eq!(reads().last(), Some(&(fds[1], 60, 310, 190, lane(1))));
        lane_done(&mut io, 0, -libc::EINTR);
        assert_eq!(reads().last(), Some(&(fds[1], 60, 310, 190, lane(1))));
        assert_eq!(reads().len(), 6, "pushed again after each");
        lane_done(&mut io, 0, 190);
        lead(&mut io, 300);
        lane_done(&mut io, 1, 100);
        assert_eq!(replied(98), (0, 600));

        // A middle extent that never makes progress is given up on, with what landed
        let mut io = try_ring_io(2048, 4096).unwrap();
        in_io(&mut io, 99);
        lead(&mut io, 300);
        lane_done(&mut io, 1, 100);
        lane_done(&mut io, 0, 10);
        for _ in 0..=OP_RETRIES {
            lane_done(&mut io, 0, -libc::EAGAIN);
        }
        assert_eq!(replied(99), (0, 310));

        // A CQE for a slot with nothing in flight changes nothing
        let mut io = try_ring_io(2048, 4096).unwrap();
        in_io(&mut io, 100);
        lane_done(&mut io, 5, 100);
        lane_done(&mut io, 0, 200);
        lane_done(&mut io, 0, 200);
        lead(&mut io, 300);
        lane_done(&mut io, 1, 100);
        assert_eq!(replied(100), (0, 600));

        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
        ring.live.lock().pending.clear();
    }

    /// More extents than `LANES`: that many are in flight beside the first, each that ends
    /// whole frees its slot for the next, and none is pushed after one that ends early
    #[test]
    fn extents_beyond_the_lanes_wait_for_a_slot() {
        let Some(mut io) = try_ring_io(2048, 4096) else {
            return;
        };
        let ring = zero_copy_ring(1, 2, 2, 8192);
        let file = Arc::new(tempfile::tempfile().unwrap());
        let e = &ring.entries[1];
        let count = LANES + 4;
        ring.live.lock().in_kernel = 1;
        let extents = (0..=count as u64).map(|i| Extent::new(Arc::clone(&file), i * 100, 10));
        *e.state.lock() = EntryState::Io {
            commit_id: 7,
            op: FixedOp::read(extents, LANES).expect("extents with bytes to read"),
            pushed: false,
        };
        ring.flush_one(&mut io, e.idx).unwrap();
        // (file offset, page address, lane tag) of the pushed reads
        let reads = || -> Vec<(u64, u64, u64)> {
            ring.hooks
                .op_sqes
                .lock()
                .iter()
                .map(|sqe| {
                    let (_, offset, addr, _, user_data, _) = op_sqe_fields(sqe);
                    (offset, addr, (user_data >> LANE_SHIFT) & LANE_MASK)
                })
                .collect()
        };
        assert_eq!(reads().len(), 1 + LANES, "the first extent and LANES more");
        assert_eq!(
            reads()[LANES],
            (LANES as u64 * 100, LANES as u64 * 10, LANES as u64)
        );
        // Lane 0 (the second extent) ends whole: its slot takes the next extent
        ring.lane_done(&mut io, e, 0, 10).unwrap();
        assert_eq!(reads().len(), 2 + LANES);
        assert_eq!(
            reads()[1 + LANES],
            ((LANES as u64 + 1) * 100, (LANES as u64 + 1) * 10, 1)
        );
        // The third extent's file ends: nothing more is pushed, and the reply waits for the
        // rest in flight
        ring.lane_done(&mut io, e, 1, 0).unwrap();
        assert_eq!(reads().len(), 2 + LANES);
        ring.op_done(&mut io, e, 10, &mut no_dispatch()).unwrap();
        for slot in 0..LANES {
            assert_eq!(state_name(e), "Io");
            ring.lane_done(&mut io, e, slot, 10).unwrap();
        }
        assert_eq!(state_name(e), "Pending");
        assert_eq!(
            reads().len(),
            2 + LANES,
            "nothing pushed after the short extent"
        );
        assert_eq!(u32_at(&header_bytes(e), PAYLOAD_SZ_OFFSET), 20);

        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
        ring.live.lock().pending.clear();
    }

    /// A lane's `-EAGAIN` count starts again after progress: two runs of retries that together
    /// exceed `OP_RETRIES`, with bytes between them, do not end the lane
    #[test]
    fn lane_retries_reset_after_progress() {
        let Some(mut io) = try_ring_io(2048, 4096) else {
            return;
        };
        let ring = zero_copy_ring(1, 2, 2, 8192);
        let file = Arc::new(tempfile::tempfile().unwrap());
        let e = &ring.entries[1];
        ring.live.lock().in_kernel = 1;
        let extents = [
            Extent::new(Arc::clone(&file), 0, 100),
            Extent::new(Arc::clone(&file), 1000, 300),
        ];
        *e.state.lock() = EntryState::Io {
            commit_id: 8,
            op: FixedOp::read(extents, LANES).expect("extents with bytes to read"),
            pushed: false,
        };
        ring.flush_one(&mut io, e.idx).unwrap();
        let half = OP_RETRIES / 2 + 1;
        ring.lane_done(&mut io, e, 0, 10).unwrap();
        for _ in 0..half {
            ring.lane_done(&mut io, e, 0, -libc::EAGAIN).unwrap();
        }
        ring.lane_done(&mut io, e, 0, 10).unwrap();
        for _ in 0..half {
            ring.lane_done(&mut io, e, 0, -libc::EAGAIN).unwrap();
        }
        ring.lane_done(&mut io, e, 0, 280).unwrap();
        ring.op_done(&mut io, e, 100, &mut no_dispatch()).unwrap();
        assert_eq!(state_name(e), "Pending");
        assert_eq!(
            u32_at(&header_bytes(e), PAYLOAD_SZ_OFFSET),
            400,
            "the lane was not given up on"
        );

        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
        ring.live.lock().pending.clear();
    }

    /// A lane that cannot be submitted (a full SQ whose submit fails) ends where it stands:
    /// its slot is freed, no lane after it is pushed, and the READ is answered with the bytes
    /// before it once the rest in flight are done
    #[test]
    fn a_lane_that_cannot_be_pushed_ends_the_read_there() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let ring = zero_copy_ring(1, 2, 2, 8192);
        let file = Arc::new(tempfile::tempfile().unwrap());
        let e = &ring.entries[1];
        ring.live.lock().in_kernel = 1;
        let extents = (0..11u64).map(|i| Extent::new(Arc::clone(&file), i * 100, 10));
        *e.state.lock() = EntryState::Io {
            commit_id: 9,
            op: FixedOp::read(extents, LANES).expect("extents with bytes to read"),
            pushed: false,
        };
        // The SQ takes the first extent's read and 7 lanes; the 8th lane's push submits, which
        // fails
        io.hooks.fail_submit = Some(libc::EBUSY);
        ring.flush_one(&mut io, e.idx).unwrap();
        assert_eq!(ring.hooks.op_sqes.lock().len(), 9, "8 pushed, 1 refused");
        ring.op_done(&mut io, e, 10, &mut no_dispatch()).unwrap();
        for slot in 0..7 {
            assert_eq!(state_name(e), "Io");
            ring.lane_done(&mut io, e, slot, 10).unwrap();
        }
        assert_eq!(
            state_name(e),
            "Pending",
            "answered without the refused lane"
        );
        assert_eq!(u32_at(&header_bytes(e), PAYLOAD_SZ_OFFSET), 80);
        assert_eq!(
            ring.hooks.op_sqes.lock().len(),
            9,
            "nothing pushed after it"
        );

        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
        ring.live.lock().pending.clear();
    }

    /// A lane's tag rides in `user_data` beside the entry's, and the CQE loop tells it from
    /// the operation's own and from `WAKE` and `SETUP`
    #[test]
    fn lane_user_data_round_trips() {
        for slot in 0..LANES {
            let ud = lane_user_data(u16::MAX, u32::MAX, slot);
            assert_eq!(lane_slot(ud), Some(slot));
            assert_ne!(ud & FIXED_OP, 0);
            assert_eq!(decode(ud & !FIXED_OP), (u16::MAX, u32::MAX));
            assert!(ud != WAKE && ud != SETUP);
        }
        assert_eq!(lane_slot(user_data(3, 4) | FIXED_OP), None);
    }

    /// A stand-in for the pages the kernel registers in an entry's slot: a user buffer in
    /// the same slot, whose fixed-read addresses are pointers instead of offsets
    /// (`RingHooks::slot_base`)
    struct StandIn {
        pages: Vec<u8>,
    }

    impl StandIn {
        /// Registers `len` poisoned bytes in `ring`'s slot of entry `idx`; `io` must not be
        /// enabled yet, since then only the ring thread may register
        fn new(io: &mut RingIo, ring: &Ring, idx: usize, len: usize) -> Self {
            let mut pages = vec![0xEEu8; len];
            let iov = libc::iovec {
                iov_base: pages.as_mut_ptr().cast(),
                iov_len: len,
            };
            let slot = u32::from(ring.zero_copy_slot(&ring.entries[idx]));
            // SAFETY: `pages` outlives the registration: the test drops the RingIo first.
            unsafe {
                io.io
                    .submitter()
                    .register_buffers_update(slot, &[iov], None)
            }
            .unwrap();
            ring.hooks
                .slot_base
                .store(pages.as_ptr() as u64, Ordering::SeqCst);
            Self { pages }
        }
    }

    fn zero_copy_dispatched(ring: &Arc<Ring>, idx: usize, commit_id: u64, len: u32) -> RingCommit {
        RingCommit {
            zero_copy: Some(ZeroCopied::Read(ZeroCopyRead { len })),
            payload: PayloadBuf::NONE,
            ..fake_dispatched(ring, idx, commit_id)
        }
    }

    fn events(ring: &Ring, idx: u32) -> Vec<Event> {
        ring.hooks
            .events
            .lock()
            .iter()
            .filter(|(i, _)| *i == idx)
            .map(|(_, e)| *e)
            .collect()
    }

    /// Made-up fixed-write results through `op_done`: a short `WRITE_FIXED` continues at `done`
    /// in the pages and in the file, the reply is a `fuse_write_out` of the count in the
    /// fetch's buffer, an error after some bytes reports those bytes, and a bounce that does not
    /// move every byte is answered `EIO` instead of being dispatched
    /// A zero-copy ring like `zero_copy_ring`'s whose zero-copied requests are routed
    /// (`Config::io_uring_zero_copy_adaptive`).
    fn adaptive_zero_copy_ring() -> Arc<Ring> {
        adaptive_ring_with(Arc::new(Policy::default()))
    }

    /// As `adaptive_zero_copy_ring`, with `policy`, which other rings may share
    fn adaptive_ring_with(policy: Arc<Policy>) -> Arc<Ring> {
        adaptive_ring_of(policy, &[0], 2)
    }

    /// As `adaptive_ring_with`, of queues `qids` with `depth` entries each
    fn adaptive_ring_of(policy: Arc<Policy>, qids: &[u16], depth: u32) -> Arc<Ring> {
        let ring = Ring::new(7, true, not_fuse(), qids, depth, 8192).unwrap();
        ring.fix_payloads(Payloads::Pool {
            nr_bufs: 2,
            registered: false,
            zero_copy: true,
        });
        ring.ring_thread.set(thread::current().id()).ok();
        let bounce = Bounce::new(ring.entries.len(), ring.buf_size()).unwrap();
        let adaptive = Adaptive {
            policy,
            pipe_bytes: largest_request(ring.buf_size()),
            pipes: (0..ring.entries.len()).map(|_| OnceLock::new()).collect(),
        };
        ring.zero_copy
            .set(ZeroCopyRing {
                bounce,
                bounced: AtomicBool::new(false),
                bounced_writes: AtomicBool::new(false),
                adaptive: Some(adaptive),
            })
            .unwrap();
        ring
    }

    /// The pipe route of a WRITE: each fixed write into the entry's pipe (done here by hand, as
    /// the kernel would from the writer's pages) is spliced on into the file at the right
    /// offset, the continuation picks up the pages where it left off, and the reply counts
    /// every byte; a splice that fails replies with what reached the file and empties the pipe
    #[test]
    fn the_pipe_route_writes_the_same_bytes() {
        let Some(mut io) = try_ring_io(64, 128) else {
            return;
        };
        let ring = adaptive_zero_copy_ring();
        let e = &ring.entries[1];
        let pipe = ring.entry_pipe(e).expect("a pipe");
        let reply_buf = PayloadBuf::new(e.own.ptr(), ring.buf_size());
        let file = Arc::new(tempfile::tempfile().unwrap());
        file.set_len(2000).unwrap();
        let in_io = |commit_id: u64, file: Box<dyn AsFd + Send>, len: u32| {
            std::mem::take(&mut *ring.hooks.op_sqes.lock());
            std::mem::take(&mut ring.live.lock().pending);
            ring.live.lock().in_kernel = 1;
            *e.state.lock() = EntryState::Io {
                commit_id,
                op: FixedOp {
                    file: OpFile::PipeTo(file),
                    offset: 1000,
                    len,
                    done: 0,
                    retries: 0,
                    then: Then::WriteOut(reply_buf),
                    lanes: Lanes::default(),
                },
                pushed: true,
            };
        };
        let reply = || {
            let bytes = header_bytes(e);
            let error = u32_at(&bytes, 4) as i32;
            let count = u32_at(bytes_at(addr(reply_buf.ptr()), 4).as_slice(), 0);
            (error, if error == 0 { count } else { 0 })
        };
        const WRITE_FIXED: u8 = 5;
        let ud = user_data(e.qid, e.idx) | FIXED_OP;

        in_io(95, Box::new(Arc::clone(&file)), 300);
        nix::unistd::write(&pipe.write, &[b'a'; 100]).unwrap();
        ring.op_done(&mut io, e, 100, &mut no_dispatch()).unwrap();
        assert_eq!(state_name(e), "Io");
        let (opcode, offset, page_offset, len, user, _) =
            op_sqe_fields(ring.hooks.op_sqes.lock().last().expect("the rest"));
        assert_eq!(
            (opcode, offset, page_offset, len, user),
            (WRITE_FIXED, 0, 100, 200, ud),
            "the rest of the pages, into the pipe"
        );
        nix::unistd::write(&pipe.write, &[b'b'; 200]).unwrap();
        ring.op_done(&mut io, e, 200, &mut no_dispatch()).unwrap();
        assert_eq!(state_name(e), "Pending");
        assert_eq!(reply(), (0, 300));
        let mut written = vec![0; 302];
        std::os::unix::fs::FileExt::read_exact_at(&*file, &mut written, 999).unwrap();
        assert_eq!(written[0], 0);
        assert_eq!(&written[1..101], [b'a'; 100]);
        assert_eq!(&written[101..301], [b'b'; 200]);
        assert_eq!(written[301], 0);

        // A file the splice cannot write: the pipe is emptied and the same pages go to the file
        // with a fixed write, whose result is the reply
        let read_only = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        let read_only_fd = read_only.as_raw_fd();
        in_io(96, Box::new(read_only), 300);
        nix::unistd::write(&pipe.write, &[b'c'; 50]).unwrap();
        ring.op_done(&mut io, e, 50, &mut no_dispatch()).unwrap();
        let mut left = [0u8; 1];
        assert_eq!(
            nix::unistd::read(&pipe.read, &mut left),
            Err(nix::errno::Errno::EAGAIN),
            "the pipe was emptied"
        );
        let sqe = *ring.hooks.op_sqes.lock().last().expect("a direct write");
        let (opcode, offset, page_offset, len, _, _) = op_sqe_fields(&sqe);
        assert_eq!(
            (opcode, offset, page_offset, len),
            (WRITE_FIXED, 1000, 0, 300)
        );
        assert_eq!(
            i32::from_ne_bytes(sqe[4..8].try_into().unwrap()),
            read_only_fd
        );
        ring.op_done(&mut io, e, -libc::EBADF, &mut no_dispatch())
            .unwrap();
        assert_eq!(reply(), (-libc::EBADF, 0));
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    /// A direct READ of an adaptive ring goes with `RWF_NOWAIT`. Refused with `EAGAIN` (pages
    /// not cached) it goes again plain; with `EOPNOTSUPP` (no nonblocking reads) the rest of it
    /// is spliced into the entry's pipe and read from there, and the descriptor's next reads
    /// start there
    #[test]
    fn refused_inline_reads_go_another_way() {
        let Some(mut io) = try_ring_io(64, 128) else {
            return;
        };
        let ring = adaptive_zero_copy_ring();
        let e = &ring.entries[0];
        let mut file = tempfile::tempfile().unwrap();
        let bytes: Vec<u8> = (0..5000u32).map(|i| (i % 253) as u8).collect();
        std::io::Write::write_all(&mut file, &bytes).unwrap();
        let file = Arc::new(file);
        let in_io = || {
            std::mem::take(&mut *ring.hooks.op_sqes.lock());
            std::mem::take(&mut ring.live.lock().pending);
            ring.live.lock().in_kernel = 1;
            *e.state.lock() = EntryState::Io {
                commit_id: 98,
                op: FixedOp {
                    file: OpFile::TryInline(Box::new(Arc::clone(&file))),
                    offset: 1000,
                    len: 3000,
                    done: 0,
                    retries: 0,
                    then: Then::ReadReply,
                    lanes: Lanes::default(),
                },
                pushed: true,
            };
        };
        let last = || *ring.hooks.op_sqes.lock().last().expect("pushed again");
        const READ_FIXED: u8 = 4;
        let rw_flags = |sqe: &[u8; 128]| u32_at(sqe, 28) as i32;

        in_io();
        let sqe = ring.op_sqe(
            e,
            match &*e.state.lock() {
                EntryState::Io { op, .. } => op,
                _ => unreachable!(),
            },
        );
        assert_eq!(rw_flags(&sqe_bytes(sqe.unwrap())), libc::RWF_NOWAIT);
        ring.op_done(&mut io, e, -libc::EAGAIN, &mut no_dispatch())
            .unwrap();
        let (opcode, offset, _, len, _, _) = op_sqe_fields(&last());
        assert_eq!(
            (opcode, offset, len),
            (READ_FIXED, 1000, 3000),
            "the same read"
        );
        assert_eq!(rw_flags(&last()), 0, "plain");

        in_io();
        ring.op_done(&mut io, e, -libc::EOPNOTSUPP, &mut no_dispatch())
            .unwrap();
        let (opcode, offset, page_offset, len, _, _) = op_sqe_fields(&last());
        assert_eq!(
            (opcode, offset, page_offset, len),
            (READ_FIXED, 0, 0, 3000),
            "from the pipe"
        );
        let pipe = ring.entry_pipe(e).unwrap();
        let mut got = vec![0; 3000];
        assert_eq!(nix::unistd::read(&pipe.read, &mut got), Ok(3000));
        assert_eq!(got, bytes[1000..4000]);
        let policy = ring.policy().unwrap();
        policy.read_route(file.as_fd());
        assert_eq!(
            policy.read_route(file.as_fd()),
            ReadRoute::Pipe,
            "the descriptor's next reads"
        );
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    /// verify-e6d: a probe refused with EOPNOTSUPP on a file that cannot be spliced from
    /// (procfs) must still be answered with the file's bytes, as the direct route would
    #[test]
    fn verify_unspliceable_refused_read_still_reads() {
        let Some(mut io) = try_ring_io(64, 128) else {
            return;
        };
        let ring = adaptive_zero_copy_ring();
        let e = &ring.entries[0];
        let file = File::open("/proc/self/status").unwrap();
        std::mem::take(&mut *ring.hooks.op_sqes.lock());
        std::mem::take(&mut ring.live.lock().pending);
        ring.live.lock().in_kernel = 1;
        *e.state.lock() = EntryState::Io {
            commit_id: 99,
            op: FixedOp {
                file: OpFile::TryInline(Box::new(file)),
                offset: 0,
                len: 100,
                done: 0,
                retries: 0,
                then: Then::ReadReply,
                lanes: Lanes::default(),
            },
            pushed: true,
        };
        ring.op_done(&mut io, e, -libc::EOPNOTSUPP, &mut no_dispatch())
            .unwrap();
        let header = header_bytes(e);
        assert_eq!(
            u32_at(&header, 4) as i32,
            0,
            "an error reply instead of a read"
        );
        // Pushed again as a plain fixed read of the file, the descriptor's reads direct now
        const READ_FIXED: u8 = 4;
        let sqe = *ring.hooks.op_sqes.lock().last().expect("pushed again");
        let (opcode, offset, _, len, _, _) = op_sqe_fields(&sqe);
        assert_eq!((opcode, offset, len), (READ_FIXED, 0, 100), "a direct read");
        assert_eq!(u32_at(&sqe, 28), 0, "without RWF_NOWAIT");
        let fd = match &*e.state.lock() {
            EntryState::Io { op, .. } => match &op.file {
                OpFile::File(file) => file.as_fd().as_raw_fd(),
                other => panic!("{other:?}"),
            },
            _ => panic!("not in Io"),
        };
        // SAFETY: the operation's file, open while the entry holds it.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let policy = ring.policy().unwrap();
        policy.read_route(fd);
        assert_eq!(policy.read_route(fd), ReadRoute::Direct);
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    /// A READ whose descriptor reads through the pipe, of a file splice refuses: read direct,
    /// and from then on, instead of answered with the splice's error
    #[test]
    fn an_unspliceable_pipe_read_reads_direct() {
        let ring = adaptive_zero_copy_ring();
        let file = Arc::new(File::open("/proc/self/status").unwrap());
        let policy = ring.policy().unwrap();
        policy.read_route(file.as_fd());
        policy.read_verdict(file.as_fd(), ReadRoute::Pipe);
        assert_eq!(policy.read_route(file.as_fd()), ReadRoute::Pipe);
        let commit = RingCommit {
            zero_copy: Some(ZeroCopied::Read(ZeroCopyRead { len: 4096 })),
            payload: PayloadBuf::NONE,
            ..fake_dispatched(&ring, 0, 41)
        };
        commit
            .read_from(vec![Extent::new(Arc::clone(&file), 0, 100)])
            .unwrap();
        assert_eq!(queued_op_file(&commit), "File", "the direct route");
        assert_eq!(policy.read_route(file.as_fd()), ReadRoute::Direct);
        *ring.entries[0].state.lock() = EntryState::Dead;
        ring.live.lock().outstanding = 0;
        ring.live.lock().in_kernel = 0;
        std::mem::take(&mut ring.live.lock().pending);
    }

    /// The rings of a session share its entry pipes evenly: each ring's entries past its
    /// share go without one, whichever ring makes its pipes first
    #[test]
    fn every_ring_gets_its_share_of_pipes() {
        let policy = Arc::new(Policy::default());
        let first = adaptive_ring_with(Arc::clone(&policy));
        let second = adaptive_ring_with(Arc::clone(&policy));
        assert_eq!(first.entries.len(), 2);
        // Room for 2 pipes in all, over the two rings
        policy.set_pipes_per_ring(1);
        for ring in [&first, &second] {
            let made: Vec<bool> = ring
                .entries
                .iter()
                .map(|e| ring.entry_pipe(e).is_some())
                .collect();
            assert_eq!(made, [true, false]);
        }
    }

    /// With pipes for fewer entries than a ring has, every queue gets some: the share goes to
    /// the first entry of each queue, then the second, not to the first queues whole
    #[test]
    fn pipes_spread_over_every_queue() {
        let policy = Arc::new(Policy::default());
        let ring = adaptive_ring_of(Arc::clone(&policy), &[0, 1, 2], 2);
        policy.set_pipes_per_ring(4);
        let made: Vec<(u16, bool)> = ring
            .entries
            .iter()
            .map(|e| (e.qid, ring.entry_pipe(e).is_some()))
            .collect();
        assert_eq!(
            made,
            [
                (0, true),
                (0, true),
                (1, true),
                (1, false),
                (2, true),
                (2, false)
            ],
            "one pipe per queue, then the rest from the first"
        );
    }

    /// A refused probe of a read larger than the entry's pipe reads direct, whole, instead of
    /// a fill the pipe cuts short
    #[test]
    fn a_refused_probe_larger_than_the_pipe_reads_direct() {
        let Some(mut io) = try_ring_io(64, 128) else {
            return;
        };
        let ring = adaptive_zero_copy_ring();
        let e = &ring.entries[0];
        let capacity = ring.entry_pipe(e).unwrap().capacity;
        let len = u32::try_from(2 * capacity).unwrap();
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, &vec![9u8; 2 * capacity + 100]).unwrap();
        std::mem::take(&mut *ring.hooks.op_sqes.lock());
        std::mem::take(&mut ring.live.lock().pending);
        ring.live.lock().in_kernel = 1;
        *e.state.lock() = EntryState::Io {
            commit_id: 95,
            op: FixedOp {
                file: OpFile::TryInline(Box::new(file)),
                offset: 0,
                len,
                done: 0,
                retries: 0,
                then: Then::ReadReply,
                lanes: Lanes::default(),
            },
            pushed: true,
        };
        ring.op_done(&mut io, e, -libc::EOPNOTSUPP, &mut no_dispatch())
            .unwrap();
        const READ_FIXED: u8 = 4;
        let sqe = *ring.hooks.op_sqes.lock().last().expect("pushed again");
        let (opcode, offset, _, sqe_len, _, _) = op_sqe_fields(&sqe);
        assert_eq!(
            (opcode, offset, sqe_len),
            (READ_FIXED, 0, len),
            "the whole read"
        );
        assert!(matches!(
            &*e.state.lock(),
            EntryState::Io { op, .. } if matches!(op.file, OpFile::File(_)) && op.len == len
        ));
        let mut left = [0u8; 16];
        let pipe = ring.entry_pipe(e).unwrap();
        assert_eq!(
            nix::unistd::read(&pipe.read, &mut left),
            Err(nix::errno::Errno::EAGAIN),
            "nothing went into the pipe"
        );
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    /// A pipe-route read larger than the entry's pipe reads direct, whole, instead of a
    /// fill the pipe cuts short, which would read as the end of the file
    #[test]
    fn a_read_larger_than_the_pipe_reads_direct() {
        let ring = adaptive_zero_copy_ring();
        let capacity = ring.entry_pipe(&ring.entries[0]).unwrap().capacity;
        let len = u32::try_from(2 * capacity).unwrap();
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, &vec![3u8; 2 * capacity + 100]).unwrap();
        let file = Arc::new(file);
        let policy = ring.policy().unwrap();
        policy.read_route(file.as_fd());
        policy.read_verdict(file.as_fd(), ReadRoute::Pipe);
        let commit = RingCommit {
            zero_copy: Some(ZeroCopied::Read(ZeroCopyRead { len })),
            payload: PayloadBuf::NONE,
            ..fake_dispatched(&ring, 0, 42)
        };
        commit
            .read_from(vec![Extent::new(Arc::clone(&file), 0, len)])
            .unwrap();
        assert_eq!(queued_op_file(&commit), "File", "the direct route");
        match &*ring.entries[0].state.lock() {
            EntryState::Io { op, .. } => assert_eq!(op.len, len, "the whole read"),
            other => panic!("{other:?}"),
        }
        *ring.entries[0].state.lock() = EntryState::Dead;
        ring.live.lock().outstanding = 0;
        ring.live.lock().in_kernel = 0;
        std::mem::take(&mut ring.live.lock().pending);
    }

    /// A reply after the ring stopped (an async method evicted at shutdown, abort or DESTROY,
    /// answering from another thread) is dropped before the pipe route moves anything: the
    /// entry's pipe stays empty and nothing is queued
    #[test]
    fn a_read_after_the_ring_exited_leaves_the_pipe_alone() {
        let ring = adaptive_zero_copy_ring();
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, &[5u8; 4096]).unwrap();
        let file = Arc::new(file);
        let policy = ring.policy().unwrap();
        policy.read_route(file.as_fd());
        policy.read_verdict(file.as_fd(), ReadRoute::Pipe);
        let commit = RingCommit {
            zero_copy: Some(ZeroCopied::Read(ZeroCopyRead { len: 4096 })),
            payload: PayloadBuf::NONE,
            ..fake_dispatched(&ring, 0, 43)
        };
        ring.live.lock().exited = true;
        let other = thread::spawn(move || {
            commit
                .read_from(vec![Extent::new(Arc::clone(&file), 0, 4096)])
                .unwrap();
        });
        other.join().unwrap();
        assert_eq!(state_name(&ring.entries[0]), "Dead");
        assert!(ring.live.lock().pending.is_empty(), "nothing queued");
        let pipe = ring.entry_pipe(&ring.entries[0]).unwrap();
        let mut left = [0u8; 16];
        assert_eq!(
            nix::unistd::read(&pipe.read, &mut left),
            Err(nix::errno::Errno::EAGAIN),
            "the pipe is empty"
        );
    }

    /// A pipe-route read that ends early (an error, or the file ends) leaves its bytes in the
    /// pipe; they are emptied before the entry's next request finds them
    #[test]
    fn an_early_end_empties_the_pipe() {
        let Some(mut io) = try_ring_io(64, 128) else {
            return;
        };
        let ring = adaptive_zero_copy_ring();
        let e = &ring.entries[0];
        let pipe = ring.entry_pipe(e).expect("a pipe");
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, &[7u8; 3000]).unwrap();
        for res in [-libc::EIO, 0] {
            assert_eq!(pipe.fill_from(file.as_fd(), 0, 3000), Ok(3000));
            std::mem::take(&mut ring.live.lock().pending);
            ring.live.lock().in_kernel = 1;
            *e.state.lock() = EntryState::Io {
                commit_id: 96,
                op: FixedOp {
                    file: OpFile::PipeFrom,
                    offset: 0,
                    len: 3000,
                    done: 0,
                    retries: 0,
                    then: Then::ReadReply,
                    lanes: Lanes::default(),
                },
                pushed: true,
            };
            ring.op_done(&mut io, e, res, &mut no_dispatch()).unwrap();
            let mut left = [0u8; 16];
            assert_eq!(
                nix::unistd::read(&pipe.read, &mut left),
                Err(nix::errno::Errno::EAGAIN),
                "the pipe is empty after {res}"
            );
        }
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    /// A fill that the pipe ends before `len` (it is full) is the bytes it took, not an error
    #[test]
    fn a_full_pipe_ends_a_fill_with_what_it_took() {
        let pipe = EntryPipe::new(4096).unwrap();
        let mut file = tempfile::tempfile().unwrap();
        let bytes: Vec<u8> = (0..65536u32).map(|i| (i % 249) as u8).collect();
        std::io::Write::write_all(&mut file, &bytes).unwrap();
        let n = pipe.fill_from(file.as_fd(), 0, 65536).unwrap();
        assert!(n > 0 && n < 65536, "{n}");
        let n = usize::try_from(n).unwrap();
        let mut got = vec![0; n];
        assert_eq!(nix::unistd::read(&pipe.read, &mut got), Ok(n));
        assert_eq!(got, bytes[..n]);
    }

    /// An entry pipe holds the largest request, not the whole payload buffer, when the
    /// kernel caps requests below it
    #[test]
    fn entry_pipes_hold_the_largest_request() {
        let limit = std::fs::read_to_string("/proc/sys/fs/fuse/max_pages_limit")
            .ok()
            .and_then(|l| l.trim().parse::<usize>().ok());
        let page = page_size::get();
        let big = 16 << 20;
        match limit {
            Some(pages) => assert_eq!(largest_request(big), big.min(pages * page)),
            None => assert_eq!(largest_request(big), big),
        }
        assert_eq!(largest_request(8192), 8192);
    }

    /// The pipe route of a READ: the file is spliced into the entry's pipe, fewer bytes where
    /// it ends, and the fixed reads from the pipe (done here by hand, as the kernel would into
    /// the reader's pages) continue until all of it moved; the reply is that count
    #[test]
    fn the_pipe_route_reads_the_same_bytes() {
        let Some(mut io) = try_ring_io(64, 128) else {
            return;
        };
        let ring = adaptive_zero_copy_ring();
        let e = &ring.entries[0];
        let pipe = ring.entry_pipe(e).expect("a pipe");
        let mut file = tempfile::tempfile().unwrap();
        let bytes: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        std::io::Write::write_all(&mut file, &bytes).unwrap();
        assert_eq!(
            pipe.fill_from(file.as_fd(), 4000, 4096),
            Ok(1000),
            "to the end"
        );
        let mut got = vec![0; 1000];
        assert_eq!(nix::unistd::read(&pipe.read, &mut got), Ok(1000));
        assert_eq!(got, bytes[4000..]);
        assert_eq!(pipe.fill_from(file.as_fd(), 100, 3000), Ok(3000));

        std::mem::take(&mut *ring.hooks.op_sqes.lock());
        std::mem::take(&mut ring.live.lock().pending);
        ring.live.lock().in_kernel = 1;
        *e.state.lock() = EntryState::Io {
            commit_id: 97,
            op: FixedOp {
                file: OpFile::PipeFrom,
                offset: 100,
                len: 3000,
                done: 0,
                retries: 0,
                then: Then::ReadReply,
                lanes: Lanes::default(),
            },
            pushed: true,
        };
        let mut part = vec![0; 1000];
        assert_eq!(nix::unistd::read(&pipe.read, &mut part), Ok(1000));
        ring.op_done(&mut io, e, 1000, &mut no_dispatch()).unwrap();
        const READ_FIXED: u8 = 4;
        let (opcode, offset, page_offset, len, _, _) =
            op_sqe_fields(ring.hooks.op_sqes.lock().last().expect("the rest"));
        assert_eq!(
            (opcode, offset, page_offset, len),
            (READ_FIXED, 0, 1000, 2000)
        );
        let mut rest = vec![0; 2000];
        assert_eq!(nix::unistd::read(&pipe.read, &mut rest), Ok(2000));
        assert_eq!([part, rest].concat(), bytes[100..3100]);
        ring.op_done(&mut io, e, 2000, &mut no_dispatch()).unwrap();
        let header = header_bytes(e);
        assert_eq!(
            (u32_at(&header, 4), u32_at(&header, PAYLOAD_SZ_OFFSET)),
            (0, 3000)
        );
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    #[test]
    fn fixed_write_results_drive_the_continuation() {
        let Some(mut io) = try_ring_io(64, 128) else {
            return;
        };
        let ring = zero_copy_ring(1, 2, 2, 8192);
        let file = Arc::new(tempfile::tempfile().unwrap());
        let e = &ring.entries[1];
        let slot = ring.zero_copy_slot(e);
        // Entry 1's reply buffer: pool buffer 1, poisoned
        let reply_buf = PayloadBuf::new(e.own.ptr(), ring.buf_size());
        let in_io = |commit_id: u64, len: u32, then: Then| {
            std::mem::take(&mut *ring.hooks.op_sqes.lock());
            std::mem::take(&mut ring.live.lock().pending);
            ring.live.lock().in_kernel = 1;
            // SAFETY: test-owned buffer with no command pending.
            unsafe { ptr::write_bytes(reply_buf.ptr().as_ptr(), 0xEE, 16) };
            let file: Box<dyn AsFd + Send> = Box::new(Arc::clone(&file));
            *e.state.lock() = EntryState::Io {
                commit_id,
                op: FixedOp::new(OpFile::File(file), 1000, len, then),
                pushed: true,
            };
        };
        let last_sqe = || {
            *ring
                .hooks
                .op_sqes
                .lock()
                .last()
                .expect("an operation was pushed")
        };
        let replied = |unique: u64| -> (i32, Option<u32>) {
            assert_eq!(state_name(e), "Pending");
            assert_eq!(ring.live.lock().pending, [e.idx]);
            let bytes = header_bytes(e);
            assert_eq!(u64_at(&bytes, 8), unique);
            let error = u32_at(&bytes, 4) as i32;
            if error != 0 {
                assert_eq!(
                    (u32_at(&bytes, 0), u32_at(&bytes, PAYLOAD_SZ_OFFSET)),
                    (16, 0)
                );
                return (error, None);
            }
            assert_eq!(u32_at(&bytes, 0), 16 + 8);
            assert_eq!(u32_at(&bytes, PAYLOAD_SZ_OFFSET), 8, "a fuse_write_out");
            let out = bytes_at(addr(reply_buf.ptr()), 8);
            assert_eq!(&out[4..], [0; 4], "padding");
            (0, Some(u32_at(&out, 0)))
        };
        let ud = user_data(e.qid, e.idx) | FIXED_OP;
        const WRITE_FIXED: u8 = 5;

        // Short, then the rest: the continuation takes the pages from byte 100 and writes the
        // file from offset 1100
        in_io(91, 300, Then::WriteOut(reply_buf));
        ring.op_done(&mut io, e, 100, &mut no_dispatch()).unwrap();
        assert_eq!(state_name(e), "Io");
        assert_eq!(
            op_sqe_fields(&last_sqe()),
            (WRITE_FIXED, 1100, 100, 200, ud, slot)
        );
        ring.op_done(&mut io, e, -libc::EAGAIN, &mut no_dispatch())
            .unwrap();
        assert_eq!(
            op_sqe_fields(&last_sqe()),
            (WRITE_FIXED, 1100, 100, 200, ud, slot)
        );
        ring.op_done(&mut io, e, 200, &mut no_dispatch()).unwrap();
        assert_eq!(replied(91), (0, Some(300)));

        // Some bytes, then an error or a write that takes nothing: the count written
        for (unique, last) in [(92, -libc::ENOSPC), (93, 0)] {
            in_io(unique, 300, Then::WriteOut(reply_buf));
            ring.op_done(&mut io, e, 120, &mut no_dispatch()).unwrap();
            ring.op_done(&mut io, e, last, &mut no_dispatch()).unwrap();
            assert_eq!(replied(unique), (0, Some(120)), "{last}");
        }
        // An error before any byte is the reply
        in_io(94, 300, Then::WriteOut(reply_buf));
        ring.op_done(&mut io, e, -libc::EBADF, &mut no_dispatch())
            .unwrap();
        assert_eq!(replied(94), (-libc::EBADF, None));

        // A bounce dispatches only a whole write: short and failing ones are answered EIO
        // and never reach the handler
        for (unique, results) in [
            (95, vec![120, 0]),
            (96, vec![120, -libc::EIO]),
            (97, vec![-libc::ENOMEM]),
        ] {
            let request = Arc::new(header_struct(e));
            in_io(
                unique,
                300,
                Then::Dispatch {
                    payload: reply_buf,
                    request,
                },
            );
            for res in &results {
                ring.op_done(&mut io, e, *res, &mut no_dispatch()).unwrap();
            }
            let want = if results == [-libc::ENOMEM] {
                -libc::ENOMEM
            } else {
                -libc::EIO
            };
            assert_eq!(replied(unique), (want, None), "{results:?}");
        }
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
        ring.live.lock().pending.clear();
    }

    /// A zero-copied WRITE as fetched: `fuse_write_in` of `len` bytes at `offset`, and the
    /// trailer the kernel writes, pages counted in `payload_sz`, buffer `buf` for the reply
    fn fake_zero_copied_write(e: &RingEntry, unique: u64, offset: u64, len: u32, buf: u32) {
        let op_in = crate::uring::fetch::test::write_in(offset, len);
        let header = fetch_header(
            unique,
            fuse_opcode::FUSE_WRITE as u32,
            &op_in,
            len as usize,
            buf,
        );
        let mut header = header;
        header.ring_ent_in_out.flags = abi::FUSE_URING_ENT_ZERO_COPY;
        // SAFETY: test-owned entry with no command pending and no reference live.
        unsafe { e.header.0.cast().write(header) };
    }

    /// Real `WRITE_FIXED`s from a stand-in for the writer's pages: `write_to` puts them in a
    /// file and answers with the count after the last CQE; `copy_to_write` puts them in the
    /// bounce region and dispatches the WRITE again with them as its data, through the ring
    /// thread's handler, whose reply is committed as usual
    #[test]
    fn zero_copied_write_reaches_its_file_or_the_handler() {
        const PAGES: usize = 64 << 10;
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        // Entry 1 of two, so a region or slot taken from entry 0 shows
        let ring = zero_copy_ring(1, 2, 2, PAGES);
        ring.register_buffer_table(&mut io, None, true).unwrap();
        let stand_in = StandIn::new(&mut io, &ring, 1, PAGES);
        let pages = stand_in.pages.as_ptr() as usize;
        let data: Vec<u8> = (0..PAGES as u32).map(|i| (i % 253) as u8).collect();
        // SAFETY: no fixed operation is in flight yet.
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), pages as *mut u8, PAGES) };
        // The handler gets the bounced WRITE and answers it from the ring thread
        let (seen_tx, seen) = mpsc::channel::<(u64, Vec<u8>, u64)>();
        let handler = move |commit: RingCommit, request: SplitRequest<'_>| {
            assert_eq!(request.zero_copy_write, None, "dispatched as a plain WRITE");
            let parsed = request.parse().unwrap();
            let Ok(Operation::Write(w)) = parsed.operation() else {
                panic!("not a WRITE: {:?}", parsed.operation());
            };
            assert_eq!(w.zero_copy(), None);
            seen_tx
                .send((commit.commit_id, w.data().to_vec(), w.offset().unwrap()))
                .unwrap();
            let out = abi::fuse_write_out {
                size: w.data().len() as u32,
                padding: 0,
            };
            let header = success_header(commit.commit_id, 8);
            commit
                .commit(&[
                    IoSlice::new(header.as_bytes()),
                    IoSlice::new(out.as_bytes()),
                ])
                .unwrap();
        };
        let served = Served::start_with(io, ring, true, Box::new(handler));
        let ring = &served.ring;
        let reply_buf = PayloadBuf::new(ring.entries[1].own.ptr(), PAGES);
        let file = Arc::new(tempfile::tempfile().unwrap());
        let zero_copied = |unique: u64, len: u32| -> RingCommit {
            let e = &ring.entries[1];
            fake_zero_copied_write(e, unique, 777, len, PAGES as u32);
            let request = Arc::new(header_struct(e));
            // The commit carries the fetch's header: the redispatch never reads the entry's
            // SAFETY: test-owned entry with no command pending and no reference live.
            unsafe { ptr::write_bytes(e.header.0.as_ptr(), 0xEE, HEADER_SZ) };
            RingCommit {
                zero_copy: Some(ZeroCopied::Write { len, request }),
                payload: reply_buf,
                ..fake_dispatched(ring, 1, unique)
            }
        };
        let finish = |unique: u64| -> (i32, u32) {
            assert_eq!(
                served.flushed.recv_timeout(Duration::from_secs(5)).unwrap(),
                1
            );
            served.wait_retired(1);
            // Back to the one in-kernel command `Served` counts: the redispatch moved the
            // entry from `in_kernel` to `outstanding`, and the handler's commit back
            {
                let live = ring.live.lock();
                assert_eq!(
                    (live.in_kernel, live.outstanding),
                    (1, 0),
                    "unique {unique}"
                );
            }
            let bytes = header_bytes(&ring.entries[1]);
            assert_eq!(u64_at(&bytes, 8), unique);
            let error = u32_at(&bytes, 4) as i32;
            if error != 0 {
                return (error, 0);
            }
            assert_eq!(u32_at(&bytes, PAYLOAD_SZ_OFFSET), 8);
            (0, u32_at(&bytes_at(addr(reply_buf.ptr()), 4), 0))
        };

        // write_to: the pages land in the file at its offset, then the count is committed
        let commit = zero_copied(201, 50_000);
        ring.hooks.events.lock().clear();
        let f = Arc::clone(&file);
        thread::spawn(move || commit.write_to(Box::new(f), 4096).unwrap())
            .join()
            .unwrap();
        assert_eq!(finish(201), (0, 50_000));
        let mut written = vec![0u8; 50_000];
        assert_eq!(
            std::os::unix::fs::FileExt::read_at(&*file, &mut written, 4096).unwrap(),
            50_000
        );
        assert_eq!(written, data[..50_000]);
        assert_eq!(
            events(ring, 1),
            [Event::OpPushed, Event::OpDone(50_000), Event::CommitPushed]
        );

        // A file that cannot be written: its errno
        let commit = zero_copied(202, 100);
        let rdonly = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        thread::spawn(move || commit.write_to(Box::new(rdonly), 0).unwrap())
            .join()
            .unwrap();
        assert_eq!(finish(202), (-libc::EBADF, 0));
        // An offset io_uring would take as the file position
        let commit = zero_copied(203, 100);
        let f = Arc::clone(&file);
        thread::spawn(move || commit.write_to(Box::new(f), u64::MAX).unwrap())
            .join()
            .unwrap();
        assert_eq!(finish(203), (-libc::EINVAL, 0));

        // copy_to_write: the handler sees the WRITE with the pages as its data, at its offset
        let commit = zero_copied(204, PAGES as u32 - 1);
        ring.hooks.events.lock().clear();
        thread::spawn(move || commit.copy_to_write().unwrap())
            .join()
            .unwrap();
        assert_eq!(finish(204), (0, PAGES as u32 - 1));
        let (unique, bounced, offset) = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((unique, offset), (204, 777));
        assert!(bounced == data[..PAGES - 1], "the bounced data");
        assert_eq!(
            events(ring, 1),
            [
                Event::OpPushed,
                Event::OpDone(PAGES as i32 - 1),
                Event::CommitPushed
            ]
        );
        assert!(
            ring.zero_copy
                .get()
                .unwrap()
                .bounced_writes
                .load(Ordering::Relaxed)
        );

        // A copied fetch has no pages to write
        let commit = fake_dispatched(ring, 1, 205);
        assert_eq!(
            commit
                .write_to(Box::new(Arc::clone(&file)), 0)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            commit.copy_to_write().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        *ring.entries[1].state.lock() = EntryState::Dead;
        ring.live.lock().outstanding = 0;

        let (outcome, io) = served.finish();
        outcome.unwrap();
        drop(io);
        drop(stand_in);
    }

    /// The fixed read runs on the ring thread and the commit is pushed only after its last
    /// CQE: reading on past a short read, stopping at the end of the file, and taking bounced
    /// bytes from the memfd. Real READ_FIXEDs into a stand-in for the reader's pages
    #[test]
    fn zero_copied_read_commits_after_its_fixed_read() {
        const PAGES: usize = 64 << 10;
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let ring = zero_copy_ring(1, 1, 1, PAGES);
        ring.register_buffer_table(&mut io, None, true).unwrap();
        let stand_in = StandIn::new(&mut io, &ring, 0, PAGES);
        let pages = stand_in.pages.as_ptr() as usize;
        let poison = || {
            // SAFETY: no fixed read is in flight between two replies.
            unsafe { ptr::write_bytes(pages as *mut u8, 0xEE, PAGES) }
        };
        let served = Served::start(io, ring, true);
        let ring = &served.ring;
        let content: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, &content).unwrap();
        let file = Arc::new(file);
        let mut unique = 100;
        let mut read = |reply: Box<dyn FnOnce(RingCommit) + Send>| -> (Vec<u8>, u32, i32) {
            unique += 1;
            ring.hooks.events.lock().clear();
            let commit = zero_copy_dispatched(ring, 0, unique, PAGES as u32);
            thread::spawn(move || reply(commit)).join().unwrap();
            assert_eq!(
                served.flushed.recv_timeout(Duration::from_secs(5)).unwrap(),
                0
            );
            // The commit went to a non-FUSE device and was refused, so the entry is retired
            served.wait_retired(0);
            let bytes = header_bytes(&ring.entries[0]);
            assert_eq!(u64_at(&bytes, 8), unique);
            let n = u32_at(&bytes, PAYLOAD_SZ_OFFSET);
            assert_eq!(u32_at(&bytes, 0), 16 + n);
            let got = bytes_at(pages, n as usize);
            poison();
            (got, n, u32_at(&bytes, 4) as i32)
        };

        // One read, then the commit
        let f = Arc::clone(&file);
        let (got, n, err) = read(Box::new(move |c| {
            c.read_from(vec![Extent::new(f, 1000, 50_000)]).unwrap()
        }));
        assert_eq!((n, err), (50_000, 0));
        assert_eq!(got, content[1000..51_000]);
        assert_eq!(
            events(ring, 0),
            [Event::OpPushed, Event::OpDone(50_000), Event::CommitPushed]
        );

        // Past the end: the short read is followed by one that finds the end
        let f = Arc::clone(&file);
        let (got, n, _) = read(Box::new(move |c| {
            c.read_from(vec![Extent::new(f, 199_900, 4096)]).unwrap()
        }));
        assert_eq!(n, 100);
        assert_eq!(got, content[199_900..]);
        assert_eq!(
            events(ring, 0),
            [
                Event::OpPushed,
                Event::OpDone(100),
                Event::OpPushed,
                Event::OpDone(0),
                Event::CommitPushed
            ]
        );

        // Wholly past the end: an empty reply
        let f = Arc::clone(&file);
        let (_, n, err) = read(Box::new(move |c| {
            c.read_from(vec![Extent::new(f, 300_000, 4096)]).unwrap()
        }));
        assert_eq!((n, err), (0, 0));

        // A file that cannot be read: its errno
        let wronly = File::options()
            .write(true)
            .open(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .unwrap();
        let (_, n, err) = read(Box::new(move |c| {
            c.read_from(vec![Extent::new(wronly, 0, 10)]).unwrap()
        }));
        assert_eq!((n, err), (0, -libc::EBADF));

        // Bytes from data() and fill() arrive through the bounce file
        let (got, n, _) = read(Box::new(|c| {
            let header = success_header(c.commit_id, 3000);
            let data = vec![0x42u8; 3000];
            c.commit(&[IoSlice::new(header.as_bytes()), IoSlice::new(&data)])
                .unwrap()
        }));
        assert_eq!((n, got), (3000, vec![0x42; 3000]));
        assert_eq!(
            events(ring, 0),
            [Event::OpPushed, Event::OpDone(3000), Event::CommitPushed]
        );
        let (got, n, _) = read(Box::new(|c| {
            assert!(
                c.fill(PAGES, |out| {
                    out[..PAGES - 1].fill(0x24);
                    Ok(PAGES - 1)
                })
                .unwrap()
                .is_none()
            );
        }));
        assert_eq!((n as usize, got), (PAGES - 1, vec![0x24; PAGES - 1]));

        // A pipe filled in two writes: the first read comes back short, and its continuation,
        // which waits for the second write, lands right after it
        let (rx, tx) = nix::unistd::pipe().unwrap();
        let first: Vec<u8> = (0..1000u32).map(|i| (i % 7) as u8 + 1).collect();
        let second: Vec<u8> = (0..2000u32).map(|i| (i % 13) as u8 + 100).collect();
        nix::unistd::write(&tx, &first).unwrap();
        let writer = {
            let ring = Arc::clone(ring);
            let second = second.clone();
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !events(&ring, 0).contains(&Event::OpDone(1000)) {
                    assert!(
                        Instant::now() < deadline,
                        "the first pipe read never completed"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                nix::unistd::write(&tx, &second).unwrap();
            })
        };
        let (got, n, err) = read(Box::new(move |c| {
            c.read_from(vec![Extent::new(rx, 0, 3000)]).unwrap()
        }));
        writer.join().unwrap();
        assert_eq!((n, err), (3000, 0));
        assert_eq!(got, [first, second].concat());
        assert_eq!(
            events(ring, 0),
            [
                Event::OpPushed,
                Event::OpDone(1000),
                Event::OpPushed,
                Event::OpDone(2000),
                Event::CommitPushed
            ]
        );

        // Three files in one reply: each extent's bytes follow the previous one's in the
        // pages, and the commit follows the last read
        let chunks: Vec<Vec<u8>> = [4095usize, 1, 4097]
            .into_iter()
            .enumerate()
            .map(|(i, n)| (0..n).map(|j| ((j * 7 + i * 31) % 256) as u8).collect())
            .collect();
        let files: Vec<Arc<File>> = chunks
            .iter()
            .map(|chunk| {
                let mut file = tempfile::tempfile().unwrap();
                std::io::Write::write_all(&mut file, chunk).unwrap();
                Arc::new(file)
            })
            .collect();
        let extents = |spans: [(u64, u32); 3]| -> Vec<Extent> {
            files
                .iter()
                .zip(spans)
                .map(|(file, (offset, len))| Extent::new(Arc::clone(file), offset, len))
                .collect()
        };
        let whole = extents([(0, 4095), (0, 1), (0, 4097)]);
        let (got, n, err) = read(Box::new(move |c| c.read_from(whole).unwrap()));
        assert_eq!((n, err), (8193, 0));
        assert_eq!(got, chunks.concat());
        // All three reads are pushed before any completes, which they do in any order
        let mut seen = events(ring, 0);
        assert_eq!(seen[..3], [Event::OpPushed; 3]);
        assert_eq!(seen.pop(), Some(Event::CommitPushed));
        let mut done = seen.split_off(3);
        done.sort_by_key(|event| match event {
            Event::OpDone(n) => *n,
            _ => i32::MIN,
        });
        assert_eq!(
            done,
            [Event::OpDone(1), Event::OpDone(4095), Event::OpDone(4097)]
        );
        // An empty middle extent is skipped, not taken for the end of a file
        let gap = extents([(0, 4095), (0, 0), (0, 4097)]);
        let (got, n, err) = read(Box::new(move |c| c.read_from(gap).unwrap()));
        assert_eq!((n, err), (8192, 0));
        assert_eq!(got, [&chunks[0][..], &chunks[2][..]].concat());
        // The middle extent asks for 10 bytes of a 1-byte file: the reply ends with that byte
        let short = extents([(100, 3995), (0, 10), (0, 4097)]);
        let (got, n, err) = read(Box::new(move |c| c.read_from(short).unwrap()));
        assert_eq!((n, err), (3996, 0));
        assert_eq!(got, [&chunks[0][100..], &chunks[1][..]].concat());
        // The third extent was in flight beside the others, so it is read too, and the
        // commit waits for it; the middle one reads on after its byte and finds the end
        let mut seen = events(ring, 0);
        assert_eq!(seen[..3], [Event::OpPushed; 3]);
        assert_eq!(seen.pop(), Some(Event::CommitPushed));
        let mut done: Vec<i32> = seen
            .iter()
            .filter_map(|event| match event {
                Event::OpDone(n) => Some(*n),
                _ => None,
            })
            .collect();
        done.sort_unstable();
        assert_eq!(done, [0, 1, 3995, 4097]);
        assert_eq!(
            seen.len(),
            8,
            "one more push, the middle extent's continuation"
        );

        let (outcome, io) = served.finish();
        outcome.unwrap();
        drop(io);
        drop(stand_in);
    }

    #[test]
    fn late_commit_after_exit_is_dropped() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        // The non-FUSE device refuses every REGISTER; serve is to see it, as a late refusal
        io.hooks.late_refusals = true;
        let ring = fake_ring(2, true);
        let retained = RingCommit {
            ring: Arc::clone(&ring),
            idx: 0,
            commit_id: 99,
            payload: ring.entries[0].own,
            zero_copy: None,
        };
        let started = start(&ring, io);
        started.registered();
        started
            .handler_tx
            .send(Box::new(|_: RingCommit, _: SplitRequest<'_>| {}))
            .unwrap();
        assert!(started.thread.join().unwrap().is_err());
        assert!(ring.live.lock().exited);

        let header = ok_header(99);
        retained.commit(&[IoSlice::new(header.as_bytes())]).unwrap();
        retained.commit_errno(Errno::EIO);
        let live = ring.live.lock();
        assert!(live.pending.is_empty());
        assert_eq!((live.in_kernel, live.outstanding), (0, 0));
        drop(live);
        assert_eq!(state_name(&ring.entries[0]), "Dead");
        // The buffers were not touched
        assert!(header_bytes(&ring.entries[0]).iter().all(|b| *b == 0));
    }

    /// `live` is held, not `state`, because `live` is the lock the exit decision takes
    #[test]
    fn commit_racing_the_exit_is_never_lost() {
        let mut landed = 0;
        for round in 0..20 {
            let Some(mut io) = try_ring_io(8, 16) else {
                return;
            };
            let ring = fake_ring(1, true);
            let commit = fake_dispatched(&ring, 0, 70);
            ring.live.lock().conn_dead = true;
            io.push_or_submit(&ring.wake_sqe()).unwrap();
            let (tx, flushed) = mpsc::channel();
            *ring.hooks.flushed.lock() = Some(tx);
            let held = ring.live.lock();
            let server = {
                let ring = Arc::clone(&ring);
                thread::spawn(move || {
                    ring.ring_thread.set(thread::current().id()).ok();
                    io.enable().unwrap();
                    let mut handler = |_: RingCommit, _: SplitRequest<'_>| {};
                    ring.serve(&mut io, &mut handler)
                })
            };
            let committer = thread::spawn(move || {
                let header = ok_header(70);
                commit.commit(&[IoSlice::new(header.as_bytes())])
            });
            // Both threads now block on `live`; whichever wins, the outcome is the same
            thread::sleep(Duration::from_millis(if round % 2 == 0 { 5 } else { 0 }));
            drop(held);
            committer.join().unwrap().unwrap();
            server.join().unwrap().unwrap();
            let live = ring.live.lock();
            assert!(live.exited);
            assert_eq!((live.in_kernel, live.outstanding), (0, 0), "round {round}");
            assert!(live.pending.is_empty(), "round {round}");
            drop(live);
            assert_eq!(state_name(&ring.entries[0]), "Dead", "round {round}");
            if flushed.try_recv().is_ok() {
                landed += 1;
            }
        }
        eprintln!("commit landed before the exit in {landed} of 20 rounds");
    }

    #[test]
    fn flush_pending_failures() {
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let ring = fake_ring(2, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let fill_queue = |io: &mut RingIo| {
            let nop: squeue::Entry128 = opcode::Nop::new().build().user_data(WAKE - 1).into();
            // SAFETY: a Nop names no buffers.
            while unsafe { io.io.submission().push(&nop) }.is_ok() {}
            assert!(io.io.submission().is_full());
        };
        let queue = |idx: u32, commit_id: u64| {
            *ring.entries[idx as usize].state.lock() = EntryState::Pending { commit_id };
            let mut live = ring.live.lock();
            live.pending.push(idx);
            live.in_kernel += 1;
        };

        // The room-making submit fails per entry: retired, counted out, first error kept
        fill_queue(&mut io);
        queue(0, 81);
        io.hooks.fail_submit = Some(libc::EBUSY);
        ring.flush_pending(&mut io).unwrap();
        assert_eq!(state_name(&ring.entries[0]), "Dead");
        let live = ring.live.lock();
        assert_eq!(live.in_kernel, 0);
        assert!(live.pending.is_empty());
        assert_eq!(errno_of(live.fatal.as_ref().unwrap()), Some(libc::EBUSY));
        drop(live);
        assert!(io.io.submission().is_full(), "the SQE was never pushed");

        // A ring-level errno from the room-making submit ends the loop with the entry neither
        // pushed nor retired, which is why the mapping is then leaked
        queue(1, 82);
        io.hooks.fail_submit = Some(libc::EBADF);
        let err = ring.flush_pending(&mut io).unwrap_err();
        assert_eq!(errno_of(&err), Some(libc::EBADF));
        let live = ring.live.lock();
        assert_eq!(live.in_kernel, 1);
        assert!(live.pending.is_empty());
        drop(live);
        assert_eq!(last_command(&ring.entries[1]), Some(82));

        // With room in the queue no submit happens at all: the SQE waits for the next wait
        let Some(mut io) = try_ring_io(8, 16) else {
            return;
        };
        let ring = fake_ring(1, true);
        *ring.entries[0].state.lock() = EntryState::Pending { commit_id: 83 };
        ring.live.lock().pending.push(0);
        ring.live.lock().in_kernel = 1;
        io.hooks.fail_submit = Some(libc::EBUSY);
        ring.flush_pending(&mut io).unwrap();
        assert_eq!(last_command(&ring.entries[0]), Some(83));
        assert_eq!(io.io.submission().len(), 1);
        assert_eq!(
            io.hooks.fail_submit,
            Some(libc::EBUSY),
            "no submit was attempted"
        );
        assert_eq!(ring.live.lock().in_kernel, 1);
        ring.live.lock().in_kernel = 0;
    }

    #[test]
    fn drop_unmaps_only_when_nothing_is_in_the_kernel() {
        let _serial = UNMAP_CHECK.lock();
        let Some(ring) = big_ring(2, true) else {
            return;
        };
        let mapping = Watched::new(&ring.mem);
        ring.live.lock().in_kernel = 1;
        drop(ring);
        assert!(mapping.is_mapped(), "leaked while pending");

        let Some(ring) = big_ring(2, true) else {
            return;
        };
        let mapping = Watched::new(&ring.mem);
        assert!(mapping.is_mapped());
        drop(ring);
        assert!(!mapping.is_mapped());
    }

    /// A reply answers its own fetch only: the same entry with the same unique. Another entry
    /// of the ring holding the same unique, the same entry's other fetch, and the same entry
    /// and unique of another ring all answer something else
    #[test]
    fn same_fetch_needs_the_ring_the_entry_and_the_unique() {
        let ring = fake_ring(2, true);
        let other_ring = fake_ring(2, true);
        let a = fake_dispatched(&ring, 0, 7);
        let commit = |ring: &Arc<Ring>, idx: u32, commit_id: u64| RingCommit {
            ring: Arc::clone(ring),
            idx,
            commit_id,
            payload: ring.entries[idx as usize].own,
            zero_copy: None,
        };
        assert!(a.same_fetch(&commit(&ring, 0, 7)));
        assert!(!a.same_fetch(&commit(&ring, 1, 7)), "another entry");
        assert!(!a.same_fetch(&commit(&ring, 0, 8)), "another fetch");
        assert!(!a.same_fetch(&commit(&other_ring, 0, 7)), "another ring");
        let b = commit(&ring, 1, 7);
        assert!(!b.same_fetch(&a), "another entry");
        *ring.entries[0].state.lock() = EntryState::Dead;
        ring.live.lock().outstanding = 0;
    }

    #[test]
    fn write_errno_and_hand_off_then_duplicate_commit_errno() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        *e.state.lock() = EntryState::Committing;
        ring.live.lock().outstanding = 1;
        let commit = RingCommit {
            ring: Arc::clone(&ring),
            idx: 0,
            commit_id: 91,
            payload: ring.entries[0].own,
            zero_copy: None,
        };
        commit.write_errno_and_hand_off(Errno::EIO);
        let bytes = header_bytes(e);
        assert_eq!(u32_at(&bytes, 0), 16);
        assert_eq!(u32_at(&bytes, 4) as i32, -libc::EIO);
        assert_eq!(u64_at(&bytes, 8), 91);
        assert_eq!(u32_at(&bytes, PAYLOAD_SZ_OFFSET), 0);
        assert_eq!(state_name(e), "Pending");
        assert_eq!(ring.live.lock().pending, [0]);
        let live = ring.live.lock();
        assert_eq!((live.in_kernel, live.outstanding), (1, 0));
        drop(live);

        // A second errno reply is refused without touching anything
        commit.commit_errno(Errno::ENOENT);
        assert_eq!(header_bytes(e), bytes);
        assert_eq!(state_name(e), "Pending");
        assert_eq!(ring.live.lock().pending, [0]);
        assert_eq!(ring.live.lock().in_kernel, 1);
        let header = ok_header(91);
        let err = commit
            .commit(&[IoSlice::new(header.as_bytes())])
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(err.to_string(), "duplicate reply");
        // Once the connection is gone the same refusal is a late reply
        ring.live.lock().conn_dead = true;
        let err = commit
            .commit(&[IoSlice::new(header.as_bytes())])
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
        ring.live.lock().conn_dead = false;

        // commit_errno from Dispatched writes the header
        *e.state.lock() = EntryState::Dispatched { commit_id: 91 };
        ring.live.lock().outstanding = 1;
        ring.live.lock().pending.clear();
        commit.commit_errno(Errno::ENOENT);
        assert_eq!(u32_at(&header_bytes(e), 4) as i32, -libc::ENOENT);
        assert_eq!(state_name(e), "Pending");
        assert_eq!(ring.live.lock().in_kernel, 2);
        // A stale handle for an earlier fetch of the same entry is refused too
        *e.state.lock() = EntryState::Dispatched { commit_id: 92 };
        commit.commit_errno(Errno::ENOENT);
        assert_eq!(state_name(e), "Dispatched");
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    fn payload_bytes(e: &RingEntry, len: usize) -> &[u8] {
        // SAFETY: test-owned entry with no command pending.
        unsafe { slice::from_raw_parts(e.own.ptr().as_ptr(), len) }
    }

    fn reply_fields(e: &RingEntry) -> (u32, i32, u64, u32) {
        let bytes = header_bytes(e);
        (
            u32_at(&bytes, 0),
            u32_at(&bytes, 4) as i32,
            u64_at(&bytes, 8),
            u32_at(&bytes, PAYLOAD_SZ_OFFSET),
        )
    }

    fn payload_addr(e: &RingEntry) -> usize {
        e.own.ptr().as_ptr() as usize
    }

    /// Poisons the first payload bytes, as an earlier request or reply would leave them
    fn poison_payload(e: &RingEntry) {
        // SAFETY: test-owned entry, no command pending.
        unsafe { ptr::write_bytes(e.own.ptr().as_ptr(), 0xEE, 16) };
    }

    #[test]
    fn fill_writes_the_payload_in_place() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        poison_payload(e);
        let commit = fake_dispatched(&ring, 0, 41);
        let addr = payload_addr(e);
        let handed_back = commit
            .fill(8, |buf| {
                assert_eq!(buf.len(), 8);
                assert_eq!(buf, [0; 8]);
                assert_eq!(
                    buf.as_ptr() as usize,
                    addr,
                    "the buffer is the entry's payload"
                );
                buf[..5].copy_from_slice(b"hello");
                Ok(5)
            })
            .unwrap();
        assert!(handed_back.is_none());
        assert_eq!(reply_fields(e), (16 + 5, 0, 41, 5));
        assert_eq!(payload_bytes(e, 5), b"hello");
        assert_eq!(state_name(e), "Pending");
        assert_eq!(ring.live.lock().pending, [0]);
        assert_eq!(ring.live.lock().outstanding, 0);
        assert_eq!(ring.direct_fills(), 1);

        // Under-reporting the writes leaves zeros, never stale bytes, in the reply
        poison_payload(e);
        let commit = fake_dispatched(&ring, 0, 42);
        commit
            .fill(8, |buf| {
                buf[..3].copy_from_slice(b"abc");
                Ok(8)
            })
            .unwrap();
        assert_eq!(reply_fields(e), (16 + 8, 0, 42, 8));
        assert_eq!(payload_bytes(e, 8), b"abc\0\0\0\0\0");

        // An empty reply is a valid fill
        let commit = fake_dispatched(&ring, 0, 43);
        commit.fill(0, |buf| Ok(buf.len())).unwrap();
        assert_eq!(reply_fields(e), (16, 0, 43, 0));
        assert_eq!(ring.direct_fills(), 3);
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    /// `read_from` on a copied request preads into the entry's own buffer, which may still
    /// hold an earlier reply, and the reply carries exactly the bytes read
    #[test]
    fn read_from_sends_only_the_bytes_read() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        poison_payload(e);
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, b"0123456789").unwrap();
        let sender = crate::reply::ReplySender::ring(fake_dispatched(&ring, 0, 60));
        sender
            .read_from(
                crate::ll::RequestId(60),
                vec![crate::reply::Extent::new(Arc::new(file), 4, 100)],
            )
            .unwrap();
        assert_eq!(reply_fields(e), (16 + 6, 0, 60, 6));
        assert_eq!(payload_bytes(e, 6), b"456789");
        assert_eq!(ring.direct_fills(), 1, "read into the entry's own buffer");
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    #[test]
    fn fill_refusals_are_header_only() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];

        let commit = fake_dispatched(&ring, 0, 44);
        commit.fill(8, |_| Err(Errno::ENOENT)).unwrap();
        assert_eq!(reply_fields(e), (16, -libc::ENOENT, 44, 0), "errno row");
        assert_eq!(state_name(e), "Pending", "errno row");

        let commit = fake_dispatched(&ring, 0, 45);
        commit
            .fill(8, |buf| {
                buf.fill(0xAA);
                Ok(9)
            })
            .unwrap();
        assert_eq!(
            reply_fields(e),
            (16, -libc::EINVAL, 45, 0),
            "over-count row"
        );

        let commit = fake_dispatched(&ring, 0, 46);
        let handed_back = commit
            .fill(e.own.cap() + 1, |_| {
                unreachable!("the buffer was never made")
            })
            .unwrap();
        assert!(handed_back.is_none(), "over-capacity row");
        assert_eq!(
            reply_fields(e),
            (16, -libc::EINVAL, 46, 0),
            "over-capacity row"
        );
        assert_eq!(state_name(e), "Pending", "over-capacity row");

        // The whole capacity is fine
        let commit = fake_dispatched(&ring, 0, 47);
        commit.fill(e.own.cap(), |buf| Ok(buf.len())).unwrap();
        assert_eq!(
            reply_fields(e),
            (16 + e.own.cap() as u32, 0, 47, e.own.cap() as u32),
            "exact-capacity row"
        );

        // A refused fill never runs the closure
        *e.state.lock() = EntryState::Pending { commit_id: 47 };
        let err = commit
            .fill(8, |_| unreachable!("refused before the closure"))
            .err()
            .expect("refused");
        assert_eq!(err.to_string(), "duplicate reply");
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    #[test]
    fn fill_during_dispatch_without_a_payload_is_direct() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        fake_fetch(e, 48, fuse_opcode::FUSE_GETATTR, &[0; 16], &[]);
        set_in_kernel(&ring, 0, 0);
        let addr = payload_addr(e);
        let mut handler = |commit: RingCommit, request: SplitRequest<'_>| {
            assert!(matches!(
                *commit.ring.entries[0].state.lock(),
                EntryState::Dispatching {
                    direct_ok: true,
                    ..
                }
            ));
            let handed_back = commit
                .fill(8, |buf| {
                    assert_eq!(buf.as_ptr() as usize, addr, "written in place");
                    buf[..4].copy_from_slice(b"stat");
                    Ok(4)
                })
                .unwrap();
            assert!(handed_back.is_none());
            assert_eq!(state_name(&commit.ring.entries[0]), "Pending");
            // The request has no payload, so it borrows nothing the reply wrote
            assert!(request.payload.is_empty());
            assert_eq!(&request.op_in[..16], &[0; 16]);
        };
        ring.handle_fetch(e, &mut handler);
        assert_eq!(state_name(e), "Pending");
        assert_eq!(reply_fields(e), (16 + 4, 0, 48, 4));
        assert_eq!(payload_bytes(e, 4), b"stat");
        assert_eq!(ring.direct_fills(), 1);
        let live = ring.live.lock();
        assert_eq!((live.in_kernel, live.outstanding), (1, 0));
        assert_eq!(live.pending, [0]);
        drop(live);
        assert_eq!(ring.wake.read(), Err(nix::errno::Errno::EAGAIN));
        ring.live.lock().in_kernel = 0;
    }

    #[test]
    fn fill_during_dispatch_with_a_borrowed_payload_is_handed_back() {
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let ring = fake_ring(1, true);
            ring.ring_thread.set(thread::current().id()).ok();
            let e = &ring.entries[0];
            fake_fetch(e, 51, fuse_opcode::FUSE_LOOKUP, &[], b"hello\0");
            set_in_kernel(&ring, 0, 0);
            let mut handler = |commit: RingCommit, request: SplitRequest<'_>| {
                let f = commit
                    .fill(8, |_| unreachable!("not run while the payload is borrowed"))
                    .unwrap()
                    .expect("handed back");
                assert_eq!(state_name(&commit.ring.entries[0]), "Dispatching");
                assert_eq!(request.payload, b"hello\0");
                let _ = f;
                assert_eq!(ring.direct_fills(), 0);
                let header = abi::fuse_out_header {
                    len: 16 + 4,
                    error: 0,
                    unique: 51,
                };
                commit
                    .commit(&[IoSlice::new(header.as_bytes()), IoSlice::new(b"abcd")])
                    .unwrap();
                assert_eq!(state_name(&commit.ring.entries[0]), "Deferred");
                assert_eq!(request.payload, b"hello\0");
                // A stale handle for an earlier fetch is refused before its closure runs
                let stale = RingCommit {
                    ring: Arc::clone(&commit.ring),
                    idx: 0,
                    commit_id: 50,
                    payload: commit.ring.entries[0].own,
                    zero_copy: None,
                };
                let err = stale
                    .fill(8, |_| unreachable!("refused before the closure"))
                    .err()
                    .expect("refused");
                assert_eq!(err.to_string(), "duplicate reply");
            };
            ring.handle_fetch(e, &mut handler);
            assert_eq!(state_name(e), "Pending");
            assert_eq!(reply_fields(e), (16 + 4, 0, 51, 4));
            assert_eq!(payload_bytes(e, 4), b"abcd");
            let live = ring.live.lock();
            assert_eq!((live.in_kernel, live.outstanding), (1, 0));
            assert_eq!(live.pending, [0]);
            drop(live);
            ring.live.lock().in_kernel = 0;
            done_tx.send(()).unwrap();
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("handle_fetch deadlocked or panicked");
    }

    /// Nothing is written into the entry until dispatch returns, for data and for the guard's EIO
    #[test]
    fn reply_data_fill_on_a_borrowed_payload_defers_data_and_panics_alike() {
        use crate::reply::Reply;
        use crate::reply::ReplyData;
        use crate::reply::ReplySender;

        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let ring = fake_ring(1, true);
            ring.ring_thread.set(thread::current().id()).ok();
            let e = &ring.entries[0];
            fake_fetch(e, 52, fuse_opcode::FUSE_LOOKUP, &[], b"hello\0");
            set_in_kernel(&ring, 0, 0);
            let addr = payload_addr(e);
            let mut handler = |commit: RingCommit, request: SplitRequest<'_>| {
                let reply: ReplyData =
                    Reply::new(crate::ll::RequestId(52), ReplySender::ring(commit.clone()));
                reply.fill(8, |buf| {
                    assert_eq!(buf, [0; 8]);
                    assert_ne!(buf.as_ptr() as usize, addr, "a heap buffer while borrowed");
                    buf[..4].copy_from_slice(b"abcd");
                    Ok(4)
                });
                assert_eq!(state_name(&commit.ring.entries[0]), "Deferred");
                assert_eq!(request.payload, b"hello\0");
            };
            ring.handle_fetch(e, &mut handler);
            assert_eq!(state_name(e), "Pending");
            assert_eq!(reply_fields(e), (16 + 4, 0, 52, 4));
            assert_eq!(payload_bytes(e, 4), b"abcd");

            fake_fetch(e, 53, fuse_opcode::FUSE_LOOKUP, &[], b"other\0");
            *e.state.lock() = EntryState::InKernel { last: 52 };
            ring.live.lock().pending.clear();
            let mut handler = |commit: RingCommit, request: SplitRequest<'_>| {
                let reply: ReplyData =
                    Reply::new(crate::ll::RequestId(53), ReplySender::ring(commit.clone()));
                let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    reply.fill(8, |_| -> Result<usize, Errno> {
                        panic!("deliberate panic in a fill closure")
                    })
                }));
                assert!(unwound.is_err());
                assert_eq!(state_name(&commit.ring.entries[0]), "Deferred");
                assert_eq!(request.payload, b"other\0");
                // The guard's EIO is the one reply; a second one is refused
                let err = commit.fill(8, |_| Ok(0)).err().expect("refused");
                assert_eq!(err.to_string(), "duplicate reply");
            };
            ring.handle_fetch(e, &mut handler);
            assert_eq!(state_name(e), "Pending");
            assert_eq!(reply_fields(e), (16, -libc::EIO, 53, 0));
            let live = ring.live.lock();
            assert_eq!((live.in_kernel, live.outstanding), (1, 0));
            assert_eq!(live.pending, [0]);
            drop(live);
            assert_eq!(ring.direct_fills(), 0);
            ring.live.lock().in_kernel = 0;
            done_tx.send(()).unwrap();
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("handle_fetch deadlocked or panicked");
    }

    #[test]
    fn fill_panic_answers_eio_and_rearms_the_entry() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        let commit = fake_dispatched(&ring, 0, 61);
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            commit.fill(8, |buf| -> Result<usize, Errno> {
                buf.fill(0xAB);
                panic!("deliberate panic in a fill closure")
            })
        }));
        assert!(unwound.is_err());
        assert_eq!(reply_fields(e), (16, -libc::EIO, 61, 0));
        assert_eq!(state_name(e), "Pending");
        let live = ring.live.lock();
        assert_eq!((live.in_kernel, live.outstanding), (1, 0));
        assert_eq!(live.pending, [0]);
        drop(live);
        let header = header_bytes(e);
        commit.commit_errno(Errno::EIO);
        assert_eq!(header_bytes(e), header);
        assert_eq!(state_name(e), "Pending");
        assert_eq!(ring.live.lock().pending, [0]);
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    #[test]
    fn fill_from_a_foreign_thread_wakes_the_ring() {
        let ring = fake_ring(1, true);
        ring.ring_thread.set(thread::current().id()).ok();
        let e = &ring.entries[0];
        let commit = fake_dispatched(&ring, 0, 71);
        thread::spawn(move || {
            commit
                .fill(4, |buf| {
                    buf.copy_from_slice(b"wxyz");
                    Ok(4)
                })
                .unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(reply_fields(e), (16 + 4, 0, 71, 4));
        assert_eq!(payload_bytes(e, 4), b"wxyz");
        assert_eq!(state_name(e), "Pending");
        assert_eq!(ring.wake.read(), Ok(1));

        let commit = fake_dispatched(&ring, 0, 72);
        let unwound = thread::spawn(move || {
            commit.fill(4, |_| -> Result<usize, Errno> {
                panic!("deliberate panic in a fill closure")
            })
        })
        .join();
        assert!(unwound.is_err());
        assert_eq!(reply_fields(e), (16, -libc::EIO, 72, 0));
        assert_eq!(state_name(e), "Pending");
        assert_eq!(ring.live.lock().pending, [0, 0]);
        assert_eq!(ring.wake.read(), Ok(1), "the guard woke the ring thread");
        *e.state.lock() = EntryState::Dead;
        ring.live.lock().in_kernel = 0;
    }

    #[test]
    fn debug_output_names_states_without_payloads() {
        let ring = fake_ring(1, true);
        let commit = RingCommit {
            ring,
            idx: 0,
            commit_id: 5,
            payload: PayloadBuf::NONE,
            zero_copy: None,
        };
        assert_eq!(
            format!("{commit:?}"),
            "RingCommit { ring: 7, idx: 0, commit_id: 5, payload_cap: 0, zero_copy: None }"
        );
        let deferred = EntryState::Deferred {
            bytes: ReplyBytes(vec![0xAB; 4096]),
            commit_id: 8,
        };
        assert_eq!(
            format!("{deferred:?}"),
            "Deferred { bytes: 4096 bytes, commit_id: 8 }"
        );
        assert_eq!(
            format!("{:?}", EntryState::InKernel { last: 0 }),
            "InKernel { last: 0 }"
        );
    }

    /// A ring task of these tests: `future`, sent to `evicted`, if any, once evicted
    struct TestTask {
        future: Pin<Box<dyn Future<Output = ()> + Send>>,
        evicted: Option<mpsc::Sender<Pin<Box<dyn Future<Output = ()> + Send>>>>,
        /// Counts the task out once the ring lets go of it, whatever its future did
        _dropped: Option<DropCount>,
    }

    struct DropCount(Arc<AtomicUsize>);

    impl Drop for DropCount {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Future for TestTask {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<()> {
            self.future.as_mut().poll(cx)
        }
    }

    impl tasks::RingTask for TestTask {
        fn evict(self: Pin<Box<Self>>) {
            let this = *Pin::into_inner(self);
            if let Some(evicted) = this.evicted {
                evicted.send(this.future).unwrap();
            }
        }
    }

    /// What a test runs for one fetch, as a ring task given the fetch's commit
    type Method = Box<dyn FnOnce(RingCommit) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

    /// A fake ring served on its own thread, whose fetches a test makes up: for tests of what
    /// runs on a ring thread
    pub(crate) struct ServedFetches(Served);

    impl ServedFetches {
        /// A ring of `entries` entries whose fetches go to `handler`. `None` where io_uring, or
        /// `IORING_NOP_INJECT_RESULT` that the fetches are made up with, is missing
        pub(crate) fn start(entries: u16, handler: Box<dyn FetchHandler>) -> Option<Self> {
            let mut probe = try_ring_io(8, 16)?;
            probe.enable().unwrap();
            if !nop_results_supported(&mut probe) {
                return None;
            }
            let io = try_ring_io(16, 32)?;
            let ring = fake_ring(entries, true);
            Some(Self(Served::start_with(io, ring, true, handler)))
        }

        /// Entry `idx` fetches request `unique`, as the kernel would fill it in
        pub(crate) fn fetch(&self, idx: usize, unique: u64, opcode: fuse_opcode, op_in: &[u8]) {
            let ring = &self.0.ring;
            let e = &ring.entries[idx];
            fake_fetch(e, unique, opcode, op_in, &[]);
            set_in_kernel(ring, idx, 0);
            let fetched = nop_with_result(user_data(e.qid, e.idx), 0);
            ring.hooks.inject.lock().push(fetched);
            self.0.wake();
        }

        /// The next reply that the ring pushes: its entry and its error, `None` if none comes
        /// within `within`
        pub(crate) fn replied(&self, within: Duration) -> Option<(u32, i32)> {
            let idx = self.0.flushed.recv_timeout(within).ok()?;
            let header = header_bytes(&self.0.ring.entries[idx as usize]);
            Some((idx, u32_at(&header, 4) as i32))
        }

        pub(crate) fn ring_thread(&self) -> ThreadId {
            *self.0.ring.ring_thread.get().unwrap()
        }

        /// Eventfd writes that wakes of the ring's tasks have made
        pub(crate) fn task_wake_writes(&self) -> usize {
            self.0.ring.hooks.task_wake_writes.load(Ordering::SeqCst)
        }

        /// Ends the ring as a session that ends does, also while requests are unanswered
        pub(crate) fn finish(self) {
            self.0.ring.shutdown();
            let (outcome, _io) = self.0.finish();
            outcome.unwrap();
        }
    }

    /// Serves a fake ring whose handler runs the next of `methods` as a ring task for each
    /// fetch, evicted to `evicted`, and counted in `dropped` once dropped
    fn task_ring(
        entries: u16,
        methods: Vec<Method>,
        evicted: Option<mpsc::Sender<Pin<Box<dyn Future<Output = ()> + Send>>>>,
        dropped: Option<Arc<AtomicUsize>>,
    ) -> Option<ServedFetches> {
        let mut methods = methods.into_iter();
        let handler = move |commit: RingCommit, _: SplitRequest<'_>| {
            let method = methods.next().expect("a method for each fetch");
            // As a reply object does, which the method answers through
            commit.reply_created();
            let task = TestTask {
                future: method(commit),
                evicted: evicted.clone(),
                _dropped: dropped.clone().map(DropCount),
            };
            assert!(
                tasks::spawn(Box::pin(task)).is_ok(),
                "a handler runs on a ring thread"
            );
        };
        ServedFetches::start(entries, Box::new(handler))
    }

    fn reply_ok(commit: &RingCommit) {
        let header = ok_header(commit.commit_id);
        commit.commit(&[IoSlice::new(header.as_bytes())]).unwrap();
    }

    /// A future that each poll counts and keeps the waker of, ready once `done`
    #[derive(Clone, Default)]
    struct Parked {
        polls: Arc<AtomicUsize>,
        waker: Arc<Mutex<Option<std::task::Waker>>>,
        done: Arc<AtomicBool>,
    }

    impl Parked {
        fn wait(&self) -> impl Future<Output = ()> + Send + 'static {
            let parked = self.clone();
            std::future::poll_fn(move |cx| {
                parked.polls.fetch_add(1, Ordering::SeqCst);
                *parked.waker.lock() = Some(cx.waker().clone());
                if parked.done.load(Ordering::SeqCst) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
        }

        fn wake(&self) {
            self.waker.lock().as_ref().unwrap().wake_by_ref();
        }

        fn polled(&self, n: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.polls.load(Ordering::SeqCst) < n {
                assert!(Instant::now() < deadline, "never polled {n} times");
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// A task woken from another thread is polled again on its ring thread, which the wake
    /// reaches through the eventfd, written once
    #[test]
    fn a_task_woken_from_another_thread_goes_on_on_its_ring_thread() {
        let parked = Parked::default();
        let (ran_on, went_on) = mpsc::channel();
        let wait = parked.wait();
        let methods: Vec<Method> = vec![Box::new(move |commit| {
            Box::pin(async move {
                wait.await;
                ran_on.send(thread::current().id()).unwrap();
                reply_ok(&commit);
            })
        })];
        let Some(served) = task_ring(1, methods, None, None) else {
            return;
        };
        served.fetch(0, 11, fuse_opcode::FUSE_GETATTR, &[0; 16]);
        parked.polled(1);
        assert_eq!(served.replied(Duration::from_millis(50)), None, "it waits");

        parked.done.store(true, Ordering::SeqCst);
        let parked_ = parked.clone();
        thread::spawn(move || parked_.wake()).join().unwrap();
        assert_eq!(served.replied(Duration::from_secs(5)), Some((0, 0)));
        assert_eq!(went_on.try_recv(), Ok(served.ring_thread()));
        assert_eq!(served.task_wake_writes(), 1);
        // A wake after the task ended finds nothing to poll
        parked.wake();
        served.finish();
        assert_eq!(parked.polls.load(Ordering::SeqCst), 2);
    }

    /// A task that wakes itself while polled is polled again in the ring's next pass, which
    /// does not wait for a CQE, and no eventfd write is made for it
    #[test]
    fn a_task_woken_on_its_ring_thread_goes_on_without_the_eventfd() {
        let methods: Vec<Method> = vec![Box::new(|commit| {
            Box::pin(async move {
                let mut yielded = false;
                std::future::poll_fn(|cx| {
                    if yielded {
                        return Poll::Ready(());
                    }
                    yielded = true;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                })
                .await;
                reply_ok(&commit);
            })
        })];
        let Some(served) = task_ring(1, methods, None, None) else {
            return;
        };
        served.fetch(0, 12, fuse_opcode::FUSE_GETATTR, &[0; 16]);
        assert_eq!(served.replied(Duration::from_secs(5)), Some((0, 0)));
        assert_eq!(served.task_wake_writes(), 0);
        served.finish();
    }

    /// Wakes from other threads while the ring thread is busy: the first writes the eventfd and
    /// the rest do not, and a task woken twice before it is polled is polled once
    #[test]
    fn wakes_that_find_tasks_queued_write_no_eventfd_and_poll_once() {
        let [busy, twice, once] = [(); 3].map(|()| Parked::default());
        let (inside, is_inside) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let busy_wait = busy.wait();
        let methods: Vec<Method> = vec![
            Box::new(move |_commit| {
                Box::pin(async move {
                    busy_wait.await;
                    // Its second poll holds the ring thread until the test lets it go
                    std::future::poll_fn(move |_| {
                        inside.send(()).unwrap();
                        released.recv().unwrap();
                        Poll::Ready(())
                    })
                    .await;
                    std::future::pending::<()>().await;
                })
            }),
            Box::new({
                let wait = twice.wait();
                move |_commit| Box::pin(wait)
            }),
            Box::new({
                let wait = once.wait();
                move |_commit| Box::pin(wait)
            }),
        ];
        let Some(served) = task_ring(3, methods, None, None) else {
            return;
        };
        for (idx, parked) in [&busy, &twice, &once].into_iter().enumerate() {
            served.fetch(idx, 20 + idx as u64, fuse_opcode::FUSE_GETATTR, &[0; 16]);
            parked.polled(1);
        }
        busy.done.store(true, Ordering::SeqCst);
        busy.wake();
        is_inside.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(served.task_wake_writes(), 1);

        twice.wake();
        twice.wake();
        once.wake();
        release.send(()).unwrap();
        twice.polled(2);
        once.polled(2);
        assert_eq!(
            served.task_wake_writes(),
            2,
            "one write for the three wakes"
        );
        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            twice.polls.load(Ordering::SeqCst),
            2,
            "woken twice, polled once"
        );
        served.finish();
    }

    /// The tasks that a ring thread still has when it stops serving are evicted, not dropped
    #[test]
    fn tasks_left_when_the_ring_stops_are_evicted() {
        let parked = Parked::default();
        let wait = parked.wait();
        let methods: Vec<Method> = vec![Box::new(move |_commit| Box::pin(wait))];
        let (evicted, was_evicted) = mpsc::channel();
        let Some(served) = task_ring(1, methods, Some(evicted), None) else {
            return;
        };
        served.fetch(0, 30, fuse_opcode::FUSE_GETATTR, &[0; 16]);
        parked.polled(1);
        served.finish();
        let mut task = was_evicted.try_recv().expect("evicted");
        // It goes on wherever it is polled next
        parked.done.store(true, Ordering::SeqCst);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert_eq!(task.as_mut().poll(&mut cx), Poll::Ready(()));
    }

    /// A task that panics is dropped, which drops what it holds, as its request's reply: the
    /// ring keeps no task whose future panicked, and goes on with the others
    #[test]
    fn a_task_that_panics_is_dropped_and_its_ring_goes_on() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let parked = Parked::default();
        let wait = parked.wait();
        let methods: Vec<Method> = vec![
            Box::new(move |_commit| {
                Box::pin(async move {
                    wait.await;
                    panic!("a ring task panics");
                })
            }),
            Box::new(|commit| Box::pin(async move { reply_ok(&commit) })),
        ];
        let Some(served) = task_ring(2, methods, None, Some(Arc::clone(&dropped))) else {
            return;
        };
        served.fetch(0, 40, fuse_opcode::FUSE_GETATTR, &[0; 16]);
        parked.polled(1);
        parked.done.store(true, Ordering::SeqCst);
        parked.wake();
        let deadline = Instant::now() + Duration::from_secs(5);
        while dropped.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "the task that panicked is still held"
            );
            thread::sleep(Duration::from_millis(1));
        }
        served.fetch(1, 41, fuse_opcode::FUSE_GETATTR, &[0; 16]);
        assert_eq!(served.replied(Duration::from_secs(5)), Some((1, 0)));
        served.finish();
    }

    /// Wakes itself on every poll, and commits its reply when it is evicted
    struct CommitsOnEvict(Option<RingCommit>);

    impl Future for CommitsOnEvict {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<()> {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }

    impl tasks::RingTask for CommitsOnEvict {
        fn evict(self: Pin<Box<Self>>) {
            let commit = Pin::into_inner(self).0.take().unwrap();
            reply_ok(&commit);
        }
    }

    /// A ring that fails has exited by the time it hands its tasks on: a reply that a task
    /// commits as it is evicted is dropped, and is not queued for a ring thread that is gone
    #[test]
    fn a_ring_that_fails_has_exited_before_it_evicts_its_tasks() {
        let Some(mut probe) = try_ring_io(8, 16) else {
            return;
        };
        probe.enable().unwrap();
        if !nop_results_supported(&mut probe) {
            return;
        }
        let Some(mut io) = try_ring_io(16, 32) else {
            return;
        };
        // The first submit that does not wait fails: the one after a pass that left the task
        // woken, as it wakes itself
        io.hooks.fail_submit = Some(libc::EIO);
        let handler = |commit: RingCommit, _: SplitRequest<'_>| {
            commit.reply_created();
            let task = CommitsOnEvict(Some(commit));
            assert!(tasks::spawn(Box::pin(task)).is_ok());
        };
        let ring = fake_ring(1, true);
        let served = ServedFetches(Served::start_with(io, ring, true, Box::new(handler)));
        served.fetch(0, 50, fuse_opcode::FUSE_GETATTR, &[0; 16]);
        let Served { ring, thread, .. } = served.0;
        let (outcome, _io) = thread.join().unwrap();
        assert_eq!(errno_of(&outcome.unwrap_err()), Some(libc::EIO));
        let live = ring.live.lock();
        assert!(live.exited);
        assert!(
            live.pending.is_empty(),
            "the evicted task's reply was queued"
        );
        drop(live);
        assert_eq!(state_name(&ring.entries[0]), "Dead");
    }
}
