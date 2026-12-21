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
    registered: Vec<mpsc::Receiver<io::Result<Payloads>>>,
    handler_tx: Vec<mpsc::Sender<Box<dyn FetchHandler>>>,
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

/// What the queues get when the kernel has buffer pools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pools {
    /// Buffers per queue pool, before `pool_size` bounds it; by default a buffer for every
    /// entry a queue may grow to, or registered, for every entry of the depth.
    pub(crate) nr_bufs: Option<u32>,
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
            nr_bufs: Some(nr_bufs),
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
    /// Each queue registers `depth` entries at start and may grow to `max_depth`
    /// (`queue_max_depth`) as requests hold them. Each entry gets a payload buffer of `buf`
    /// bytes, which must be at least the kernel's payload size, and with `pools` exactly that
    /// size: the queues then try buffer pools of `nr_bufs` buffers instead (at most the max
    /// depth, and fewer if a pool would reach 4 GiB). With `register`, each ring registers its
    /// pools as fixed buffers here, before the INIT reply; a refusal is `NewError::Refused`,
    /// since the pinned pools were asked for. With `zero_copy` the queues ask for zero-copy
    /// too, and the same registration adds an empty fixed-buffer slot per entry for the kernel
    /// to put the reader's pages in.
    pub(crate) fn new(
        device: Arc<DevFuse>,
        mounted: bool,
        n_threads: usize,
        depth: u32,
        max_depth: Option<u32>,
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
        let mut zero_copy = pools.is_some_and(|p| p.zero_copy);
        // Ring 0 holds the most queues, so if its table fits, every ring's does
        let slots = largest.saturating_add(entries);
        if zero_copy && slots > IORING_MAX_REG_BUFFERS {
            warn!(
                "io_uring: zero-copy needs {slots} fixed-buffer slots per ring, more than the \
                 {IORING_MAX_REG_BUFFERS} of an io_uring (lower io_uring_queue_depth or raise \
                 io_uring_rings); using buffer pools"
            );
            zero_copy = false;
        }
        let max_depth = queue_max_depth(
            max_depth,
            depth,
            entries_fit(largest, buf, pools.is_some(), zero_copy),
            n_queues,
            buf,
            Memory::of_this_host(),
        );
        let mut set = Self {
            rings: Vec::new(),
            threads: Vec::new(),
            go: Vec::new(),
            registered: Vec::new(),
            handler_tx: Vec::new(),
            pool_bufs: pools.map(|p| {
                // An unregistered buffer is address space until the kernel lends it, lowest
                // first, so by default a pool holds one for every entry and never makes a
                // request wait behind requests held by the filesystem; a registered one is
                // pinned
                let wanted = p
                    .nr_bufs
                    .unwrap_or(if p.register { depth } else { max_depth });
                pool_size(wanted, max_depth, buf)
            }),
            pools_registered: false,
            zero_copy,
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
        let mut pinned_bytes = 0;
        // With a ring for every queue, each ring serves the requests of one CPU, which the
        // kernel queues there: run its thread on that CPU, so a request is served where it was
        // made instead of waking another CPU (and, in a VM, another vCPU) twice a request
        let pinned = rings.len() == usize::from(n_queues);
        let mut bodies = Vec::new();
        for (index, qids) in rings.into_iter().enumerate() {
            let cpu = pinned.then(|| qids[0]);
            // The cheapest and likeliest refusal (a sandbox without io_uring) comes first
            let (sq, cq) = ring_sizes(qids.len() * max_depth as usize, set.zero_copy);
            // Once a ring pinned its pools, falling back would drop what was asked for
            let registered = set.pools_registered;
            let mut io = RingIo::open(sq, cq).map_err(|err| {
                NewError::after_registration(registered, Some("io_uring_setup"), err)
            })?;
            let ring =
                Ring::with_max_depth(index, mounted, device.clone(), &qids, depth, max_depth, buf)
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
            "io_uring: {n_queues} queues over {} rings, depth {depth}, up to {max_depth} entries \
             per queue as requests hold them, payload {} bytes per entry, {} bytes reserved, \
             pools of {:?} buffers, registered={}, zero-copy={}",
            set.rings.len(),
            set.rings.first().map_or(0, |r| r.buf_size()),
            set.rings.iter().map(|r| r.reserved_bytes()).sum::<usize>(),
            set.pool_bufs,
            set.pools_registered,
            set.zero_copy,
        );
        Ok(set)
    }

    /// Releases the parked threads to set up and register their queues, and waits for every
    /// ring's REGISTER submit. With pools, ring 0 goes first and probes for them, and the
    /// others follow what it found. Only valid once the INIT reply echoing the flag was
    /// written; an error here leaves the mount blocked on queues nobody serves, so the caller
    /// must end the session, and the rings that did register are abandoned (`Ring::abandon`).
    pub(crate) fn start(&mut self) -> io::Result<Payloads> {
        let result = self.start_rings();
        if result.is_err() {
            for ring in &self.rings {
                ring.abandon();
            }
            self.handler_tx.clear();
        }
        result
    }

    fn start_rings(&mut self) -> io::Result<Payloads> {
        let go = std::mem::take(&mut self.go);
        let registered = std::mem::take(&mut self.registered);
        let first = match self.pool_bufs {
            Some(nr_bufs) => Setup::Probe {
                nr_bufs,
                zero_copy: self.zero_copy,
            },
            None => Setup::Use(Payloads::PerEntry),
        };
        let mut decided = None;
        for (index, (go, registered)) in go.into_iter().zip(registered).enumerate() {
            let setup = decided.map_or(first, Setup::Use);
            // A thread that is already gone shows up as a disconnected `registered` below
            let _ = go.send(setup);
            if decided.is_none() {
                decided = Some(wait_registered(index, &registered)?);
            } else {
                self.registered.push(registered);
            }
        }
        let decided = decided.ok_or_else(|| io::Error::other("io_uring: no rings"))?;
        for (index, registered) in self.registered.drain(..).enumerate() {
            let payloads = wait_registered(index + 1, &registered)?;
            if payloads != decided {
                return Err(io::Error::other(format!(
                    "io_uring: ring {} set up {payloads:?} where ring 0 set up {decided:?}",
                    index + 1
                )));
            }
        }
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
    registered: &mpsc::Receiver<io::Result<Payloads>>,
) -> io::Result<Payloads> {
    registered.recv().map_err(|_| {
        io::Error::other(format!(
            "io_uring: ring {index} thread exited before registering"
        ))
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

/// What a queue may grow to by default, in times `Config::io_uring_queue_depth`.
const GROWTH: u32 = 16;

/// The share of physical memory the spare entries of a session may reserve by default, as a
/// divisor: an eighth, were every spare holding a full payload at once.
const SPARE_MEMORY_DIVISOR: u64 = 8;

/// What the host offers spare entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Memory {
    /// `MemTotal`, in bytes; `None` when unknown.
    total: Option<u64>,
    /// `vm.overcommit_memory=2`: address space is committed in full, `MAP_NORESERVE` or not.
    strict_overcommit: bool,
}

impl Memory {
    fn of_this_host() -> Self {
        Self {
            total: mem_total(&fs::read_to_string("/proc/meminfo").unwrap_or_default()),
            strict_overcommit: fs::read_to_string("/proc/sys/vm/overcommit_memory")
                .is_ok_and(|mode| mode.trim() == "2"),
        }
    }
}

/// The most entries a queue of a ring of `largest` queues may have: the ring's submission
/// queue holds `IORING_MAX_ENTRIES` entries, a `zero_copy` ring's buffer table a slot per queue
/// and per entry, `IORING_MAX_REG_BUFFERS` in all, and with `pools` a queue's pool a buffer of
/// `buf` bytes per entry, in under 4 GiB.
fn entries_fit(largest: usize, buf: usize, pools: bool, zero_copy: bool) -> u32 {
    let largest = largest.max(1);
    let mut fit = IORING_MAX_ENTRIES / largest;
    if zero_copy {
        fit = fit.min(IORING_MAX_REG_BUFFERS.saturating_sub(largest) / largest);
    }
    if pools {
        let buf = mem::payload_buf_size(buf).unwrap_or(usize::MAX);
        fit = fit.min(u32::MAX as usize / buf);
    }
    u32::try_from(fit).unwrap_or(u32::MAX)
}

/// Entries each queue may grow to (`Config::io_uring_queue_max_depth`): `wanted`, or by default
/// `GROWTH` times `depth`, but no more than lets the spares of `queues` queues reserve an
/// eighth of `memory`'s total at a header and `buf` payload bytes each, and none where address
/// space is committed in full, as `MAP_NORESERVE` is then ignored; never more than `fit`, nor
/// less than `depth`.
fn queue_max_depth(
    wanted: Option<u32>,
    depth: u32,
    fit: u32,
    queues: u16,
    buf: usize,
    memory: Memory,
) -> u32 {
    let max = match wanted {
        Some(wanted) => wanted,
        None if memory.strict_overcommit => depth,
        None => {
            let per_entry = mem::payload_buf_size(buf)
                .and_then(|buf| buf.checked_add(mem::HEADER_STRIDE))
                .map_or(u64::MAX, |n| n as u64);
            let spares = memory.total.map_or(u64::MAX, |total| {
                total / SPARE_MEMORY_DIVISOR / per_entry.saturating_mul(u64::from(queues.max(1)))
            });
            let spares = u32::try_from(spares).unwrap_or(u32::MAX);
            depth
                .saturating_mul(GROWTH)
                .min(depth.saturating_add(spares))
        }
    };
    if max > fit && wanted.is_some() {
        warn!(
            "io_uring: io_uring_queue_max_depth {max} exceeds the {fit} entries per queue a ring \
             holds here; using {}",
            fit.max(depth)
        );
    }
    max.min(fit).max(depth)
}

/// The max depth `RingSet::new` gives a session of one ring on this host, its queues of
/// `depth` entries and `buf`-byte payloads, with or without pools.
#[cfg(test)]
pub(crate) fn host_max_depth(depth: u32, buf: usize) -> u32 {
    let queues = possible_cpus().unwrap();
    // A pool of the default sizes holds far more buffers than the default max depth
    queue_max_depth(
        None,
        depth,
        entries_fit(usize::from(queues), buf, false, false),
        queues,
        buf,
        Memory::of_this_host(),
    )
}

/// Buffers per queue pool: `wanted`, but no more than `depth`, the entries a queue may grow
/// to, since only entries in userspace hold one, and no more than a `u32` pool length allows;
/// at least 1.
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

    /// By default a queue grows to 16 times its depth, less where its spares would reserve
    /// more than an eighth of memory, and not at all where address space is committed in
    /// full; a wanted max depth is taken as is. Both stay within what a ring holds, and never
    /// go below the depth
    #[test]
    fn the_max_depth_follows_the_depth_memory_and_ring_limits() {
        const MIB: usize = 1 << 20;
        const GIB: u64 = 1 << 30;
        let host = |total| Memory {
            total,
            strict_overcommit: false,
        };
        let max = |wanted, depth, fit, queues, buf, memory| {
            queue_max_depth(wanted, depth, fit, queues, buf, memory)
        };
        // casd: depth 8, 1 MiB payloads, 32 CPUs, 64 GiB: 16 x 8
        assert_eq!(max(None, 8, 32768, 32, MIB, host(Some(64 * GIB))), 128);
        // Unknown memory takes no bound from it
        assert_eq!(max(None, 8, 32768, 32, MIB, host(None)), 128);
        // A small guest: 2 CPUs and 512 MiB, an eighth of which is 64 MiB, 31 spares of
        // 1 MiB and a header each
        assert_eq!(max(None, 8, 32768, 2, MIB, host(Some(GIB / 2))), 8 + 31);
        // fuser's default 16 MiB payloads on 4 CPUs and 4 GiB: 512 MiB, 7 spares each
        assert_eq!(max(None, 8, 32768, 4, 16 * MIB, host(Some(4 * GIB))), 8 + 7);
        // Too little memory for one spare keeps the depth
        assert_eq!(max(None, 8, 32768, 448, 16 * MIB, host(Some(GIB))), 8);
        let strict = Memory {
            total: Some(64 * GIB),
            strict_overcommit: true,
        };
        assert_eq!(max(None, 8, 32768, 32, MIB, strict), 8);
        // Wanted: as asked, memory or not, but within the ring and at least the depth
        assert_eq!(max(Some(40), 8, 32768, 32, MIB, strict), 40);
        assert_eq!(
            max(Some(4096), 8, 32768, 448, 16 * MIB, host(Some(GIB))),
            4096
        );
        assert_eq!(max(Some(4), 8, 32768, 32, MIB, host(None)), 8);
        assert_eq!(max(Some(100), 8, 73, 448, MIB, host(None)), 73);
        assert_eq!(max(None, 8, 73, 448, MIB, host(None)), 73);
        assert_eq!(
            max(None, 8, 5, 448, MIB, host(None)),
            8,
            "the depth was checked"
        );
        assert_eq!(max(None, 1, 32768, 4, 8192, host(None)), 16);
        assert_eq!(max(None, u32::MAX, u32::MAX, 1, 8192, host(None)), u32::MAX);
    }

    /// What a queue of a ring of `largest` queues holds: the submission queue's 32768
    /// entries, a zero-copy ring's 16384 fixed-buffer slots, a slot per queue and per entry,
    /// and a pool's 4 GiB
    #[test]
    fn entries_fit_the_ring_the_table_and_the_pool() {
        const MIB: usize = 1 << 20;
        assert_eq!(entries_fit(1, MIB, false, false), 32768);
        assert_eq!(entries_fit(448, MIB, false, false), 73);
        assert_eq!(entries_fit(0, MIB, false, false), 32768);
        assert_eq!(
            entries_fit(1, MIB, true, false),
            4095,
            "1 MiB buffers under 4 GiB"
        );
        assert_eq!(entries_fit(1, 16 * MIB, true, false), 255);
        assert_eq!(entries_fit(1, MIB, true, true), 4095);
        assert_eq!(entries_fit(32, 8192, true, true), (16384 - 32) / 32);
        assert_eq!(entries_fit(448, 8192, true, true), (16384 - 448) / 448);
        // Buffers round up to a page
        let buf = (1 << 20) + 1;
        assert_eq!(
            entries_fit(1, buf, true, false),
            u32::MAX / ((1 << 20) + page_size::get() as u32)
        );
    }

    /// By default an unregistered pool holds a buffer for every entry its queue may grow to,
    /// a registered one for every entry of the depth; asked for, what was asked, at most the
    /// max depth
    #[test]
    fn pools_follow_the_max_depth() {
        let _serial = crate::session::uring_test::serial();
        let device = Arc::new(DevFuse::new(fs::File::open("/dev/zero").unwrap()));
        for (register, nr_bufs, max_depth, want) in [
            (false, None, Some(6), 6),
            (false, None, Some(1), 3),
            (false, Some(2), Some(6), 2),
            (false, Some(9), Some(6), 6),
            (true, None, Some(6), 3),
            (true, Some(2), Some(6), 2),
            (true, Some(9), Some(6), 6),
        ] {
            let set = match RingSet::new(
                device.clone(),
                false,
                1,
                3,
                max_depth,
                8192,
                Some(Pools {
                    register,
                    nr_bufs,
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
            assert_eq!(
                set.pool_bufs,
                Some(want),
                "{register} {nr_bufs:?} {max_depth:?}"
            );
            // Every queue's block holds the max depth's buffers, after the headers
            let ring = &set.rings[0];
            assert_eq!(ring.max_depth(), max_depth.unwrap().max(3));
            let entries = usize::from(possible_cpus().unwrap()) * ring.max_depth() as usize;
            assert_eq!(
                ring.reserved_bytes(),
                (entries * mem::HEADER_STRIDE).next_multiple_of(page_size::get())
                    + entries * ring.buf_size()
            );
        }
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
            None,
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
        let err = set.start().unwrap_err();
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
            None,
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
                None,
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
        let err = RingSet::new(device.clone(), true, 1, depth, None, 8192, None).unwrap_err();
        assert!(matches!(err, NewError::Unavailable(_)), "{err}");
        assert!(
            err.to_string()
                .starts_with(&format!("{queues} queues x depth {depth} exceed")),
            "{err}"
        );
        assert!(RingSet::new(device, true, 1, u32::MAX, None, 8192, None).is_err());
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
