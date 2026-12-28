//! FUSE-over-io_uring transport (kernel protocol 7.42 and later). The transport itself is
//! internal; [`buffered_writes_stay_inline`] is public, for filesystems deciding where to ask for
//! zero-copied writes.
//!
//! Userspace registers per-CPU queues of entries with `IORING_OP_URING_CMD` SQEs on an SQE128
//! ring. The kernel fills an entry with a request and posts a CQE; the reply is written into the
//! same entry and committed with `COMMIT_AND_FETCH`, which re-arms the entry. Every SQE of a ring
//! is submitted by that ring's own thread, because the kernel delivers the next request into an
//! entry as task work of the task that submitted the entry's SQE; the ring is created
//! `SINGLE_ISSUER | DEFER_TASKRUN` so that task work runs inside that thread's own
//! `io_uring_enter` rather than being signalled to it.

pub(crate) mod fetch;
pub(crate) mod mem;
pub(crate) mod policy;
pub(crate) mod ring;
pub(crate) mod tasks;

use std::fmt;
use std::fs;
use std::io;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use log::debug;
use log::info;
use log::warn;
use nix::sched::CpuSet;
use nix::sched::sched_getaffinity;
use nix::sched::sched_setaffinity;
use nix::unistd::Pid;
use nix::unistd::SysconfVar;

use crate::dev_fuse::DevFuse;
use crate::session::spawn_named;
use crate::uring::ring::FetchHandler;
use crate::uring::ring::IORING_MAX_ENTRIES;
use crate::uring::ring::IORING_MAX_REG_BUFFERS;
use crate::uring::ring::Payloads;
use crate::uring::ring::Ring;
use crate::uring::ring::RingIo;
use crate::uring::ring::Setup;
use crate::uring::ring::SetupError;
use crate::uring::ring::ring_sizes;

/// Whether io_uring does buffered writes to files in the directory `dir` inline, rather than
/// handing each to an io-wq worker thread: true on xfs and btrfs, false on ext4 and tmpfs,
/// whose buffered writes refuse `IOCB_NOWAIT`. [`ZeroCopyWrite::write_to`] issues
/// `IORING_OP_WRITE_FIXED`, so on a filesystem where this is false every zero-copied write pays
/// that handoff, which costs more than the copy it saves at small sizes (0.5x at 4 KiB on ext4)
/// and less at large ones (1.2x at 1 MiB). A filesystem can probe each backing directory and
/// return [`Filesystem::zero_copy_writes`] or set `FOPEN_IO_URING_ZERO_COPY` accordingly.
///
/// The probe writes one byte with `pwritev2(RWF_NOWAIT)` to an `O_TMPFILE` in `dir`, so no file
/// is created or changed; a zero-length write would return before the filesystem sees it.
/// Only buffered writes are probed: a backing file opened `O_DIRECT` takes another path.
///
/// The probe is one writer. Concurrent writers to one file punt even on xfs: its nonblocking
/// write cannot take the inode lock while another writer holds it, so io_uring hands the write
/// to io-wq. With four writers to one backing file, 99% of zero-copied 1 MiB writes were punted
/// and they ran 3-17% slower than with pools across runs, on xfs and ext4 alike, for fuser and
/// for the libfuse zero-copy draft. Zero-copied writes pay off for single-stream large writes.
///
/// # Errors
///
/// When `dir` is not a directory, or its filesystem cannot create an `O_TMPFILE`, or the write
/// fails some other way.
///
/// [`ZeroCopyWrite::write_to`]: crate::ZeroCopyWrite::write_to
/// [`Filesystem::zero_copy_writes`]: crate::Filesystem::zero_copy_writes
pub fn buffered_writes_stay_inline(dir: impl AsFd) -> io::Result<bool> {
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;
    let file = nix::fcntl::openat(
        dir,
        ".",
        OFlag::O_TMPFILE | OFlag::O_RDWR | OFlag::O_CLOEXEC,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )?;
    let byte = [0u8];
    let iov = libc::iovec {
        iov_base: byte.as_ptr().cast_mut().cast(),
        iov_len: byte.len(),
    };
    // SAFETY: `iov` describes `byte`, which outlives the call and which a write only reads, and
    // `file` is an open descriptor.
    let res = unsafe { libc::pwritev2(file.as_raw_fd(), &iov, 1, 0, libc::RWF_NOWAIT) };
    if res >= 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        // Inline, though this write would have had to wait
        Some(libc::EAGAIN) => Ok(true),
        Some(libc::EOPNOTSUPP) => Ok(false),
        _ => Err(err),
    }
}

/// The kernel's `cpu_possible_mask`, which is the number of queues `REGISTER` must populate
/// before the connection becomes ready.
const POSSIBLE_CPUS: &str = "/sys/devices/system/cpu/possible";

/// Test-only (the `test-hooks` feature, or this crate's tests; never a release build): the
/// REGISTER that the kernel is made to refuse, counted from 1 over every entry of the session,
/// ring by ring and each ring's queues in turn: `FUSER_TEST_REFUSE_REGISTER`, or what a test
/// of this crate set in `REFUSE_REGISTER`.
#[cfg(any(test, feature = "test-hooks"))]
fn refuse_register() -> Option<usize> {
    #[cfg(test)]
    if let n @ 1.. = REFUSE_REGISTER.load(std::sync::atomic::Ordering::Relaxed) {
        return Some(n);
    }
    #[cfg(feature = "test-hooks")]
    if let Some(n) = std::env::var("FUSER_TEST_REFUSE_REGISTER")
        .ok()
        .and_then(|n| n.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        return Some(n);
    }
    None
}

/// `refuse_register` for this crate's tests, which hold the session serial lock while it is set.
#[cfg(test)]
pub(crate) static REFUSE_REGISTER: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Every ring of a session and the thread serving each.
///
/// Created before the INIT reply with the threads parked, so that any failure here leaves the
/// session free to use `/dev/fuse` instead. `start` registers the queues once the reply that
/// committed the kernel to them was written; the session hands each thread its handler when
/// it runs. Dropping the set detaches the threads, whose exit depends on the kernel ending
/// the connection.
pub(crate) struct RingSet {
    rings: Vec<Arc<Ring>>,
    threads: Vec<JoinHandle<io::Result<()>>>,
    go: Vec<mpsc::Sender<Setup>>,
    registered: Vec<mpsc::Receiver<Result<Payloads, SetupError>>>,
    handler_tx: Vec<mpsc::Sender<Box<dyn FetchHandler>>>,
    /// Possible CPUs, the kernel's queues, and the entries each gets.
    n_queues: u16,
    depth: u32,
    /// Buffers per queue pool when the queues are to get pools, else `None`.
    pool_bufs: Option<u32>,
    /// The pools are registered as io_uring fixed buffers.
    pools_registered: bool,
    /// The queues are to ask for zero-copy (with pools only).
    zero_copy: bool,
    /// What the queues got, once `start` registered them.
    payloads: Option<Payloads>,
}

impl fmt::Debug for RingSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingSet")
            .field("rings", &self.rings.len())
            .field("payloads", &self.payloads)
            .finish_non_exhaustive()
    }
}

/// Why `RingSet::new` made no rings.
#[derive(Debug)]
pub(crate) enum NewError {
    /// io_uring cannot serve this session here; `/dev/fuse` can.
    Unavailable(io::Error),
    /// The configuration asked for what the system refuses, so the session must not start;
    /// `errno` answers the INIT request.
    Refused { errno: i32, err: io::Error },
}

impl NewError {
    /// A refusal with the errno of `err`, its OS error or else that of its kind.
    pub(crate) fn refused(err: io::Error) -> Self {
        NewError::Refused {
            errno: crate::Errno::of_io_error(&err).code(),
            err,
        }
    }

    /// `cause`, of `what` when given, before any pool is registered may fall back to
    /// `/dev/fuse`; after, the registration the configuration asked for would be lost, so it
    /// is a refusal, with the errno of `cause`.
    fn after_registration(registered: bool, what: Option<&str>, cause: io::Error) -> Self {
        let errno = crate::Errno::of_io_error(&cause).code();
        let err = match what {
            Some(what) => io::Error::new(cause.kind(), format!("{what} failed ({cause})")),
            None => cause,
        };
        if registered {
            NewError::Refused { errno, err }
        } else {
            NewError::Unavailable(err)
        }
    }
}

impl fmt::Display for NewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NewError::Unavailable(err) | NewError::Refused { err, .. } => err.fmt(f),
        }
    }
}

/// Why `RingSet::start` left the session without its rings.
#[derive(Debug)]
pub(crate) enum StartError {
    /// The kernel refused a REGISTER before every queue had an entry: the connection never
    /// went live on the rings, and the kernel turned io_uring off for it, so it serves its
    /// requests over `/dev/fuse`. The rings are abandoned.
    BeforeLive(Refusal),
    /// The kernel refused a REGISTER once every queue had an entry: the connection's
    /// requests go to its queues, and the kernel turned io_uring off for it, after which
    /// Linux 7.3 refuses every ring command, commits included. The session must end.
    Live(Refusal),
    /// Any other failure; the session must end.
    Failed(io::Error),
}

/// A REGISTER the kernel refused: the `nth` (from 1) of the `of` the session registers, ring
/// by ring and queue by queue, the `entry`th (from 0) of queue `qid`'s.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) nth: usize,
    pub(crate) of: usize,
    pub(crate) qid: u16,
    pub(crate) entry: u32,
    pub(crate) err: io::Error,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the kernel refused REGISTER {} of {} (queue {}, entry {}: {})",
            self.nth, self.of, self.qid, self.entry, self.err
        )
    }
}

/// Whether the connection is live when the kernel refuses REGISTER `nth` (from 1) of the
/// session's, which registers `depth` entries for each of `n_queues` queues, queue after
/// queue: whether every queue got an entry from the REGISTERs before it, which is when the
/// kernel routes requests to the queues (`is_ring_ready`). Only the last queue's REGISTERs
/// after its first come then.
fn live_when_refused(n_queues: u16, depth: u32, nth: usize) -> bool {
    let before = nth.saturating_sub(1);
    let depth = depth.max(1) as usize;
    before.div_ceil(depth) >= usize::from(n_queues)
}

/// What the queues get when the kernel has buffer pools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pools {
    /// Buffers per queue pool, before `pool_size` bounds it.
    pub(crate) nr_bufs: u32,
    /// Register the pools as io_uring fixed buffers.
    pub(crate) register: bool,
    /// Ask for zero-copy queues.
    pub(crate) zero_copy: bool,
    /// Route each zero-copied request's pages by `policy` (`Config::io_uring_zero_copy_adaptive`).
    pub(crate) adaptive: bool,
}

impl Pools {
    /// `nr_bufs` buffers per pool, unregistered, without zero-copy.
    #[cfg(test)]
    pub(crate) fn plain(nr_bufs: u32) -> Self {
        Self {
            nr_bufs,
            register: false,
            zero_copy: false,
            adaptive: false,
        }
    }
}

impl RingSet {
    /// Opens the io_urings of `min(n_threads, queues)` rings over every possible CPU's queue,
    /// reserves their buffers and spawns their parked threads. The error text names what
    /// failed, for the session's fallback warning.
    ///
    /// Each entry gets a payload buffer of `buf` bytes, which must be at least the kernel's
    /// payload size, and with `pools` exactly that size: the queues then try buffer pools of
    /// `nr_bufs` buffers (at most `depth`, and fewer if a pool would reach 4 GiB) instead.
    /// With `register`, each ring registers its pools as fixed buffers here, before the INIT
    /// reply; a refusal is `NewError::Refused`, since the pinned pools were asked for. With
    /// `zero_copy` the queues ask for zero-copy too, and the same registration adds an empty
    /// fixed-buffer slot per entry for the kernel to put the reader's pages in.
    pub(crate) fn new(
        device: Arc<DevFuse>,
        mounted: bool,
        n_threads: usize,
        depth: u32,
        buf: usize,
        pools: Option<Pools>,
    ) -> Result<Self, NewError> {
        let n_queues = possible_cpus()
            .map_err(|err| io::Error::other(format!("the possible CPU count is unknown ({err})")))
            .map_err(NewError::Unavailable)?;
        let rings = partition(n_queues, n_threads);
        // Beyond the largest ring the completion queue overflows and fetches can be lost
        let largest = rings.iter().map(Vec::len).max().unwrap_or(0);
        let entries = largest.checked_mul(depth as usize).unwrap_or(usize::MAX);
        if entries > IORING_MAX_ENTRIES {
            return Err(NewError::Unavailable(io::Error::other(format!(
                "{largest} queues x depth {depth} exceed the {IORING_MAX_ENTRIES} entries an \
                 io_uring holds (lower io_uring_queue_depth or raise io_uring_rings)"
            ))));
        }
        let mut set = Self {
            rings: Vec::new(),
            threads: Vec::new(),
            go: Vec::new(),
            registered: Vec::new(),
            handler_tx: Vec::new(),
            n_queues,
            depth,
            pool_bufs: pools.map(|p| pool_size(p.nr_bufs, depth, buf)),
            pools_registered: false,
            zero_copy: pools.is_some_and(|p| p.zero_copy),
            payloads: None,
        };
        let register_bufs = set.pool_bufs.filter(|_| pools.is_some_and(|p| p.register));
        if let Some(bufs) = register_bufs {
            // A buffer too large for an entry is refused when its memory is reserved
            let buf_size = mem::payload_buf_size(buf)
                .and_then(|b| u64::try_from(b).ok())
                .unwrap_or(u64::MAX);
            PinBudget::of_this_process()
                .check(n_queues, bufs, buf_size)
                .map_err(|why| NewError::Refused {
                    errno: libc::ENOMEM,
                    err: io::Error::new(io::ErrorKind::OutOfMemory, why),
                })?;
        }
        // One policy for the session: a file's requests arrive on every CPU's queue
        let policy = pools
            .is_some_and(|p| p.zero_copy && p.adaptive)
            .then(|| Arc::new(policy::Policy::default()));
        if let Some(policy) = &policy {
            policy.share_pipes(rings.len());
        }
        // Ring 0 holds the most queues, so if its table fits, every ring's does
        let slots = largest.saturating_add(entries);
        if set.zero_copy && slots > IORING_MAX_REG_BUFFERS {
            warn!(
                "io_uring: zero-copy needs {slots} fixed-buffer slots per ring, more than the \
                 {IORING_MAX_REG_BUFFERS} of an io_uring (lower io_uring_queue_depth or raise \
                 io_uring_rings); using buffer pools"
            );
            set.zero_copy = false;
        }
        let mut pinned_bytes = 0;
        // With a ring for every queue, each ring serves the requests of one CPU, which the
        // kernel queues there: run its thread on that CPU, so a request is served where it was
        // made instead of waking another CPU (and, in a VM, another vCPU) twice a request
        let pinned = rings.len() == usize::from(n_queues);
        let mut bodies = Vec::new();
        for (index, qids) in rings.into_iter().enumerate() {
            let cpu = pinned.then(|| qids[0]);
            // The cheapest and likeliest refusal (a sandbox without io_uring) comes first
            let (sq, cq) = ring_sizes(qids.len() * depth as usize, set.zero_copy);
            // Once a ring pinned its pools, falling back would drop what was asked for
            let registered = set.pools_registered;
            let mut io = RingIo::open(sq, cq).map_err(|err| {
                NewError::after_registration(registered, Some("io_uring_setup"), err)
            })?;
            let ring = Ring::new(index, mounted, device.clone(), &qids, depth, buf)
                .map_err(|err| NewError::after_registration(registered, None, err))?;
            if let Some(policy) = &policy {
                let _ = ring.policy_for_zero_copy.set(Arc::clone(policy));
            }
            // One table per ring: the pools, then an empty slot per entry for zero-copy
            if register_bufs.is_some() || set.zero_copy {
                match ring.register_buffer_table(&mut io, register_bufs, set.zero_copy) {
                    Ok(bytes) => {
                        pinned_bytes += bytes;
                        set.pools_registered |= register_bufs.is_some();
                    }
                    // Empty slots pin nothing and zero-copy is best effort: the rings
                    // registered before keep theirs unused
                    Err(err) if register_bufs.is_none() => {
                        warn!("io_uring: zero-copy is unavailable ({err}); using buffer pools");
                        set.zero_copy = false;
                    }
                    Err(err) => return Err(err),
                }
            }
            let (go_tx, go_rx) = mpsc::channel();
            let (registered_tx, registered_rx) = mpsc::channel();
            let (handler_tx, handler_rx) = mpsc::channel();
            bodies.push((format!("fuser-ring-{index}"), {
                let ring = Arc::clone(&ring);
                move || {
                    if let Some(cpu) = cpu {
                        pin_to_cpu(index, cpu);
                    }
                    ring.thread_main(io, go_rx, registered_tx, handler_rx)
                }
            }));
            set.rings.push(ring);
            set.go.push(go_tx);
            set.registered.push(registered_rx);
            set.handler_tx.push(handler_tx);
        }
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(nth) = refuse_register() {
            let mut first = 0;
            for ring in &set.rings {
                let n = ring.entry_count();
                if (first..first + n).contains(&(nth - 1)) {
                    ring.refuse_register_of((nth - 1 - first) as u32);
                }
                first += n;
            }
        }
        set.threads = spawn_named(bodies).map_err(|err| {
            NewError::after_registration(
                set.pools_registered,
                Some("creating the ring threads"),
                err,
            )
        })?;
        if let (true, Some(bufs)) = (set.pools_registered, set.pool_bufs) {
            info!(
                "io_uring: {pinned_bytes} bytes of buffer pools pinned as io_uring fixed \
                 buffers ({n_queues} queues x {bufs} buffers x {} bytes)",
                set.rings.first().map_or(0, |r| r.buf_size()),
            );
        }
        debug!(
            "io_uring: {n_queues} queues over {} rings, depth {depth}, payload {} bytes per \
             entry, {} bytes reserved, pools of {:?} buffers, registered={}, zero-copy={}",
            set.rings.len(),
            set.rings.first().map_or(0, |r| r.buf_size()),
            set.rings.iter().map(|r| r.reserved_bytes()).sum::<usize>(),
            set.pool_bufs,
            set.pools_registered,
            set.zero_copy,
        );
        Ok(set)
    }

    /// Releases the parked threads to set up and register their queues, one ring after
    /// another, each waited for. Ring 0 goes first and, with pools, probes for them, and the
    /// others follow what it found. Only valid once the INIT reply echoing the flag was
    /// written. On an error the rings are abandoned (`Ring::abandon`); unless the kernel
    /// refused a REGISTER before the connection went live (`StartError::BeforeLive`), the
    /// mount is left blocked on queues nobody serves, so the caller must end the session.
    pub(crate) fn start(&mut self) -> Result<Payloads, StartError> {
        let result = self.start_rings();
        if let Err(err) = &result {
            if matches!(err, StartError::BeforeLive(_)) {
                for ring in &self.rings {
                    ring.forget_unlive_registrations();
                }
            }
            for ring in &self.rings {
                ring.abandon();
            }
            self.handler_tx.clear();
        }
        result
    }

    /// Each ring registers all its queues' entries, queue by queue, before the next ring
    /// starts, so the session's REGISTERs reach the kernel one queue after another and only
    /// the last queue's after its first come once the connection is live
    /// (`live_when_refused`). The rings after one whose REGISTER was refused are never
    /// released.
    fn start_rings(&mut self) -> Result<Payloads, StartError> {
        let go = std::mem::take(&mut self.go);
        let registered = std::mem::take(&mut self.registered);
        let first = match self.pool_bufs {
            Some(nr_bufs) => Setup::Probe {
                nr_bufs,
                zero_copy: self.zero_copy,
            },
            None => Setup::Use(Payloads::PerEntry),
        };
        let of = self.rings.iter().map(|r| r.entry_count()).sum();
        let mut decided = None;
        let mut before = 0;
        for (index, (go, registered)) in go.into_iter().zip(registered).enumerate() {
            let setup = decided.map_or(first, Setup::Use);
            // A thread that is already gone shows up as a disconnected `registered` below
            let _ = go.send(setup);
            match wait_registered(index, &registered) {
                Ok(payloads) => match decided {
                    None => decided = Some(payloads),
                    Some(decided) if payloads != decided => {
                        return Err(StartError::Failed(io::Error::other(format!(
                            "io_uring: ring {index} set up {payloads:?} where ring 0 set up \
                             {decided:?}"
                        ))));
                    }
                    Some(_) => {}
                },
                Err(SetupError::Refused {
                    idx,
                    qid,
                    entry,
                    err,
                }) => {
                    let nth = before + idx as usize + 1;
                    let refusal = Refusal {
                        nth,
                        of,
                        qid,
                        entry,
                        err,
                    };
                    return Err(if live_when_refused(self.n_queues, self.depth, nth) {
                        StartError::Live(refusal)
                    } else {
                        StartError::BeforeLive(refusal)
                    });
                }
                Err(SetupError::Failed(err)) => return Err(StartError::Failed(err)),
            }
            before += self.rings[index].entry_count();
        }
        let decided =
            decided.ok_or_else(|| StartError::Failed(io::Error::other("io_uring: no rings")))?;
        self.payloads = Some(decided);
        Ok(decided)
    }

    /// Hands every ring thread the handler `make(index)` builds for it.
    pub(crate) fn serve(
        &self,
        mut make: impl FnMut(usize) -> Box<dyn FetchHandler>,
    ) -> io::Result<()> {
        for (index, handler_tx) in self.handler_tx.iter().enumerate() {
            handler_tx.send(make(index)).map_err(|_| {
                io::Error::other(format!(
                    "io_uring: ring {index} thread exited before serving"
                ))
            })?;
        }
        Ok(())
    }

    /// What the queues got, once `start` registered them.
    pub(crate) fn payloads(&self) -> Option<Payloads> {
        self.payloads
    }

    /// Has every ring release its payload buffers' pages once it waited `after` with nothing
    /// to do (`Config::io_uring_idle_release`). Call before `start`.
    pub(crate) fn release_idle_after(&self, after: Duration) {
        for ring in &self.rings {
            ring.release_idle_after(after);
        }
    }

    /// Has every ring keep the pages of only the first `buffers` buffers of each pool between
    /// requests (`Config::io_uring_bufpool_resident`). Call before `start`.
    pub(crate) fn keep_resident(&self, buffers: u32) {
        for ring in &self.rings {
            ring.keep_resident(buffers);
        }
    }

    /// How many rings serve the session.
    pub(crate) fn len(&self) -> usize {
        self.rings.len()
    }

    #[cfg(test)]
    pub(crate) fn rings(&self) -> &[Arc<Ring>] {
        &self.rings
    }

    /// `Ring::shutdown` for every ring; call after the connection ended.
    pub(crate) fn shutdown(&self) {
        for ring in &self.rings {
            ring.shutdown();
        }
    }

    pub(crate) fn take_threads(&mut self) -> Vec<JoinHandle<io::Result<()>>> {
        std::mem::take(&mut self.threads)
    }
}

impl Drop for RingSet {
    /// Threads still attached were never joined by `run` and are not joined now: a registered
    /// ring drains to the end of the connection, which nothing here can wait for.
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.shutdown();
            debug!("io_uring: detaching {} ring threads", self.threads.len());
        }
    }
}

/// The REGISTER result of ring `index`.
fn wait_registered(
    index: usize,
    registered: &mpsc::Receiver<Result<Payloads, SetupError>>,
) -> Result<Payloads, SetupError> {
    registered.recv().map_err(|_| {
        SetupError::Failed(io::Error::other(format!(
            "io_uring: ring {index} thread exited before registering"
        )))
    })?
}

/// What registered pools may pin: the kernel pins every page of them before the INIT reply,
/// for the life of the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PinBudget {
    /// `RLIMIT_MEMLOCK`, which the pins count against; `None` when unlimited or the process has
    /// `CAP_IPC_LOCK`.
    memlock: Option<u64>,
    /// Physical memory, `MemTotal`; `None` when unknown.
    mem_total: Option<u64>,
}

impl PinBudget {
    fn of_this_process() -> Self {
        let soft = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_MEMLOCK)
            .ok()
            .map(|(soft, _)| soft);
        Self::from_parts(
            soft,
            &fs::read_to_string("/proc/self/status").unwrap_or_default(),
            &fs::read_to_string("/proc/meminfo").unwrap_or_default(),
        )
    }

    /// The budget of a process whose soft `RLIMIT_MEMLOCK` is `soft` (`None` when unknown),
    /// with `status` and `meminfo` the text of its `/proc/self/status` and `/proc/meminfo`
    fn from_parts(soft: Option<u64>, status: &str, meminfo: &str) -> Self {
        let memlock = soft
            .filter(|&soft| soft != nix::sys::resource::RLIM_INFINITY && !has_cap_ipc_lock(status));
        Self {
            memlock,
            mem_total: mem_total(meminfo),
        }
    }

    /// Refuses `queues` pools of `bufs` buffers of `buf_size` bytes that exceed
    /// `RLIMIT_MEMLOCK` or half of physical memory, before any is pinned: the kernel would
    /// refuse the first with `ENOMEM` after pinning what fits, and pin the second.
    fn check(self, queues: u16, bufs: u32, buf_size: u64) -> Result<(), String> {
        let total = u64::from(queues)
            .saturating_mul(u64::from(bufs))
            .saturating_mul(buf_size);
        let pools = format!(
            "registered buffer pools would pin {total} bytes ({queues} queues x {bufs} buffers \
             x {buf_size} bytes)"
        );
        let lower = "lower max_write or io_uring_bufpool_buffers, or turn off \
                     io_uring_register_bufpool";
        if let Some(limit) = self.memlock.filter(|&limit| total > limit) {
            return Err(format!(
                "io_uring: {pools}, but RLIMIT_MEMLOCK is {limit} bytes; raise it \
                 (ulimit -l, LimitMEMLOCK=), grant CAP_IPC_LOCK, or {lower}"
            ));
        }
        if let Some(mem) = self.mem_total.filter(|&mem| total > mem / 2) {
            return Err(format!(
                "io_uring: {pools}, more than half of the {mem} bytes of memory; {lower}"
            ));
        }
        Ok(())
    }
}

/// Whether the effective capabilities in `status`, the text of `/proc/self/status`, hold
/// `CAP_IPC_LOCK`, which exempts pins from `RLIMIT_MEMLOCK`; false when it cannot tell. Only
/// the capability in the initial user namespace exempts them, which `CapEff` does not show: in a
/// user namespace the check is skipped and the kernel refuses past the limit, after pinning.
fn has_cap_ipc_lock(status: &str) -> bool {
    const CAP_IPC_LOCK: u32 = 14;
    status
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        .is_some_and(|caps| caps & (1 << CAP_IPC_LOCK) != 0)
}

/// `MemTotal` of `meminfo`, the text of `/proc/meminfo`, in bytes. That is all of the
/// machine's memory: a cgroup's `memory.max` is not taken into account.
fn mem_total(meminfo: &str) -> Option<u64> {
    let kb = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))?
        .trim()
        .strip_suffix("kB")?
        .trim();
    kb.parse::<u64>().ok()?.checked_mul(1024)
}

/// Buffers per queue pool: `wanted`, but no more than `depth`, since only entries in
/// userspace hold one, and no more than a `u32` pool length allows; at least 1.
fn pool_size(wanted: u32, depth: u32, buf: usize) -> u32 {
    let fit = u32::try_from(u32::MAX as usize / buf.max(1)).unwrap_or(u32::MAX);
    let n = wanted.min(depth).min(fit).max(1);
    if n < wanted.min(depth) {
        warn!(
            "io_uring: {} pool buffers of {buf} bytes exceed the 4 GiB a pool can hold; \
             using {n}",
            wanted.min(depth)
        );
    }
    n
}

/// Pins the calling thread, ring `index`'s, to `cpu` when `cpu` is in the thread's allowed CPU
/// mask (`sched_getaffinity`). A CPU excluded by `taskset` or a cpuset, or an offline one, leaves
/// the thread on its inherited mask: the ring still serves its queue, only from further away.
fn pin_to_cpu(index: usize, cpu: u16) {
    let allowed = match sched_getaffinity(Pid::from_raw(0)) {
        Ok(set) => set,
        Err(err) => {
            warn!(
                "io_uring: ring {index} could not be pinned to CPU {cpu} \
                 (sched_getaffinity: {err})"
            );
            return;
        }
    };
    match allowed.is_set(usize::from(cpu)) {
        Ok(true) => {}
        Ok(false) => {
            debug!("io_uring: ring {index} skipped pinning to CPU {cpu} (not in allowed CPU mask)");
            return;
        }
        Err(err) => {
            warn!("io_uring: ring {index} could not be pinned to CPU {cpu} ({err})");
            return;
        }
    }
    let mut set = CpuSet::new();
    let pinned = set
        .set(usize::from(cpu))
        .and_then(|()| sched_setaffinity(Pid::from_raw(0), &set));
    match pinned {
        Ok(()) => debug!("io_uring: ring {index} pinned to CPU {cpu}"),
        Err(err) => warn!("io_uring: ring {index} could not be pinned to CPU {cpu} ({err})"),
    }
}

/// Number of queues the kernel expects, from `num_possible_cpus()`.
///
/// `sysconf(_SC_NPROCESSORS_CONF)` counts present CPUs, which on hotplug-capable VMs is less
/// than the possible count; registering that many queues would leave every request on the mount
/// blocked. So only sysfs is consulted, and a value below the present count means the file
/// is not what this expects. Callers fall back to `/dev/fuse` on `Err`.
pub(crate) fn possible_cpus() -> io::Result<u16> {
    let text = fs::read_to_string(POSSIBLE_CPUS)?;
    let count = possible_cpus_parse(&text)?;
    let present = nix::unistd::sysconf(SysconfVar::_NPROCESSORS_CONF)
        .ok()
        .flatten()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0);
    if count < present {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{POSSIBLE_CPUS} lists {count} CPUs but {present} are present"),
        ));
    }
    u16::try_from(count).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{count} possible CPUs exceed the 16-bit queue id"),
        )
    })
}

/// Counts the CPUs in a sysfs CPU list such as `0-3,8-11`.
fn possible_cpus_parse(text: &str) -> io::Result<usize> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cannot parse CPU list {text:?}"),
        )
    };
    let mut count = 0usize;
    for range in text.trim().split(',') {
        let (lo, hi) = match range.split_once('-') {
            Some((lo, hi)) => (lo, hi),
            None => (range, range),
        };
        let lo: usize = lo.parse().map_err(|_| invalid())?;
        let hi: usize = hi.parse().map_err(|_| invalid())?;
        if hi < lo {
            return Err(invalid());
        }
        count = count.checked_add(hi - lo + 1).ok_or_else(invalid)?;
    }
    if count == 0 {
        return Err(invalid());
    }
    Ok(count)
}

/// Assigns the queues `0..n_queues` round-robin to `min(n_threads, n_queues)` rings. Ring `r`
/// owns queue `q` when `q % rings == r`, so every queue belongs to exactly one ring.
pub(crate) fn partition(n_queues: u16, n_threads: usize) -> Vec<Vec<u16>> {
    let rings = n_threads.max(1).min(usize::from(n_queues));
    (0..rings)
        .map(|r| {
            (r..usize::from(n_queues))
                .step_by(rings)
                .map(|q| q as u16)
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod test {
    use super::*;

    /// 48 queues of 8 buffers of 16 MiB are 6 GiB: refused past `RLIMIT_MEMLOCK` or half of
    /// memory, with the arithmetic and the limit named; allowed within both
    #[test]
    fn registered_pools_are_refused_past_the_pin_budget() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        let check = |memlock, mem_total| PinBudget { memlock, mem_total }.check(48, 8, 16 * MIB);
        let err = check(Some(8 << 20), Some(188 * GIB)).unwrap_err();
        assert!(
            err.contains("would pin 6442450944 bytes (48 queues x 8 buffers x 16777216 bytes)"),
            "{err}"
        );
        assert!(err.contains("RLIMIT_MEMLOCK is 8388608 bytes"), "{err}");
        let err = check(None, Some(8 * GIB)).unwrap_err();
        assert!(
            err.contains("more than half of the 8589934592 bytes"),
            "{err}"
        );
        assert_eq!(check(None, Some(188 * GIB)), Ok(()));
        assert_eq!(check(Some(6 * GIB), Some(13 * GIB)), Ok(()));
        assert_eq!(check(None, None), Ok(()));
        assert!(check(Some(6 * GIB - 1), None).is_err());
        assert!(check(None, Some(12 * GIB - 1)).is_err());
        // Exactly half of memory, or exactly the limit, still fits
        assert_eq!(check(None, Some(12 * GIB)), Ok(()));
        assert_eq!(check(Some(6 * GIB), None), Ok(()));
    }

    /// The budget reads the soft limit, which `CAP_IPC_LOCK` (bit 14 of `CapEff`) or
    /// `RLIM_INFINITY` lifts, and `MemTotal`
    #[test]
    fn the_pin_budget_follows_the_limit_the_capability_and_memtotal() {
        const MEMINFO: &str = "MemFree:  100 kB\nMemTotal:       197604248 kB\nBuffers: 1 kB\n";
        const MEM: Option<u64> = Some(197_604_248 * 1024);
        let status = |caps: &str| format!("Name:\tfuser\nCapPrm:\t{caps}\nCapEff:\t{caps}\n");
        let budget = |soft, status: &str, meminfo| PinBudget::from_parts(soft, status, meminfo);
        let limited = PinBudget {
            memlock: Some(8 << 20),
            mem_total: MEM,
        };
        assert_eq!(
            budget(Some(8 << 20), &status("0000000000000000"), MEMINFO),
            limited
        );
        // Every other capability, without CAP_IPC_LOCK
        assert_eq!(
            budget(Some(8 << 20), &status("000001ffffffbfff"), MEMINFO),
            limited
        );
        let unlimited = PinBudget {
            memlock: None,
            mem_total: MEM,
        };
        assert_eq!(
            budget(Some(8 << 20), &status("0000000000004000"), MEMINFO),
            unlimited
        );
        assert_eq!(
            budget(Some(8 << 20), &status("000001ffffffffff"), MEMINFO),
            unlimited
        );
        let infinity = Some(nix::sys::resource::RLIM_INFINITY);
        assert_eq!(
            budget(infinity, &status("0000000000000000"), MEMINFO),
            unlimited
        );
        assert_eq!(
            budget(None, &status("0000000000000000"), MEMINFO),
            unlimited
        );
        // Unreadable status is no capability; unreadable meminfo, no memory figure
        assert_eq!(budget(Some(8 << 20), "", MEMINFO), limited);
        assert_eq!(budget(Some(8 << 20), "CapEff:\tzz\n", MEMINFO), limited);
        assert_eq!(
            budget(Some(8 << 20), "", "MemTotal: 12 MB\n"),
            PinBudget {
                memlock: Some(8 << 20),
                mem_total: None,
            }
        );
    }

    /// `of_this_process` is `from_parts` of this process's own limit and /proc files
    #[test]
    fn the_pin_budget_of_this_process_reads_this_process() {
        let soft = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_MEMLOCK)
            .ok()
            .map(|(soft, _)| soft);
        let status = fs::read_to_string("/proc/self/status").unwrap();
        let meminfo = fs::read_to_string("/proc/meminfo").unwrap();
        let budget = PinBudget::of_this_process();
        assert_eq!(budget, PinBudget::from_parts(soft, &status, &meminfo));
        assert!(budget.mem_total.is_some_and(|mem| mem > 0), "{budget:?}");
    }

    /// The probe answers by filesystem: tmpfs and ext4 punt buffered writes, xfs and btrfs do
    /// them inline; a file is no directory to probe
    #[test]
    fn buffered_write_probe_follows_the_filesystem() {
        use nix::sys::statfs::BTRFS_SUPER_MAGIC;
        use nix::sys::statfs::EXT4_SUPER_MAGIC;
        use nix::sys::statfs::TMPFS_MAGIC;
        use nix::sys::statfs::XFS_SUPER_MAGIC;
        use nix::sys::statfs::fstatfs;
        let dirs = [
            std::env::temp_dir(),
            "/dev/shm".into(),
            env!("CARGO_MANIFEST_DIR").into(),
        ];
        let mut probed = 0;
        for dir in dirs {
            let Ok(fd) = fs::File::open(&dir) else {
                continue;
            };
            let magic = fstatfs(&fd).unwrap().filesystem_type();
            let want = match magic {
                TMPFS_MAGIC | EXT4_SUPER_MAGIC => false,
                XFS_SUPER_MAGIC | BTRFS_SUPER_MAGIC => true,
                _ => continue,
            };
            assert_eq!(
                buffered_writes_stay_inline(&fd).unwrap(),
                want,
                "{} ({magic:?})",
                dir.display()
            );
            probed += 1;
        }
        eprintln!("probed {probed} directories");
        let file = tempfile::tempfile().unwrap();
        assert!(buffered_writes_stay_inline(&file).is_err());
    }

    #[test]
    fn parses_cpu_lists() {
        assert_eq!(possible_cpus_parse("0-447\n").unwrap(), 448);
        assert_eq!(possible_cpus_parse("0").unwrap(), 1);
        assert_eq!(possible_cpus_parse("0-3,8-11").unwrap(), 8);
        for garbage in ["", "\n", "abc", "3-1", "0-", "-1", "0,,1"] {
            let err = possible_cpus_parse(garbage).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{garbage:?}");
        }
    }

    #[test]
    fn possible_cpus_agrees_with_sysfs() {
        let count = possible_cpus().unwrap();
        let text = fs::read_to_string(POSSIBLE_CPUS).unwrap();
        assert_eq!(usize::from(count), possible_cpus_parse(&text).unwrap());
        let present = nix::unistd::sysconf(SysconfVar::_NPROCESSORS_CONF)
            .unwrap()
            .unwrap();
        assert!(i64::from(count) >= present);
    }

    #[test]
    fn pools_hold_at_most_depth_buffers_and_4_gib() {
        assert_eq!(pool_size(2, 4, 8192), 2);
        assert_eq!(
            pool_size(8, 4, 8192),
            4,
            "only entries in flight hold buffers"
        );
        assert_eq!(pool_size(0, 4, 8192), 1);
        // 16 MiB buffers, the default max_write: 255 fit below 4 GiB
        assert_eq!(pool_size(1024, 1024, 16 << 20), 255);
        assert!(255 * (16u64 << 20) <= u64::from(u32::MAX));
        assert_eq!(pool_size(1024, 1024, 1 << 20), 1024);
        assert_eq!(pool_size(8192, 8192, 1 << 20), 4095);
    }

    /// Ring 0 probes alone; when its setup fails the others are never released, and every
    /// thread ends without serving
    #[test]
    fn a_failed_probe_releases_no_other_ring() {
        for register in [false, true] {
            a_failed_probe_releases_no_other_ring_with(register);
        }
    }

    fn a_failed_probe_releases_no_other_ring_with(register: bool) {
        // Its ring threads and log lines would otherwise show in the session tests' counts
        let _serial = crate::session::uring_test::serial();
        let device = Arc::new(DevFuse::new(fs::File::open("/dev/zero").unwrap()));
        let mut set = match RingSet::new(
            device,
            false,
            2,
            1,
            8192,
            Some(Pools {
                register,
                ..Pools::plain(1)
            }),
        ) {
            Ok(set) => set,
            Err(err) if err.to_string().starts_with("io_uring_setup failed") => {
                eprintln!("skipping: {err}");
                return;
            }
            Err(err) => panic!("RingSet::new: {err}"),
        };
        assert_eq!(set.pools_registered, register);
        // /dev/zero has no uring_cmd: ADD_QUEUE fails with something other than EINVAL
        let StartError::Failed(err) = set.start().unwrap_err() else {
            panic!("ADD_QUEUE fails before any REGISTER")
        };
        assert!(
            err.to_string()
                .starts_with("io_uring: ADD_QUEUE for qid 0 failed"),
            "{err}"
        );
        assert_eq!(set.payloads(), None);
        // Ring 1 never got its setup, so it left without enabling its ring
        for thread in set.take_threads() {
            thread.join().unwrap().unwrap();
        }
    }

    /// Before any pool is pinned a failure may fall back to `/dev/fuse`; after, it refuses
    #[test]
    fn failures_after_registration_refuse() {
        let eperm = || io::Error::from_raw_os_error(libc::EPERM);
        assert!(matches!(
            NewError::after_registration(false, Some("io_uring_setup"), eperm()),
            NewError::Unavailable(_)
        ));
        // The OS errno answers INIT, not the errno of the error's kind (EACCES for EPERM, EIO
        // for EMFILE), and the error says what failed
        for (what, errno, text) in [
            (
                Some("io_uring_setup"),
                libc::EPERM,
                "io_uring_setup failed (",
            ),
            (
                Some("creating the ring threads"),
                libc::EMFILE,
                "creating the ring threads failed (",
            ),
            (None, libc::ENFILE, ""),
        ] {
            let cause = io::Error::from_raw_os_error(errno);
            let shown = format!("{text}{cause}");
            match NewError::after_registration(true, what, cause) {
                NewError::Refused {
                    errno: answered,
                    err,
                } => {
                    assert_eq!(answered, errno, "{err}");
                    assert!(err.to_string().starts_with(&shown), "{err}");
                }
                other => panic!("{other}"),
            }
        }
        let NewError::Refused { errno, .. } =
            NewError::refused(io::Error::from_raw_os_error(libc::ENOMEM))
        else {
            panic!("refused");
        };
        assert_eq!(errno, libc::ENOMEM);
    }

    /// A session's rings split its entry pipes evenly (`Policy::share_pipes`), whatever its
    /// number of rings
    #[test]
    fn the_rings_of_a_set_share_the_entry_pipes() {
        let _serial = crate::session::uring_test::serial();
        if possible_cpus().unwrap() < 2 {
            eprintln!("skipping: one possible CPU, one ring");
            return;
        }
        let device = Arc::new(DevFuse::new(fs::File::open("/dev/zero").unwrap()));
        let set = match RingSet::new(
            device,
            false,
            2,
            1,
            8192,
            Some(Pools {
                zero_copy: true,
                adaptive: true,
                ..Pools::plain(1)
            }),
        ) {
            Ok(set) => set,
            Err(err) if err.to_string().starts_with("io_uring_setup failed") => {
                eprintln!("skipping: {err}");
                return;
            }
            Err(err) => panic!("RingSet::new: {err}"),
        };
        assert_eq!(set.rings.len(), 2);
        let expected = policy::Policy::default();
        expected.share_pipes(2);
        for ring in &set.rings {
            let policy = ring.policy_for_zero_copy.get().expect("an adaptive ring");
            assert_eq!(policy.pipes_per_ring(), expected.pipes_per_ring());
        }
        let one = policy::Policy::default();
        one.share_pipes(1);
        assert_ne!(
            one.pipes_per_ring(),
            expected.pipes_per_ring(),
            "the split shows"
        );
    }

    /// A zero-copy table past io_uring's 16384 slots: the set runs plain pools, warned
    #[test]
    fn zero_copy_degrades_when_the_table_would_not_fit() {
        let _serial = crate::session::uring_test::serial();
        let device = Arc::new(DevFuse::new(fs::File::open("/dev/zero").unwrap()));
        let queues = usize::from(possible_cpus().unwrap());
        // One ring of every queue: queues + queues x depth slots
        let depth = (IORING_MAX_REG_BUFFERS / queues) as u32;
        if queues * depth as usize > IORING_MAX_ENTRIES {
            eprintln!("skipping: {queues} queues need a deeper ring than io_uring has");
            return;
        }
        for (depth, fits) in [(depth, false), (depth - 1, true)] {
            let set = match RingSet::new(
                device.clone(),
                false,
                1,
                depth,
                8192,
                Some(Pools {
                    zero_copy: true,
                    ..Pools::plain(1)
                }),
            ) {
                Ok(set) => set,
                Err(err) if err.to_string().starts_with("io_uring_setup failed") => {
                    eprintln!("skipping: {err}");
                    return;
                }
                Err(err) => panic!("RingSet::new: {err}"),
            };
            assert_eq!(set.zero_copy, fits, "depth {depth}");
            assert_eq!(
                set.rings[0].zero_copy_slots_registered(),
                fits,
                "depth {depth}"
            );
        }
    }

    #[test]
    fn oversized_depth_is_refused_up_front() {
        let device = Arc::new(DevFuse::new(fs::File::open("/dev/zero").unwrap()));
        let queues = usize::from(possible_cpus().unwrap());
        let depth = (IORING_MAX_ENTRIES / queues + 1) as u32;
        let err = RingSet::new(device.clone(), true, 1, depth, 8192, None).unwrap_err();
        assert!(matches!(err, NewError::Unavailable(_)), "{err}");
        assert!(
            err.to_string()
                .starts_with(&format!("{queues} queues x depth {depth} exceed")),
            "{err}"
        );
        assert!(RingSet::new(device, true, 1, u32::MAX, 8192, None).is_err());
    }

    /// Registered queue after queue, the REGISTERs that come once every queue has an entry
    /// are the last queue's after its first, whatever the queue count and depth
    #[test]
    fn a_refusal_is_live_only_past_the_last_queues_first_entry() {
        for (queues, depth) in [(1_u16, 8_u32), (2, 1), (4, 8), (64, 8), (4, 128), (448, 2)] {
            let of = usize::from(queues) * depth as usize;
            let live: Vec<usize> = (1..=of)
                .filter(|&nth| live_when_refused(queues, depth, nth))
                .collect();
            let last_queues_first = of - depth as usize + 1;
            assert_eq!(
                live,
                ((last_queues_first + 1)..=of).collect::<Vec<_>>(),
                "{queues} queues of {depth}"
            );
        }
    }

    #[test]
    fn partition_is_round_robin_and_complete() {
        let one = partition(448, 1);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].len(), 448);
        assert_eq!(one[0], (0..448).collect::<Vec<u16>>());

        let three = partition(448, 3);
        assert_eq!(
            three.iter().map(Vec::len).collect::<Vec<_>>(),
            [150, 149, 149]
        );
        let mut all: Vec<u16> = three.iter().flatten().copied().collect();
        all.sort_unstable();
        assert_eq!(all, (0..448).collect::<Vec<u16>>());
        for (r, qids) in three.iter().enumerate() {
            assert!(qids.iter().all(|&q| usize::from(q) % 3 == r));
        }

        // More threads than queues clamps to one ring per queue; zero threads means one ring
        assert_eq!(partition(4, 16), [[0], [1], [2], [3]]);
        assert_eq!(partition(4, 0), [[0, 1, 2, 3]]);
        assert!(partition(0, 3).is_empty());
    }

    #[test]
    fn pin_to_cpu_respects_allowed_affinity_mask() {
        fn current_cpus() -> Vec<usize> {
            let set = sched_getaffinity(Pid::from_raw(0)).unwrap();
            (0..CpuSet::count())
                .filter(|&cpu| set.is_set(cpu).unwrap_or(false))
                .collect()
        }

        let own = current_cpus();
        if own.len() < 2 {
            eprintln!("skipping pin_to_cpu_respects_allowed_affinity_mask: fewer than 2 CPUs");
            return;
        }
        let (first, second) = (own[0], own[1]);

        // Disallowed CPU: pinning is skipped and the inherited affinity stays intact.
        let kept = std::thread::spawn(move || {
            let mut only_first = CpuSet::new();
            only_first.set(first).unwrap();
            sched_setaffinity(Pid::from_raw(0), &only_first).unwrap();
            pin_to_cpu(1, second as u16);
            current_cpus()
        })
        .join()
        .unwrap();
        assert_eq!(kept, [first]);

        // Allowed CPU: pinning narrows the mask to that CPU alone.
        let narrowed = std::thread::spawn(move || {
            let mut both = CpuSet::new();
            both.set(first).unwrap();
            both.set(second).unwrap();
            sched_setaffinity(Pid::from_raw(0), &both).unwrap();
            pin_to_cpu(1, second as u16);
            current_cpus()
        })
        .join()
        .unwrap();
        assert_eq!(narrowed, [second]);
    }
}
