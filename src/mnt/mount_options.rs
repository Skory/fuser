use std::collections::HashSet;
use std::io;
use std::io::ErrorKind;
use std::time::Duration;

use crate::SessionACL;

/// Fuser session configuration, including mount options.
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct Config {
    /// Mount options.
    pub mount_options: Vec<MountOption>,
    /// Who can access the filesystem.
    pub acl: SessionACL,
    /// Number of event loop threads, at least 1. If unspecified, one thread is used. More than
    /// one is supported on Linux and macOS.
    pub n_threads: Option<usize>,
    /// Use `FUSE_DEV_IOC_CLONE` to give each worker thread its own fd.
    /// This enables more efficient request processing
    /// when multiple threads are used. Requires Linux 4.5+.
    pub clone_fd: bool,
    /// Serve requests over FUSE-over-io_uring instead of `/dev/fuse` reads and writes.
    ///
    /// Needs the `io-uring` cargo feature, Linux 6.14 or later, and the fuse module parameter
    /// `enable_uring=Y`. When the kernel does not offer it, or `io_uring_setup(2)` or the
    /// buffer reservation fails, the session logs a warning and uses `/dev/fuse`. Setting this
    /// without the feature, or on another target, makes `Session::new` and `Session::from_fd`
    /// fail. Once the kernel has been told to use the rings (in the INIT reply), a failure to
    /// deliver that reply or to register the queues is an error from the constructor as well.
    ///
    /// Up to `io_uring_rings` rings are created (falling back to `n_threads`, or 1 when neither
    /// is set), one per worker thread but never more than the number of possible CPUs, and the
    /// kernel's per-CPU queues are spread round-robin across them. A separate thread keeps
    /// reading `/dev/fuse` for the requests the kernel never sends over the ring (FORGET,
    /// INTERRUPT, notify replies), so the filesystem always sees at least two dispatching
    /// threads: `n_threads = 1` no longer serializes callbacks, and `forget` may run concurrently
    /// with `lookup` or `release`. `clone_fd` has no effect in this mode.
    ///
    /// The ring threads are started and the queues are registered with the kernel before
    /// `Session::new` returns, and from that moment every request on the mount waits for
    /// `Session::run` or `Session::spawn` to start serving them, so call one of those promptly.
    /// Replies may be sent from any thread, as on `/dev/fuse`; the replying thread does not
    /// have to outlive anything.
    ///
    /// A panic in a `Filesystem` callback ends the session with an error, as on `/dev/fuse`,
    /// but the ring threads keep the mount's queues served: the ring whose callback panicked
    /// answers its requests with `EIO` from then on, while other rings and the `/dev/fuse`
    /// reader keep dispatching, as the surviving readers of a multi-threaded `/dev/fuse`
    /// session do. A session made with `Session::spawn` stays mounted in that state until the
    /// `BackgroundSession` is dropped or unmounted with `umount_and_join`.
    pub io_uring: bool,
    /// Number of `io_uring` rings when `io_uring` is set, at least 1 and capped at the possible
    /// CPU count. When `None`, `n_threads` is used (default 1). Setting this separately from
    /// `n_threads` keeps a `/dev/fuse` fallback at `n_threads` reader threads instead of
    /// inheriting the ring count.
    pub io_uring_rings: Option<usize>,
    /// Entries registered per kernel queue and ring when `io_uring` is set. Default 8, at
    /// least 1. At most this many requests from one CPU are in flight in the filesystem at a
    /// time; the kernel queues the rest until an entry is committed, so size it for the
    /// concurrency of a filesystem that replies asynchronously, not only for memory.
    ///
    /// Each entry reserves a 512-byte header plus `max(8192, max_write, max_pages * PAGE_SIZE)`
    /// bytes of address space, where `max_write` and `max_pages` are what `Filesystem::init` negotiated
    /// (`KernelConfig::set_max_write`); with fuser's default 16 MiB `max_write` that is about
    /// 16 MiB per entry, times this depth, times the number of possible CPUs. The memory is
    /// reserved with `MAP_NORESERVE` and only becomes resident as requests use it, but pages a
    /// request or reply touched are never returned, so a filesystem's resident memory can grow
    /// to `online CPUs x depth x max_write` under a client that keeps every entry busy (with
    /// `io_uring_bufpool`, `x io_uring_bufpool_buffers` instead of the depth). On a
    /// mount other users can reach (`allow_other`), lower `max_write` or the depth accordingly.
    ///
    /// The queues of one ring times the depth must fit io_uring's largest ring, 32768 entries
    /// (73 per queue on a 448-CPU machine with one ring); a larger product falls back to
    /// `/dev/fuse` with a warning.
    pub io_uring_queue_depth: u32,
    /// Use kernel-managed payload buffer pools when `io_uring` is set and the kernel has them
    /// (Linux 7.3 and later). Default true.
    ///
    /// Each queue then shares `io_uring_bufpool_buffers` payload buffers between its entries
    /// instead of giving every entry its own: the kernel lends a buffer to a request that
    /// carries or returns data and takes it back when the reply is committed, and a request
    /// for which none is free waits in the kernel. The kernel lends the lowest free buffer, so
    /// at low concurrency the first buffers serve almost every request and the rest are never
    /// touched, which keeps the resident memory of a mostly idle mount small.
    ///
    /// A pool's buffers must be exactly the kernel's payload size, which it does not report,
    /// so with pools `max_write` is rounded down to whole pages and `max_pages` is capped at
    /// `max_write`, making the size `max(8192, max_write)`. Read requests are then at most
    /// `max_write` bytes, even with a larger `max_readahead`: the default `max_write` of
    /// 16 MiB is above any readahead window, but a filesystem that lowers it to 128 KiB gets
    /// 128 KiB reads where a 1 MiB readahead would otherwise ask for 1 MiB at a time, so it
    /// should raise `max_write` with pools rather than lower it. Kernels without pools, and
    /// this option off, keep a buffer per entry and the configured sizes;
    /// [`Session::io_uring_mode`](crate::Session::io_uring_mode) says which the session got.
    pub io_uring_bufpool: bool,
    /// Payload buffers per queue pool, at least 1. Default (`None`) and values above
    /// `io_uring_queue_depth` mean one per entry, since only a request held by the filesystem
    /// holds a buffer; fewer make requests that need one wait for one. A pool holds less than
    /// 4 GiB, so with a 16 MiB `max_write` at most 255 buffers.
    pub io_uring_bufpool_buffers: Option<u32>,
    /// With `io_uring_bufpool`, how many buffers of each queue's pool keep their pages between
    /// requests. Default (`None`) keeps every buffer's pages until `io_uring_idle_release`.
    ///
    /// The kernel lends the lowest free buffer, so the first buffers serve most requests and
    /// the rest serve only requests that arrive while the first are all held. With this set,
    /// a buffer past the first `n` gives its pages back to the kernel (`MADV_DONTNEED`) once
    /// its reply is committed and no request holds it, and its next request faults them in
    /// again, one minor fault per page it fills. A held request's buffer has no pages until it
    /// is written, so a pool as deep as the queue then keeps about `n` buffers' pages per
    /// queue resident, plus those of the replies in flight: the memory of a pool of `n`
    /// without making requests wait for a buffer. Registered pools
    /// (`io_uring_register_bufpool`) and zero-copy queues keep their pages, since they are
    /// pinned for the kernel; so do pools of no more than `n` buffers.
    pub io_uring_bufpool_resident: Option<u32>,
    /// Register the buffer pools as io_uring fixed buffers, when the session gets pools
    /// (`io_uring_bufpool` on a kernel that has them). Default false.
    ///
    /// The kernel then copies request and reply payloads through the pools' pinned pages
    /// instead of mapping the server's memory for each request. That mapping pins the pages
    /// one at a time (a 1 MiB READ makes 252 `get_user_pages_fast` calls on Linux 7.3.9) and
    /// costs about 15-20 µs of server CPU per 1 MiB request, so with it off 1 MiB direct reads
    /// reach about 0.9 of libfuse's registered pools. The pools are pinned in full
    /// for the life of the session: `possible CPUs x io_uring_bufpool_buffers x
    /// max(8192, max_write)` bytes, 512 MiB for 4 CPUs, 8 buffers and the default 16 MiB
    /// `max_write`, so set a smaller `max_write` with it. Without `CAP_IPC_LOCK` the pinned
    /// bytes count against `RLIMIT_MEMLOCK`, which is shared by all of the user's processes.
    /// The option is meant for a `max_write` near 1 MiB. The pools are registered, all of a
    /// ring's at once, before the INIT reply; if the kernel refuses (for example, the limit is
    /// too low), the session does not start and the error says why. Before pinning anything,
    /// the session refuses pools larger than `RLIMIT_MEMLOCK` (unless `CAP_IPC_LOCK` is among
    /// its effective capabilities) or than half of `MemTotal`. That check cannot see the
    /// memory the user's other processes have locked, nor tell `CAP_IPC_LOCK` in a user
    /// namespace (which does not exempt the pins) from the real one, nor a cgroup's
    /// `memory.max`; past those, the kernel refuses after pinning, or the cgroup runs out of
    /// memory. A server that wants
    /// registered pools only where possible retries with the option off; the refused
    /// session's pins are released asynchronously, shortly after it ends. On a session
    /// without pools this option does nothing.
    pub io_uring_register_bufpool: bool,
    /// Ask for zero-copy queues when `io_uring` and `io_uring_bufpool` are set and the kernel
    /// has buffer pools (Linux 7.3 and later). Default false.
    ///
    /// The kernel then puts the pages of a READ or WRITE on a file whose open reply set
    /// `FopenFlags::FOPEN_IO_URING_ZERO_COPY`
    /// into the ring instead of a buffer.
    /// [`ReplyData::read_from`](crate::ReplyData::read_from) reads a file straight into a
    /// reader's pages, and a WRITE goes to
    /// [`Filesystem::write_zero_copy`](crate::Filesystem::write_zero_copy), where
    /// [`ZeroCopyWrite::write_to`](crate::ZeroCopyWrite::write_to) writes the writer's pages
    /// straight to a file, with no copy in userspace. Writes are zero-copied only for a
    /// filesystem whose [`Filesystem::zero_copy_writes`](crate::Filesystem::zero_copy_writes)
    /// is true; any other gets them copied, as without this option. It pays off only for data
    /// that comes from or goes to a file descriptor; bytes given to `data()` or `fill()` still
    /// arrive, through a bounce copy.
    ///
    /// Each zero-copied request costs a fixed-buffer operation on the ring before its commit,
    /// so it wins on large reads and writes and can lose on small ones. A file that cannot be
    /// read without blocking (tmpfs, which lacks `FMODE_NOWAIT`) is read by an io_uring worker
    /// thread, which adds a thread handoff per read; files with nonblocking cached reads (ext4,
    /// xfs, btrfs) are read inline. Buffered writes to ext4 and tmpfs files always take that
    /// handoff, since io_uring cannot do them without blocking, so zero-copied writes there
    /// lose at 4 KiB (about 0.5x) and gain only on large writes (about 1.2x at 1 MiB); on xfs
    /// and btrfs they stay inline.
    /// `fuser::uring::buffered_writes_stay_inline` tells
    /// which a backing directory does.
    ///
    /// Zero-copy needs `CAP_SYS_ADMIN` in the initial user namespace. Without it the session
    /// logs a warning and uses plain buffer pools; [`Session::io_uring_mode`] says which it
    /// got. Each ring also needs a fixed-buffer slot per queue and per entry, at most 16384,
    /// and keeps a sparse memfd of one payload buffer per entry for the bounce copies, so a
    /// `max_write` of about 1 MiB keeps its address space and the pools small. Setting this
    /// without `io_uring_bufpool` makes the constructor fail.
    ///
    /// [`Session::io_uring_mode`]: crate::Session::io_uring_mode
    pub io_uring_zero_copy: bool,
    /// With `io_uring_zero_copy`, choose per zero-copied request how its pages move, so that
    /// zero-copy is not slower than copying where an io_uring worker would otherwise do the
    /// move. A request whose file cannot be read or written without blocking (buffered writes
    /// on ext4 and tmpfs, reads on tmpfs), or a buffered write to a file that already has one
    /// in flight, moves through a pipe: a fixed operation between the pages and the pipe, and
    /// a `splice` between the pipe and the file. A read's splice runs in the thread that
    /// replies with `read_from` (on the ring's thread after its first read of a descriptor),
    /// a write's on the ring's thread once its fixed write is done. Every other request keeps
    /// the fixed operation on the file, as do writes to files open `O_APPEND`, which `splice`
    /// refuses. From 256 KiB, buffered writes that would wait in a worker take whichever way
    /// has cost less per byte on their filesystem lately. The bytes moved are the same either
    /// way.
    ///
    /// Needs a pipe per ring entry, of the largest request plus a page (`max_write`, or
    /// `fs.fuse.max_pages_limit` pages where that is less: 1 MiB by default), which beyond
    /// `/proc/sys/fs/pipe-max-size` needs `CAP_SYS_RESOURCE`. The pipes take two descriptors
    /// per entry, `2 x possible CPUs x io_uring_queue_depth` in all (64 at 4 CPUs and depth 8,
    /// 2048 at 128 CPUs), and at most a quarter of the soft `RLIMIT_NOFILE`, split evenly
    /// over the rings and, within a ring, round-robin over its queues, so that each queue gets some
    /// while a ring has at least as many pipes as queues. An entry without a pipe, and a read
    /// larger than its entry's pipe (the sysctl raised after the session started), keep the fixed
    /// operation on the file; the first entry without one is logged. Off by default.
    pub io_uring_zero_copy_adaptive: bool,
    /// How long a ring waits with nothing to do before it gives its payload buffers' pages
    /// back to the kernel (`MADV_DONTNEED`), so that an idle server does not keep the memory
    /// of its last burst: up to queues x buffers x `max_write` bytes. The next requests fault
    /// the pages in again, one minor fault per page they fill. Default 10 s; `None` keeps the
    /// pages. Registered pools (`io_uring_register_bufpool`) and zero-copy queues are never
    /// released, since their pages are pinned for the kernel.
    pub io_uring_idle_release: Option<Duration>,
}

/// How a session exchanges requests with the kernel, from [`Session::io_uring_mode`].
///
/// [`Session::io_uring_mode`]: crate::Session::io_uring_mode
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IoUringMode {
    /// `/dev/fuse` reads and writes: `Config::io_uring` is off or the kernel cannot serve
    /// rings.
    Off,
    /// io_uring rings with a payload buffer per entry (Linux 6.14 and later).
    PerEntry,
    /// io_uring rings whose queues share pools of payload buffers (Linux 7.3 and later).
    Bufpool,
    /// Buffer pools on zero-copy queues (`Config::io_uring_zero_copy`): reads of files opened
    /// with `FOPEN_IO_URING_ZERO_COPY` arrive as the reader's pages, and writes as the writer's
    /// for a filesystem whose `Filesystem::zero_copy_writes` is true.
    ZeroCopy,
}

/// A REGISTER of one of a session's io_uring entries that the kernel refused. The kernel turns
/// io_uring off for a connection whose REGISTER it refuses, and what follows depends on whether
/// every queue had an entry by then ([`live`](Self::live)):
///
/// - Not yet: the kernel serves the connection over `/dev/fuse`, and so does the session,
///   whose [`Session::io_uring_mode`] is then [`IoUringMode::Off`];
///   [`Session::io_uring_refusal`] tells this apart from a kernel without io_uring.
/// - After: the kernel had begun to route the connection's requests to the queues, and Linux
///   7.3 refuses every later command of its rings, the commits of replies included; so the
///   session ended before reporting the mount, and it was unmounted. [`Session::new`] fails
///   with this inside an [`io::Error`] (find it with `get_ref` and `downcast_ref`). Mounting
///   again with `Config::io_uring` off serves it over `/dev/fuse`.
///
/// Its text begins `io_uring: the kernel refused REGISTER `. Its fields are public so that a
/// caller's tests can make one.
///
/// [`Session::new`]: crate::Session::new
/// [`Session::io_uring_mode`]: crate::Session::io_uring_mode
/// [`Session::io_uring_refusal`]: crate::Session::io_uring_refusal
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IoUringRefused {
    /// The refused REGISTER, counted from 1 over the session's, ring by ring and queue by
    /// queue.
    pub nth: usize,
    /// How many REGISTERs the session makes: `io_uring_queue_depth` for each possible CPU.
    pub of: usize,
    /// The queue (a possible CPU) whose entry was refused.
    pub qid: u16,
    /// Which of the queue's entries, from 0.
    pub entry: u32,
    /// The kernel's errno.
    pub errno: i32,
    /// Whether every queue had an entry, so the kernel routed requests to them, when the
    /// REGISTER was refused.
    pub live: bool,
}

impl IoUringRefused {
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    pub(crate) fn of(refusal: &crate::uring::Refusal, live: bool) -> Self {
        Self {
            nth: refusal.nth,
            of: refusal.of,
            qid: refusal.qid,
            entry: refusal.entry,
            errno: crate::Errno::of_io_error(&refusal.err).code(),
            live,
        }
    }
}

impl std::fmt::Display for IoUringRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "io_uring: the kernel refused REGISTER {} of {} (queue {}, entry {}: {}) ",
            self.nth,
            self.of,
            self.qid,
            self.entry,
            io::Error::from_raw_os_error(self.errno)
        )?;
        f.write_str(if self.live {
            "after every queue had an entry, which turns io_uring off for the connection, so \
             the session ended; mount again with io_uring off"
        } else {
            "before every queue had an entry, so the kernel serves the connection over /dev/fuse"
        })
    }
}

impl std::error::Error for IoUringRefused {}

impl Default for Config {
    fn default() -> Self {
        Self {
            mount_options: Vec::new(),
            acl: SessionACL::default(),
            n_threads: None,
            clone_fd: false,
            io_uring: false,
            io_uring_rings: None,
            io_uring_queue_depth: 8,
            io_uring_bufpool: true,
            io_uring_bufpool_buffers: None,
            io_uring_bufpool_resident: None,
            io_uring_register_bufpool: false,
            io_uring_zero_copy: false,
            io_uring_zero_copy_adaptive: false,
            io_uring_idle_release: Some(Duration::from_secs(10)),
        }
    }
}

/// Mount options accepted by the FUSE filesystem type
/// See 'man mount.fuse' for details
// TODO: add all options that 'man mount.fuse' documents and libfuse supports
#[derive(Debug, Eq, PartialEq, Hash, Clone)]
pub enum MountOption {
    /// Set the name of the source in mtab
    ///
    /// On Linux the value may contain any character except NUL. On other platforms it may
    /// contain neither comma nor backslash, because the mount helpers there cannot escape them.
    FSName(String),
    /// Set the filesystem subtype in mtab
    ///
    /// The value may not contain NUL, comma, or backslash. macOS has no subtypes, and ignores
    /// it.
    Subtype(String),
    /// Allows passing an option which is not otherwise supported in these enums
    ///
    /// The value may not contain NUL, comma, or backslash.
    #[allow(clippy::upper_case_acronyms)]
    CUSTOM(String),

    /* Parameterless options */
    /// Automatically unmount when the mounting process exits
    ///
    /// This needs a FUSE mount helper (`fusermount3`), which unmounts once the process exits.
    /// With the default [`SessionACL::Owner`], which mounts without `allow_other`, only
    /// fusermount3 3.15 or later does so for a user other than root, so mounting fails with
    /// `InvalidInput` if the helper is older. [`SessionACL::All`] and
    /// [`SessionACL::RootAndOwner`] mount with `allow_other`, which works with any helper, but a
    /// user other than root then needs `user_allow_other` in `/etc/fuse.conf`, or the helper
    /// refuses the mount.
    ///
    /// On macOS there is no helper. macFUSE's FSKit backend cannot unmount once the process
    /// has gone, so this has no effect there: the mount stays, answering "Device not
    /// configured", until unmounted with `umount`. The experimental NFS backend forks a process of
    /// its own, without exec, which unmounts the mount by force as the process exits. It keeps
    /// the pages of memory that the process had as it mounted, as the process changes them, and
    /// files that the process then had mapped into memory stay in use until the mount goes. It
    /// does not end an exit that waits on the mount itself, as with a thread of the process
    /// inside an open, close or lock there, or a file open there above the watcher's pipe. See
    /// [`docs/macos-nfs.md`] for the rest of what it does and does not do, and for when macOS
    /// drops such a mount by itself.
    ///
    /// [`docs/macos-nfs.md`]: https://github.com/cberner/fuser/blob/master/docs/macos-nfs.md
    AutoUnmount,
    /// Enable permission checking in the kernel
    DefaultPermissions,

    /* Flags */
    /// Enable special character and block devices
    Dev,
    /// Disable special character and block devices
    NoDev,
    /// Honor set-user-id and set-groupd-id bits on files
    Suid,
    /// Don't honor set-user-id and set-groupd-id bits on files
    NoSuid,
    /// Read-only filesystem
    RO,
    /// Read-write filesystem
    RW,
    /// Allow execution of binaries
    Exec,
    /// Don't allow execution of binaries
    NoExec,
    /// Support inode access time
    Atime,
    /// Don't update inode access time
    NoAtime,
    /// All modifications to directories will be done synchronously. macOS has no such option,
    /// and ignores it with a warning
    DirSync,
    /// All I/O will be done synchronously
    Sync,
    /// All I/O will be done asynchronously
    Async,
    /* libfuse library options, such as "direct_io", are not included since they are specific
    to libfuse, and not part of the kernel ABI */
}

impl MountOption {
    #[cfg(test)]
    fn from_str(s: &str) -> MountOption {
        match s {
            "auto_unmount" => MountOption::AutoUnmount,
            "default_permissions" => MountOption::DefaultPermissions,
            "dev" => MountOption::Dev,
            "nodev" => MountOption::NoDev,
            "suid" => MountOption::Suid,
            "nosuid" => MountOption::NoSuid,
            "ro" => MountOption::RO,
            "rw" => MountOption::RW,
            "exec" => MountOption::Exec,
            "noexec" => MountOption::NoExec,
            "atime" => MountOption::Atime,
            "noatime" => MountOption::NoAtime,
            "dirsync" => MountOption::DirSync,
            "sync" => MountOption::Sync,
            "async" => MountOption::Async,
            x if x.starts_with("fsname=") => MountOption::FSName(x[7..].into()),
            x if x.starts_with("subtype=") => MountOption::Subtype(x[8..].into()),
            x => MountOption::CUSTOM(x.into()),
        }
    }
}

#[allow(dead_code)]
#[derive(PartialEq)]
pub(crate) enum MountOptionGroup {
    KernelOption,
    KernelFlag,
    Fusermount,
}

pub(crate) fn check_option_conflicts(options: &Config) -> Result<(), io::Error> {
    let mut options_set = HashSet::new();
    options_set.extend(options.mount_options.iter().cloned());
    let conflicting: HashSet<MountOption> = options
        .mount_options
        .iter()
        .flat_map(conflicts_with)
        .collect();
    let intersection: Vec<MountOption> = conflicting.intersection(&options_set).cloned().collect();
    if intersection.is_empty() {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("Conflicting mount options found: {intersection:?}"),
        ))
    }
}

/// Option values reach the kernel, libfuse, or a fusermount helper inside a comma
/// separated list, so an unescaped comma in a value is read as the start of the next
/// option. libfuse and fusermount decode backslash escapes, but of the values fuser sends
/// them only `fsname` is re-escaped by libfuse when it forwards options to fusermount, so
/// every other value must be free of both characters. NUL terminates the list and can
/// never be represented.
pub(crate) fn check_option_values(options: &[MountOption]) -> Result<(), io::Error> {
    for option in options {
        match option {
            // Linux is the only platform where every consumer of fsname either takes it
            // verbatim (as the mount(2) source) or decodes the escapes added by
            // option_to_escaped_string
            MountOption::FSName(name) if cfg!(target_os = "linux") => {
                check_option_value(option, name, &['\0'])?;
            }
            MountOption::FSName(value)
            | MountOption::Subtype(value)
            | MountOption::CUSTOM(value) => {
                check_option_value(option, value, &['\0', ',', '\\'])?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_option_value(
    option: &MountOption,
    value: &str,
    invalid: &[char],
) -> Result<(), io::Error> {
    match value.chars().find(|c| invalid.contains(c)) {
        Some(c) => Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("Mount option {option:?} contains an invalid character: {c:?}"),
        )),
        None => Ok(()),
    }
}

fn conflicts_with(option: &MountOption) -> Vec<MountOption> {
    match option {
        MountOption::FSName(_)
        | MountOption::Subtype(_)
        | MountOption::CUSTOM(_)
        | MountOption::DirSync
        | MountOption::AutoUnmount
        | MountOption::DefaultPermissions => vec![],
        MountOption::Dev => vec![MountOption::NoDev],
        MountOption::NoDev => vec![MountOption::Dev],
        MountOption::Suid => vec![MountOption::NoSuid],
        MountOption::NoSuid => vec![MountOption::Suid],
        MountOption::RO => vec![MountOption::RW],
        MountOption::RW => vec![MountOption::RO],
        MountOption::Exec => vec![MountOption::NoExec],
        MountOption::NoExec => vec![MountOption::Exec],
        MountOption::Atime => vec![MountOption::NoAtime],
        MountOption::NoAtime => vec![MountOption::Atime],
        MountOption::Sync => vec![MountOption::Async],
        MountOption::Async => vec![MountOption::Sync],
    }
}

// Format option to be passed to libfuse or kernel
#[allow(dead_code)]
pub(crate) fn option_to_string(option: &MountOption) -> String {
    match option {
        MountOption::FSName(name) => format!("fsname={name}"),
        MountOption::Subtype(subtype) => format!("subtype={subtype}"),
        MountOption::CUSTOM(value) => value.to_string(),
        MountOption::AutoUnmount => "auto_unmount".to_string(),
        MountOption::DefaultPermissions => "default_permissions".to_string(),
        MountOption::Dev => "dev".to_string(),
        MountOption::NoDev => "nodev".to_string(),
        MountOption::Suid => "suid".to_string(),
        MountOption::NoSuid => "nosuid".to_string(),
        MountOption::RO => "ro".to_string(),
        MountOption::RW => "rw".to_string(),
        MountOption::Exec => "exec".to_string(),
        MountOption::NoExec => "noexec".to_string(),
        MountOption::Atime => "atime".to_string(),
        MountOption::NoAtime => "noatime".to_string(),
        MountOption::DirSync => "dirsync".to_string(),
        MountOption::Sync => "sync".to_string(),
        MountOption::Async => "async".to_string(),
    }
}

// Format option to be passed to libfuse or a fusermount helper, both of which split the
// option list on commas and decode backslash escapes, unlike the kernel, which takes
// option values verbatim
#[allow(dead_code)]
pub(crate) fn option_to_escaped_string(option: &MountOption) -> String {
    match option {
        // fsname is the only value allowed to contain characters that need escaping,
        // see check_option_values()
        MountOption::FSName(name) => format!("fsname={}", escape_option_value(name)),
        option => option_to_string(option),
    }
}

fn escape_option_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if c == ',' || c == '\\' {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

#[allow(dead_code)]
pub(crate) fn option_group(option: &MountOption) -> MountOptionGroup {
    match option {
        MountOption::FSName(_) => MountOptionGroup::Fusermount,
        MountOption::Subtype(_) => MountOptionGroup::Fusermount,
        MountOption::CUSTOM(_) => MountOptionGroup::KernelOption,
        MountOption::AutoUnmount => MountOptionGroup::Fusermount,
        MountOption::Dev => MountOptionGroup::KernelFlag,
        MountOption::NoDev => MountOptionGroup::KernelFlag,
        MountOption::Suid => MountOptionGroup::KernelFlag,
        MountOption::NoSuid => MountOptionGroup::KernelFlag,
        MountOption::RO => MountOptionGroup::KernelFlag,
        MountOption::RW => MountOptionGroup::KernelFlag,
        MountOption::Exec => MountOptionGroup::KernelFlag,
        MountOption::NoExec => MountOptionGroup::KernelFlag,
        MountOption::Atime => MountOptionGroup::KernelFlag,
        MountOption::NoAtime => MountOptionGroup::KernelFlag,
        MountOption::DirSync => MountOptionGroup::KernelFlag,
        MountOption::Sync => MountOptionGroup::KernelFlag,
        MountOption::Async => MountOptionGroup::KernelFlag,
        MountOption::DefaultPermissions => MountOptionGroup::KernelOption,
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[allow(dead_code)]
pub(crate) fn option_to_flag(option: &MountOption) -> io::Result<nix::mount::MsFlags> {
    match option {
        MountOption::Dev => Ok(nix::mount::MsFlags::empty()), // There is no option for dev. It's the absence of NoDev
        MountOption::NoDev => Ok(nix::mount::MsFlags::MS_NODEV),
        MountOption::Suid => Ok(nix::mount::MsFlags::empty()),
        MountOption::NoSuid => Ok(nix::mount::MsFlags::MS_NOSUID),
        MountOption::RW => Ok(nix::mount::MsFlags::empty()),
        MountOption::RO => Ok(nix::mount::MsFlags::MS_RDONLY),
        MountOption::Exec => Ok(nix::mount::MsFlags::empty()),
        MountOption::NoExec => Ok(nix::mount::MsFlags::MS_NOEXEC),
        MountOption::Atime => Ok(nix::mount::MsFlags::empty()),
        MountOption::NoAtime => Ok(nix::mount::MsFlags::MS_NOATIME),
        MountOption::Async => Ok(nix::mount::MsFlags::empty()),
        MountOption::Sync => Ok(nix::mount::MsFlags::MS_SYNCHRONOUS),
        MountOption::DirSync => Ok(nix::mount::MsFlags::MS_DIRSYNC),
        option => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid mount option for flag conversion: {option:?}"),
        )),
    }
}

#[cfg_attr(
    any(
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    ),
    allow(dead_code)
)]
#[cfg(any(
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
))]
pub(crate) fn option_to_flag(option: &MountOption) -> io::Result<nix::mount::MntFlags> {
    match option {
        MountOption::Dev => Ok(nix::mount::MntFlags::empty()),
        #[cfg(target_os = "freebsd")]
        MountOption::NoDev => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "NoDev option is not supported on FreeBSD",
        )),
        // nix only defines MNT_NODEV for Apple targets
        #[cfg(not(target_os = "freebsd"))]
        MountOption::NoDev => Ok(nix::mount::MntFlags::from_bits_retain(libc::MNT_NODEV)),
        MountOption::Suid => Ok(nix::mount::MntFlags::empty()),
        MountOption::NoSuid => Ok(nix::mount::MntFlags::MNT_NOSUID),
        MountOption::RW => Ok(nix::mount::MntFlags::empty()),
        MountOption::RO => Ok(nix::mount::MntFlags::MNT_RDONLY),
        MountOption::Exec => Ok(nix::mount::MntFlags::empty()),
        MountOption::NoExec => Ok(nix::mount::MntFlags::MNT_NOEXEC),
        MountOption::Atime => Ok(nix::mount::MntFlags::empty()),
        MountOption::NoAtime => Ok(nix::mount::MntFlags::MNT_NOATIME),
        MountOption::Async => Ok(nix::mount::MntFlags::MNT_ASYNC),
        MountOption::Sync => Ok(nix::mount::MntFlags::MNT_SYNCHRONOUS),
        MountOption::DirSync => Ok(nix::mount::MntFlags::MNT_SYNCHRONOUS),
        option => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid mount option for flag conversion: {option:?}"),
        )),
    }
}

#[cfg(test)]
mod test {
    use crate::mnt::mount_options::*;

    #[test]
    fn option_checking() {
        assert!(
            check_option_conflicts(&Config {
                mount_options: vec![MountOption::Suid, MountOption::NoSuid],
                ..Config::default()
            })
            .is_err()
        );
        assert!(
            check_option_conflicts(&Config {
                mount_options: vec![MountOption::Suid, MountOption::NoExec],
                ..Config::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn config_defaults() {
        let config = Config::default();
        assert!(!config.io_uring);
        assert_eq!(config.io_uring_rings, None);
        assert_eq!(config.io_uring_queue_depth, 8);
        assert!(config.io_uring_bufpool);
        assert_eq!(config.io_uring_bufpool_buffers, None);
        assert_eq!(config.io_uring_bufpool_resident, None);
        assert!(!config.io_uring_register_bufpool);
        assert!(!config.io_uring_zero_copy);
        assert!(config.mount_options.is_empty());
        assert_eq!(config.acl, SessionACL::Owner);
        assert_eq!(config.n_threads, None);
        assert!(!config.clone_fd);
    }

    #[test]
    fn option_value_checking() {
        use crate::mnt::mount_options::MountOption::*;

        for option in [FSName, Subtype, CUSTOM] {
            assert!(check_option_values(&[option("no\0name".to_owned())]).is_err());
        }
        for option in [Subtype, CUSTOM] {
            assert!(check_option_values(&[option("comma,injected".to_owned())]).is_err());
            assert!(check_option_values(&[option("back\\slash".to_owned())]).is_err());
        }
        // Only on Linux can fsname be escaped everywhere it is used
        assert_eq!(
            check_option_values(&[FSName("comma,and\\backslash".to_owned())]).is_ok(),
            cfg!(target_os = "linux")
        );
        assert!(
            check_option_values(&[FSName("plain".to_owned()), CUSTOM("plain".to_owned())]).is_ok()
        );
    }

    /// A comma in an option value must not be read as the start of another option by
    /// libfuse or fusermount
    #[test]
    fn option_escaping() {
        use crate::mnt::mount_options::MountOption::*;

        assert_eq!(
            option_to_escaped_string(&FSName("foo,ro".to_owned())),
            "fsname=foo\\,ro"
        );
        assert_eq!(
            option_to_escaped_string(&FSName("back\\slash".to_owned())),
            "fsname=back\\\\slash"
        );
        // A backslash escape must survive libfuse's octal decoding: "\\123" decodes to
        // a literal backslash followed by "123", not to the byte 0o123
        assert_eq!(
            option_to_escaped_string(&FSName("\\123".to_owned())),
            "fsname=\\\\123"
        );
        assert_eq!(
            option_to_escaped_string(&FSName("plain".to_owned())),
            "fsname=plain"
        );
        assert_eq!(
            option_to_escaped_string(&Subtype("plain".to_owned())),
            "subtype=plain"
        );
        assert_eq!(option_to_escaped_string(&RO), "ro");
    }

    #[test]
    fn option_round_trip() {
        use crate::mnt::mount_options::MountOption::*;
        for x in &[
            FSName("Blah".to_owned()),
            Subtype("Bloo".to_owned()),
            CUSTOM("bongos".to_owned()),
            AutoUnmount,
            DefaultPermissions,
            Dev,
            NoDev,
            Suid,
            NoSuid,
            RO,
            RW,
            Exec,
            NoExec,
            Atime,
            NoAtime,
            DirSync,
            Sync,
            Async,
        ] {
            assert_eq!(*x, MountOption::from_str(option_to_string(x).as_ref()));
        }
    }

    /// A refusal's text names the REGISTER and says what followed: `/dev/fuse` before the
    /// queues were live, the session's end after
    #[test]
    fn an_io_uring_refusal_says_whether_the_queues_were_live() {
        let refused = |live| IoUringRefused {
            nth: 26,
            of: 32,
            qid: 3,
            entry: 1,
            errno: libc::ENOMEM,
            live,
        };
        let enomem = io::Error::from_raw_os_error(libc::ENOMEM);
        let head =
            format!("io_uring: the kernel refused REGISTER 26 of 32 (queue 3, entry 1: {enomem}) ");
        assert_eq!(
            refused(false).to_string(),
            format!(
                "{head}before every queue had an entry, so the kernel serves the connection over \
                 /dev/fuse"
            )
        );
        assert_eq!(
            refused(true).to_string(),
            format!(
                "{head}after every queue had an entry, which turns io_uring off for the connection, \
                 so the session ended; mount again with io_uring off"
            )
        );
    }
}
