//! How a zero-copied READ or WRITE moves its pages, with `Config::io_uring_zero_copy_adaptive`.
//!
//! The kernel zero-copies every READ and WRITE of a file opened with
//! `FOPEN_IO_URING_ZERO_COPY`, so the session cannot turn a request back into a copied one. What
//! it chooses is the operation that moves the pages:
//!
//! - [`Route::Direct`]: `READ_FIXED` or `WRITE_FIXED` between the file and the pages, no copy.
//!   io_uring completes it inline only where the file takes the I/O without blocking; otherwise
//!   it hands it to an io-wq worker, and that handoff costs more than a copy for small requests:
//!   buffered writes on ext4 and tmpfs (no `FOP_BUFFER_WASYNC`, or no `FMODE_NOWAIT` at all),
//!   reads on tmpfs, and buffered writes that contend for the inode lock with another one in
//!   flight, which wait in the workers.
//! - [`Route::Pipe`]: the same fixed operation between the pages and the entry's pipe, which is
//!   inline on every kernel, and a `splice` between the pipe and the file: a read's in the
//!   thread that replies with `read_from` (the ring's thread after a refused probe), a write's
//!   on the ring's thread when its fixed write completes. A read moves the bytes once, as the
//!   direct route does; a write twice, as the copy path does. A file splice cannot read or
//!   write takes the direct route instead.
//!
//! The choice is per request. A READ costs no syscall: it is tried direct with `RWF_NOWAIT`,
//! which io_uring refuses with `EOPNOTSUPP`, instead of handing it to a worker, where the file
//! cannot be read without blocking; that READ then takes the pipe, and so do the descriptor's
//! next ones. A WRITE costs two (`statx`, `fcntl`): the file's filesystem (whether io_uring
//! writes its buffered data inline, learned once per filesystem), whether the file is open
//! `O_DIRECT`, the request's size, and whether another direct write to the same file is in
//! flight. `RWF_NOWAIT` cannot decide writes: xfs refuses it for writes io_uring would complete
//! inline.
//!
//! No `fstat`: since multigrain timestamps (xfs, ext4 and tmpfs in Linux 6.13 and later), a
//! query of a file's ctime makes its next write update the ctime, which xfs cannot do without
//! blocking, so every direct write after an `fstat` went to an io-wq worker.

use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use parking_lot::Mutex;

/// How a zero-copied READ is moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadRoute {
    /// A fixed read of the file with `RWF_NOWAIT`, whose result tells which of the others
    /// the descriptor's next reads take (`Policy::read_verdict`).
    Probe,
    /// A fixed read of the file.
    Direct,
    /// A splice of the file into the entry's pipe, then a fixed read of the pipe.
    Pipe,
}

/// The operation that moves a zero-copied request's pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// A fixed operation between the file and the pages.
    Direct,
    /// A fixed operation between the pages and the entry's pipe, and a splice to the file.
    Pipe,
}

/// From this size a buffered write that io_uring would hand to a worker takes whichever route
/// has cost less per byte on its filesystem lately (`Crossover`); below it, the pipe. Where the
/// handoff stops costing more than the copies it saves depends on the host: E6 measured
/// zero-copied writes on ext4 ahead of copied ones from 512 KiB on a laptop, and E6d behind
/// them at every size up to 1 MiB on a shared cloud VM.
pub(crate) const LEARN_FROM: u32 = 256 << 10;

/// One in this many learned decisions takes the other route, so its cost stays known.
const EXPLORE: u32 = 8;

/// One read in this many of a descriptor probes again, in case it was closed and its number
/// reused for another file.
const REPROBE: u8 = 64;

/// A descriptor's cached `statx` and `fcntl` are done again after this many writes, in case
/// it was closed and its number reused for another file.
const REVALIDATE: u32 = 64;

/// What a filesystem does without blocking, learned once per `st_dev`.
#[derive(Clone, Copy, Debug)]
struct Fs {
    /// io_uring writes its files' buffered data inline.
    buffered_writes_inline: bool,
}

/// The route decisions of one session's zero-copy rings, shared by all of them: requests for
/// one file arrive on every CPU's queue.
#[derive(Debug)]
pub(crate) struct Policy {
    filesystems: Mutex<HashMap<u64, Fs>>,
    /// What each descriptor's writes need, by descriptor number.
    descriptors: Mutex<HashMap<i32, Descriptor>>,
    /// Per filesystem, the recent cost of each route for large writes io_uring would punt.
    crossovers: Mutex<HashMap<u64, Crossover>>,
    /// Direct buffered writes in flight per `(st_dev, st_ino)`.
    writes: Mutex<HashMap<(u64, u64), u32>>,
    /// Per descriptor below `HINTED_FDS`, how its last probe said to read it (a `Verdict`). A
    /// descriptor closed and reused for another file keeps its verdict until its next probe;
    /// either route moves the same bytes.
    read_verdicts: Box<[AtomicU8]>,
    /// Reads per descriptor, wrapping, for `REPROBE`.
    read_counts: Box<[AtomicU8]>,
    /// Entry pipes each ring may make (`share_pipes`).
    pipes_per_ring: AtomicUsize,
    /// An entry went without a pipe, which is logged once per session.
    pipeless: AtomicBool,
}

/// A descriptor's last read probe, as `Policy::read_verdicts` keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Unknown,
    Direct,
    Pipe,
}

impl Verdict {
    fn load(cell: &AtomicU8) -> Self {
        match cell.load(Ordering::Relaxed) {
            1 => Self::Direct,
            2 => Self::Pipe,
            _ => Self::Unknown,
        }
    }

    fn store(self, cell: &AtomicU8) {
        let code = match self {
            Self::Unknown => 0,
            Self::Direct => 1,
            Self::Pipe => 2,
        };
        cell.store(code, Ordering::Relaxed);
    }
}

/// The share of the soft `RLIMIT_NOFILE` the entry pipes of a session may take, two
/// descriptors each, split evenly over its rings (`Policy::share_pipes`): one entry per
/// possible CPU and queue slot (`2 x CPUs x depth` descriptors, 2048 at 128 CPUs and depth 8)
/// would otherwise exhaust the default soft limit of 1024 and leave the filesystem none for
/// its own files.
const PIPE_FDS_SHARE: usize = 4;

/// Descriptors the read hints cover; reads of higher ones always try direct first.
const HINTED_FDS: usize = 4096;

impl Default for Policy {
    fn default() -> Self {
        Self {
            filesystems: Mutex::default(),
            descriptors: Mutex::default(),
            crossovers: Mutex::default(),
            writes: Mutex::default(),
            read_verdicts: (0..HINTED_FDS).map(|_| AtomicU8::new(0)).collect(),
            read_counts: (0..HINTED_FDS).map(|_| AtomicU8::new(0)).collect(),
            pipes_per_ring: AtomicUsize::new(pipe_share(pipe_fd_budget(), 1)),
            pipeless: AtomicBool::new(false),
        }
    }
}

/// What a descriptor's writes need to know, from `statx` and `fcntl`.
#[derive(Clone, Copy, Debug)]
struct Descriptor {
    /// `(st_dev, st_ino)` and the filesystem of a regular file open for buffered I/O; `None`
    /// for anything else, which writes direct.
    buffered: Option<((u64, u64), Fs)>,
    /// Writes since the last check.
    uses: u32,
}

/// The recent cost of each route, in nanoseconds per KiB, for one filesystem's large writes
/// that io_uring would hand to a worker.
///
/// A write's cost is the time from its decision to the next one on the filesystem: what the
/// writers see. Not the operation's own time: a punted write's operation is quick, and its
/// handoff costs the writer elsewhere (E6d: 180 ns/KiB direct against 265 through the pipe
/// at 256 KiB, while the pipe moved 2.4 times the bytes per second).
#[derive(Debug, Default)]
struct Crossover {
    direct: Option<f64>,
    pipe: Option<f64>,
    decisions: u32,
    /// The last decision: when, which route, how many bytes.
    last: Option<(Instant, Route, u32)>,
}

/// A gap this long between two decisions is a pause of the writers, not a route's cost.
const PAUSE: Duration = Duration::from_millis(50);

impl Crossover {
    /// The route of a write of `len` bytes decided at `now`: the cheaper one lately, each one
    /// tried first while unknown, and the other one every `EXPLORE` decisions. The time since
    /// the last decision is the last route's cost.
    fn pick(&mut self, len: u32, now: Instant) -> Route {
        if let Some((at, route, bytes)) = self.last.take() {
            let gap = now.saturating_duration_since(at);
            if gap < PAUSE {
                self.record(
                    route,
                    gap.as_secs_f64() * 1e9 * 1024.0 / f64::from(bytes.max(1)),
                );
            }
        }
        let route = self.choose();
        self.last = Some((now, route, len));
        route
    }

    fn choose(&mut self) -> Route {
        self.decisions = self.decisions.wrapping_add(1);
        let (direct, pipe) = match (self.direct, self.pipe) {
            (None, _) => return Route::Direct,
            (_, None) => return Route::Pipe,
            (Some(direct), Some(pipe)) => (direct, pipe),
        };
        let cheaper = if direct <= pipe {
            Route::Direct
        } else {
            Route::Pipe
        };
        match (self.decisions % EXPLORE == 0, cheaper) {
            (true, Route::Direct) => Route::Pipe,
            (true, Route::Pipe) => Route::Direct,
            (false, route) => route,
        }
    }

    /// A moving average over about the last four writes of each route.
    fn record(&mut self, route: Route, ns_per_kib: f64) {
        let cost = match route {
            Route::Direct => &mut self.direct,
            Route::Pipe => &mut self.pipe,
        };
        *cost = Some(cost.map_or(ns_per_kib, |old| old + (ns_per_kib - old) / 4.0));
    }
}

/// A direct buffered write counted in flight, carried by its operation; the count drops with
/// it.
#[derive(Debug)]
pub(crate) struct Pending {
    policy: Arc<Policy>,
    key: (u64, u64),
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut writes = self.policy.writes.lock();
        if let Some(n) = writes.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                writes.remove(&self.key);
            }
        }
    }
}

impl Policy {
    /// The route of a zero-copied READ of `file`: what its last probe said, and a probe on its
    /// first read and every `REPROBE`th.
    pub(crate) fn read_route(&self, file: BorrowedFd<'_>) -> ReadRoute {
        let Some(fd) = hinted(file) else {
            return ReadRoute::Probe;
        };
        if self.read_counts[fd].fetch_add(1, Ordering::Relaxed) % REPROBE == 0 {
            return ReadRoute::Probe;
        }
        match Verdict::load(&self.read_verdicts[fd]) {
            Verdict::Direct => ReadRoute::Direct,
            Verdict::Pipe => ReadRoute::Pipe,
            Verdict::Unknown => ReadRoute::Probe,
        }
    }

    /// Records a probe's verdict: `Pipe` where io_uring refused the `RWF_NOWAIT` read with
    /// `EOPNOTSUPP`, `Direct` where it took it or only found pages missing (`EAGAIN`).
    pub(crate) fn read_verdict(&self, file: BorrowedFd<'_>, route: ReadRoute) {
        let verdict = match route {
            ReadRoute::Direct => Verdict::Direct,
            ReadRoute::Pipe => Verdict::Pipe,
            ReadRoute::Probe => return,
        };
        if let Some(fd) = hinted(file) {
            verdict.store(&self.read_verdicts[fd]);
        }
    }

    /// The route of a zero-copied WRITE of `len` bytes to `file`, and what is left to do when
    /// the write is done, which the operation must keep until then.
    pub(crate) fn write_route(
        self: &Arc<Self>,
        file: BorrowedFd<'_>,
        len: u32,
    ) -> (Route, Option<Pending>) {
        let Some((key, fs)) = self.descriptor(file).buffered else {
            return (Route::Direct, None);
        };
        let mut writes = self.writes.lock();
        let n = writes.entry(key).or_insert(0);
        let mut route = write_route_for(fs.buffered_writes_inline, *n > 0, len);
        if route == Route::Direct && !fs.buffered_writes_inline {
            // Large enough that the handoff may pay: the route that has cost less lately
            route = self
                .crossovers
                .lock()
                .entry(key.0)
                .or_default()
                .pick(len, Instant::now());
        }
        let pending = (route == Route::Direct).then(|| {
            *n += 1;
            Pending {
                policy: Arc::clone(self),
                key,
            }
        });
        if *n == 0 {
            writes.remove(&key);
        }
        drop(writes);
        (route, pending)
    }

    /// What `file`'s writes need, from its cached `statx` and `fcntl`, which are done again
    /// on first sight and every `REVALIDATE` writes.
    fn descriptor(&self, file: BorrowedFd<'_>) -> Descriptor {
        let fd = file.as_raw_fd();
        if let Some(d) = self.descriptors.lock().get_mut(&fd) {
            d.uses += 1;
            if d.uses < REVALIDATE {
                return *d;
            }
        }
        let buffered = regular_file_id(file)
            .filter(|_| !writes_direct(file))
            .map(|id| (id, self.filesystem(id.0, file)));
        let d = Descriptor { buffered, uses: 0 };
        self.descriptors.lock().insert(fd, d);
        d
    }
}

impl Policy {
    /// What filesystem `dev`, which `file` is on, does without blocking: probed once, and
    /// cached only when the probe could tell. Until it can, buffered writes are taken to punt,
    /// the cheaper mistake: a pipe where a direct write would have been inline costs a copy, a
    /// direct write that punts costs an io-wq handoff (10x at 4 KiB).
    fn filesystem(&self, dev: u64, file: BorrowedFd<'_>) -> Fs {
        if let Some(fs) = self.filesystems.lock().get(&dev) {
            return *fs;
        }
        match probe(file) {
            Some(fs) => *self.filesystems.lock().entry(dev).or_insert(fs),
            None => Fs {
                buffered_writes_inline: false,
            },
        }
    }
}

impl Policy {
    /// Splits the session's entry pipes (`PIPE_FDS_SHARE` of the descriptors) evenly over
    /// its `rings`, so that a ring set up late gets as many as one set up first.
    pub(crate) fn share_pipes(&self, rings: usize) {
        self.pipes_per_ring
            .store(pipe_share(pipe_fd_budget(), rings), Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn set_pipes_per_ring(&self, pipes: usize) {
        self.pipes_per_ring.store(pipes, Ordering::Relaxed);
    }

    /// Entry pipes each ring may make: its entries from this index on go without one.
    pub(crate) fn pipes_per_ring(&self) -> usize {
        self.pipes_per_ring.load(Ordering::Relaxed)
    }

    /// Whether this is the session's first entry without a pipe, the one to log.
    pub(crate) fn first_without_pipe(&self) -> bool {
        !self.pipeless.swap(true, Ordering::Relaxed)
    }
}

/// Pipes per ring for `rings` rings sharing `fds` descriptors, two per pipe.
fn pipe_share(fds: usize, rings: usize) -> usize {
    fds / 2 / rings.max(1)
}

/// `PIPE_FDS_SHARE` of the soft `RLIMIT_NOFILE`; no limit if it is unknown or infinite.
fn pipe_fd_budget() -> usize {
    match nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE) {
        Ok((soft, _)) if soft != nix::sys::resource::RLIM_INFINITY => {
            usize::try_from(soft).map_or(usize::MAX, |soft| soft / PIPE_FDS_SHARE)
        }
        _ => usize::MAX,
    }
}

/// `file`'s index into the read verdicts, if it has one.
fn hinted(file: BorrowedFd<'_>) -> Option<usize> {
    usize::try_from(file.as_raw_fd())
        .ok()
        .filter(|fd| *fd < HINTED_FDS)
}

/// `(st_dev, st_ino)` of `file` if it is a regular file, from a `statx` that asks for neither
/// timestamp, so the file's ctime is not marked queried (multigrain timestamps).
fn regular_file_id(file: BorrowedFd<'_>) -> Option<(u64, u64)> {
    let mut stx = MaybeUninit::<libc::statx>::uninit();
    // SAFETY: `file` is open, the path is an empty C string, and `stx` is valid for the
    // kernel to write a `struct statx` into.
    let res = unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_TYPE | libc::STATX_INO,
            stx.as_mut_ptr(),
        )
    };
    if res != 0 {
        return None;
    }
    // SAFETY: `statx` succeeded, so it filled `stx`.
    let stx = unsafe { stx.assume_init() };
    if u32::from(stx.stx_mode) & libc::S_IFMT != libc::S_IFREG {
        return None;
    }
    let dev = libc::makedev(stx.stx_dev_major, stx.stx_dev_minor);
    Some((dev, stx.stx_ino))
}

/// The write route from what decides it: whether io_uring writes the filesystem's buffered
/// data inline, whether another direct write to the file is in flight, and the size.
/// `Direct` where the size alone does not decide, on a filesystem that punts: `write_route`
/// then learns the crossover.
fn write_route_for(buffered_writes_inline: bool, contended: bool, len: u32) -> Route {
    if contended {
        // Two direct writes to one file serialize on its inode lock, the second in a worker
        return Route::Pipe;
    }
    if !buffered_writes_inline && len < LEARN_FROM {
        return Route::Pipe;
    }
    Route::Direct
}

/// Probes `file`'s filesystem for buffered writes; `None` when it cannot tell. A one-byte
/// `RWF_NOWAIT` read changes nothing and fails with `EOPNOTSUPP` only where the file has no
/// `FMODE_NOWAIT` (tmpfs in Linux 7.3), where io_uring hands reads and writes alike to a
/// worker. A descriptor open only for writing cannot be read (`EBADF`), so the probe reads a
/// read-only reopen of it (`/proc/self/fd`), which needs read permission on the file. Buffered
/// writes need `FOP_BUFFER_WASYNC` as well, which no syscall shows: ext2/3/4 lack it (Linux
/// 7.3), so their type decides.
fn probe(file: BorrowedFd<'_>) -> Option<Fs> {
    let ext4 = nix::sys::statfs::fstatfs(file)
        .is_ok_and(|fs| fs.filesystem_type() == nix::sys::statfs::EXT4_SUPER_MAGIC);
    probe_with(file, ext4, reopen_for_reading)
}

/// `probe` of `file`, on ext4 or not, reopening a write-only descriptor with `reopen`.
fn probe_with(
    file: BorrowedFd<'_>,
    ext4: bool,
    reopen: impl FnOnce(BorrowedFd<'_>) -> Option<std::os::fd::OwnedFd>,
) -> Option<Fs> {
    // Its type decides, whatever a read would say
    if ext4 {
        return Some(Fs {
            buffered_writes_inline: false,
        });
    }
    let reads_inline = match reads_without_blocking(file) {
        Err(nix::errno::Errno::EBADF) => reads_without_blocking(reopen(file)?.as_fd()),
        other => other,
    };
    reads_inline.ok().map(|reads_inline| Fs {
        buffered_writes_inline: reads_inline,
    })
}

/// Whether io_uring can read `file` inline: a one-byte `RWF_NOWAIT` read refused with
/// `EOPNOTSUPP` says no, any other outcome yes, except `EBADF` (not open for reading), which
/// says nothing.
fn reads_without_blocking(file: BorrowedFd<'_>) -> Result<bool, nix::errno::Errno> {
    let mut byte = [0u8];
    let iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: byte.len(),
    };
    // SAFETY: `iov` describes `byte`, which outlives the call, and `file` is open.
    let res = unsafe { libc::preadv2(file.as_raw_fd(), &iov, 1, 0, libc::RWF_NOWAIT) };
    if res >= 0 {
        return Ok(true);
    }
    match nix::errno::Errno::last() {
        nix::errno::Errno::EOPNOTSUPP => Ok(false),
        nix::errno::Errno::EBADF => Err(nix::errno::Errno::EBADF),
        _ => Ok(true),
    }
}

/// The file `file` is open on, opened again read-only, if its permissions allow. Without
/// blocking: an open that would break a lease fails with `EWOULDBLOCK` instead of waiting
/// for the lease holder (`lease-break-time`, 45 s by default) on the ring's thread.
fn reopen_for_reading(file: BorrowedFd<'_>) -> Option<std::os::fd::OwnedFd> {
    use nix::fcntl::OFlag;
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    nix::fcntl::open(
        path.as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK,
        nix::sys::stat::Mode::empty(),
    )
    .ok()
}

/// Whether `file`'s writes take the direct route whatever its filesystem: open `O_DIRECT`,
/// which takes the inode lock shared and does not wait in io-wq, or `O_APPEND`, which
/// `splice` refuses (`EINVAL`), so the pipe route would only add a failed splice per write.
fn writes_direct(file: BorrowedFd<'_>) -> bool {
    nix::fcntl::fcntl(file, nix::fcntl::FcntlArg::F_GETFL)
        .is_ok_and(|flags| flags & (libc::O_DIRECT | libc::O_APPEND) != 0)
}

#[cfg(test)]
mod test {
    use std::fs::File;
    use std::os::fd::AsFd;

    use super::*;

    #[test]
    fn writes_go_through_the_pipe_where_a_direct_write_would_wait() {
        let big = LEARN_FROM;
        // A filesystem that writes inline: direct at every size, unless contended
        assert_eq!(write_route_for(true, false, 4096), Route::Direct);
        assert_eq!(write_route_for(true, false, big), Route::Direct);
        assert_eq!(write_route_for(true, true, big), Route::Pipe);
        // One whose buffered writes go to io-wq: the pipe below the learned sizes
        assert_eq!(write_route_for(false, false, big - 1), Route::Pipe);
        assert_eq!(write_route_for(false, false, big), Route::Direct);
        assert_eq!(write_route_for(false, true, big), Route::Pipe);
    }

    /// The crossover tries each route once, then takes the cheaper one, the other one in one
    /// decision of `EXPLORE`, and follows the costs as they change; a pause costs nothing
    #[test]
    fn the_crossover_follows_the_cheaper_route() {
        let mut c = Crossover::default();
        let t0 = Instant::now();
        let at = |us: u64| t0 + Duration::from_micros(us);
        assert_eq!(c.pick(1024, at(0)), Route::Direct);
        // 300 us for the direct write's KiB, then 100 us for the pipe's
        assert_eq!(c.pick(1024, at(300)), Route::Pipe);
        assert_eq!(c.direct.map(f64::round), Some(300_000.0));
        let mut now = 400;
        let mut picks = Vec::new();
        for _ in 0..EXPLORE {
            let route = c.pick(1024, at(now));
            now += if route == Route::Pipe { 100 } else { 300 };
            picks.push(route);
        }
        assert_eq!(c.pipe.map(f64::round), Some(100_000.0));
        let direct = picks.iter().filter(|r| **r == Route::Direct).count();
        assert_eq!(direct, 1, "{picks:?}");
        // A pause records nothing
        let (direct, pipe) = (c.direct, c.pipe);
        c.pick(1024, at(now + 1_000_000));
        assert_eq!((c.direct, c.pipe), (direct, pipe));
        // The pipe gets dearer than the direct route
        for _ in 0..40 {
            c.record(Route::Pipe, 900_000.0);
        }
        let picks: Vec<Route> = (0..EXPLORE).map(|_| c.choose()).collect();
        let pipe = picks.iter().filter(|r| **r == Route::Pipe).count();
        assert_eq!(pipe, 1, "{picks:?}");
    }

    /// Only one direct buffered write per file is in flight; the rest take the pipe until it
    /// is done, and other files are unaffected
    #[test]
    fn a_second_write_to_a_file_in_flight_takes_the_pipe() {
        let policy = Arc::new(Policy::default());
        let dir = tempfile::tempdir().unwrap();
        let a = File::create(dir.path().join("a")).unwrap();
        let b = File::create(dir.path().join("b")).unwrap();
        let inline = policy
            .descriptor(a.as_fd())
            .buffered
            .unwrap()
            .1
            .buffered_writes_inline;
        // Large enough to go direct either way: inline, or tried first while unlearned
        let big = LEARN_FROM;
        let (route, first) = policy.write_route(a.as_fd(), big);
        assert_eq!(route, Route::Direct);
        assert!(first.is_some());
        assert_eq!(
            policy.write_route(a.as_fd(), big).0,
            Route::Pipe,
            "contended"
        );
        // Another file is not contended; where writes punt, the crossover decides its route
        let (route, other) = policy.write_route(b.as_fd(), big);
        if inline {
            assert_eq!(route, Route::Direct, "another file");
        }
        assert_eq!(
            other.is_some(),
            route == Route::Direct,
            "counted only when direct"
        );
        drop(first);
        drop(other);
        assert!(policy.writes.lock().is_empty());
        if inline {
            let (route, again) = policy.write_route(a.as_fd(), 4096);
            assert_eq!(route, Route::Direct, "the first write is done");
            drop(again);
        }
        assert!(policy.writes.lock().is_empty());
    }

    /// Where buffered writes punt, small writes take the pipe and large ones are learned:
    /// tried direct first, then the pipe, each costing the time to the next decision. The
    /// file's filesystem is set to punt, whatever this kernel's tmpfs does
    #[test]
    fn large_punted_writes_learn_the_crossover() {
        let policy = Arc::new(Policy::default());
        let dir = tempfile::tempdir().unwrap();
        let file = File::create(dir.path().join("f")).unwrap();
        let (dev, _) = regular_file_id(file.as_fd()).unwrap();
        policy.filesystems.lock().insert(
            dev,
            Fs {
                buffered_writes_inline: false,
            },
        );
        let fs = policy.descriptor(file.as_fd()).buffered.unwrap().1;
        assert!(!fs.buffered_writes_inline);
        assert_eq!(policy.write_route(file.as_fd(), 4096).0, Route::Pipe);
        let (route, pending) = policy.write_route(file.as_fd(), LEARN_FROM);
        assert_eq!(route, Route::Direct, "unknown, tried first");
        drop(pending);
        let (route, _) = policy.write_route(file.as_fd(), LEARN_FROM);
        assert_eq!(route, Route::Pipe, "the other one, still unknown");
        policy.write_route(file.as_fd(), LEARN_FROM);
        let crossovers = policy.crossovers.lock();
        let c = crossovers.values().next().expect("a crossover");
        assert!(c.direct.is_some() && c.pipe.is_some(), "{c:?}");
    }

    /// A descriptor's first read probes; its next ones follow the verdict, with a probe again
    /// every `REPROBE` reads; descriptors past the verdicts always probe
    #[test]
    fn reads_follow_the_last_probe() {
        let policy = Policy::default();
        let a = tempfile::tempfile().unwrap();
        let b = tempfile::tempfile().unwrap();
        assert_eq!(policy.read_route(a.as_fd()), ReadRoute::Probe);
        policy.read_verdict(a.as_fd(), ReadRoute::Pipe);
        policy.read_verdict(b.as_fd(), ReadRoute::Direct);
        let routes: Vec<ReadRoute> = (1..=u32::from(REPROBE))
            .map(|_| policy.read_route(a.as_fd()))
            .collect();
        assert!(
            routes[..usize::from(REPROBE) - 1]
                .iter()
                .all(|r| *r == ReadRoute::Pipe)
        );
        assert_eq!(
            routes[usize::from(REPROBE) - 1],
            ReadRoute::Probe,
            "{routes:?}"
        );
        assert_eq!(
            policy.read_route(b.as_fd()),
            ReadRoute::Probe,
            "b's first read"
        );
        assert_eq!(policy.read_route(b.as_fd()), ReadRoute::Direct);
        // SAFETY: a descriptor number past the verdicts, never closed or used for I/O here.
        let high = unsafe { BorrowedFd::borrow_raw(i32::try_from(HINTED_FDS).unwrap() + 7) };
        policy.read_verdict(high, ReadRoute::Pipe);
        assert_eq!(policy.read_route(high), ReadRoute::Probe);
    }

    /// Pipes and other non-regular files keep the direct route, uncounted
    #[test]
    fn only_regular_files_are_routed() {
        let policy = Arc::new(Policy::default());
        let (read, write) = nix::unistd::pipe().unwrap();
        assert_eq!(policy.read_route(read.as_fd()), ReadRoute::Probe);
        let (route, in_flight) = policy.write_route(write.as_fd(), 4096);
        assert_eq!((route, in_flight.is_none()), (Route::Direct, true));
    }

    /// Files open `O_APPEND`, which `splice` refuses, and `O_DIRECT` write direct, uncounted
    #[test]
    fn append_and_direct_files_write_direct() {
        let policy = Arc::new(Policy::default());
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        let path = dir.path().join("f");
        let append = File::options()
            .append(true)
            .create(true)
            .open(&path)
            .unwrap();
        // Set to punt, so a plain descriptor of the file would take the pipe at 4 KiB
        let (dev, _) = regular_file_id(append.as_fd()).unwrap();
        policy.filesystems.lock().insert(
            dev,
            Fs {
                buffered_writes_inline: false,
            },
        );
        let plain = File::options().write(true).open(&path).unwrap();
        assert_eq!(policy.write_route(plain.as_fd(), 4096).0, Route::Pipe);
        let (route, in_flight) = policy.write_route(append.as_fd(), 4096);
        assert_eq!((route, in_flight.is_none()), (Route::Direct, true));
    }

    /// The entry pipes take at most their share of the descriptor limit
    #[test]
    fn entry_pipes_stay_within_their_share_of_descriptors() {
        // The default soft limit of 1024: 256 descriptors, 128 pipes, over 32 rings 4 each
        assert_eq!(pipe_share(1024 / PIPE_FDS_SHARE, 32), 4);
        assert_eq!(pipe_share(1024 / PIPE_FDS_SHARE, 1), 128);
        assert_eq!(pipe_share(usize::MAX, 0), usize::MAX / 2);
        let policy = Policy::default();
        policy.share_pipes(4);
        assert_eq!(policy.pipes_per_ring(), pipe_share(pipe_fd_budget(), 4));
        assert!(policy.first_without_pipe());
        assert!(!policy.first_without_pipe(), "logged once");
    }

    /// verify-e6d: the filesystem's verdict must not depend on the descriptor's access mode;
    /// a write-only descriptor is probed through a read-only reopen
    #[test]
    fn verify_probe_ignores_the_access_mode() {
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        let path = dir.path().join("f");
        let write_only = File::create(&path).unwrap();
        let read_write = File::options().read(true).write(true).open(&path).unwrap();
        let inline = |file: &File| probe(file.as_fd()).map(|fs| fs.buffered_writes_inline);
        assert!(inline(&read_write).is_some());
        assert_eq!(
            inline(&write_only),
            inline(&read_write),
            "O_WRONLY vs O_RDWR on one tmpfs file"
        );
    }

    /// A write-only descriptor whose file cannot be reopened for reading tells nothing: its
    /// filesystem is not cached, and its writes are taken to punt until a probe can tell
    #[test]
    fn an_unreadable_file_leaves_its_filesystem_unknown() {
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        let path = dir.path().join("f");
        let write_only = File::create(&path).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o200))
            .unwrap();
        if reopen_for_reading(write_only.as_fd()).is_some() {
            eprintln!("skipping: the file can still be read (CAP_DAC_OVERRIDE)");
            return;
        }
        assert!(probe(write_only.as_fd()).is_none());
        let policy = Policy::default();
        let d = policy.descriptor(write_only.as_fd());
        assert!(!d.buffered.unwrap().1.buffered_writes_inline);
        assert!(policy.filesystems.lock().is_empty(), "not cached");
    }

    /// On ext4 the type decides, so an unreadable write-only descriptor still tells, and its
    /// filesystem is cached: no probe again for each of its descriptors
    #[test]
    fn ext4_decides_without_a_read() {
        // Whatever this host's filesystems and privileges: an ext4 file whose write-only
        // descriptor cannot be reopened for reading
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        let write_only = File::create(dir.path().join("f")).unwrap();
        let fs = probe_with(write_only.as_fd(), true, |_| None).expect("ext4 tells by its type");
        assert!(!fs.buffered_writes_inline);
        assert!(
            probe_with(write_only.as_fd(), false, |_| None).is_none(),
            "tmpfs cannot tell"
        );
        // And a real ext4 file, where there is one
        let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        let path = dir.path().join("f");
        let write_only = File::create(&path).unwrap();
        let ext4 = nix::sys::statfs::fstatfs(write_only.as_fd())
            .is_ok_and(|fs| fs.filesystem_type() == nix::sys::statfs::EXT4_SUPER_MAGIC);
        if !ext4 {
            eprintln!("skipping: {} is not on ext4", path.display());
            return;
        }
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o200))
            .unwrap();
        let fs = probe(write_only.as_fd()).expect("ext4 tells by its type");
        assert!(!fs.buffered_writes_inline);
    }

    /// The reopen of a write-only descriptor does not wait for a lease on the file to break:
    /// it fails at once, and the filesystem stays unknown
    #[test]
    fn a_leased_file_does_not_stall_the_probe() {
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        let path = dir.path().join("f");
        let write_only = File::create(&path).unwrap();
        // A write lease, as a filesystem's other user could hold: an open breaks it, and an
        // open that waits for that waits up to lease-break-time
        let lease = |kind: libc::c_int| {
            // SAFETY: F_SETLEASE on a descriptor this test owns takes an int and no pointer.
            unsafe { libc::fcntl(write_only.as_raw_fd(), libc::F_SETLEASE, kind) }
        };
        // The break is signalled to this process: SIGURG, which is ignored by default, instead
        // of SIGIO, which would end the test binary
        /// `F_SETSIG` of Linux's `fcntl.h`, which the libc crate does not export
        const F_SETSIG: libc::c_int = 10;
        // SAFETY: F_SETSIG on a descriptor this test owns takes an int and no pointer.
        assert_eq!(
            unsafe { libc::fcntl(write_only.as_raw_fd(), F_SETSIG, libc::SIGURG) },
            0
        );
        if lease(libc::F_WRLCK) != 0 {
            eprintln!("skipping: no write lease (fs.leases-enable)");
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let fd = write_only.as_raw_fd();
        std::thread::spawn(move || {
            // SAFETY: `write_only` stays open until this thread answered or the test ended.
            let file = unsafe { BorrowedFd::borrow_raw(fd) };
            tx.send(reopen_for_reading(file).is_some()).unwrap();
        });
        let reopened = rx.recv_timeout(Duration::from_secs(10));
        assert_eq!(reopened, Ok(false), "the reopen waited for the lease");
        assert_eq!(lease(libc::F_UNLCK), 0);
    }

    /// tmpfs files reject `RWF_NOWAIT` reads where they lack `FMODE_NOWAIT`; whatever this
    /// kernel says, the probe agrees with a `preadv2` of the same file
    #[test]
    fn the_read_probe_matches_preadv2() {
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("f"))
            .unwrap();
        let fs = probe(file.as_fd()).expect("a readable file tells");
        let mut byte = [0u8];
        let iov = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        // SAFETY: as in `probe`.
        let res = unsafe { libc::preadv2(file.as_raw_fd(), &iov, 1, 0, libc::RWF_NOWAIT) };
        assert!(res >= 0 || nix::errno::Errno::last() != nix::errno::Errno::EBADF);
        let refused = res < 0 && nix::errno::Errno::last() == nix::errno::Errno::EOPNOTSUPP;
        // tmpfs is not ext4, so its reads decide
        assert_eq!(fs.buffered_writes_inline, !refused, "preadv2 gave {res}");
    }
}
