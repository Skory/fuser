//! Filesystem session
//!
//! A session runs a filesystem implementation while it is being mounted to a specific mount
//! point. A session begins by mounting the filesystem and ends by unmounting it. While the
//! filesystem is mounted, the session loop receives, dispatches and replies to kernel requests
//! for filesystem operations under its mount point.

use std::borrow::Cow;
use std::cell::Cell;
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::thread::{self};

use log::debug;
use log::error;
use log::info;
use log::warn;
use nix::unistd::Uid;
use nix::unistd::geteuid;
use parking_lot::Mutex;
use parking_lot::RwLock;
use parking_lot::RwLockReadGuard;

use crate::Errno;
use crate::Filesystem;
use crate::IoUringRefused;
use crate::KernelConfig;
use crate::MountOption;
use crate::ReplyEmpty;
use crate::Request;
use crate::channel::Channel;
use crate::channel::ChannelSender;
use crate::dev_fuse::DevFuse;
use crate::interrupt::InFlight;
use crate::ll;
use crate::ll::Operation;
use crate::ll::ResponseErrno;
use crate::ll::Version;
use crate::ll::flags::init_flags::InitFlags;
use crate::ll::fuse_abi as abi;
use crate::ll::reply::Response;
use crate::mnt::Mount;
use crate::mnt::Unmount;
use crate::mnt::mount_options::Config;
use crate::mnt::mount_options::IoUringMode;
use crate::mnt::mount_options::check_option_conflicts;
use crate::notify::Notifier;
use crate::read_buf::FuseReadBuf;
use crate::reply::Reply;
use crate::reply::ReplyRaw;
use crate::reply::ReplySender;
use crate::request::RequestWithSender;
#[cfg(all(feature = "io-uring", target_os = "linux"))]
use crate::uring::NewError;
#[cfg(all(feature = "io-uring", target_os = "linux"))]
use crate::uring::RingSet;
#[cfg(all(feature = "io-uring", target_os = "linux"))]
use crate::uring::StartError;
#[cfg(all(feature = "io-uring", target_os = "linux"))]
use crate::uring::fetch::SplitRequest;
#[cfg(all(feature = "io-uring", target_os = "linux"))]
use crate::uring::ring::RingCommit;

/// The max size of write requests from the kernel. The absolute minimum is 4k,
/// FUSE recommends at least 128k, max 16M. The FUSE default is 16M on macOS
/// and 128k on other systems.
pub(crate) const MAX_WRITE_SIZE: usize = 16 * 1024 * 1024;

/// Identifies a spawned session, so that a `BackgroundSession` can tell whether it is
/// being dropped or joined from one of that session's own threads. 0 is no session
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// The spawned session this thread runs, or 0. Set on the session's background
    /// thread and inherited by its worker threads, which run the filesystem callbacks
    static CURRENT_SESSION: Cell<u64> = const { Cell::new(0) };
}

/// The spawned session this thread runs, or 0
pub(crate) fn current_session() -> u64 {
    CURRENT_SESSION.get()
}

/// Has this thread, which runs filesystem callbacks, count as one of the session `id`'s own
pub(crate) fn set_current_session(id: u64) {
    CURRENT_SESSION.set(id);
}

/// The minimum write size the kernel will honor: process_init_reply() in the
/// kernel's fs/fuse/inode.c clamps a smaller negotiated max_write up to 4096,
/// so advertising less would not stop larger write requests from arriving.
pub(crate) const MIN_WRITE_SIZE: usize = 4096;

/// The error `run` ends with when a session thread panicked.
const THREAD_PANICKED: &str = "event loop thread panicked";

/// The error of a session that a panic ended at once, with the other threads left running
#[derive(Debug)]
struct Panicked;

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(THREAD_PANICKED)
    }
}

impl std::error::Error for Panicked {}

/// Whether a panic ended the session that `reply` is the end of
fn panicked(reply: &io::Result<()>) -> bool {
    reply
        .as_ref()
        .is_err_and(|err| err.get_ref().is_some_and(|err| err.is::<Panicked>()))
}

#[derive(Default, Debug, Eq, PartialEq, Clone, Copy)]
/// How requests should be filtered based on the calling UID.
///
/// # macOS
///
/// With macFUSE, nothing below fuser keeps other users out: its FSKit backend implements
/// neither `allow_other` nor `allow_root`. [`Owner`](Self::Owner) is therefore enforced by
/// fuser alone, as [`RootAndOwner`](Self::RootAndOwner) is, so it allows root too and has the
/// same limits. The requests that macFUSE makes itself, as when it mounts, read as root's.
///
/// macFUSE's FSKit backend says who makes a request on macOS 27 or later only. Before macOS 27
/// every request reads as root's, and mounting fails unless the session allows
/// [`All`](Self::All).
pub enum SessionACL {
    /// Allow requests from any user. Corresponds to the `allow_other` mount option.
    All,
    /// Allow requests from root. Corresponds to the `allow_root` mount option.
    ///
    /// The kernel has no such option, so this mounts with `allow_other` and fuser refuses
    /// requests from other users itself, as libfuse does. Requests on a handle that is
    /// already open (reads, writes, releases and the like) are let through whoever sends
    /// them, since the open was checked.
    ///
    /// Only requests reach fuser, though, and the kernel answers some from its caches, which
    /// every user can then see: names and attributes within their TTLs, and file data and
    /// directory listings once opened. If [`open()`](crate::Filesystem::open) or
    /// [`opendir()`](crate::Filesystem::opendir) replies `ENOSYS`, the kernel stops sending
    /// opens, so those are never checked either. To keep other users out, use
    /// [`MountOption::DefaultPermissions`](crate::MountOption::DefaultPermissions) with
    /// accurate permissions, so that the kernel checks every access itself.
    ///
    /// That is no remedy with macFUSE on macOS, which mounts with `noowners`: macOS ignores
    /// the owner that a filesystem reports, so permissions do not tell users apart. macFUSE
    /// may also answer requests from its own caches, and let a process that opens a file share
    /// a handle that another process opened, without an open that fuser could refuse. To keep
    /// other users out there, mount where they cannot reach the mount point, as in a directory
    /// that only its owner may enter (mode 0700).
    RootAndOwner,
    /// Allow requests from the owning UID. This is FUSE's default mode of operation, in which
    /// the kernel itself keeps other users out.
    ///
    /// Not with macFUSE on macOS: there this allows root too, and is enforced by fuser alone,
    /// with the limits of [`RootAndOwner`](Self::RootAndOwner).
    #[default]
    Owner,
}

impl SessionACL {
    /// Returns the mount option string for kernel/fusermount/libfuse paths.
    /// Both `All` and `RootAndOwner` map to `allow_other` - the kernel only
    /// understands `allow_other`, and fuser enforces the root-only restriction internally.
    #[allow(dead_code)]
    pub(crate) fn to_mount_option(self) -> Option<&'static str> {
        match self {
            SessionACL::All | SessionACL::RootAndOwner => Some("allow_other"),
            SessionACL::Owner => None,
        }
    }
}

/// Holds the filesystem and calls its `destroy` exactly once: on `FUSE_DESTROY`, or else
/// when the session ends or is dropped. No other method runs during or after it: every
/// dispatch, and every interrupt passed on, holds `destroyed` for reading, and `destroy` holds
/// it for writing.
#[derive(Debug)]
pub(crate) struct FilesystemHolder<FS: Filesystem> {
    pub(crate) fs: Option<FS>,
    destroyed: RwLock<bool>,
}

impl<FS: Filesystem> FilesystemHolder<FS> {
    pub(crate) fn new(fs: FS) -> Self {
        Self {
            fs: Some(fs),
            destroyed: RwLock::new(false),
        }
    }

    /// Held while a request is dispatched, which holds off `destroy` until it returns.
    /// None once `destroy` has been called, when requests are no longer dispatched.
    pub(crate) fn begin_dispatch(&self) -> Option<RwLockReadGuard<'_, bool>> {
        let destroyed = self.destroyed.read();
        (!*destroyed).then_some(destroyed)
    }

    /// Held while an interrupt is passed to the filesystem. Unlike `begin_dispatch`, not held
    /// off by a `destroy` that waits for the requests being dispatched, so that one waiting
    /// for its interrupt can return. None once `destroy` has been called
    pub(crate) fn begin_interrupt(&self) -> Option<RwLockReadGuard<'_, bool>> {
        let destroyed = self.destroyed.read_recursive();
        (!*destroyed).then_some(destroyed)
    }

    /// Waits for requests being dispatched to return, then calls `destroy` unless it
    /// already has been
    pub(crate) fn destroy(&self) {
        let mut destroyed = self.destroyed.write();
        if !*destroyed {
            *destroyed = true;
            if let Some(fs) = &self.fs {
                fs.destroy();
            }
        }
    }
}

impl<FS: Filesystem> Drop for FilesystemHolder<FS> {
    fn drop(&mut self) {
        self.destroy();
    }
}

#[derive(Debug)]
struct UmountOnDrop {
    mount: Arc<Mutex<Option<Mount>>>,
}

impl UmountOnDrop {
    fn umount(&self) -> io::Result<()> {
        try_umount(&self.mount)
    }
}

impl Drop for UmountOnDrop {
    fn drop(&mut self) {
        // The last try
        if let Some(mount) = self.mount.lock().take() {
            if let Err(e) = mount.umount(Unmount::Final) {
                warn!("Failed to umount filesystem: {}", e);
            }
        }
    }
}

/// Unmounts a session's mount, unless that was done already. A mount that could not be
/// unmounted is kept: for another try, and for the session's end
fn try_umount(mount: &Mutex<Option<Mount>>) -> io::Result<()> {
    let mut mount = mount.lock();
    if let Some(mounted) = mount.as_mut() {
        mounted.try_umount()?;
        *mount = None;
    }
    Ok(())
}

/// The session data structure
#[derive(Debug)]
pub struct Session<FS: Filesystem> {
    /// Filesystem operation implementations. None after `destroy` called.
    pub(crate) filesystem: FilesystemHolder<FS>,
    /// Communication channel to the kernel driver
    pub(crate) ch: Channel,
    /// Handle to the mount.  Dropping this unmounts.
    mount: UmountOnDrop,
    /// Whether to restrict access to owner, root + owner, or unrestricted
    /// Used to implement `allow_root` and `auto_unmount`
    pub(crate) allowed: SessionACL,
    /// User that launched the fuser process
    pub(crate) session_owner: Uid,
    /// FUSE protocol version, as reported by the kernel.
    /// The field is set to `Some` when the init message is received.
    pub(crate) proto_version: Option<Version>,
    /// Capabilities agreed with the kernel during init. Some request layouts depend on
    /// them, so the event loops need them to parse correctly
    pub(crate) negotiated: InitFlags,
    /// Everything the kernel advertised during init, whether or not it was requested.
    /// Some operations are honoured by the kernel without being negotiated, so this,
    /// not `negotiated`, says whether the kernel can perform them
    pub(crate) kernel_capabilities: InitFlags,
    pub(crate) config: Config,
    /// The io_uring rings, when the kernel serves this session over them. Declared after
    /// `mount` so that the unmount, which completes their kernel commands, happens first.
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    ring: Option<RingSet>,
    /// The REGISTER the kernel refused before every queue had an entry, which left this
    /// session on `/dev/fuse`.
    io_uring_refusal: Option<IoUringRefused>,
}

impl<FS: Filesystem> AsFd for Session<FS> {
    /// The FUSE device fd the session reads requests from, e.g. to pass it to another
    /// process.
    ///
    /// On macOS there is no such fd: macFUSE's FSKit backend connects through its MFMount
    /// framework, and the NFS backend within the process. This returns a placeholder
    /// (`/dev/null`) that is not connected to the session, so do not poll or read it.
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.ch.as_fd()
    }
}

impl<FS: Filesystem> Session<FS> {
    /// Create a new session by mounting the given filesystem to the given mountpoint
    /// # Errors
    /// Returns an error if the options are incorrect, or if the fuse device can't be mounted.
    pub fn new<P: AsRef<Path>>(
        filesystem: FS,
        mountpoint: P,
        options: &Config,
    ) -> io::Result<Session<FS>> {
        check_option_conflicts(options)?;
        validate_transport(options)?;

        crate::mnt::check_auto_unmount(&options.mount_options, options.acl)?;

        let mountpoint = mountpoint.as_ref();
        info!("Mounting {}", mountpoint.display());
        let (file, mount) = Mount::new(mountpoint, &options.mount_options, options.acl)?;
        #[allow(unused_mut)]
        let mut allowed = options.acl;
        #[cfg(fuser_macfuse_fskit)]
        if file.mf_channel.is_some() {
            allowed = crate::mnt::mfmount::filtered_acl(allowed);
        }

        let ch = Channel::new(file);

        let mut session = Session {
            filesystem: FilesystemHolder::new(filesystem),
            ch,
            mount: UmountOnDrop {
                mount: Arc::new(Mutex::new(Some(mount))),
            },
            allowed,
            session_owner: geteuid(),
            proto_version: None,
            negotiated: InitFlags::empty(),
            kernel_capabilities: InitFlags::empty(),
            config: options.clone(),
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            ring: None,
            io_uring_refusal: None,
        };

        session.handshake()?;

        Ok(session)
    }

    /// Wrap an existing /dev/fuse file descriptor. This doesn't mount the
    /// filesystem anywhere; that must be done separately.
    ///
    /// Not supported on macOS, which has no FUSE device to wrap: macFUSE's FSKit backend
    /// connects through its MFMount framework, and the NFS backend within the process.
    pub fn from_fd(
        filesystem: FS,
        fd: OwnedFd,
        acl: SessionACL,
        config: Config,
    ) -> io::Result<Self> {
        Self::from_channel(
            filesystem,
            Channel::new(Arc::new(DevFuse::new(File::from(fd)))),
            acl,
            config,
        )
    }

    /// A session over a connection that is not mounted here
    pub(crate) fn from_channel(
        filesystem: FS,
        ch: Channel,
        acl: SessionACL,
        config: Config,
    ) -> io::Result<Self> {
        validate_transport(&config)?;
        let mut session = Session {
            filesystem: FilesystemHolder::new(filesystem),
            ch,
            mount: UmountOnDrop {
                mount: Arc::new(Mutex::new(None)),
            },
            allowed: acl,
            session_owner: geteuid(),
            proto_version: None,
            negotiated: InitFlags::empty(),
            kernel_capabilities: InitFlags::empty(),
            config,
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            ring: None,
            io_uring_refusal: None,
        };

        session.handshake()?;

        Ok(session)
    }

    /// Run the session loop in a background thread. If the returned handle is dropped,
    /// the filesystem is unmounted and the session is waited for, so that
    /// `Filesystem::destroy` has run when drop returns - except in the cases documented
    /// on [`BackgroundSession`], where the session thread is detached instead.
    pub fn spawn(self) -> io::Result<BackgroundSession> {
        let sender = self.ch.sender();
        let fuse_device = self.ch.device();
        let kernel_capabilities = self.kernel_capabilities;
        let kernel_abi = self.proto_version;
        // Take the fuse_session, so that we can unmount it
        let mount = std::mem::take(&mut *self.mount.mount.lock());
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let guard = thread::Builder::new()
            .name("fuser-bg".to_string())
            .spawn(move || {
                CURRENT_SESSION.set(id);
                self.run()
            })?;
        let session = BackgroundSession {
            id,
            guard: Some(guard),
            sender,
            fuse_device,
            mount,
            kernel_capabilities,
            kernel_abi,
        };
        // A mount that completes in the background must be done before the caller uses it.
        // If it fails, dropping the session unmounts what there is and waits for it to end
        if let Some(mount) = &session.mount {
            mount.wait_mounted()?;
        }
        Ok(session)
    }

    /// Run the session loop that receives kernel requests and dispatches them to method
    /// calls into the filesystem, and return when the session ends.
    ///
    /// [`Config::n_threads`](crate::Config::n_threads) event loops run this, each on its own
    /// thread with its own request buffer, so filesystem methods may be called concurrently.
    /// With one thread, the default, requests are dispatched one at a time, but a method may
    /// still reply later from a thread of its own. More than one thread is supported on
    /// Linux and macOS.
    /// # Errors
    /// Returns any final error when the session comes to an end.
    pub fn run(self) -> io::Result<()> {
        let Session {
            filesystem,
            ch,
            // Not unmounted until this returns
            mount,
            allowed,
            session_owner,
            proto_version,
            negotiated,
            kernel_capabilities,
            config,
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            ring,
            io_uring_refusal: _,
        } = self;

        let filesystem = Arc::new(filesystem);
        let event_loop =
            |thread_name: String, ch: Channel, in_flight: &Arc<InFlight>, index| SessionEventLoop {
                thread_name,
                filesystem: filesystem.clone(),
                ch,
                allowed,
                session_owner,
                negotiated,
                kernel_capabilities,
                kernel_abi: proto_version,
                in_flight: in_flight.clone(),
                index,
            };

        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        let reply = match ring {
            Some(ring) => serve_ring(ring, ch, &config, event_loop),
            None => serve_channels(ch, &config, event_loop),
        };
        #[cfg(not(all(feature = "io-uring", target_os = "linux")))]
        let reply = serve_channels(ch, &config, event_loop);

        if panicked(&reply) {
            // The threads still running hold the filesystem, and destroy() runs when the
            // last of them exits
            return reply;
        }
        // Unless FUSE_DESTROY already did. The filesystem itself is dropped with the last
        // reference to it, normally here
        filesystem.destroy();

        // A mount that completes in the background ends the session when it fails. Why it
        // failed is then what to report, rather than the end of the connection that the
        // event loop saw
        let mounted = match &*mount.mount.lock() {
            Some(mount) => mount.outcome(),
            None => Ok(()),
        };
        mounted.and(reply)
    }

    fn handshake(&mut self) -> io::Result<()> {
        let mut buf = FuseReadBuf::new();
        let buf = buf.as_mut();

        loop {
            // Read the init request from the kernel
            let size = match self.ch.receive_retrying(buf) {
                Ok(size) => size,
                Err(nix::errno::Errno::ENODEV | nix::errno::Errno::ECONNABORTED) => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "FUSE device disconnected during handshake",
                    ));
                }
                Err(err) => return Err(err.into()),
            };

            // Parse the request
            let request = match ll::AnyRequest::try_from(&buf[..size]) {
                Ok(request) => request,
                Err(err) => {
                    error!("{err}");
                    return Err(io::Error::new(io::ErrorKind::InvalidData, err.to_string()));
                }
            };

            // Extract the init operation
            let op = match request.operation() {
                Ok(op) => op,
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Failed to parse FUSE operation",
                    ));
                }
            };

            let init = match op {
                ll::Operation::Init(init) => init,
                _ => {
                    error!("Received non-init FUSE operation before init: {}", request);
                    // Send error response and return error - non-init during handshake is invalid
                    <ReplyRaw as Reply>::new(
                        request.unique(),
                        ReplySender::Channel(self.ch.sender()),
                    )
                    .send_ll(&ResponseErrno(ll::Errno::EIO));
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Received non-init FUSE operation during handshake",
                    ));
                }
            };

            let v = init.version();
            if v.0 > abi::FUSE_KERNEL_VERSION {
                // Kernel has a newer major version than we support.
                // Send our version and wait for a second INIT request with a compatible version.
                debug!(
                    "INIT: Kernel version {} > our version {}, sending our version and waiting for next init",
                    v.0,
                    abi::FUSE_KERNEL_VERSION
                );
                let response = init.reply_version_only();
                <ReplyRaw as Reply>::new(request.unique(), ReplySender::Channel(self.ch.sender()))
                    .send_ll(&response);
                continue;
            }

            // We don't support ABI versions before 7.6
            if v < Version(7, 6) {
                error!("Unsupported FUSE ABI version {v}");
                <ReplyRaw as Reply>::new(request.unique(), ReplySender::Channel(self.ch.sender()))
                    .send_ll(&ResponseErrno(ll::Errno::EPROTO));
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("Unsupported FUSE ABI version {v}"),
                ));
            }

            let mut config = KernelConfig::new(
                init.capabilities(),
                init.max_readahead(),
                v,
                self.config
                    .mount_options
                    .contains(&MountOption::DefaultPermissions),
                self.allowed,
            );

            // Call filesystem init method and give it a chance to return an error
            let Some(filesystem) = &mut self.filesystem.fs else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Bug: filesystem must be initialized during handshake",
                ));
            };
            let res = filesystem.init(Request::ref_cast(request.header()), &mut config);
            if let Err(error) = res {
                let errno = Errno::of_io_error(&error);
                <ReplyRaw as Reply>::new(request.unique(), ReplySender::Channel(self.ch.sender()))
                    .send_ll(&ResponseErrno(errno));
                return Err(error);
            }

            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            if self.config.io_uring {
                if init.capabilities().contains(InitFlags::FUSE_OVER_IO_URING) {
                    let pools = self.config.io_uring_bufpool
                        && init
                            .capabilities()
                            .contains(InitFlags::FUSE_HAS_IO_URING_BUFPOOL);
                    if pools {
                        config.fit_io_uring_pools();
                    } else if self.config.io_uring_zero_copy {
                        warn!(
                            "io_uring zero-copy requested but the kernel has no buffer pools \
                             (FUSE_HAS_IO_URING_BUFPOOL, Linux 7.3); copying payloads"
                        );
                    }
                    match self.create_rings(&config, pools) {
                        Ok(ring) => {
                            config.enable_io_uring();
                            self.ring = Some(ring);
                        }
                        Err(NewError::Unavailable(err)) => {
                            warn!("io_uring requested but {err}; using /dev/fuse");
                        }
                        Err(NewError::Refused { errno, err }) => {
                            error!("{err}");
                            let errno = Errno::from_i32(errno);
                            <ReplyRaw as Reply>::new(
                                request.unique(),
                                ReplySender::Channel(self.ch.sender()),
                            )
                            .send_ll(&ResponseErrno(errno));
                            return Err(err);
                        }
                    }
                } else {
                    warn!(
                        "io_uring requested but the kernel did not advertise FUSE_OVER_IO_URING \
                         (fuse.enable_uring=N or kernel < 6.14); using /dev/fuse"
                    );
                }
            }

            // Remember the ABI version supported by kernel and mark the session initialized.
            self.proto_version = Some(v);
            self.negotiated = init.capabilities() & config.requested;
            self.kernel_capabilities = init.capabilities();

            // Log capability status for debugging
            for bit in 0..64 {
                let bitflags = InitFlags::from_bits_retain(1 << bit);
                #[cfg(not(target_os = "macos"))]
                if bitflags == InitFlags::FUSE_INIT_EXT {
                    continue;
                }
                let bitflag_is_known = InitFlags::all().contains(bitflags);
                let kernel_supports = init.capabilities().contains(bitflags);
                let we_requested = config.requested.contains(bitflags);
                let name = if let Some((name, _)) = bitflags.iter_names().next() {
                    Cow::Borrowed(name)
                } else {
                    Cow::Owned(format!("(1 << {bit})"))
                };
                if we_requested && kernel_supports {
                    debug!("capability {name} enabled")
                } else if we_requested {
                    debug!("capability {name} not supported by kernel")
                } else if kernel_supports {
                    debug!("capability {name} not requested by client")
                } else if bitflag_is_known {
                    debug!("capability {name} not supported nor requested")
                }
            }

            // Reply with our desired version and settings.
            debug!(
                "INIT response: ABI {}.{}, flags {:#x}, max readahead {}, max write {}",
                abi::FUSE_KERNEL_VERSION,
                abi::FUSE_KERNEL_MINOR_VERSION,
                init.capabilities() & config.requested,
                config.max_readahead,
                config.max_write
            );

            let response = init.reply(&config);
            let sent = response.with_iovec(request.unique(), |iov| self.ch.sender().send(iov));
            if let Err(err) = sent {
                // A reply that echoed the flag but never arrived leaves nothing to register
                // against, so the session cannot go on; a /dev/fuse session is only failed
                // by its event loop
                #[cfg(all(feature = "io-uring", target_os = "linux"))]
                if self.ring.is_some() {
                    return Err(err);
                }
                error!("Failed to send FUSE reply: {err}");
            }

            // From here every request on the mount waits for the queues to be registered, so
            // the ring threads register now and the session is handed over ready
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            match self.ring.as_mut().map(RingSet::start) {
                None => {}
                Some(Ok(payloads)) => {
                    debug!("io_uring: mode {:?}, {payloads:?}", self.io_uring_mode());
                }
                Some(Err(StartError::BeforeLive(refusal))) => {
                    // The kernel woke the requests that waited for the queues, and sends them
                    // and all later ones to /dev/fuse
                    let refused = IoUringRefused::of(&refusal, false);
                    warn!("{refused}; using /dev/fuse");
                    self.io_uring_refusal = Some(refused);
                    self.ring = None;
                }
                Some(Err(StartError::Live(refusal))) => {
                    let refused = IoUringRefused::of(&refusal, true);
                    error!("{refused}");
                    return Err(io::Error::other(refused));
                }
                Some(Err(StartError::Failed(err))) => return Err(err),
            }

            return Ok(());
        }
    }

    /// The rings of this session, from the negotiated buffer sizes: the kernel's REGISTER
    /// requires a payload buffer of at least its payload size per entry, and a pool buffers
    /// of exactly that size, which `fit_io_uring_pools` made computable when `pools`.
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    fn create_rings(&self, config: &KernelConfig, pools: bool) -> Result<RingSet, NewError> {
        let n_rings = self
            .config
            .io_uring_rings
            .or(self.config.n_threads)
            .unwrap_or(1);
        let depth = self.config.io_uring_queue_depth;
        let rings = RingSet::new(
            self.ch.device(),
            self.mount.mount.lock().is_some(),
            n_rings,
            depth,
            config.io_uring_payload_size(),
            pools.then(|| crate::uring::Pools {
                nr_bufs: self.config.io_uring_bufpool_buffers.unwrap_or(depth),
                register: self.config.io_uring_register_bufpool || register_bufpool_override(),
                zero_copy: self.config.io_uring_zero_copy,
                adaptive: self.config.io_uring_zero_copy_adaptive,
            }),
        )?;
        if let Some(after) = self.config.io_uring_idle_release {
            rings.release_idle_after(after);
        }
        if let Some(buffers) = self.config.io_uring_bufpool_resident {
            rings.keep_resident(buffers);
        }
        Ok(rings)
    }

    /// Unmount the filesystem
    ///
    /// # Errors
    /// The unmount's error if it failed: see [`SessionUnmounter::unmount()`].
    pub fn unmount(&mut self) -> io::Result<()> {
        self.mount.umount()
    }

    /// How many io_uring rings serve this session: 0 when it runs over `/dev/fuse` reads and
    /// writes, because `Config::io_uring` was off or the kernel could not serve rings (it is
    /// older than 6.14, or `fuse.enable_uring` is off). Known once `new` returns.
    pub fn io_uring_rings(&self) -> usize {
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        if let Some(ring) = &self.ring {
            return ring.len();
        }
        0
    }

    /// How this session exchanges requests with the kernel: [`IoUringMode::Off`] over
    /// `/dev/fuse`, else whether its io_uring queues got buffer pools
    /// (`Config::io_uring_bufpool`) and zero-copy (`Config::io_uring_zero_copy`). Known once
    /// `new` returns.
    pub fn io_uring_mode(&self) -> IoUringMode {
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        if let Some(ring) = &self.ring {
            return match ring.payloads() {
                Some(crate::uring::ring::Payloads::Pool {
                    zero_copy: true, ..
                }) => IoUringMode::ZeroCopy,
                Some(crate::uring::ring::Payloads::Pool { .. }) => IoUringMode::Bufpool,
                Some(crate::uring::ring::Payloads::PerEntry) | None => IoUringMode::PerEntry,
            };
        }
        IoUringMode::Off
    }

    /// The REGISTER the kernel refused before every queue had an entry, which left this
    /// session on `/dev/fuse` ([`IoUringRefused::live`] is false), where
    /// [`io_uring_mode`](Self::io_uring_mode) alone reads as a kernel without io_uring. `None`
    /// when nothing was refused. Known once `new` returns.
    pub fn io_uring_refusal(&self) -> Option<&IoUringRefused> {
        self.io_uring_refusal.as_ref()
    }

    /// Returns a thread-safe object that can be used to unmount the Filesystem
    pub fn unmount_callable(&mut self) -> SessionUnmounter {
        SessionUnmounter {
            mount: self.mount.mount.clone(),
        }
    }

    /// Returns an object that can be used to send notifications to the kernel
    pub fn notifier(&self) -> Notifier {
        Notifier::new(
            self.ch.sender(),
            self.kernel_capabilities,
            self.proto_version,
        )
    }
}

/// `FUSER_TEST_REGISTER_BUFPOOL=1` registers the pools of every session the library tests
/// start, so `make vm_test` can run the whole session suite with registered pools.
#[cfg(all(test, feature = "io-uring", target_os = "linux"))]
fn register_bufpool_override() -> bool {
    std::env::var_os("FUSER_TEST_REGISTER_BUFPOOL").is_some_and(|v| v == "1")
}

#[cfg(all(not(test), feature = "io-uring", target_os = "linux"))]
const fn register_bufpool_override() -> bool {
    false
}

/// Rejects a thread count or transport choice this build or target cannot honor, before
/// anything is mounted.
fn validate_transport(config: &Config) -> io::Result<()> {
    if config.n_threads == Some(0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "n_threads must be at least 1",
        ));
    }
    if !config.io_uring {
        return Ok(());
    }
    if !cfg!(target_os = "linux") {
        return Err(io::Error::other(
            "io_uring transport is only supported on Linux",
        ));
    }
    if !cfg!(feature = "io-uring") {
        return Err(io::Error::other(
            "io_uring transport requires the io-uring cargo feature",
        ));
    }
    if config.io_uring_queue_depth == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "io_uring_queue_depth must be at least 1",
        ));
    }
    if config.io_uring_rings == Some(0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "io_uring_rings must be at least 1",
        ));
    }
    if config.io_uring_bufpool_buffers == Some(0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "io_uring_bufpool_buffers must be at least 1",
        ));
    }
    if config.io_uring_zero_copy && !config.io_uring_bufpool {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "io_uring_zero_copy needs io_uring_bufpool: the kernel zero-copies only on \
             queues with buffer pools",
        ));
    }
    Ok(())
}

/// Serves the session over `/dev/fuse` alone, with `n_threads` readers, until the
/// connection ends.
fn serve_channels<FS: Filesystem>(
    ch: Channel,
    config: &Config,
    event_loop: impl Fn(String, Channel, &Arc<InFlight>, usize) -> SessionEventLoop<FS>,
) -> io::Result<()> {
    let n_threads = config.n_threads.unwrap_or(1);

    if !cfg!(any(target_os = "linux", target_os = "macos")) && n_threads != 1 {
        // TODO: check whether it works on the BSDs and enable if it works.
        return Err(io::Error::other(
            "n_threads != 1 is only supported on Linux and macOS",
        ));
    }

    let Some(n_threads_minus_one) = n_threads.checked_sub(1) else {
        return Err(io::Error::other("n_threads"));
    };

    let mut channels = Vec::with_capacity(n_threads);

    for _ in 0..n_threads_minus_one {
        if config.clone_fd {
            #[cfg(target_os = "linux")]
            {
                channels.push(ch.clone_fd()?);
                continue;
            }
            #[cfg(not(target_os = "linux"))]
            {
                return Err(io::Error::other("clone_fd is only supported on Linux"));
            }
        } else {
            channels.push(ch.clone());
        }
    }
    channels.push(ch);

    let in_flight = Arc::new(InFlight::new(channels.iter().map(Channel::sender)));
    let threads = spawn_named(channels.into_iter().enumerate().map(|(i, ch)| {
        let thread_name = format!("fuser-{i}");
        let event_loop = event_loop(thread_name.clone(), ch, &in_flight, i);
        (thread_name, move || event_loop.event_loop())
    }))?;

    let reply = join_all(threads);
    if !panicked(&reply) {
        // No interrupt is passed on to the filesystem any longer, nor holds on to it
        in_flight.end();
    }
    reply
}

/// What a thread of a ring session tells `serve_ring`.
#[cfg(all(feature = "io-uring", target_os = "linux"))]
enum Event {
    /// The thread at this index of `serve_ring`'s list is done, panicked or not.
    Exited(usize),
    /// A filesystem callback on a ring thread panicked; the reply it owed went out as EIO
    /// during the unwind.
    Panicked,
}

/// Sends `Event::Exited` when dropped, which the owning thread does as its last act.
#[cfg(all(feature = "io-uring", target_os = "linux"))]
struct ExitNotice {
    events: std::sync::mpsc::Sender<Event>,
    thread: usize,
}

#[cfg(all(feature = "io-uring", target_os = "linux"))]
impl Drop for ExitNotice {
    fn drop(&mut self) {
        let _ = self.events.send(Event::Exited(self.thread));
    }
}

/// The `FetchHandler` of one ring thread; it lives exactly as long as the thread serves.
#[cfg(all(feature = "io-uring", target_os = "linux"))]
struct RingHandler<FS: Filesystem> {
    ctx: SessionEventLoop<FS>,
    /// The spawned session this ring serves, for `CURRENT_SESSION`: ring threads start in
    /// `Session::new`, before the session knows it will be spawned
    session: u64,
    exit: ExitNotice,
    /// A callback panicked on this ring: it no longer enters the filesystem, as a `/dev/fuse`
    /// reader that died does not either; other rings and the reader are unaffected
    panicked: bool,
}

#[cfg(all(feature = "io-uring", target_os = "linux"))]
impl<FS: Filesystem> crate::uring::ring::FetchHandler for RingHandler<FS> {
    fn handle(&mut self, commit: RingCommit, request: SplitRequest<'_>) {
        CURRENT_SESSION.set(self.session);
        if self.panicked {
            return commit.commit_errno(Errno::EIO);
        }
        // A ring thread must outlive its panicking callback: only it can submit the EIO the
        // unwind committed, and its kernel commands hold the mount's queues
        let ctx = &self.ctx;
        let dispatch = std::panic::AssertUnwindSafe(|| ctx.handle_fetch(commit, request));
        if std::panic::catch_unwind(dispatch).is_err() {
            self.panicked = true;
            let _ = self.exit.events.send(Event::Panicked);
        }
    }
}

/// Serves the session over its rings, with one `/dev/fuse` reader for the requests the kernel
/// never sends over a ring, until the connection ends or a thread fails.
///
/// The ring threads have no way to learn that the connection ended while every entry they
/// own is held by userspace, so they are told to leave once the `/dev/fuse` reader has seen
/// the end of the connection, and joined only then. A panic or error on any thread ends the
/// session at once, as `join_all` does for `/dev/fuse` sessions; the other threads are left
/// to exit with the connection, which is still alive at that point and is not told to shut
/// down: `Session::run` callers end it by dropping the mount, a `Session::spawn` session
/// keeps it, answering EIO, until the `BackgroundSession` is dropped.
#[cfg(all(feature = "io-uring", target_os = "linux"))]
fn serve_ring<FS: Filesystem>(
    mut ring: RingSet,
    ch: Channel,
    config: &Config,
    event_loop: impl Fn(String, Channel, &Arc<InFlight>, usize) -> SessionEventLoop<FS>,
) -> io::Result<()> {
    const DEV: usize = 0;
    if config.clone_fd {
        debug!("clone_fd has no effect with io_uring");
    }
    // The reader first, then the rings, as `threads` has them. Interrupts come only over
    // `/dev/fuse`, and are answered there, whichever loop has their request
    let in_flight = Arc::new(InFlight::new(
        std::iter::repeat_with(|| ch.sender()).take(1 + ring.len()),
    ));
    let (events_tx, events) = std::sync::mpsc::channel();
    let session = CURRENT_SESSION.get();
    ring.serve(|index| {
        Box::new(RingHandler {
            ctx: event_loop(
                format!("fuser-ring-{index}"),
                ch.clone(),
                &in_flight,
                index + 1,
            ),
            session,
            exit: ExitNotice {
                events: events_tx.clone(),
                thread: index + 1,
            },
            panicked: false,
        })
    })?;
    let dev = spawn_named([("fuser-dev".to_string(), {
        let event_loop = event_loop("fuser-dev".to_string(), ch, &in_flight, DEV);
        let exit = ExitNotice {
            events: events_tx,
            thread: DEV,
        };
        move || {
            let _exit = exit;
            event_loop.event_loop()
        }
    })])?;
    let mut threads: Vec<Option<JoinHandle<io::Result<()>>>> = dev
        .into_iter()
        .chain(ring.take_threads())
        .map(Some)
        .collect();
    loop {
        let event = events
            .recv()
            .map_err(|_| io::Error::other("BUG: every session thread exited unnoticed"))?;
        match event {
            Event::Panicked => return Err(io::Error::other(Panicked)),
            Event::Exited(DEV) => {
                join_all(threads[DEV].take())?;
                ring.shutdown();
                join_all(threads.into_iter().flatten())?;
                // No interrupt is passed on to the filesystem any longer, nor holds on to it
                in_flight.end();
                return Ok(());
            }
            // A ring leaving cleanly before the reader means the connection is ending
            Event::Exited(thread) => join_all(threads[thread].take())?,
        }
    }
}

/// A spawn failure returns at once; the threads spawned before it keep running detached.
pub(crate) fn spawn_named<F>(
    threads: impl IntoIterator<Item = (String, F)>,
) -> io::Result<Vec<JoinHandle<io::Result<()>>>>
where
    F: FnOnce() -> io::Result<()> + Send + 'static,
{
    // A spawned session's worker threads are its own too: they run its callbacks
    let session = CURRENT_SESSION.get();
    threads
        .into_iter()
        .map(|(name, body)| {
            thread::Builder::new().name(name).spawn(move || {
                CURRENT_SESSION.set(session);
                body()
            })
        })
        .collect()
}

/// First error wins. A panicked thread ends the join at once, leaving later threads detached.
fn join_all(threads: impl IntoIterator<Item = JoinHandle<io::Result<()>>>) -> io::Result<()> {
    let mut reply: io::Result<()> = Ok(());
    for thread in threads {
        let res = match thread.join() {
            Ok(res) => res,
            Err(_) => {
                return Err(io::Error::other(Panicked));
            }
        };
        if let Err(e) = res {
            if reply.is_ok() {
                reply = Err(e);
            }
        }
    }
    reply
}

#[derive(Debug)]
/// A thread-safe object that can be used to unmount a Filesystem
pub struct SessionUnmounter {
    mount: Arc<Mutex<Option<Mount>>>,
}

impl SessionUnmounter {
    /// Unmount the filesystem
    ///
    /// # Errors
    /// The unmount's error if it failed, as it does with `EBUSY` for a filesystem in use
    /// where unmounting is eager, as on macOS and the BSDs. The filesystem is then still
    /// mounted and served, and this can be called again. On macOS, what is still mounted
    /// when the session ends or is dropped is unmounted by force.
    pub fn unmount(&mut self) -> io::Result<()> {
        try_umount(&self.mount)
    }
}

pub(crate) struct SessionEventLoop<FS: Filesystem> {
    /// Cache thread name for faster `debug!`.
    pub(crate) thread_name: String,
    pub(crate) ch: Channel,
    pub(crate) filesystem: Arc<FilesystemHolder<FS>>,
    pub(crate) allowed: SessionACL,
    pub(crate) session_owner: Uid,
    pub(crate) negotiated: InitFlags,
    pub(crate) kernel_capabilities: InitFlags,
    pub(crate) kernel_abi: Option<Version>,
    /// The requests being handled, shared by the session's event loops
    pub(crate) in_flight: Arc<InFlight>,
    /// Which of them this is, as `in_flight` knows them
    pub(crate) index: usize,
}

impl<FS: Filesystem> SessionEventLoop<FS> {
    fn event_loop(&self) -> io::Result<()> {
        // Buffer for receiving requests from the kernel. Only one is allocated and
        // it is reused immediately after dispatching to conserve memory and allocations.
        let mut buf = FuseReadBuf::new();
        let buf = buf.as_mut();
        loop {
            // Read the next request from the given channel to kernel driver
            // The kernel driver makes sure that we get exactly one request per read
            match self.ch.receive_retrying(buf) {
                Ok(size) => {
                    let sender = ReplySender::Channel(self.ch.sender());
                    match RequestWithSender::new(sender, &buf[..size], self.negotiated) {
                        // Dispatch request
                        Some(req) => {
                            if let Ok(Operation::Destroy(_)) = req.request.operation() {
                                // As libfuse does, finish destroy() before replying: the
                                // kernel completes umount once it has the reply, and on a
                                // fuseblk mount releases the block device with it. The reply
                                // exists first, so that a panic in destroy() still sends EIO
                                // rather than leaving umount waiting
                                let reply: ReplyEmpty = req.reply();
                                self.filesystem.destroy();
                                reply.ok();
                                return Ok(());
                            } else {
                                req.dispatch(self)
                            }
                        }
                        // Quit loop on illegal request
                        None => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Invalid request",
                            ));
                        }
                    }
                }
                // The kernel returns ENODEV when the filesystem was unmounted, or
                // ECONNABORTED when the connection was aborted with FUSE_ABORT_ERROR
                // negotiated. Either way the connection is gone: a normal end of the
                // session, not an operation failure (issue #212)
                Err(nix::errno::Errno::ENODEV | nix::errno::Errno::ECONNABORTED) => return Ok(()),
                Err(err) => return Err(err.into()),
            }
        }
    }

    /// Dispatches one request fetched over a ring; the ring thread answers a request the
    /// filesystem was not given a reply object for.
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    fn handle_fetch(&self, commit: RingCommit, request: SplitRequest<'_>) {
        let request = match request.parse() {
            Ok(request) => request,
            // Unlike a `/dev/fuse` stream, one unparsable request leaves the ring usable
            Err(err) => {
                error!("{err}");
                return commit.commit_errno(Errno::EIO);
            }
        };
        let req =
            RequestWithSender::from_request(ReplySender::ring(commit), request, self.negotiated);
        if let Ok(Operation::Destroy(_)) = req.request.operation() {
            // As over `/dev/fuse`: destroy() is done before the kernel has the reply
            let reply: ReplyEmpty = req.reply();
            self.filesystem.destroy();
            reply.ok();
        } else {
            req.dispatch(self)
        }
    }
}

/// The background session data structure
///
/// Dropping this unmounts the filesystem and blocks until the session has ended,
/// which guarantees that `Filesystem::destroy` has run when drop returns. The
/// session's own threads, which run the filesystem callbacks and `destroy`, cannot
/// wait for it to end: dropped there, it unmounts and leaves the session to end on
/// its own, and `join` and `umount_and_join` return an error. Waiting can still
/// deadlock if the dropping thread holds something `destroy` or a callback in
/// progress needs, such as a lock. For a session created via
/// `Session::from_fd` there is no mount to remove, so dropping cannot end the
/// session and leaves its thread detached; end the session externally and use
/// `join` to wait for it instead. The thread is likewise left detached, with a
/// warning, rather than waiting for a session that may never end when the
/// unmount fails, or when the kernel connection is still alive a few seconds
/// after a successful unmount request (e.g. a lazily unmounted filesystem that
/// is still in use, or an unmount helper that failed without reporting it).
///
/// On macOS a filesystem cannot be unmounted lazily. One that is still in use
/// when this is dropped is unmounted by force, which fails whatever its users
/// do from then on. Not on one of the session's own threads, which a forced
/// unmount could wait for: dropped there, a filesystem in use stays mounted.
#[derive(Debug)]
pub struct BackgroundSession {
    /// Which spawned session this is, as recorded in `CURRENT_SESSION`
    id: u64,
    /// Thread guard of the background session. None once joined.
    guard: Option<JoinHandle<io::Result<()>>>,
    /// Object for creating Notifiers for client use
    sender: ChannelSender,
    /// The FUSE device fd of the session's kernel connection
    fuse_device: Arc<DevFuse>,
    /// Ensures the filesystem is unmounted when the session ends
    mount: Option<Mount>,
    /// Everything the kernel advertised during init, for notifications whose support
    /// depends on it
    kernel_capabilities: InitFlags,
    /// The ABI version agreed during init, for notifications with no capability bit
    kernel_abi: Option<Version>,
}

/// How long teardown waits for the kernel connection to end after a successful
/// unmount request, before giving up on joining the session thread. The
/// connection can end asynchronously (auto_unmount, kernel teardown), but a few
/// seconds only pass without it ending when the session cannot be waited for,
/// e.g. a lazily unmounted filesystem still in use
const UNMOUNT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

impl BackgroundSession {
    /// Unmount the filesystem and join the background thread, returning the
    /// session result. `Filesystem::destroy` has run when this returns `Ok`.
    ///
    /// # Errors
    /// Besides the session's own result: the unmount's error if it failed, and
    /// `EBUSY` if the filesystem is still in use a few seconds after a lazy unmount
    /// detached it. Either way the session thread is left detached, as waiting for
    /// it could block indefinitely; a detached filesystem's session ends once it is
    /// no longer in use. On macOS a filesystem in use is unmounted by force instead,
    /// as when the session is dropped.
    pub fn umount_and_join(mut self) -> io::Result<()> {
        if let Some(mount) = self.mount.take() {
            if let Err(err) = mount.umount(self.last_unmount()) {
                // The filesystem is still mounted and the session still running,
                // so joining would block indefinitely; leave the thread detached,
                // as before
                self.guard.take();
                return Err(err);
            }
            // On one of the session's own threads the connection cannot end before this
            // returns, which is reported below rather than waited out
            if !self.on_session_thread()
                && !crate::mnt::connection_ended(&self.fuse_device, UNMOUNT_WAIT)
            {
                // Lazily detached but still in use, which can last indefinitely (a
                // shell's working directory, say). An eager unmount would have failed
                // with EBUSY here, so report the same
                warn!("FUSE connection still alive after unmount; detaching session thread");
                self.guard.take();
                return Err(io::Error::from_raw_os_error(libc::EBUSY));
            }
        }
        if self.on_session_thread() {
            // Unmounted, so the session ends once this callback returns
            self.guard.take();
            return Err(Self::own_thread_error());
        }
        self.join_impl()
    }

    /// Returns an object that can be used to send notifications to the kernel
    pub fn notifier(&self) -> Notifier {
        Notifier::new(
            self.sender.clone(),
            self.kernel_capabilities,
            self.kernel_abi,
        )
    }

    /// Join the filesystem thread without unmounting first: blocks until
    /// something else ends the session, e.g. an external unmount.
    pub fn join(mut self) -> io::Result<()> {
        if self.on_session_thread() {
            self.guard.take();
            return Err(Self::own_thread_error());
        }
        self.join_impl()
    }

    /// Whether the current thread is one of this session's own, which the session
    /// cannot end without: joining it from here would wait on itself
    fn on_session_thread(&self) -> bool {
        CURRENT_SESSION.get() == self.id
    }

    /// How the mount is unmounted when it is given up. Not by force on one of the session's
    /// own threads: where an orderly unmount fails, a forced one may ask something of the
    /// filesystem, which this thread would be the one to answer
    fn last_unmount(&self) -> Unmount {
        if self.on_session_thread() {
            Unmount::Orderly
        } else {
            Unmount::Final
        }
    }

    fn own_thread_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::Deadlock,
            "cannot wait for a FUSE session from one of its own threads",
        )
    }

    fn join_impl(&mut self) -> io::Result<()> {
        let Some(guard) = self.guard.take() else {
            return Ok(());
        };
        guard
            .join()
            .map_err(|_panic: Box<dyn std::any::Any + Send>| {
                io::Error::new(
                    io::ErrorKind::Other,
                    "filesystem background thread panicked",
                )
            })?
    }
}

impl Drop for BackgroundSession {
    fn drop(&mut self) {
        // Unmount and wait for the session to end, so that Filesystem::destroy
        // has run by the time drop returns (issues #239 and #411). Without the
        // join, the process could exit before the detached session thread got
        // around to calling destroy
        let Some(mount) = self.mount.take() else {
            // No mount to remove (Session::from_fd): nothing here can end the
            // session, so joining could block forever; leave the thread detached
            return;
        };
        if let Err(err) = mount.umount(self.last_unmount()) {
            // Still mounted, so the session is still running and joining would
            // block indefinitely
            warn!("Failed to unmount filesystem during drop: {err}");
            return;
        }
        if self.on_session_thread() {
            // Waiting here would wait on this very thread, so the session is left to
            // end once the callback returns
            warn!("BackgroundSession dropped on one of its own threads; not waiting for it");
            return;
        }
        // The connection can end asynchronously (e.g. auto_unmount), and some
        // unmount helpers cannot report failures. Wait boundedly, and if the
        // session lives on, detach rather than block indefinitely
        if !crate::mnt::connection_ended(&self.fuse_device, UNMOUNT_WAIT) {
            warn!("FUSE connection still alive after unmount; detaching session thread");
            return;
        }
        if let Err(err) = self.join_impl() {
            warn!("Session ended with an error during drop: {err}");
        }
    }
}

#[cfg(test)]
mod thread_test {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::*;

    /// Distinct closures have distinct types, so a mixed list needs boxing
    type Body = Box<dyn FnOnce() -> io::Result<()> + Send>;

    #[test]
    fn join_all_reports_the_first_error_after_joining_every_thread() {
        let done = Arc::new(AtomicUsize::new(0));
        let body = |result: io::Result<()>, delay: u64| -> Body {
            let done = done.clone();
            Box::new(move || {
                thread::sleep(Duration::from_millis(delay));
                done.fetch_add(1, Ordering::SeqCst);
                result
            })
        };
        let mut threads = spawn_named([
            ("a".to_string(), body(Err(io::Error::other("first")), 0)),
            ("b".to_string(), body(Err(io::Error::other("second")), 50)),
            ("c".to_string(), body(Ok(()), 0)),
        ])
        .unwrap();
        threads.push(thread::spawn(body(
            Err(io::Error::other("pre-spawned")),
            100,
        )));

        let err = join_all(threads).unwrap_err();
        assert_eq!(err.to_string(), "first");
        assert_eq!(
            done.load(Ordering::SeqCst),
            4,
            "every thread must be joined"
        );
    }

    #[test]
    fn join_all_reports_a_panic() {
        let threads = spawn_named([("p".to_string(), || -> io::Result<()> {
            panic!("deliberate panic from a test thread")
        })])
        .unwrap();
        let err = join_all(threads).unwrap_err();
        assert_eq!(err.to_string(), "event loop thread panicked");
    }

    #[test]
    fn spawn_named_names_the_threads() {
        let threads = spawn_named([("fuser-99".to_string(), || {
            if thread::current().name() == Some("fuser-99") {
                Ok(())
            } else {
                Err(io::Error::other("wrong thread name"))
            }
        })])
        .unwrap();
        join_all(threads).unwrap();
    }
}

// The abort test uses fusectl, which only exists on Linux; on other targets the
// whole module would be dead code
#[cfg(all(test, target_os = "linux"))]
mod test {
    use std::io::Write;
    use std::mem::ManuallyDrop;

    use super::*;
    use crate::Config;
    use crate::InitFlags;
    use crate::KernelConfig;
    use crate::Request;

    /// A filesystem that requests FUSE_ABORT_ERROR during init, so that after an
    /// abort the FUSE device fails reads with ECONNABORTED instead of ENODEV.
    struct AbortErrorFs;

    impl Filesystem for AbortErrorFs {
        fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
            // Ignore the error: on kernels without FUSE_ABORT_ERROR an abort
            // yields ENODEV, which ends the session cleanly anyway
            let _ = config.add_capabilities(InitFlags::FUSE_ABORT_ERROR);
            Ok(())
        }
    }

    /// Aborting the connection (via fusectl) with FUSE_ABORT_ERROR negotiated makes
    /// the FUSE device return ECONNABORTED. The session loop must treat that as a
    /// normal end of the session, so that umount_and_join() reports success rather
    /// than an error for an administratively aborted filesystem (issue #212).
    #[test]
    fn session_ends_cleanly_after_abort() {
        let Some(_fusectl) = Fusectl::ensure() else {
            eprintln!("skipping session_ends_cleanly_after_abort: fusectl not available");
            return;
        };
        // Leak the directory on failure: it may still be a (dead) mountpoint
        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        // The mount table lists the canonical path; resolve while it is a plain dir
        let mountpoint = tmp.path().canonicalize().unwrap();

        let session = Session::new(AbortErrorFs, &mountpoint, &Config::default()).unwrap();
        let bg = session.spawn().unwrap();

        // Wait until the handshake completed: the kernel forwards filesystem
        // requests only after the init reply was processed, so a completed
        // operation (the errno does not matter) proves the loop is past it
        let _ = std::fs::metadata(&mountpoint);

        let abort_path = fusectl_abort_path(&mountpoint).expect("fusectl is mounted");
        std::fs::OpenOptions::new()
            .write(true)
            .open(abort_path)
            .unwrap()
            .write_all(b"1")
            .unwrap();

        bg.umount_and_join()
            .expect("session must end cleanly after the connection was aborted");

        // Teardown intentionally leaves the dead mount in the mount table (the
        // same as libfuse); detach it so the tempdir can be removed
        detach(&mountpoint);
        ManuallyDrop::into_inner(tmp);
    }

    #[test]
    fn zero_threads_are_refused_before_mounting() {
        let config = Config {
            n_threads: Some(0),
            ..Config::default()
        };
        let err = validate_transport(&config).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "n_threads must be at least 1");
        let tmp = tempfile::tempdir().unwrap();
        let err = Session::new(AbortErrorFs, tmp.path(), &config)
            .err()
            .expect("n_threads == 0 must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
        assert!(!mounts.contains(tmp.path().to_str().unwrap()));
        let fd = OwnedFd::from(File::open("/dev/null").unwrap());
        let err = Session::from_fd(AbortErrorFs, fd, SessionACL::Owner, config)
            .err()
            .expect("n_threads == 0 must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    #[cfg(not(feature = "io-uring"))]
    fn io_uring_without_the_feature_is_refused() {
        let config = Config {
            io_uring: true,
            ..Config::default()
        };
        assert!(validate_transport(&Config::default()).is_ok());
        let err = validate_transport(&config).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(
            err.to_string(),
            "io_uring transport requires the io-uring cargo feature"
        );

        let tmp = tempfile::tempdir().unwrap();
        let err = Session::new(AbortErrorFs, tmp.path(), &config)
            .err()
            .expect("io_uring without the feature must be refused");
        assert_eq!(err.kind(), io::ErrorKind::Other);
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
        assert!(!mounts.contains(tmp.path().to_str().unwrap()));
        let fd = OwnedFd::from(File::open("/dev/null").unwrap());
        let err = Session::from_fd(AbortErrorFs, fd, SessionACL::Owner, config)
            .err()
            .expect("io_uring without the feature must be refused");
        assert_eq!(
            err.to_string(),
            "io_uring transport requires the io-uring cargo feature"
        );
    }

    /// A panic in init() must reach the caller with the filesystem unmounted. The
    /// handshake used to run inside the session loop, so with spawn() the caller was
    /// handed a live BackgroundSession while the kernel waited forever for an init
    /// reply that would never come, hanging every process that touched the mountpoint
    /// (issue #271). Running the handshake in Session::new() makes the panic unwind
    /// through it, unmounting on the way out.
    #[test]
    fn panic_in_init_leaves_nothing_mounted() {
        struct PanicInInit;
        impl Filesystem for PanicInInit {
            fn init(&mut self, _req: &Request, _config: &mut KernelConfig) -> io::Result<()> {
                panic!("deliberate panic from a test filesystem's init()");
            }
        }

        // Leak the directory on failure: it may still be a mountpoint nothing serves
        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        // The mount table lists the canonical path
        let mountpoint = tmp.path().canonicalize().unwrap();

        let session = std::panic::catch_unwind(|| {
            Session::new(PanicInInit, &mountpoint, &Config::default()).and_then(Session::spawn)
        });
        assert!(
            session.is_err(),
            "the panic must reach the caller, rather than a session thread it cannot see"
        );

        // Anything left mounted here has nothing serving it, so every access to the
        // mountpoint would block indefinitely
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
        assert!(
            !mounts
                .lines()
                .any(|line| line.split(' ').nth(1) == mountpoint.to_str()),
            "the filesystem must not be left mounted with nothing serving it:\n{mounts}"
        );
        ManuallyDrop::into_inner(tmp);
    }

    /// A rename is given an owner only when it creates an inode to own, which is a rename with
    /// `RENAME_WHITEOUT` and no other. Off an idmapped mount every request carries ids, so the
    /// flags have to decide this rather than the ids do.
    #[test]
    #[cfg(target_os = "linux")]
    fn rename_names_an_owner_only_for_a_whiteout() {
        use std::sync::Mutex as StdMutex;
        use std::time::Duration;
        use std::time::SystemTime;

        use crate::FileAttr;
        use crate::FileType;
        use crate::INodeNo;
        use crate::RenameFlags;

        /// Each rename's flags, and whether it was given an owner
        static SEEN: StdMutex<Vec<(RenameFlags, bool)>> = StdMutex::new(Vec::new());

        struct RenameFs;
        impl Filesystem for RenameFs {
            fn lookup(
                &self,
                _req: &Request,
                _parent: INodeNo,
                name: &std::ffi::OsStr,
                reply: crate::ReplyEntry,
            ) {
                if name == "src" {
                    reply.entry(
                        &Duration::from_secs(0),
                        &FileAttr {
                            ino: INodeNo(2),
                            size: 0,
                            blocks: 0,
                            atime: SystemTime::UNIX_EPOCH,
                            mtime: SystemTime::UNIX_EPOCH,
                            ctime: SystemTime::UNIX_EPOCH,
                            crtime: SystemTime::UNIX_EPOCH,
                            kind: FileType::RegularFile,
                            perm: 0o644,
                            nlink: 1,
                            uid: 0,
                            gid: 0,
                            rdev: 0,
                            blksize: 512,
                            flags: 0,
                        },
                        crate::Generation(0),
                    );
                } else {
                    reply.error(Errno::ENOENT);
                }
            }
            fn getattr(
                &self,
                _req: &Request,
                ino: INodeNo,
                _fh: Option<crate::FileHandle>,
                reply: crate::ReplyAttr,
            ) {
                reply.attr(
                    &Duration::from_secs(0),
                    &FileAttr {
                        ino,
                        size: 0,
                        blocks: 0,
                        atime: SystemTime::UNIX_EPOCH,
                        mtime: SystemTime::UNIX_EPOCH,
                        ctime: SystemTime::UNIX_EPOCH,
                        crtime: SystemTime::UNIX_EPOCH,
                        kind: FileType::Directory,
                        perm: 0o777,
                        nlink: 2,
                        uid: 0,
                        gid: 0,
                        rdev: 0,
                        blksize: 512,
                        flags: 0,
                    },
                );
            }
            fn rename(
                &self,
                _req: &Request,
                _parent: INodeNo,
                _name: &std::ffi::OsStr,
                _newparent: INodeNo,
                _newname: &std::ffi::OsStr,
                flags: RenameFlags,
                owner: Option<crate::Owner>,
                reply: crate::ReplyEmpty,
            ) {
                SEEN.lock().unwrap().push((flags, owner.is_some()));
                reply.ok();
            }
        }

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let bg = Session::new(RenameFs, &mountpoint, &Config::default())
            .unwrap()
            .spawn()
            .unwrap();

        use std::os::unix::ffi::OsStringExt;
        let src =
            std::ffi::CString::new(mountpoint.join("src").into_os_string().into_vec()).unwrap();
        let dst =
            std::ffi::CString::new(mountpoint.join("dst").into_os_string().into_vec()).unwrap();
        for flags in [0, libc::RENAME_WHITEOUT] {
            unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    libc::AT_FDCWD,
                    src.as_ptr(),
                    libc::AT_FDCWD,
                    dst.as_ptr(),
                    flags,
                )
            };
        }

        let seen = std::mem::take(&mut *SEEN.lock().unwrap());
        drop(bg);
        ManuallyDrop::into_inner(tmp);

        // This mount is not idmapped, so the header carries ids for both of these
        assert_eq!(
            seen,
            vec![
                (RenameFlags::empty(), false),
                (RenameFlags::RENAME_WHITEOUT, true),
            ],
            "an owner belongs to the rename that creates an inode, and to no other"
        );
    }

    /// An idmapped mount has no caller ids to report. Pinned against a real kernel, since
    /// what it sends is its rule rather than fuser's: nothing reports a caller, and the
    /// requests that create an inode name its owner instead - the caller's ids mapped through
    /// the mount, which are not the caller's.
    #[test]
    #[cfg(target_os = "linux")]
    fn idmap_withholds_caller_ids_and_names_the_owner() {
        use std::sync::atomic::AtomicBool;
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use std::time::SystemTime;

        use crate::FileAttr;
        use crate::FileType;
        use crate::INodeNo;
        use crate::MountOption;

        struct IdmapFs {
            negotiated: Arc<AtomicBool>,
            /// Whether `getattr` was given the caller's uid at all
            getattr_had_uid: Arc<Mutex<Option<bool>>>,
            mkdir_owner: Arc<Mutex<Option<crate::Owner>>>,
            /// Whether the request that names an owner also reported a caller
            mkdir_had_uid: Arc<Mutex<Option<bool>>>,
        }

        impl Filesystem for IdmapFs {
            fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
                let accepted = config
                    .add_capabilities(crate::InitFlags::FUSE_ALLOW_IDMAP)
                    .is_ok();
                self.negotiated.store(accepted, Ordering::SeqCst);
                Ok(())
            }
            /// Answered so that creating a name gets as far as mkdir: the kernel looks it up
            /// first, and a default ENOSYS there would end the operation before it
            fn lookup(
                &self,
                _req: &Request,
                _parent: INodeNo,
                _name: &std::ffi::OsStr,
                reply: crate::ReplyEntry,
            ) {
                reply.error(crate::Errno::ENOENT);
            }
            fn getattr(
                &self,
                req: &Request,
                ino: INodeNo,
                _fh: Option<crate::FileHandle>,
                reply: crate::ReplyAttr,
            ) {
                *self.getattr_had_uid.lock() = Some(req.uid().is_some());
                reply.attr(
                    &Duration::from_secs(0),
                    &FileAttr {
                        ino,
                        size: 0,
                        blocks: 0,
                        atime: SystemTime::UNIX_EPOCH,
                        mtime: SystemTime::UNIX_EPOCH,
                        ctime: SystemTime::UNIX_EPOCH,
                        crtime: SystemTime::UNIX_EPOCH,
                        kind: FileType::Directory,
                        perm: 0o777,
                        nlink: 2,
                        uid: 0,
                        gid: 0,
                        rdev: 0,
                        blksize: 512,
                        flags: 0,
                    },
                );
            }
            fn mkdir(
                &self,
                _req: &Request,
                _parent: INodeNo,
                _name: &std::ffi::OsStr,
                _mode: u32,
                _umask: u32,
                owner: crate::Owner,
                reply: crate::ReplyEntry,
            ) {
                *self.mkdir_had_uid.lock() = Some(_req.uid().is_some());
                *self.mkdir_owner.lock() = Some(owner);
                // Nothing is created; the owner is the whole point here
                reply.error(crate::Errno::ENOSPC);
            }
        }

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let negotiated = Arc::new(AtomicBool::new(false));
        let getattr_had_uid = Arc::new(Mutex::new(None));
        let mkdir_owner = Arc::new(Mutex::new(None));
        let mkdir_had_uid = Arc::new(Mutex::new(None));

        // Both are what the capability requires: without default_permissions the kernel
        // refuses the connection, and without allow_other fuser refuses the capability
        let mut config = Config::default();
        config.mount_options.push(MountOption::DefaultPermissions);
        config.acl = crate::SessionACL::All;

        let session = match Session::new(
            IdmapFs {
                negotiated: negotiated.clone(),
                getattr_had_uid: getattr_had_uid.clone(),
                mkdir_owner: mkdir_owner.clone(),
                mkdir_had_uid: mkdir_had_uid.clone(),
            },
            &mountpoint,
            &config,
        ) {
            Ok(session) => session,
            Err(error) => {
                // allow_other needs either root or user_allow_other in /etc/fuse.conf
                eprintln!("skipping idmap: cannot mount with allow_other: {error}");
                ManuallyDrop::into_inner(tmp);
                return;
            }
        };
        // FUSE_ALLOW_IDMAP arrived in ABI 7.41; an older kernel never offers it
        let supported = session.proto_version.is_some_and(|v| v >= Version(7, 41));
        let bg = session.spawn().unwrap();

        let _ = std::fs::metadata(&mountpoint);
        let _ = std::fs::create_dir(mountpoint.join("newdir"));

        let getattr_had_uid = getattr_had_uid.lock().take();
        let mkdir_owner = mkdir_owner.lock().take();
        let mkdir_had_uid = mkdir_had_uid.lock().take();
        let negotiated = negotiated.load(Ordering::SeqCst);
        drop(bg);
        ManuallyDrop::into_inner(tmp);

        if !supported {
            eprintln!("skipping idmap: the kernel's FUSE protocol predates 7.41");
            return;
        }
        assert!(
            negotiated,
            "a mount with default_permissions and allow_other must be allowed the capability"
        );
        assert_eq!(
            getattr_had_uid,
            Some(false),
            "a request that creates nothing must arrive with the caller's ids withheld"
        );
        assert_eq!(
            mkdir_owner,
            Some(crate::Owner {
                uid: nix::unistd::geteuid().as_raw(),
                gid: nix::unistd::getegid().as_raw(),
            }),
            "a request that creates an inode must name the owner it should get"
        );
        // The header carries ids on this request, but they are the owner mapped through the
        // mount rather than the caller's. Reporting them as the caller would let an idmapping
        // that lands on uid 0 pass for root
        assert_eq!(
            mkdir_had_uid,
            Some(false),
            "the mapped owner must not be reported as the caller's id"
        );
    }

    /// statx(2) must reach Filesystem::statx(), and the creation time it carries - which no
    /// other request can express on Linux - must arrive intact. Also pins the one field the
    /// wire format carries but the kernel drops, so that a kernel change shows up here.
    #[test]
    #[cfg(target_os = "linux")]
    fn statx_reports_btime() {
        use std::os::unix::ffi::OsStringExt;
        use std::time::Duration;
        use std::time::SystemTime;

        use crate::FileAttr;
        use crate::FileType;
        use crate::INodeNo;
        use crate::ReplyStatx;
        use crate::StatxAttr;
        use crate::StatxAttributes;
        use crate::StatxMask;

        const FILE_INO: INodeNo = INodeNo(2);
        /// Distinctive enough that reading it out of the wrong field would show
        const BTIME_SECS: u64 = 1_000_000_000;

        struct StatxFs {
            asked: Arc<Mutex<Option<StatxMask>>>,
        }

        impl StatxFs {
            fn attr(ino: INodeNo, kind: FileType) -> FileAttr {
                FileAttr {
                    ino,
                    size: 4096,
                    blocks: 8,
                    atime: SystemTime::UNIX_EPOCH,
                    mtime: SystemTime::UNIX_EPOCH,
                    ctime: SystemTime::UNIX_EPOCH,
                    crtime: SystemTime::UNIX_EPOCH,
                    kind,
                    perm: if kind == FileType::Directory {
                        0o755
                    } else {
                        0o644
                    },
                    nlink: 1,
                    uid: 0,
                    gid: 0,
                    rdev: 0,
                    blksize: 512,
                    flags: 0,
                }
            }
        }

        impl Filesystem for StatxFs {
            fn lookup(
                &self,
                _req: &Request,
                _parent: INodeNo,
                _name: &std::ffi::OsStr,
                reply: crate::ReplyEntry,
            ) {
                reply.entry(
                    &Duration::from_secs(0),
                    &Self::attr(FILE_INO, FileType::RegularFile),
                    crate::Generation(0),
                );
            }
            fn getattr(
                &self,
                _req: &Request,
                ino: INodeNo,
                _fh: Option<crate::FileHandle>,
                reply: crate::ReplyAttr,
            ) {
                let kind = if ino == FILE_INO {
                    FileType::RegularFile
                } else {
                    FileType::Directory
                };
                reply.attr(&Duration::from_secs(0), &Self::attr(ino, kind));
            }
            fn statx(
                &self,
                _req: &Request,
                ino: INodeNo,
                _fh: Option<crate::FileHandle>,
                _flags: u32,
                mask: StatxMask,
                reply: ReplyStatx,
            ) {
                *self.asked.lock() = Some(mask);
                let kind = if ino == FILE_INO {
                    FileType::RegularFile
                } else {
                    FileType::Directory
                };
                reply.statx(
                    &Duration::from_secs(0),
                    &StatxAttr {
                        btime: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(BTIME_SECS)),
                        attributes: StatxAttributes::IMMUTABLE | StatxAttributes::APPEND,
                        attributes_mask: StatxAttributes::IMMUTABLE
                            | StatxAttributes::APPEND
                            | StatxAttributes::NODUMP,
                        ..Self::attr(ino, kind).into()
                    },
                );
            }
        }

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let asked = Arc::new(Mutex::new(None));
        let session = Session::new(
            StatxFs {
                asked: asked.clone(),
            },
            &mountpoint,
            &Config::default(),
        )
        .unwrap();
        // FUSE_STATX arrived in ABI 7.39. An older kernel answers statx(2) out of
        // FUSE_GETATTR without ever asking, so there is nothing to assert against
        let supported = session
            .proto_version
            .is_some_and(|v| v >= crate::ll::fuse_abi::FUSE_STATX_VERSION);
        let bg = session.spawn().unwrap();
        if !supported {
            eprintln!("skipping statx: the kernel's FUSE protocol predates 7.39");
            bg.umount_and_join().unwrap();
            ManuallyDrop::into_inner(tmp);
            return;
        }

        let mut buf: libc::statx = unsafe { std::mem::zeroed() };
        let path =
            std::ffi::CString::new(mountpoint.join("file").into_os_string().into_vec()).unwrap();
        let rc = unsafe {
            libc::statx(
                libc::AT_FDCWD,
                path.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
                libc::STATX_BASIC_STATS | libc::STATX_BTIME,
                &mut buf,
            )
        };
        let err = std::io::Error::last_os_error();

        let asked = asked.lock().take();
        drop(bg);
        ManuallyDrop::into_inner(tmp);

        assert_eq!(rc, 0, "statx(2) must be answered: {err}");
        assert!(
            asked.is_some(),
            "statx(2) must reach Filesystem::statx rather than falling back to getattr"
        );
        assert_eq!(
            buf.stx_btime.tv_sec as u64, BTIME_SECS,
            "the creation time must survive the round trip"
        );
        assert_ne!(
            buf.stx_mask & libc::STATX_BTIME,
            0,
            "the reply must mark the creation time as filled in"
        );
        assert_eq!(
            buf.stx_size, 4096,
            "the fields stat(2) also carries must still be right"
        );
        eprintln!(
            "DIAG stx_attributes={:#x} stx_attributes_mask={:#x} stx_mask={:#x} btime={}",
            buf.stx_attributes, buf.stx_attributes_mask, buf.stx_mask, buf.stx_btime.tv_sec
        ); // The kernel does not pass `attributes` on to the caller: fuse_do_statx() copies the
        // mask, btime and basic stats out of the reply and ignores this field, so the
        // immutable and append-only bits set above go nowhere. Asserted so that this stops
        // being true loudly rather than silently, since the wire format has carried the field
        // since 7.39 and only the kernel's use of it is missing
        assert_eq!(
            buf.stx_attributes, 0,
            "STATX_ATTR_* from a FUSE filesystem is dropped by the kernel; if this now \
             arrives, StatxAttr::attributes and the CHANGELOG need their caveats removed"
        );
    }

    /// An O_TMPFILE open must reach Filesystem::tmpfile() with the mode and flags it was
    /// made with, and hand back a working descriptor. The kernel takes ENOSYS from this as
    /// permanent, so a filesystem that does implement it has one chance to say so.
    ///
    /// Naming the file afterwards is the other half of what it is for, and reaches
    /// Filesystem::link() with the inode tmpfile() replied with.
    #[test]
    fn tmpfile_open_and_link() {
        use std::os::fd::AsRawFd;
        use std::time::Duration;
        use std::time::SystemTime;

        use crate::FileAttr;
        use crate::FileType;
        use crate::FopenFlags;
        use crate::Generation;
        use crate::INodeNo;
        use crate::ReplyCreate;

        const TMPFILE_INO: INodeNo = INodeNo(2);

        struct TmpFileFs {
            seen: Arc<Mutex<Option<(u32, i32)>>>,
            linked: Arc<Mutex<Option<INodeNo>>>,
        }
        impl TmpFileFs {
            fn attr(ino: INodeNo, kind: FileType, perm: u16) -> FileAttr {
                let now = SystemTime::now();
                FileAttr {
                    ino,
                    size: 0,
                    blocks: 0,
                    atime: now,
                    mtime: now,
                    ctime: now,
                    crtime: now,
                    kind,
                    perm,
                    nlink: if kind == FileType::Directory { 2 } else { 0 },
                    uid: geteuid().as_raw(),
                    gid: 0,
                    rdev: 0,
                    blksize: 4096,
                    flags: 0,
                }
            }
        }
        impl Filesystem for TmpFileFs {
            fn lookup(
                &self,
                _req: &Request,
                _parent: INodeNo,
                _name: &std::ffi::OsStr,
                reply: crate::ReplyEntry,
            ) {
                // The name the link below creates must not exist yet
                reply.error(Errno::ENOENT);
            }
            fn link(
                &self,
                _req: &Request,
                ino: INodeNo,
                _newparent: INodeNo,
                _newname: &std::ffi::OsStr,
                reply: crate::ReplyEntry,
            ) {
                *self.linked.lock() = Some(ino);
                reply.entry(
                    &Duration::from_secs(0),
                    &Self::attr(ino, FileType::RegularFile, 0o600),
                    Generation(0),
                );
            }
            fn getattr(
                &self,
                _req: &Request,
                ino: INodeNo,
                _fh: Option<crate::FileHandle>,
                reply: crate::ReplyAttr,
            ) {
                let attr = if ino == TMPFILE_INO {
                    Self::attr(ino, FileType::RegularFile, 0o600)
                } else {
                    Self::attr(ino, FileType::Directory, 0o755)
                };
                reply.attr(&Duration::from_secs(0), &attr);
            }
            fn tmpfile(
                &self,
                _req: &Request,
                _parent: INodeNo,
                mode: u32,
                _umask: u32,
                flags: i32,
                _kill_suid_gid: bool,
                _owner: crate::Owner,
                reply: ReplyCreate,
            ) {
                *self.seen.lock() = Some((mode, flags));
                reply.created(
                    &Duration::from_secs(0),
                    &Self::attr(TMPFILE_INO, FileType::RegularFile, 0o600),
                    Generation(0),
                    crate::FileHandle(1),
                    FopenFlags::empty(),
                );
            }
        }

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let seen = Arc::new(Mutex::new(None));
        let linked = Arc::new(Mutex::new(None));
        let session = Session::new(
            TmpFileFs {
                seen: seen.clone(),
                linked: linked.clone(),
            },
            &mountpoint,
            &Config::default(),
        )
        .unwrap();
        // FUSE_TMPFILE arrived in ABI 7.37, and a kernel without it has no tmpfile inode
        // operation at all, so it answers O_TMPFILE itself without asking the filesystem
        // anything. fuser supports back to 7.6, so that is not a failure of this change
        let supported = session.proto_version.is_some_and(|v| v >= Version(7, 37));
        let bg = session.spawn().unwrap();
        if !supported {
            eprintln!("skipping tmpfile_open: the kernel's FUSE protocol predates 7.37");
            bg.umount_and_join().unwrap();
            ManuallyDrop::into_inner(tmp);
            return;
        }

        let opened = nix::fcntl::open(
            &mountpoint,
            nix::fcntl::OFlag::O_TMPFILE | nix::fcntl::OFlag::O_RDWR,
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        );
        // Give the anonymous file a name, which is what it exists to allow. Going through
        // /proc/self/fd rather than AT_EMPTY_PATH, which would need CAP_DAC_READ_SEARCH
        let named = opened.as_ref().map_err(|err| *err).and_then(|fd| {
            let by_fd = format!("/proc/self/fd/{}", fd.as_raw_fd());
            nix::unistd::linkat(
                nix::fcntl::AT_FDCWD,
                by_fd.as_str(),
                nix::fcntl::AT_FDCWD,
                mountpoint.join("named.txt").as_path(),
                nix::fcntl::AtFlags::AT_SYMLINK_FOLLOW,
            )
        });

        let seen = seen.lock().take();
        let linked = linked.lock().take();
        let opened = opened.map(drop);
        drop(bg);
        ManuallyDrop::into_inner(tmp);

        opened.expect("the descriptor the filesystem replied with must reach the caller");
        named.expect("linking the anonymous file must reach the filesystem");
        assert_eq!(
            linked,
            Some(TMPFILE_INO),
            "the link must name the inode tmpfile() replied with"
        );
        let (mode, flags) = seen.expect("O_TMPFILE must reach Filesystem::tmpfile");
        // The kernel insists on S_IFREG for these, and applies the umask itself
        assert_eq!(mode & libc::S_IFMT, libc::S_IFREG);
        assert_eq!(
            flags & libc::O_TMPFILE,
            libc::O_TMPFILE,
            "flags {flags:#x} must carry O_TMPFILE"
        );
    }

    /// The kernel fills a request's uid, gid and pid from the task that caused it, for
    /// every operation that goes through fuse_simple_request(). Every access decision
    /// fuser makes rests on that - SessionACL, and which operations are exempt from it
    /// because the kernel issues them with no caller - so it is worth pinning down rather
    /// than assuming. `FUSE_ARGS()` zero-initializes, so a header fuser had merely copied
    /// from there would carry uid 0 and pid 0.
    #[test]
    fn requests_carry_the_calling_task() {
        /// The caller's uid, absent on an idmapped mount, and the calling thread's id
        type Caller = (Option<u32>, u32);

        struct CallerFs {
            seen: Arc<Mutex<Option<Caller>>>,
        }
        impl Filesystem for CallerFs {
            fn getattr(
                &self,
                req: &Request,
                _ino: crate::INodeNo,
                _fh: Option<crate::FileHandle>,
                reply: crate::ReplyAttr,
            ) {
                *self.seen.lock() = Some((req.uid(), req.pid()));
                reply.error(Errno::ENOSYS);
            }
        }

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let seen = Arc::new(Mutex::new(None));
        let bg = Session::new(
            CallerFs { seen: seen.clone() },
            &mountpoint,
            &Config::default(),
        )
        .unwrap()
        .spawn()
        .unwrap();

        // Any operation will do; this one is answered from the mountpoint's root inode
        let _ = std::fs::metadata(&mountpoint);
        let seen = seen.lock().take();
        drop(bg);
        ManuallyDrop::into_inner(tmp);

        let (uid, pid) = seen.expect("the filesystem must have been asked for the root inode");
        assert_eq!(
            uid,
            Some(geteuid().as_raw()),
            "the request must carry the caller's uid, this mount not being idmapped"
        );
        // Discriminating even when the test runs as root, where the uid above is 0 either
        // way. The kernel takes this from task_pid(current), so it is the id of the thread
        // that made the call rather than of the process
        assert_eq!(
            pid,
            nix::unistd::gettid().as_raw() as u32,
            "the request must carry the calling thread's id"
        );
    }

    /// A request blocked in the filesystem is interrupted by a signal, which the kernel
    /// reports as FUSE_INTERRUPT. It is sent with uid 0, and reaches the filesystem though
    /// the session only allows its owner. The first time it is answered with `EAGAIN`, and
    /// passed on again a little later; the second time it is acted on by replying `EINTR` to
    /// the blocked request, the interrupt itself getting no reply.
    #[test]
    fn interrupt_reaches_the_filesystem() {
        check_interrupt_reaches_the_filesystem(&Config::default());
    }

    /// `interrupt_reaches_the_filesystem` over the transport that `config` asks for
    pub(super) fn check_interrupt_reaches_the_filesystem(config: &Config) {
        use std::collections::HashMap;
        use std::sync::atomic::AtomicU32;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        use crate::ReplyAttr;
        use crate::RequestId;

        struct InterruptFs {
            /// Replies of requests that were left unanswered
            pending: Arc<Mutex<HashMap<RequestId, ReplyAttr>>>,
            calls: Arc<AtomicUsize>,
            /// Thread id of the process making the request that is held
            caller: Arc<AtomicU32>,
        }
        impl Filesystem for InterruptFs {
            fn getattr(
                &self,
                req: &Request,
                _ino: crate::INodeNo,
                _fh: Option<crate::FileHandle>,
                reply: ReplyAttr,
            ) {
                // Only the thread the test signals is held; the mount's own lookups are not
                if req.pid() == self.caller.load(Ordering::SeqCst) {
                    self.pending.lock().insert(req.unique(), reply);
                } else {
                    reply.error(Errno::EIO);
                }
            }

            fn interrupt(&self, _req: &Request, unique: RequestId) -> Result<(), Errno> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(Errno::EAGAIN);
                }
                let Some(reply) = self.pending.lock().remove(&unique) else {
                    return Err(Errno::EAGAIN);
                };
                reply.error(Errno::EINTR);
                Ok(())
            }
        }

        extern "C" fn on_signal(_: libc::c_int) {}

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let caller_tid = Arc::new(AtomicU32::new(0));
        let session = Session::new(
            InterruptFs {
                pending: pending.clone(),
                calls: calls.clone(),
                caller: caller_tid.clone(),
            },
            &mountpoint,
            config,
        )
        .unwrap();
        assert_eq!(session.io_uring_rings() > 0, config.io_uring);
        let bg = session.spawn().unwrap();

        // A handled signal without SA_RESTART interrupts the wait for the reply
        // SAFETY: the handler does nothing, so it is async-signal-safe
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()),
                0
            );
        }

        let path = mountpoint.clone();
        let tid_slot = caller_tid.clone();
        let caller = std::thread::spawn(move || {
            // The test runner may have inherited the signal blocked
            // SAFETY: only changes this thread's signal mask
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGUSR1);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            }
            tid_slot.store(nix::unistd::gettid().as_raw() as u32, Ordering::SeqCst);
            std::fs::metadata(&path)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while pending.lock().is_empty() {
            assert!(
                !caller.is_finished() && std::time::Instant::now() < deadline,
                "the caller's getattr is held"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // SAFETY: plain syscall, signalling a thread of this process
        let rc = unsafe {
            libc::syscall(
                libc::SYS_tgkill,
                libc::getpid(),
                caller_tid.load(Ordering::SeqCst),
                libc::SIGUSR1,
            )
        };
        assert_eq!(rc, 0);

        while !caller.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Should the interrupt not be passed on again, so that the test fails rather than hangs
        for (_, reply) in pending.lock().drain() {
            reply.error(Errno::EIO);
        }
        let result = caller.join().unwrap();
        let calls = calls.load(Ordering::SeqCst);
        drop(bg);
        ManuallyDrop::into_inner(tmp);

        assert!(calls >= 2, "EAGAIN must have the interrupt passed on again");
        assert_eq!(
            result
                .expect_err("the request was interrupted")
                .raw_os_error(),
            Some(libc::EINTR)
        );
    }

    /// The kernel would send an interrupt answered `EAGAIN` again at once, ahead of every
    /// other request, so that the session thread reading it could do nothing else. fuser
    /// passes it on again itself instead, a little later each time: while the filesystem
    /// answers `EAGAIN`, as for a request that it has not recorded yet, the session's other
    /// thread goes on serving other requests, and the filesystem is not asked over and over
    #[test]
    fn an_interrupt_answered_eagain_holds_up_no_other_request() {
        use std::sync::atomic::AtomicBool;
        use std::sync::atomic::AtomicU32;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use std::time::Instant;

        use crate::RequestId;

        /// How long interrupts are answered `EAGAIN` for at least, so that they are passed on
        /// again several times
        const RECORDING: Duration = Duration::from_millis(300);
        /// How long they are at most, should the other request not be answered meanwhile, so
        /// that the test fails rather than hangs
        const GIVE_UP: Duration = Duration::from_secs(5);

        #[derive(Default)]
        struct Shared {
            /// Thread id of the process whose request is held
            caller: AtomicU32,
            /// That request is held, and its session thread with it
            holding: AtomicBool,
            /// Another request was answered, so that interrupts need no longer be answered
            /// `EAGAIN`
            other_answered: AtomicBool,
            interrupted: Mutex<bool>,
            wake: parking_lot::Condvar,
            /// When interrupt() was first called, and how often it has been
            first: Mutex<Option<Instant>>,
            calls: AtomicUsize,
        }
        struct SlowToRecordFs(Arc<Shared>);
        impl Filesystem for SlowToRecordFs {
            fn getattr(
                &self,
                req: &Request,
                _ino: crate::INodeNo,
                _fh: Option<crate::FileHandle>,
                reply: crate::ReplyAttr,
            ) {
                if req.pid() != self.0.caller.load(Ordering::SeqCst) {
                    reply.error(Errno::EIO);
                    return;
                }
                self.0.holding.store(true, Ordering::SeqCst);
                let mut interrupted = self.0.interrupted.lock();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !*interrupted
                    && !self
                        .0
                        .wake
                        .wait_until(&mut interrupted, deadline)
                        .timed_out()
                {}
                reply.error(if *interrupted {
                    Errno::EINTR
                } else {
                    Errno::ETIMEDOUT
                });
            }

            fn interrupt(&self, _req: &Request, _unique: RequestId) -> Result<(), Errno> {
                self.0.calls.fetch_add(1, Ordering::SeqCst);
                let first = *self.0.first.lock().get_or_insert_with(Instant::now);
                let recorded =
                    self.0.other_answered.load(Ordering::SeqCst) && first.elapsed() >= RECORDING;
                if !recorded && first.elapsed() < GIVE_UP {
                    return Err(Errno::EAGAIN);
                }
                *self.0.interrupted.lock() = true;
                self.0.wake.notify_all();
                Ok(())
            }
        }

        extern "C" fn on_signal(_: libc::c_int) {}

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let config = Config {
            n_threads: Some(2),
            ..Config::default()
        };
        let fs = Arc::new(Shared::default());
        let bg = Session::new(SlowToRecordFs(fs.clone()), &mountpoint, &config)
            .unwrap()
            .spawn()
            .unwrap();

        // A handled signal without SA_RESTART interrupts the wait for the reply
        // SAFETY: the handler does nothing, so it is async-signal-safe
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut action.sa_mask);
            assert_eq!(
                libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()),
                0
            );
        }
        let (tid_sender, tid) = std::sync::mpsc::channel();
        let caller = std::thread::spawn({
            let path = mountpoint.clone();
            let fs = fs.clone();
            move || {
                // SAFETY: only changes this thread's signal mask
                unsafe {
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut set);
                    libc::sigaddset(&mut set, libc::SIGUSR2);
                    libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                }
                // Known before it asks, so that its request is the one held
                let tid = nix::unistd::gettid().as_raw() as u32;
                fs.caller.store(tid, Ordering::SeqCst);
                tid_sender.send(tid).unwrap();
                std::fs::metadata(&path)
            }
        });
        let caller_tid = tid.recv().unwrap();
        while !fs.holding.load(Ordering::SeqCst) && !caller.is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            fs.holding.load(Ordering::SeqCst),
            "the caller's getattr is held"
        );
        // SAFETY: plain syscall, signalling a thread of this process
        let rc =
            unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), caller_tid, libc::SIGUSR2) };
        assert_eq!(rc, 0);
        // Its getattr gives up after a while
        while fs.calls.load(Ordering::SeqCst) == 0 && !caller.is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            fs.calls.load(Ordering::SeqCst) > 0,
            "the interrupt reached the filesystem"
        );

        // Another request, while the interrupt is answered EAGAIN, as it is until then
        let other = std::fs::metadata(&mountpoint);
        let taken_meanwhile = *fs.interrupted.lock();
        fs.other_answered.store(true, Ordering::SeqCst);

        let result = caller.join().unwrap();
        let calls = fs.calls.load(Ordering::SeqCst);
        drop(bg);
        ManuallyDrop::into_inner(tmp);

        assert_eq!(other.unwrap_err().raw_os_error(), Some(libc::EIO));
        assert!(
            !taken_meanwhile,
            "another request was answered only once the interrupt was no longer answered EAGAIN"
        );
        assert_eq!(
            result
                .expect_err("the request was interrupted")
                .raw_os_error(),
            Some(libc::EINTR)
        );
        assert!(calls < 20, "interrupt() was called {calls} times");
    }

    /// Dropping a BackgroundSession must unmount the filesystem and wait for the
    /// session to end, so that Filesystem::destroy has run when drop returns.
    #[test]
    fn drop_waits_for_destroy() {
        struct DestroyFs {
            destroyed: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Filesystem for DestroyFs {
            fn destroy(&self) {
                // Give drop a chance to return early: without the join, drop
                // consistently wins this race and the assertion below fails
                std::thread::sleep(std::time::Duration::from_millis(200));
                self.destroyed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let destroyed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fs = DestroyFs {
            destroyed: destroyed.clone(),
        };
        let bg = Session::new(fs, tmp.path(), &Config::default())
            .unwrap()
            .spawn()
            .unwrap();
        drop(bg);
        assert!(
            destroyed.load(std::sync::atomic::Ordering::SeqCst),
            "destroy() must have been called by the time drop returns"
        );
        ManuallyDrop::into_inner(tmp);
    }

    /// An unmount must not fail merely because the filesystem is still in use. The
    /// Mount is consumed by the unmount attempt, so a caller that gets EBUSY has
    /// nothing left to retry with and the filesystem is left mounted (issue #686).
    #[test]
    fn umount_succeeds_while_filesystem_is_busy() {
        use std::time::SystemTime;

        use crate::FileAttr;
        use crate::FileHandle;
        use crate::FileType;
        use crate::INodeNo;
        use crate::ReplyAttr;

        /// Serves getattr, which is all that opening the mount root needs
        struct RootDirFs;
        impl Filesystem for RootDirFs {
            fn getattr(
                &self,
                _req: &Request,
                ino: INodeNo,
                _fh: Option<FileHandle>,
                reply: ReplyAttr,
            ) {
                let now = SystemTime::now();
                reply.attr(
                    &std::time::Duration::from_secs(1),
                    &FileAttr {
                        ino,
                        size: 0,
                        blocks: 0,
                        atime: now,
                        mtime: now,
                        ctime: now,
                        crtime: now,
                        kind: FileType::Directory,
                        perm: 0o755,
                        nlink: 2,
                        uid: 0,
                        gid: 0,
                        rdev: 0,
                        blksize: 4096,
                        flags: 0,
                    },
                );
            }
        }

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let mut session = Session::new(RootDirFs, &mountpoint, &Config::default()).unwrap();
        let mut unmounter = session.unmount_callable();
        let runner = std::thread::spawn(move || session.run());
        // The kernel forwards requests only after the init reply was processed, so a
        // completed operation proves the session loop is past the handshake
        let _ = std::fs::metadata(&mountpoint);

        // An open handle on the mount root makes an eager unmount fail with EBUSY
        let busy = std::fs::File::open(&mountpoint).unwrap();
        unmounter
            .unmount()
            .expect("unmount must not fail while the filesystem is in use");

        // Releasing the handle lets the lazily detached filesystem go away, ending
        // the session
        drop(busy);
        runner.join().unwrap().unwrap();
        ManuallyDrop::into_inner(tmp);
    }

    /// The filesystem is still destroyed exactly once and unmounted
    #[test]
    fn panic_in_callback_ends_the_session() {
        struct PanicFs(Arc<std::sync::atomic::AtomicUsize>);
        impl Filesystem for PanicFs {
            fn getattr(
                &self,
                _req: &Request,
                _ino: crate::INodeNo,
                _fh: Option<crate::FileHandle>,
                _reply: crate::ReplyAttr,
            ) {
                panic!("deliberate panic from a test filesystem's getattr()");
            }
            fn destroy(&self) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let destroyed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let session =
            Session::new(PanicFs(destroyed.clone()), &mountpoint, &Config::default()).unwrap();
        let runner = std::thread::spawn(move || session.run());
        // The dropped reply answers with EIO, so this returns once the panic has happened
        assert!(std::fs::metadata(&mountpoint).is_err());

        let err = runner.join().unwrap().unwrap_err();
        assert_eq!(err.to_string(), "event loop thread panicked");
        assert_eq!(destroyed.load(std::sync::atomic::Ordering::SeqCst), 1);
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
        assert!(
            !mounts
                .lines()
                .any(|l| l.split(' ').nth(1) == mountpoint.to_str())
        );
        ManuallyDrop::into_inner(tmp);
    }

    /// A root with one 5000-byte file whose `read` answers through `ReplyData::fill`
    struct FillFs {
        foreign: bool,
        panic: bool,
        destroyed: Arc<std::sync::atomic::AtomicUsize>,
    }

    const FILL_FILE_LEN: usize = 5000;

    fn fill_byte(offset: usize) -> u8 {
        (offset % 251) as u8
    }

    impl FillFs {
        fn attr(ino: crate::INodeNo) -> crate::FileAttr {
            let (kind, size, perm) = match ino.0 {
                2 => (crate::FileType::RegularFile, FILL_FILE_LEN as u64, 0o644),
                _ => (crate::FileType::Directory, 0, 0o755),
            };
            crate::FileAttr {
                ino,
                size,
                blocks: size.div_ceil(512),
                atime: std::time::SystemTime::UNIX_EPOCH,
                mtime: std::time::SystemTime::UNIX_EPOCH,
                ctime: std::time::SystemTime::UNIX_EPOCH,
                crtime: std::time::SystemTime::UNIX_EPOCH,
                kind,
                perm,
                nlink: 1,
                uid: geteuid().as_raw(),
                gid: 0,
                rdev: 0,
                blksize: 4096,
                flags: 0,
            }
        }
    }

    impl Filesystem for FillFs {
        fn destroy(&self) {
            self.destroyed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn lookup(
            &self,
            _req: &Request,
            _parent: crate::INodeNo,
            name: &std::ffi::OsStr,
            reply: crate::ReplyEntry,
        ) {
            if name == "data.bin" {
                reply.entry(
                    &std::time::Duration::ZERO,
                    &Self::attr(crate::INodeNo(2)),
                    crate::Generation(0),
                );
            } else {
                reply.error(Errno::ENOENT);
            }
        }
        fn getattr(
            &self,
            _req: &Request,
            ino: crate::INodeNo,
            _fh: Option<crate::FileHandle>,
            reply: crate::ReplyAttr,
        ) {
            reply.attr(&std::time::Duration::ZERO, &Self::attr(ino));
        }
        /// Direct I/O without flush, so a `read(2)` is exactly one READ and `close(2)` sends
        /// nothing synchronous: once the panicking session's only thread is gone, any further
        /// request (the synchronous READ after a failed readahead, the FLUSH on close) would
        /// block the reader until the connection is aborted
        fn open(
            &self,
            _req: &Request,
            _ino: crate::INodeNo,
            _flags: crate::OpenFlags,
            _kill_suid_gid: bool,
            reply: crate::ReplyOpen,
        ) {
            reply.opened(
                crate::FileHandle(0),
                crate::FopenFlags::FOPEN_DIRECT_IO | crate::FopenFlags::FOPEN_NOFLUSH,
            );
        }
        fn read(
            &self,
            _req: &Request,
            _ino: crate::INodeNo,
            _fh: crate::FileHandle,
            offset: u64,
            size: u32,
            _flags: crate::OpenFlags,
            _lock_owner: Option<crate::LockOwner>,
            reply: crate::ReplyData,
        ) {
            let panic = self.panic;
            let answer = move |buf: &mut [u8]| -> Result<usize, Errno> {
                if panic {
                    panic!("deliberate panic from a test filesystem's fill closure");
                }
                assert_eq!(buf.len(), size as usize);
                let start = (offset as usize).min(FILL_FILE_LEN);
                let end = start.saturating_add(size as usize).min(FILL_FILE_LEN);
                for (i, b) in buf[..end - start].iter_mut().enumerate() {
                    *b = fill_byte(start + i);
                }
                Ok(end - start)
            };
            if self.foreign {
                std::thread::spawn(move || reply.fill(size as usize, answer));
            } else {
                reply.fill(size as usize, answer);
            }
        }
    }

    /// A filesystem of one file, `data`, a view of a backing file whose reads are answered
    /// with `ReplyData::read_from`, or with `data()` from a `pread` copy; every open asks for
    /// zero-copy, which the reply drops unless the queue has it
    pub(super) struct ReadFromFs {
        pub(super) backing: Arc<std::fs::File>,
        pub(super) len: u64,
        pub(super) reply_data: bool,
        /// Reads that arrived zero-copied, and all reads
        pub(super) zero_copied: Arc<std::sync::atomic::AtomicUsize>,
        pub(super) reads: Arc<std::sync::atomic::AtomicUsize>,
    }

    /// Bytes of `ReadFromFs`'s backing file: a page multiple plus a partial page, so reads
    /// run into the end of the file at every alignment
    pub(super) const READ_FROM_LEN: usize = (1 << 20) + 4097;

    impl ReadFromFs {
        pub(super) fn new(reply_data: bool) -> (Self, Vec<u8>) {
            let mut x = 0x9e37_79b9_7f4a_7c15u64;
            let content: Vec<u8> = (0..READ_FROM_LEN)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            let mut backing = tempfile::tempfile().unwrap();
            backing.write_all(&content).unwrap();
            let fs = Self {
                backing: Arc::new(backing),
                len: READ_FROM_LEN as u64,
                reply_data,
                zero_copied: Arc::default(),
                reads: Arc::default(),
            };
            (fs, content)
        }

        fn attr(&self, ino: crate::INodeNo) -> crate::FileAttr {
            let (kind, size, perm) = match ino.0 {
                2 => (crate::FileType::RegularFile, self.len, 0o444),
                _ => (crate::FileType::Directory, 0, 0o755),
            };
            crate::FileAttr {
                ino,
                size,
                blocks: size.div_ceil(512),
                atime: std::time::SystemTime::UNIX_EPOCH,
                mtime: std::time::SystemTime::UNIX_EPOCH,
                ctime: std::time::SystemTime::UNIX_EPOCH,
                crtime: std::time::SystemTime::UNIX_EPOCH,
                kind,
                perm,
                nlink: 1,
                uid: geteuid().as_raw(),
                gid: 0,
                rdev: 0,
                blksize: 4096,
                flags: 0,
            }
        }
    }

    impl Filesystem for ReadFromFs {
        fn lookup(
            &self,
            _req: &Request,
            _parent: crate::INodeNo,
            name: &std::ffi::OsStr,
            reply: crate::ReplyEntry,
        ) {
            if name == "data" {
                let ttl = std::time::Duration::ZERO;
                reply.entry(&ttl, &self.attr(crate::INodeNo(2)), crate::Generation(0));
            } else {
                reply.error(Errno::ENOENT);
            }
        }
        fn getattr(
            &self,
            _req: &Request,
            ino: crate::INodeNo,
            _fh: Option<crate::FileHandle>,
            reply: crate::ReplyAttr,
        ) {
            reply.attr(&std::time::Duration::ZERO, &self.attr(ino));
        }
        fn open(
            &self,
            _req: &Request,
            _ino: crate::INodeNo,
            _flags: crate::OpenFlags,
            _kill_suid_gid: bool,
            reply: crate::ReplyOpen,
        ) {
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            let flags = crate::FopenFlags::FOPEN_IO_URING_ZERO_COPY;
            #[cfg(not(all(feature = "io-uring", target_os = "linux")))]
            let flags = crate::FopenFlags::empty();
            reply.opened(crate::FileHandle(0), flags);
        }
        fn read(
            &self,
            _req: &Request,
            _ino: crate::INodeNo,
            _fh: crate::FileHandle,
            offset: u64,
            size: u32,
            _flags: crate::OpenFlags,
            _lock_owner: Option<crate::LockOwner>,
            reply: crate::ReplyData,
        ) {
            use std::sync::atomic::Ordering;
            self.reads.fetch_add(1, Ordering::SeqCst);
            if reply.is_zero_copy() {
                self.zero_copied.fetch_add(1, Ordering::SeqCst);
            }
            if self.reply_data {
                let mut buf = vec![0; size as usize];
                let n =
                    std::os::unix::fs::FileExt::read_at(&*self.backing, &mut buf, offset).unwrap();
                reply.data(&buf[..n]);
            } else {
                // More than the READ's size: capped on every transport
                reply.read_from(Arc::clone(&self.backing), offset, u32::MAX);
            }
        }
    }

    /// Reads `data` under `mountpoint` buffered, with `O_DIRECT` into a page-aligned and an
    /// unaligned buffer, and through `mmap`, at aligned and unaligned offsets and past its end,
    /// and checks every byte against `content`
    pub(super) fn check_read_from(mountpoint: &Path, content: &[u8]) {
        use std::os::unix::fs::FileExt;
        use std::os::unix::fs::OpenOptionsExt;
        let path = mountpoint.join("data");
        assert_eq!(std::fs::read(&path).unwrap(), content, "buffered");
        let len = content.len();
        let at = |file: &std::fs::File, buf: &mut [u8], offset: usize, what: &str| {
            let n = file.read_at(buf, offset as u64).unwrap();
            let want = &content[offset.min(len)..(offset + buf.len()).min(len)];
            assert_eq!(&buf[..n], want, "{what} at {offset} for {}", buf.len());
        };
        let buffered = std::fs::File::open(&path).unwrap();
        let direct = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(&path)
            .unwrap();
        // A page-aligned buffer, as O_DIRECT readers usually have, and one off by 3 bytes
        let map_len = 300_000usize.next_multiple_of(4096) + 4096;
        // SAFETY: a fresh anonymous mapping aliases nothing.
        let scratch = unsafe {
            nix::sys::mman::mmap_anonymous(
                None,
                std::num::NonZeroUsize::new(map_len).unwrap(),
                nix::sys::mman::ProtFlags::PROT_READ | nix::sys::mman::ProtFlags::PROT_WRITE,
                nix::sys::mman::MapFlags::MAP_PRIVATE,
            )
        }
        .unwrap();
        for (offset, size) in [
            (0, 4096),
            (4096, 131072),
            (1, 4095),
            (4095, 4097),
            (12345, 300_000),
            (len - 1, 1),
            (len - 100, 4096),
            (len, 4096),
            (len + 8192, 10),
        ] {
            let mut buf = vec![0xEE; size];
            at(&buffered, &mut buf, offset, "buffered");
            for skew in [0usize, 3] {
                // SAFETY: inside the mapping, which nothing else references.
                let buf = unsafe {
                    std::slice::from_raw_parts_mut(scratch.as_ptr().cast::<u8>().add(skew), size)
                };
                buf.fill(0xEE);
                at(&direct, buf, offset, &format!("O_DIRECT skew {skew}"));
            }
        }
        // SAFETY: unmapped once, with no reference into it left.
        unsafe { nix::sys::mman::munmap(scratch, map_len).unwrap() };
        // SAFETY: a private read-only mapping of the file, read through a slice of exactly its
        // length while it stays mapped.
        unsafe {
            let map = nix::sys::mman::mmap(
                None,
                std::num::NonZeroUsize::new(len).unwrap(),
                nix::sys::mman::ProtFlags::PROT_READ,
                nix::sys::mman::MapFlags::MAP_SHARED,
                &buffered,
                0,
            )
            .unwrap();
            let mapped = std::slice::from_raw_parts(map.as_ptr().cast::<u8>(), len);
            assert!(mapped == content, "mmap");
            nix::sys::mman::munmap(map, len).unwrap();
        }
    }

    /// `read_from` over `/dev/fuse` is a `pread` into the reply, by every reader
    #[test]
    fn read_from_serves_reads_over_dev_fuse() {
        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let (fs, content) = ReadFromFs::new(false);
        let zero_copied = fs.zero_copied.clone();
        let session = Session::new(fs, &mountpoint, &Config::default()).unwrap();
        assert_eq!(session.io_uring_mode(), crate::IoUringMode::Off);
        let bg = session.spawn().unwrap();
        check_read_from(&mountpoint, &content);
        bg.umount_and_join().unwrap();
        assert_eq!(zero_copied.load(std::sync::atomic::Ordering::SeqCst), 0);
        ManuallyDrop::into_inner(tmp);
    }

    /// A filesystem of one writable file, `data`, a view of a backing file: reads with
    /// `read_from`, writes with `pwrite`, and zero-copied writes either with
    /// `ZeroCopyWrite::write_to` (`write_to`) or left to the default `write_zero_copy`, which
    /// bounces them to `write`. Every open asks for zero-copy
    pub(super) struct WriteFs {
        pub(super) backing: Arc<std::fs::File>,
        pub(super) write_to: bool,
        /// What `zero_copy_writes` answers
        pub(super) zero_copy_writes: bool,
        /// `write` calls, and zero-copied WRITEs (`write_zero_copy` calls)
        pub(super) writes: Arc<std::sync::atomic::AtomicUsize>,
        pub(super) zero_copied: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl WriteFs {
        pub(super) fn new(write_to: bool) -> Self {
            let backing = tempfile::tempfile().unwrap();
            backing.set_len(READ_FROM_LEN as u64).unwrap();
            Self {
                backing: Arc::new(backing),
                write_to,
                zero_copy_writes: true,
                writes: Arc::default(),
                zero_copied: Arc::default(),
            }
        }

        fn attr(&self, ino: crate::INodeNo) -> crate::FileAttr {
            let size = self.backing.metadata().unwrap().len();
            let (kind, size, perm) = match ino.0 {
                2 => (crate::FileType::RegularFile, size, 0o644),
                _ => (crate::FileType::Directory, 0, 0o755),
            };
            crate::FileAttr {
                ino,
                size,
                blocks: size.div_ceil(512),
                atime: std::time::SystemTime::UNIX_EPOCH,
                mtime: std::time::SystemTime::UNIX_EPOCH,
                ctime: std::time::SystemTime::UNIX_EPOCH,
                crtime: std::time::SystemTime::UNIX_EPOCH,
                kind,
                perm,
                nlink: 1,
                uid: geteuid().as_raw(),
                gid: 0,
                rdev: 0,
                blksize: 4096,
                flags: 0,
            }
        }
    }

    impl Filesystem for WriteFs {
        fn zero_copy_writes(&self) -> bool {
            self.zero_copy_writes
        }
        fn lookup(
            &self,
            _req: &Request,
            _parent: crate::INodeNo,
            name: &std::ffi::OsStr,
            reply: crate::ReplyEntry,
        ) {
            if name == "data" {
                let ttl = std::time::Duration::ZERO;
                reply.entry(&ttl, &self.attr(crate::INodeNo(2)), crate::Generation(0));
            } else {
                reply.error(Errno::ENOENT);
            }
        }
        fn getattr(
            &self,
            _req: &Request,
            ino: crate::INodeNo,
            _fh: Option<crate::FileHandle>,
            reply: crate::ReplyAttr,
        ) {
            reply.attr(&std::time::Duration::ZERO, &self.attr(ino));
        }
        fn open(
            &self,
            _req: &Request,
            _ino: crate::INodeNo,
            _flags: crate::OpenFlags,
            _kill_suid_gid: bool,
            reply: crate::ReplyOpen,
        ) {
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            let flags = crate::FopenFlags::FOPEN_IO_URING_ZERO_COPY;
            #[cfg(not(all(feature = "io-uring", target_os = "linux")))]
            let flags = crate::FopenFlags::empty();
            reply.opened(crate::FileHandle(0), flags);
        }
        fn read(
            &self,
            _req: &Request,
            _ino: crate::INodeNo,
            _fh: crate::FileHandle,
            offset: u64,
            size: u32,
            _flags: crate::OpenFlags,
            _lock_owner: Option<crate::LockOwner>,
            reply: crate::ReplyData,
        ) {
            reply.read_from(Arc::clone(&self.backing), offset, size);
        }
        fn write(
            &self,
            _req: &Request,
            _ino: crate::INodeNo,
            _fh: crate::FileHandle,
            offset: u64,
            data: &[u8],
            _write_flags: crate::WriteFlags,
            _flags: crate::OpenFlags,
            _lock_owner: Option<crate::LockOwner>,
            reply: crate::ReplyWrite,
        ) {
            self.writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match std::os::unix::fs::FileExt::write_all_at(&*self.backing, data, offset) {
                Ok(()) => reply.written(data.len() as u32),
                Err(err) => reply.error(Errno::from(err)),
            }
        }
        fn write_zero_copy(
            &self,
            _req: &Request,
            _ino: crate::INodeNo,
            _fh: crate::FileHandle,
            offset: u64,
            data: crate::ZeroCopyWrite,
            _write_flags: crate::WriteFlags,
            _flags: crate::OpenFlags,
            _lock_owner: Option<crate::LockOwner>,
            reply: crate::ReplyWrite,
        ) {
            self.zero_copied
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.write_to {
                data.write_to(Arc::clone(&self.backing), offset, reply);
            } else {
                // What the default does
                data.copy_to_write(reply);
            }
        }
    }

    /// Writes `data` under `mountpoint` buffered at unaligned offsets, with `O_DIRECT` from a
    /// page-aligned and an unaligned buffer, and through a shared `mmap`, then reads the whole
    /// file back through the mount and from `backing`, and checks both against what was written
    pub(super) fn check_writes(mountpoint: &Path, backing: &std::fs::File) {
        use std::os::unix::fs::FileExt;
        use std::os::unix::fs::OpenOptionsExt;
        let path = mountpoint.join("data");
        let len = READ_FROM_LEN;
        let mut want = vec![0u8; len];
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut fill = |buf: &mut [u8]| {
            for b in buf {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = x as u8;
            }
        };
        let buffered = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        for (offset, size) in [
            (0, 1),
            (1, 4095),
            (4095, 4097),
            (12345, 300_000),
            (len - 3, 3),
        ] {
            let mut buf = vec![0; size];
            fill(&mut buf);
            buffered.write_all_at(&buf, offset as u64).unwrap();
            want[offset..offset + size].copy_from_slice(&buf);
        }
        let direct = std::fs::File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_DIRECT)
            .open(&path)
            .unwrap();
        let map_len = 300_000usize.next_multiple_of(4096) + 4096;
        // SAFETY: a fresh anonymous mapping aliases nothing.
        let scratch = unsafe {
            nix::sys::mman::mmap_anonymous(
                None,
                std::num::NonZeroUsize::new(map_len).unwrap(),
                nix::sys::mman::ProtFlags::PROT_READ | nix::sys::mman::ProtFlags::PROT_WRITE,
                nix::sys::mman::MapFlags::MAP_PRIVATE,
            )
        }
        .unwrap();
        for (offset, size, skew) in [(4096, 131072, 0), (8191, 3, 3), (500_000, 300_000, 5)] {
            // SAFETY: inside the mapping, which nothing else references.
            let buf = unsafe {
                std::slice::from_raw_parts_mut(scratch.as_ptr().cast::<u8>().add(skew), size)
            };
            fill(buf);
            assert_eq!(
                direct.write_at(buf, offset as u64).unwrap(),
                size,
                "O_DIRECT at {offset}"
            );
            want[offset..offset + size].copy_from_slice(buf);
        }
        // SAFETY: unmapped once, with no reference into it left.
        unsafe { nix::sys::mman::munmap(scratch, map_len).unwrap() };
        // SAFETY: a shared mapping of the file, written through a slice of exactly its length
        // while it stays mapped, then synced and unmapped.
        unsafe {
            let map = nix::sys::mman::mmap(
                None,
                std::num::NonZeroUsize::new(len).unwrap(),
                nix::sys::mman::ProtFlags::PROT_READ | nix::sys::mman::ProtFlags::PROT_WRITE,
                nix::sys::mman::MapFlags::MAP_SHARED,
                &buffered,
                0,
            )
            .unwrap();
            let mapped = std::slice::from_raw_parts_mut(map.as_ptr().cast::<u8>(), len);
            for (offset, size) in [(1 << 20, 4096), (700_001, 9000)] {
                fill(&mut mapped[offset..offset + size]);
                want[offset..offset + size].copy_from_slice(&mapped[offset..offset + size]);
            }
            nix::sys::mman::msync(map, len, nix::sys::mman::MsFlags::MS_SYNC).unwrap();
            nix::sys::mman::munmap(map, len).unwrap();
        }
        buffered.sync_all().unwrap();
        drop((buffered, direct));
        let mut backed = vec![0u8; len];
        assert_eq!(backing.read_at(&mut backed, 0).unwrap(), len);
        assert!(
            backed == want,
            "the backing file differs from what was written"
        );
        assert!(std::fs::read(&path).unwrap() == want, "a read back differs");
    }

    /// Writes over `/dev/fuse` reach `write`, by every writer
    #[test]
    fn writes_reach_write_over_dev_fuse() {
        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let fs = WriteFs::new(true);
        let (backing, zero_copied) = (Arc::clone(&fs.backing), fs.zero_copied.clone());
        let session = Session::new(fs, &mountpoint, &Config::default()).unwrap();
        let bg = session.spawn().unwrap();
        check_writes(&mountpoint, &backing);
        bg.umount_and_join().unwrap();
        assert_eq!(zero_copied.load(std::sync::atomic::Ordering::SeqCst), 0);
        ManuallyDrop::into_inner(tmp);
    }

    #[test]
    fn fill_serves_reads() {
        use std::os::unix::fs::FileExt;

        for foreign in [false, true] {
            let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
            let mountpoint = tmp.path().canonicalize().unwrap();
            let fs = FillFs {
                foreign,
                panic: false,
                destroyed: Arc::default(),
            };
            let session = Session::new(fs, &mountpoint, &Config::default()).unwrap();
            let bg = session.spawn().unwrap();
            let path = mountpoint.join("data.bin");
            let data = std::fs::read(&path).unwrap();
            assert_eq!(data.len(), FILL_FILE_LEN, "foreign={foreign}");
            assert!(data.iter().enumerate().all(|(i, b)| *b == fill_byte(i)));
            let file = std::fs::File::open(&path).unwrap();
            let mut tail = [0u8; 64];
            let n = file.read_at(&mut tail, FILL_FILE_LEN as u64 - 10).unwrap();
            assert_eq!(n, 10, "foreign={foreign}");
            assert!(
                tail[..n]
                    .iter()
                    .enumerate()
                    .all(|(i, b)| *b == fill_byte(FILL_FILE_LEN - 10 + i))
            );
            drop(file);
            bg.umount_and_join().unwrap();
            ManuallyDrop::into_inner(tmp);
        }
    }

    #[test]
    fn panic_in_fill_answers_eio_and_ends_the_session() {
        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let destroyed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fs = FillFs {
            foreign: false,
            panic: true,
            destroyed: destroyed.clone(),
        };
        let session = Session::new(fs, &mountpoint, &Config::default()).unwrap();
        let runner = std::thread::spawn(move || session.run());
        let err = std::fs::read(mountpoint.join("data.bin")).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));

        let err = runner.join().unwrap().unwrap_err();
        assert_eq!(err.to_string(), THREAD_PANICKED);
        assert_eq!(destroyed.load(std::sync::atomic::Ordering::SeqCst), 1);
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
        assert!(
            !mounts
                .lines()
                .any(|l| l.split(' ').nth(1) == mountpoint.to_str())
        );
        ManuallyDrop::into_inner(tmp);
    }

    /// Mounts fusectl when root finds it missing and unmounts it when the last holder drops;
    /// the tests that abort a connection run concurrently on hosts that do not mount it
    pub(super) struct Fusectl;

    const FUSECTL: &str = "/sys/fs/fuse/connections";

    /// Live `Fusectl` values and whether one of them mounted fusectl
    static FUSECTL_HOLDERS: Mutex<(usize, bool)> = Mutex::new((0, false));

    impl Fusectl {
        pub(super) fn ensure() -> Option<Self> {
            let mut holders = FUSECTL_HOLDERS.lock();
            let mounted = std::fs::read_to_string("/proc/self/mounts")
                .is_ok_and(|m| m.lines().any(|l| l.split(' ').nth(1) == Some(FUSECTL)));
            if !mounted {
                if !geteuid().is_root() {
                    return None;
                }
                nix::mount::mount(
                    None::<&str>,
                    FUSECTL,
                    Some("fusectl"),
                    nix::mount::MsFlags::empty(),
                    None::<&str>,
                )
                .ok()?;
                holders.1 = true;
            }
            holders.0 += 1;
            Some(Self)
        }
    }

    impl Drop for Fusectl {
        fn drop(&mut self) {
            let mut holders = FUSECTL_HOLDERS.lock();
            holders.0 -= 1;
            if holders.0 == 0 && holders.1 {
                holders.1 = false;
                if let Err(err) = nix::mount::umount(FUSECTL) {
                    eprintln!("cannot unmount the fusectl the tests mounted: {err}");
                }
            }
        }
    }

    /// A filesystem holding its own BackgroundSession, which `getattr` ends as
    /// `in_getattr` says, and `destroy` drops if still held - both on the session's own
    /// threads
    struct SelfEndingFs {
        session: Arc<Mutex<Option<BackgroundSession>>>,
        in_getattr: Option<fn(BackgroundSession) -> io::Result<()>>,
        results: std::sync::mpsc::Sender<io::Result<()>>,
    }

    impl Filesystem for SelfEndingFs {
        fn getattr(
            &self,
            _req: &Request,
            ino: crate::INodeNo,
            _fh: Option<crate::FileHandle>,
            reply: crate::ReplyAttr,
        ) {
            if let Some(end) = self.in_getattr {
                if let Some(session) = self.session.lock().take() {
                    self.results.send(end(session)).unwrap();
                }
            }
            let now = std::time::SystemTime::now();
            reply.attr(
                &std::time::Duration::ZERO,
                &crate::FileAttr {
                    ino,
                    size: 0,
                    blocks: 0,
                    atime: now,
                    mtime: now,
                    ctime: now,
                    crtime: now,
                    kind: crate::FileType::Directory,
                    perm: 0o755,
                    nlink: 2,
                    uid: 0,
                    gid: 0,
                    rdev: 0,
                    blksize: 4096,
                    flags: 0,
                },
            );
        }

        fn destroy(&self) {
            // Whatever is still held is dropped here, on the session's own thread
            drop(self.session.lock().take());
            self.results.send(Ok(())).unwrap();
        }
    }

    /// What a SelfEndingFs reports: the result of ending itself in `getattr`, if it
    /// does, then that `destroy` ran
    struct SelfEnding {
        received: std::sync::mpsc::Receiver<io::Result<()>>,
        abort_path: Option<std::path::PathBuf>,
    }

    impl SelfEnding {
        /// The next report. A session that waits on itself never sends one, and leaves
        /// any request it is serving - possibly from this very process, which could then
        /// never exit - waiting with it, so the connection is aborted before failing
        fn next(&self, what: &str) -> io::Result<()> {
            match self.received.recv_timeout(SELF_ENDING_WAIT) {
                Ok(result) => result,
                Err(_) => {
                    if let Some(abort_path) = &self.abort_path {
                        let _ = std::fs::write(abort_path, "1");
                    }
                    panic!("{what}");
                }
            }
        }
    }

    /// Spawn a SelfEndingFs, handing it its own BackgroundSession
    fn spawn_self_ending(
        mountpoint: &Path,
        in_getattr: Option<fn(BackgroundSession) -> io::Result<()>>,
    ) -> SelfEnding {
        spawn_self_ending_with(mountpoint, in_getattr, &Config::default())
    }

    /// `spawn_self_ending` with a `config` of the caller's
    fn spawn_self_ending_with(
        mountpoint: &Path,
        in_getattr: Option<fn(BackgroundSession) -> io::Result<()>>,
        config: &Config,
    ) -> SelfEnding {
        let (results, received) = std::sync::mpsc::channel();
        let session = Arc::new(Mutex::new(None));
        let fs = SelfEndingFs {
            session: session.clone(),
            in_getattr,
            results,
        };
        let bg = Session::new(fs, mountpoint, config)
            .unwrap()
            .spawn()
            .unwrap();
        *session.lock() = Some(bg);
        SelfEnding {
            received,
            // Found while mounted: a lazily detached mount leaves the mount table
            abort_path: fusectl_abort_path(mountpoint),
        }
    }

    const SELF_ENDING_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

    fn stat_in_background(path: &Path) {
        let path = path.to_path_buf();
        std::thread::spawn(move || std::fs::metadata(path));
    }

    /// Dropping a BackgroundSession in `destroy`, which runs on the thread the drop
    /// would join, must neither panic on joining itself nor block
    #[test]
    fn drop_on_the_session_thread_does_not_join_itself() {
        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let session = spawn_self_ending(&mountpoint, None);
        let _ = std::fs::metadata(&mountpoint);

        // Ending the session from outside runs destroy, which drops the session
        let unmounted = ["fusermount3", "fusermount"].iter().any(|bin| {
            std::process::Command::new(bin)
                .arg("-u")
                .arg(&mountpoint)
                .status()
                .is_ok_and(|status| status.success())
        });
        if !unmounted {
            // No fusermount binary available; umount(2) requires root
            let path = std::ffi::CString::new(mountpoint.as_os_str().as_encoded_bytes()).unwrap();
            nix::mount::umount(path.as_c_str()).unwrap();
        }
        session
            .next("destroy must return after dropping its own session")
            .unwrap();
        ManuallyDrop::into_inner(tmp);
    }

    /// Unmounting and joining from a filesystem callback cannot wait for the session,
    /// which ends only once the callback returns, so it must report that rather than
    /// block or panic - and the unmount must still take effect
    #[test]
    fn umount_and_join_on_the_session_thread_reports_deadlock() {
        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let session = spawn_self_ending(&mountpoint, Some(BackgroundSession::umount_and_join));
        // Off this thread, so that a callback that never returns fails the test rather
        // than hanging it
        stat_in_background(&mountpoint);

        let err = session
            .next("umount_and_join must return promptly on the session's own thread")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Deadlock);
        // The unmount went ahead, so the session ends and destroy runs
        session
            .next("the session must end after unmounting itself")
            .unwrap();
        ManuallyDrop::into_inner(tmp);
    }

    /// The same from a callback on a ring thread, which starts before the session is spawned
    /// and so learns which session it serves from its handler
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    #[test]
    fn umount_and_join_on_a_ring_thread_reports_deadlock() {
        let uring = std::fs::read_to_string("/sys/module/fuse/parameters/enable_uring");
        if uring.map(|v| v.trim() != "Y").unwrap_or(true) {
            eprintln!("skipping umount_and_join_on_a_ring_thread_reports_deadlock: no io_uring");
            return;
        }
        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let config = Config {
            io_uring: true,
            ..Config::default()
        };
        let session = spawn_self_ending_with(
            &mountpoint,
            Some(BackgroundSession::umount_and_join),
            &config,
        );
        stat_in_background(&mountpoint);

        let err = session
            .next("umount_and_join must return promptly on a ring thread")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Deadlock);
        session
            .next("the session must end after unmounting itself")
            .unwrap();
        ManuallyDrop::into_inner(tmp);
    }

    /// Dropping a BackgroundSession in a callback must not wait for the session either
    #[test]
    fn drop_in_a_callback_does_not_wait() {
        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let session = spawn_self_ending(
            &mountpoint,
            Some(|session| {
                drop(session);
                Ok(())
            }),
        );
        let started = std::time::Instant::now();
        stat_in_background(&mountpoint);
        session.next("the callback must return").unwrap();
        // Waiting for the connection to end would take the full UNMOUNT_WAIT, since the
        // request the callback is serving keeps the filesystem in use
        assert!(
            started.elapsed() < UNMOUNT_WAIT,
            "drop in a callback waited {:?}",
            started.elapsed()
        );
        session
            .next("the session must end after the callback dropped it")
            .unwrap();
        ManuallyDrop::into_inner(tmp);
    }

    /// A lazy unmount succeeds while the filesystem is in use, but the session goes
    /// on until it no longer is, which may be never. umount_and_join must report
    /// that rather than wait for it
    #[test]
    fn umount_and_join_reports_a_filesystem_still_in_use() {
        use std::time::SystemTime;

        use crate::FileAttr;
        use crate::FileHandle;
        use crate::FileType;
        use crate::INodeNo;
        use crate::ReplyAttr;

        /// Serves getattr, which is all that opening the mount root needs
        struct RootDirFs {
            destroyed: std::sync::mpsc::Sender<()>,
        }
        impl Filesystem for RootDirFs {
            fn getattr(
                &self,
                _req: &Request,
                ino: INodeNo,
                _fh: Option<FileHandle>,
                reply: ReplyAttr,
            ) {
                let now = SystemTime::now();
                reply.attr(
                    &std::time::Duration::from_secs(1),
                    &FileAttr {
                        ino,
                        size: 0,
                        blocks: 0,
                        atime: now,
                        mtime: now,
                        ctime: now,
                        crtime: now,
                        kind: FileType::Directory,
                        perm: 0o755,
                        nlink: 2,
                        uid: 0,
                        gid: 0,
                        rdev: 0,
                        blksize: 4096,
                        flags: 0,
                    },
                );
            }

            fn destroy(&self) {
                let _ = self.destroyed.send(());
            }
        }

        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        let (destroyed, destroy_seen) = std::sync::mpsc::channel();
        let bg = Session::new(RootDirFs { destroyed }, &mountpoint, &Config::default())
            .unwrap()
            .spawn()
            .unwrap();
        // The kernel forwards requests only after the init reply was processed, so a
        // completed operation proves the session loop is past the handshake
        let _ = std::fs::metadata(&mountpoint);

        let busy = std::fs::File::open(&mountpoint).unwrap();
        // On another thread, so that waiting for the session fails the test rather
        // than hanging it
        let (result, returned) = std::sync::mpsc::channel();
        std::thread::spawn(move || result.send(bg.umount_and_join()));
        let Ok(result) = returned.recv_timeout(UNMOUNT_WAIT * 2) else {
            drop(busy);
            panic!("umount_and_join waited for a filesystem still in use");
        };
        let err = result.expect_err("a filesystem still in use must be reported");
        assert_eq!(err.raw_os_error(), Some(libc::EBUSY));

        // It was detached all the same, so releasing it ends the session
        drop(busy);
        destroy_seen
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the session must end once the filesystem is no longer in use");
        ManuallyDrop::into_inner(tmp);
    }

    /// Whether nothing is mounted at `mountpoint` any longer: it had no mount, or its mount
    /// is detached lazily, with `umount2` or, where that needs root, as it does for a mount
    /// that `fusermount3` made, with `fusermount3 -u -z`. A mountinfo that cannot be read
    /// counts as a mount still there
    pub(super) fn detach(mountpoint: &Path) -> bool {
        mounts_at(mountpoint).is_ok_and(|mounts| mounts.is_empty())
            || nix::mount::umount2(mountpoint, nix::mount::MntFlags::MNT_DETACH).is_ok()
            || ["fusermount3", "fusermount"].iter().any(|bin| {
                std::process::Command::new(bin)
                    .args(["-u", "-z"])
                    .arg(mountpoint)
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            })
    }

    /// The fusectl abort file for the FUSE mount at `mountpoint`: the connection
    /// directory is named after the mount's anonymous device number.
    pub(super) fn fusectl_abort_path(mountpoint: &Path) -> Option<std::path::PathBuf> {
        // Later entries are mounted on top of earlier ones, so the last one is the live mount
        let dev = mounts_at(mountpoint).ok()?.pop()?;
        let (major, minor) = dev.split_once(':')?;
        let (major, minor): (u64, u64) = (major.parse().ok()?, minor.parse().ok()?);
        // fusectl names the directory with the raw kernel-internal device number,
        // (major << 20) | minor: fuse_ctl_add_conn() prints fc->dev (= sb->s_dev) without
        // re-encoding it
        let device = (major << 20) | minor;
        let path = std::path::PathBuf::from(format!("/sys/fs/fuse/connections/{device}/abort"));
        path.exists().then_some(path)
    }

    /// The devices (`major:minor`) of the mounts at `mountpoint` in this process's mountinfo,
    /// in mount order
    pub(super) fn mounts_at(mountpoint: &Path) -> io::Result<Vec<String>> {
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")?;
        let mounts = mountinfo
            .lines()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let dev = fields.nth(2)?;
                let path = fields.nth(1)?;
                // mountinfo octal-escapes special characters; the tempdir paths have none
                (Path::new(path) == mountpoint).then(|| dev.to_string())
            })
            .collect();
        Ok(mounts)
    }

    /// As in libfuse, `destroy` finishes before FUSE_DESTROY is answered, since the kernel
    /// completes umount, and on fuseblk releases the device, once it has the reply. It runs
    /// once: ending the session afterwards does not call it again
    #[test]
    fn destroy_runs_before_the_destroy_reply_and_only_once() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;

        struct ReplyCheckingFs {
            kernel: UnixStream,
            calls: AtomicU64,
        }
        impl Filesystem for ReplyCheckingFs {
            fn destroy(&self) {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let mut byte = [0u8; 1];
                assert_eq!(
                    (&self.kernel).read(&mut byte).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock,
                    "FUSE_DESTROY was answered before destroy() ran"
                );
            }
        }

        let (kernel, device) = UnixStream::pair().unwrap();
        kernel.set_nonblocking(true).unwrap();
        let ch = Channel::new(Arc::new(DevFuse::new(File::from(OwnedFd::from(device)))));
        let se = SessionEventLoop {
            thread_name: "test".to_string(),
            in_flight: Arc::new(InFlight::new([ch.sender()])),
            index: 0,
            ch,
            filesystem: Arc::new(FilesystemHolder::new(ReplyCheckingFs {
                kernel: kernel.try_clone().unwrap(),
                calls: AtomicU64::new(0),
            })),
            allowed: SessionACL::All,
            session_owner: geteuid(),
            negotiated: InitFlags::empty(),
            kernel_capabilities: InitFlags::empty(),
            kernel_abi: None,
        };

        let unique: u64 = 4;
        let mut destroy = [0u8; 40];
        destroy[0..4].copy_from_slice(&40u32.to_ne_bytes());
        destroy[4..8].copy_from_slice(&(abi::fuse_opcode::FUSE_DESTROY as u32).to_ne_bytes());
        destroy[8..16].copy_from_slice(&unique.to_ne_bytes());
        (&kernel).write_all(&destroy).unwrap();
        se.event_loop().unwrap();

        let mut reply = [0u8; 16];
        kernel.set_nonblocking(false).unwrap();
        (&kernel).read_exact(&mut reply).unwrap();
        let error = i32::from_ne_bytes(reply[4..8].try_into().unwrap());
        let reply_unique = u64::from_ne_bytes(reply[8..16].try_into().unwrap());
        assert_eq!((error, reply_unique), (0, unique));

        // What run() does once the event loops have ended
        se.filesystem.destroy();
        let calls = &se.filesystem.fs.as_ref().unwrap().calls;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// A panic in `destroy` still answers FUSE_DESTROY, with EIO: otherwise umount, and the
    /// other workers waiting for it to finish, would wait forever
    #[test]
    fn destroy_reply_is_sent_when_destroy_panics() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;

        struct PanickingFs;
        impl Filesystem for PanickingFs {
            fn destroy(&self) {
                panic!("destroy failed");
            }
        }

        let (kernel, device) = UnixStream::pair().unwrap();
        // Without a reply this would wait forever, as umount would
        kernel
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let ch = Channel::new(Arc::new(DevFuse::new(File::from(OwnedFd::from(device)))));
        let se = SessionEventLoop {
            thread_name: "test".to_string(),
            in_flight: Arc::new(InFlight::new([ch.sender()])),
            index: 0,
            ch,
            filesystem: Arc::new(FilesystemHolder::new(PanickingFs)),
            allowed: SessionACL::All,
            session_owner: geteuid(),
            negotiated: InitFlags::empty(),
            kernel_capabilities: InitFlags::empty(),
            kernel_abi: None,
        };

        let unique: u64 = 4;
        let mut destroy = [0u8; 40];
        destroy[0..4].copy_from_slice(&40u32.to_ne_bytes());
        destroy[4..8].copy_from_slice(&(abi::fuse_opcode::FUSE_DESTROY as u32).to_ne_bytes());
        destroy[8..16].copy_from_slice(&unique.to_ne_bytes());
        (&kernel).write_all(&destroy).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| se.event_loop()));
        assert!(result.is_err(), "destroy() should have panicked");

        let mut reply = [0u8; 16];
        (&kernel).read_exact(&mut reply).unwrap();
        let error = i32::from_ne_bytes(reply[4..8].try_into().unwrap());
        let reply_unique = u64::from_ne_bytes(reply[8..16].try_into().unwrap());
        assert_eq!((error, reply_unique), (-libc::EIO, unique));
    }

    #[repr(C, align(8))]
    struct AlignedRequest([u8; 48]);

    /// A request with no body beyond `extra`, as the kernel would send it
    fn raw_request(opcode: abi::fuse_opcode, unique: u64, extra: &[u8]) -> AlignedRequest {
        let len = 40 + extra.len();
        let mut data = AlignedRequest([0; 48]);
        data.0[0..4].copy_from_slice(&(len as u32).to_ne_bytes());
        data.0[4..8].copy_from_slice(&(opcode as u32).to_ne_bytes());
        data.0[8..16].copy_from_slice(&unique.to_ne_bytes());
        data.0[16..24].copy_from_slice(&1u64.to_ne_bytes());
        data.0[40..len].copy_from_slice(extra);
        data
    }

    /// The methods an `OrderFs` ran, in order
    type Events = Arc<std::sync::Mutex<Vec<&'static str>>>;

    /// Records which methods ran, in order. `statfs` waits for `release_statfs` once it has
    /// recorded that it started
    struct OrderFs {
        events: Events,
        release_statfs: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl Filesystem for OrderFs {
        fn statfs(&self, _req: &Request, _ino: crate::INodeNo, reply: crate::ReplyStatfs) {
            self.events.lock().unwrap().push("statfs start");
            let _ = self
                .release_statfs
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10));
            self.events.lock().unwrap().push("statfs end");
            reply.error(Errno::ENOSYS);
        }
        fn forget(&self, _req: &Request, _ino: crate::INodeNo, _nlookup: u64) {
            self.events.lock().unwrap().push("forget");
        }
        fn destroy(&self) {
            self.events.lock().unwrap().push("destroy");
        }
    }

    fn order_fs_session() -> (
        Arc<SessionEventLoop<OrderFs>>,
        std::os::unix::net::UnixStream,
        Events,
        std::sync::mpsc::Sender<()>,
    ) {
        let (kernel, device) = std::os::unix::net::UnixStream::pair().unwrap();
        kernel
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (release, release_statfs) = std::sync::mpsc::channel();
        let ch = Channel::new(Arc::new(DevFuse::new(File::from(OwnedFd::from(device)))));
        let se = Arc::new(SessionEventLoop {
            thread_name: "test".to_string(),
            in_flight: Arc::new(InFlight::new([ch.sender()])),
            index: 0,
            ch,
            filesystem: Arc::new(FilesystemHolder::new(OrderFs {
                events: events.clone(),
                release_statfs: std::sync::Mutex::new(release_statfs),
            })),
            allowed: SessionACL::All,
            session_owner: geteuid(),
            negotiated: InitFlags::empty(),
            kernel_capabilities: InitFlags::empty(),
            kernel_abi: None,
        });
        (se, kernel, events, release)
    }

    /// What the kernel still sends after destroy() has been called is not dispatched:
    /// requests are answered EIO, and forgets, which take no reply, are dropped
    #[test]
    fn requests_after_destroy_are_not_dispatched() {
        use std::io::Read;

        let (se, kernel, events, _release) = order_fs_session();
        se.filesystem.destroy();

        let forget = raw_request(abi::fuse_opcode::FUSE_FORGET, 6, &1u64.to_ne_bytes());
        RequestWithSender::new(
            ReplySender::Channel(se.ch.sender()),
            &forget.0,
            se.negotiated,
        )
        .unwrap()
        .dispatch(&se);
        let statfs = raw_request(abi::fuse_opcode::FUSE_STATFS, 8, &[]);
        RequestWithSender::new(
            ReplySender::Channel(se.ch.sender()),
            &statfs.0[..40],
            se.negotiated,
        )
        .unwrap()
        .dispatch(&se);

        // The only reply is the statfs one: the forget got none
        let mut reply = [0u8; 16];
        (&kernel).read_exact(&mut reply).unwrap();
        let error = i32::from_ne_bytes(reply[4..8].try_into().unwrap());
        let reply_unique = u64::from_ne_bytes(reply[8..16].try_into().unwrap());
        assert_eq!((error, reply_unique), (-libc::EIO, 8));
        assert_eq!(*events.lock().unwrap(), vec!["destroy"]);
    }

    /// destroy() waits for a request another worker is still handling to return
    #[test]
    fn destroy_waits_for_requests_being_dispatched() {
        let (se, _kernel, events, release) = order_fs_session();
        let dispatcher = {
            let se = se.clone();
            std::thread::spawn(move || {
                let statfs = raw_request(abi::fuse_opcode::FUSE_STATFS, 4, &[]);
                RequestWithSender::new(
                    ReplySender::Channel(se.ch.sender()),
                    &statfs.0[..40],
                    se.negotiated,
                )
                .unwrap()
                .dispatch(&se);
            })
        };
        while events.lock().unwrap().is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let destroyer = {
            let se = se.clone();
            std::thread::spawn(move || se.filesystem.destroy())
        };

        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(
            *events.lock().unwrap(),
            vec!["statfs start"],
            "destroy() ran while statfs was still being handled"
        );
        release.send(()).unwrap();
        dispatcher.join().unwrap();
        destroyer.join().unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            vec!["statfs start", "statfs end", "destroy"]
        );
    }
}

/// Runtime tests of the io_uring transport against the kernel. They skip unless the fuse module
/// has `enable_uring=Y`, and are serialized because they inspect this process's threads and
/// captured log lines.
#[cfg(all(test, feature = "io-uring", target_os = "linux"))]
pub(crate) mod uring_test {
    use std::ffi::OsStr;
    use std::io::Read;
    use std::io::Write;
    use std::mem::ManuallyDrop;
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::Duration;
    use std::time::Instant;
    use std::time::SystemTime;

    use super::*;
    use crate::FileAttr;
    use crate::FileHandle;
    use crate::FileType;
    use crate::Generation;
    use crate::INodeNo;
    use crate::ReplyAttr;
    use crate::ReplyData;
    use crate::ReplyDirectory;
    use crate::ReplyEntry;
    use crate::ReplyWrite;
    use crate::ReplyXattr;
    use crate::ll::ResponseEmpty;
    use crate::uring::ring::RingIo;

    /// Records every log line with the writing thread's name; the ring tests hold `SERIAL`
    /// while they read it, so the ring lines they see are their own
    struct CaptureLogger;

    struct Line {
        thread: String,
        level: log::Level,
        text: String,
    }

    static LINES: Mutex<Vec<Line>> = Mutex::new(Vec::new());
    static SERIAL: Mutex<()> = Mutex::new(());

    impl log::Log for CaptureLogger {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            let text = format!("{}", record.args());
            let thread = thread::current().name().unwrap_or("?").to_string();
            if std::env::var_os("RUST_LOG").is_some() {
                eprintln!("[{} {thread} {}] {text}", record.level(), record.target());
            }
            LINES.lock().push(Line {
                thread,
                level: record.level(),
                text,
            });
        }
        fn flush(&self) {}
    }

    /// Serializes a ring test and starts it with an empty log. Any test that creates rings
    /// through `RingSet` takes it too, since these tests count `fuser-ring-` threads and read
    /// the whole process's log.
    pub(crate) fn serial() -> parking_lot::MutexGuard<'static, ()> {
        static LOGGER: CaptureLogger = CaptureLogger;
        let guard = SERIAL.lock();
        if log::set_logger(&LOGGER).is_ok() {
            log::set_max_level(log::LevelFilter::Debug);
        }
        LINES.lock().clear();
        guard
    }

    fn logged(level: log::Level, text: &str) -> Vec<String> {
        logged_by("", level, text)
    }

    /// Lines written by threads whose name starts with `thread`; a line without a ring-specific
    /// token is scoped this way, since the `/dev/fuse` session tests run alongside
    fn logged_by(thread: &str, level: log::Level, text: &str) -> Vec<String> {
        LINES
            .lock()
            .iter()
            .filter(|l| l.thread.starts_with(thread) && l.level == level && l.text.contains(text))
            .map(|l| l.text.clone())
            .collect()
    }

    /// Lines a thread other than the test's may still be about to write: waits for `n` of them
    fn wait_logged(level: log::Level, text: &str, n: usize) -> Vec<String> {
        wait_logged_by("", level, text, n)
    }

    fn wait_logged_by(thread: &str, level: log::Level, text: &str, n: usize) -> Vec<String> {
        wait_until(|| logged_by(thread, level, text).len() >= n);
        logged_by(thread, level, text)
    }

    fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            if Instant::now() > deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn session_log() -> String {
        LINES
            .lock()
            .iter()
            .filter(|l| l.thread.starts_with("fuser-"))
            .fold(String::new(), |mut log, l| {
                log += &format!("[{} {}] {}\n", l.level, l.thread, l.text);
                log
            })
    }

    fn uring_unavailable() -> Option<String> {
        match std::fs::read_to_string("/sys/module/fuse/parameters/enable_uring") {
            Ok(v) if v.trim() == "Y" => {}
            Ok(v) => return Some(format!("fuse.enable_uring is {}", v.trim())),
            Err(e) => return Some(format!("fuse.enable_uring unreadable: {e}")),
        }
        if !Path::new("/dev/fuse").exists() {
            return Some("/dev/fuse is missing".into());
        }
        if let Err(e) = RingIo::open(8, 16) {
            return Some(format!("io_uring_setup failed: {e}"));
        }
        None
    }

    fn thread_names() -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
            .map(|n| n.trim().to_string())
            .collect();
        names.sort();
        names
    }

    fn count_threads(prefix: &str) -> usize {
        thread_names()
            .iter()
            .filter(|n| n.starts_with(prefix))
            .count()
    }

    fn assert_threads(prefix: &str, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while count_threads(prefix) != n {
            assert!(
                Instant::now() < deadline,
                "expected {n} {prefix} threads, have {:?}",
                thread_names()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_ring_threads_gone(timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while count_threads("fuser-ring-") + count_threads("fuser-dev") > 0 {
            if Instant::now() > deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
        true
    }

    fn assert_not_mounted(mountpoint: &Path) {
        let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
        assert!(
            !mounts
                .lines()
                .any(|l| l.split(' ').nth(1) == mountpoint.to_str()),
            "{} is still mounted:\n{mounts}",
            mountpoint.display()
        );
    }

    fn ring_config() -> Config {
        Config {
            io_uring: true,
            ..Config::default()
        }
    }

    /// What a ring of `depth` entries per queue reserves with the default 16 MiB `max_write`,
    /// to tell this session's mapping apart from the ring unit tests' fake rings in the log:
    /// the headers, page aligned, then a payload buffer per entry, in either mode
    fn reserved_bytes(depth: usize) -> usize {
        let entries = usize::from(crate::uring::possible_cpus().unwrap()) * depth;
        (entries * crate::uring::mem::HEADER_STRIDE).next_multiple_of(page_size::get())
            + entries * MAX_WRITE_SIZE
    }

    /// Whether the running kernel has io_uring buffer pools (FUSE 7.46, Linux 7.3), which a
    /// ring session then uses by default
    fn kernel_has_bufpool() -> bool {
        let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
        let mut numbers = release
            .trim()
            .split(|c: char| !c.is_ascii_digit())
            .map(|n| n.parse::<u32>().unwrap());
        (numbers.next().unwrap(), numbers.next().unwrap()) >= (7, 3)
    }

    fn default_ring_mode() -> IoUringMode {
        if kernel_has_bufpool() {
            IoUringMode::Bufpool
        } else {
            IoUringMode::PerEntry
        }
    }

    const HELLO_INO: INodeNo = INodeNo(2);
    const HELLO: &[u8] = b"Hello World!\n";
    const BIG_INO: INodeNo = INodeNo(3);
    const BIG_LEN: usize = 4 << 20;
    const OTHER_INO: INodeNo = INodeNo(4);
    const OTHER: &[u8] = b"other\n";
    const XATTR: &[u8] = b"xattr value";

    fn big_byte(offset: usize) -> u8 {
        (offset % 251) as u8
    }

    /// A root with `hello.txt`, `other.txt` and a 4 MiB `big.bin`, attributes uncached so that
    /// every `stat` reaches it; the switches make it reply from elsewhere, or not at all
    #[derive(Default)]
    struct RingFs {
        /// `read` and `getattr` reply from a spawned thread that exits right after
        foreign: bool,
        /// How long `read` of `hello.txt` blocks the calling thread before returning
        park_hello: Duration,
        /// How long the spawned replier of `other.txt` waits before replying
        delay_other: Duration,
        /// The spawned replier of `other.txt` also waits for this, which `read` of
        /// `hello.txt` releases before it parks
        other_gate: Mutex<Option<mpsc::Receiver<()>>>,
        release_other: Option<mpsc::Sender<()>>,
        /// The replier of `other.txt` made its reply
        other_replied: Option<mpsc::Sender<Instant>>,
        /// Every `getattr` is kept here unanswered
        hold_getattr: Option<Arc<Mutex<Vec<ReplyAttr>>>>,
        /// With `hold_getattr`, only a `getattr` of this inode is kept; the rest are answered
        hold_getattr_of: Option<INodeNo>,
        /// `getattr` panics
        panic_getattr: bool,
        /// `read` answers with `ReplyData::fill` instead of `data`
        fill: bool,
        /// While set, `read` panics inside its `fill` closure, after touching the buffer
        panic_fill: Arc<AtomicBool>,
        /// How many times a `fill` closure of `read` ran
        fills: Arc<AtomicUsize>,
        /// `init` negotiates `FUSE_ABORT_ERROR`
        abort_error: bool,
        /// `init` fails with an error of this kind, which has no OS errno
        init_error: Option<io::ErrorKind>,
        /// `read` of `hello.txt` was dispatched
        hello_read: Option<mpsc::Sender<Instant>>,
        /// `read` of `other.txt` was dispatched
        other_read: Option<mpsc::Sender<Instant>>,
        /// `unlink` hands its reply to the test instead of answering
        unlink_reply: Option<mpsc::Sender<ReplyEmpty>>,
        destroyed: Arc<AtomicUsize>,
    }

    /// The name of every thread `RingFs` replies from, so log lines can be scoped to them
    const REPLIER: &str = "ringfs-replier";

    fn replier(reply: impl FnOnce() + Send + 'static) {
        thread::Builder::new()
            .name(REPLIER.to_string())
            .spawn(reply)
            .unwrap();
    }

    impl RingFs {
        fn attr(ino: INodeNo) -> FileAttr {
            let (kind, size, perm) = match ino {
                HELLO_INO => (FileType::RegularFile, HELLO.len() as u64, 0o644),
                BIG_INO => (FileType::RegularFile, BIG_LEN as u64, 0o644),
                OTHER_INO => (FileType::RegularFile, OTHER.len() as u64, 0o644),
                _ => (FileType::Directory, 0, 0o755),
            };
            FileAttr {
                ino,
                size,
                blocks: size.div_ceil(512),
                atime: SystemTime::UNIX_EPOCH,
                mtime: SystemTime::UNIX_EPOCH,
                ctime: SystemTime::UNIX_EPOCH,
                crtime: SystemTime::UNIX_EPOCH,
                kind,
                perm,
                nlink: 1,
                uid: geteuid().as_raw(),
                gid: 0,
                rdev: 0,
                blksize: 4096,
                flags: 0,
            }
        }

        fn ino_of(name: &OsStr) -> Option<INodeNo> {
            match name.as_bytes() {
                b"hello.txt" => Some(HELLO_INO),
                b"big.bin" => Some(BIG_INO),
                b"other.txt" => Some(OTHER_INO),
                _ => None,
            }
        }

        fn content(ino: INodeNo, offset: u64, size: u32) -> Vec<u8> {
            let bytes: Vec<u8> = match ino {
                HELLO_INO => HELLO.to_vec(),
                OTHER_INO => OTHER.to_vec(),
                BIG_INO => (0..BIG_LEN).map(big_byte).collect(),
                _ => Vec::new(),
            };
            let start = (offset as usize).min(bytes.len());
            let end = start.saturating_add(size as usize).min(bytes.len());
            bytes[start..end].to_vec()
        }
    }

    impl Filesystem for RingFs {
        fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
            if let Some(kind) = self.init_error {
                return Err(io::Error::new(kind, "deliberate init failure"));
            }
            if self.abort_error {
                let _ = config.add_capabilities(InitFlags::FUSE_ABORT_ERROR);
            }
            Ok(())
        }
        fn destroy(&self) {
            self.destroyed.fetch_add(1, Ordering::SeqCst);
        }
        fn lookup(&self, _req: &Request, _parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
            match Self::ino_of(name) {
                Some(ino) => reply.entry(&Duration::ZERO, &Self::attr(ino), Generation(0)),
                None => reply.error(Errno::ENOENT),
            }
        }
        fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
            if self.panic_getattr {
                panic!("deliberate panic from a test filesystem's getattr()");
            }
            if let Some(held) = &self.hold_getattr {
                if self.hold_getattr_of.is_none_or(|of| of == ino) {
                    held.lock().push(reply);
                    return;
                }
            }
            if self.foreign {
                thread::spawn(move || reply.attr(&Duration::ZERO, &Self::attr(ino)));
            } else {
                reply.attr(&Duration::ZERO, &Self::attr(ino));
            }
        }
        fn read(
            &self,
            _req: &Request,
            ino: INodeNo,
            _fh: FileHandle,
            offset: u64,
            size: u32,
            _flags: crate::OpenFlags,
            _lock_owner: Option<crate::LockOwner>,
            reply: ReplyData,
        ) {
            let data = Self::content(ino, offset, size);
            if ino == HELLO_INO {
                if let Some(tx) = &self.hello_read {
                    tx.send(Instant::now()).unwrap();
                }
                if let Some(tx) = &self.release_other {
                    tx.send(()).unwrap();
                }
                thread::sleep(self.park_hello);
            }
            if ino == OTHER_INO {
                if let Some(tx) = &self.other_read {
                    tx.send(Instant::now()).unwrap();
                }
                let delay = self.delay_other;
                let gate = self.other_gate.lock().take();
                let replied = self.other_replied.clone();
                thread::spawn(move || {
                    thread::sleep(delay);
                    if let Some(gate) = gate {
                        gate.recv().unwrap();
                    }
                    reply.data(&data);
                    if let Some(tx) = replied {
                        tx.send(Instant::now()).unwrap();
                    }
                });
            } else if self.panic_fill.load(Ordering::SeqCst) {
                let answer = |buf: &mut [u8]| -> Result<usize, Errno> {
                    buf.fill(0xAB);
                    panic!("deliberate panic from a test filesystem's fill closure");
                };
                if self.foreign {
                    replier(move || reply.fill(size as usize, answer));
                } else {
                    reply.fill(size as usize, answer);
                }
            } else if self.fill {
                // The buffer is the size asked for; the file may end before that
                let fills = self.fills.clone();
                let answer = move |buf: &mut [u8]| {
                    fills.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(buf.len(), size as usize);
                    buf[..data.len()].copy_from_slice(&data);
                    Ok(data.len())
                };
                if self.foreign {
                    replier(move || reply.fill(size as usize, answer));
                } else {
                    reply.fill(size as usize, answer);
                }
            } else if self.foreign {
                replier(move || reply.data(&data));
            } else {
                reply.data(&data);
            }
        }
        fn write(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _fh: FileHandle,
            _offset: u64,
            data: &[u8],
            _write_flags: crate::WriteFlags,
            _flags: crate::OpenFlags,
            _lock_owner: Option<crate::LockOwner>,
            reply: ReplyWrite,
        ) {
            reply.written(data.len() as u32);
        }
        fn readdir(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _fh: FileHandle,
            offset: u64,
            mut reply: ReplyDirectory,
        ) {
            let entries = [
                (INodeNo(1), FileType::Directory, "."),
                (INodeNo(1), FileType::Directory, ".."),
                (HELLO_INO, FileType::RegularFile, "hello.txt"),
                (BIG_INO, FileType::RegularFile, "big.bin"),
                (OTHER_INO, FileType::RegularFile, "other.txt"),
            ];
            for (i, (ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
                if reply.add(ino, i as u64 + 1, kind, name) {
                    break;
                }
            }
            reply.ok();
        }
        fn getxattr(
            &self,
            _req: &Request,
            _ino: INodeNo,
            name: &OsStr,
            size: u32,
            reply: ReplyXattr,
        ) {
            if name.as_bytes() != b"user.test" {
                return reply.error(Errno::ENODATA);
            }
            if size == 0 {
                reply.size(XATTR.len() as u32);
            } else {
                reply.data(XATTR);
            }
        }
        fn unlink(&self, _req: &Request, _parent: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
            match &self.unlink_reply {
                Some(tx) => tx.send(reply).unwrap(),
                None => reply.ok(),
            }
        }
        /// Never answered: the dropped reply must turn into EIO
        fn setattr(
            &self,
            _req: &Request,
            _ino: INodeNo,
            _mode: Option<u32>,
            _uid: Option<u32>,
            _gid: Option<u32>,
            _size: Option<u64>,
            _atime: Option<crate::TimeOrNow>,
            _mtime: Option<crate::TimeOrNow>,
            _ctime: Option<SystemTime>,
            _fh: Option<FileHandle>,
            _crtime: Option<SystemTime>,
            _chgtime: Option<SystemTime>,
            _bkuptime: Option<SystemTime>,
            _flags: Option<crate::BsdFileFlags>,
            _kill_suid_gid: bool,
            _reply: ReplyAttr,
        ) {
        }
    }

    struct Mounted {
        tmp: Option<tempfile::TempDir>,
        mountpoint: std::path::PathBuf,
    }

    impl Drop for Mounted {
        /// Only a failed test gets here with the directory still held: end the connection so
        /// no client stays blocked in the mount, and detach it. The directory goes too, also
        /// when it was unmounted already, as by the session dropped first; it stays only while
        /// a mount may still be on it
        fn drop(&mut self) {
            if let Some(tmp) = self.tmp.take() {
                if let Some(abort) = super::test::fusectl_abort_path(&self.mountpoint) {
                    let _ = std::fs::write(abort, b"1");
                }
                if !super::test::detach(&self.mountpoint) {
                    std::mem::forget(tmp);
                }
            }
        }
    }

    /// A failed test whose mount is gone already, as when its session was dropped first,
    /// still removes its directory: a directory with no mount counts as detached
    #[test]
    fn a_mount_directory_that_is_unmounted_already_is_removed() {
        let m = Mounted::new();
        let mountpoint = m.mountpoint.clone();
        assert_eq!(
            super::test::mounts_at(&mountpoint).unwrap(),
            Vec::<String>::new()
        );
        assert!(super::test::detach(&mountpoint), "nothing is mounted there");
        drop(m);
        assert!(
            !mountpoint.exists(),
            "{} was left behind",
            mountpoint.display()
        );
    }

    impl Mounted {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let mountpoint = tmp.path().canonicalize().unwrap();
            Self {
                tmp: Some(tmp),
                mountpoint,
            }
        }

        fn session(&self, fs: RingFs, config: &Config) -> Session<RingFs> {
            let started = Instant::now();
            let session = Session::new(fs, &self.mountpoint, config).unwrap();
            eprintln!("Session::new with io_uring took {:?}", started.elapsed());
            assert!(session.ring.is_some(), "the kernel offered the ring");
            assert!(session.negotiated.contains(InitFlags::FUSE_OVER_IO_URING));
            session
        }

        fn path(&self, name: &str) -> std::path::PathBuf {
            self.mountpoint.join(name)
        }

        fn finish(mut self) {
            assert!(
                wait_ring_threads_gone(Duration::from_secs(5)),
                "ring threads still running: {:?}",
                thread_names()
            );
            assert_not_mounted(&self.mountpoint);
            drop(self.tmp.take());
        }
    }

    /// Pools as deep as the queue with two buffers resident: many `O_DIRECT` reads and lookups
    /// at once from one CPU spread over that queue's pool, every byte of each read comes back
    /// as the file has it and every name is found, and once they end the queue's buffers past
    /// the first two hold no pages. Registered pools (`FUSER_TEST_REGISTER_BUFPOOL=1`) keep
    /// theirs
    #[test]
    fn a_deep_pool_with_two_resident_buffers_keeps_replies_whole_and_gives_the_rest_back() {
        use std::os::unix::fs::FileExt;
        use std::os::unix::fs::OpenOptionsExt;

        const DEPTH: u32 = 16;
        const READERS: usize = 16;
        const LOOKERS: usize = 4;
        const ROUNDS: usize = 64;
        const LEN: usize = 1 << 20;
        let _serial = serial();
        let name =
            "a_deep_pool_with_two_resident_buffers_keeps_replies_whole_and_gives_the_rest_back";
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping {name}: {why}");
            return;
        }
        if !kernel_has_bufpool() {
            eprintln!("skipping {name}: no buffer pools before Linux 7.3");
            return;
        }
        let allowed = nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(0)).unwrap();
        let cpu = (0..nix::sched::CpuSet::count())
            .find(|&cpu| allowed.is_set(cpu).unwrap_or(false))
            .unwrap();
        let m = Mounted::new();
        let fs = RingFs {
            foreign: true,
            ..RingFs::default()
        };
        let config = Config {
            io_uring_queue_depth: DEPTH,
            io_uring_bufpool_resident: Some(2),
            ..ring_config()
        };
        let session = m.session(fs, &config);
        assert_eq!(session.io_uring_mode(), IoUringMode::Bufpool);
        let rings = session.ring.as_ref().unwrap().rings().to_vec();
        let bg = session.spawn().unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(m.path("big.bin"))
            .unwrap();
        let file = Arc::new(file);
        let readers: Vec<_> = (0..READERS)
            .map(|reader| {
                let file = Arc::clone(&file);
                thread::spawn(move || {
                    assert!(pin_to_cpu(cpu), "pinning to CPU {cpu}");
                    let layout = std::alloc::Layout::from_size_align(LEN, 4096).unwrap();
                    // SAFETY: the layout has a non-zero size.
                    let at = unsafe { std::alloc::alloc(layout) };
                    assert!(!at.is_null());
                    // SAFETY: `at` holds `LEN` bytes, which this thread alone uses until the
                    // dealloc below; `read_at` writes them before they are read.
                    let buf = unsafe { std::slice::from_raw_parts_mut(at, LEN) };
                    let mut differ = 0;
                    for round in 0..ROUNDS {
                        let offset = (reader + round) % (BIG_LEN / LEN) * LEN;
                        assert_eq!(file.read_at(buf, offset as u64).unwrap(), LEN);
                        differ += (0..LEN).filter(|&i| buf[i] != big_byte(offset + i)).count();
                    }
                    // SAFETY: allocated above with this layout.
                    unsafe { std::alloc::dealloc(at, layout) };
                    differ
                })
            })
            .collect();
        let lookers: Vec<_> = (0..LOOKERS)
            .map(|looker| {
                let path = m.path(["hello.txt", "other.txt"][looker % 2]);
                thread::spawn(move || {
                    assert!(pin_to_cpu(cpu), "pinning to CPU {cpu}");
                    (0..ROUNDS * 4)
                        .filter(|_| std::fs::metadata(&path).is_err())
                        .count()
                })
            })
            .collect();
        let differ: usize = readers.into_iter().map(|r| r.join().unwrap()).sum();
        let missed: usize = lookers.into_iter().map(|l| l.join().unwrap()).sum();
        drop(file);
        // The last commits are pushed once their replier wakes the ring thread
        thread::sleep(Duration::from_millis(300));
        let (pages, released) = rings
            .iter()
            .map(|ring| ring.pool_pages_from(cpu as u16, 2))
            .fold((0, 0), |(p, r), (pages, released)| {
                (p + pages, r + released)
            });
        eprintln!(
            "{READERS} readers x {ROUNDS} reads of {LEN} bytes and {LOOKERS} x {} lookups from \
             CPU {cpu}, depth {DEPTH}: {differ} bytes differ, {missed} names missed, {released} \
             buffers given back, {pages} pages left past the first two",
            ROUNDS * 4
        );
        assert_eq!(differ, 0, "bytes that differ from big.bin");
        assert_eq!(missed, 0, "lookups that did not find their name");
        if super::register_bufpool_override() {
            assert_eq!(released, 0, "registered pools keep their pages");
            assert!(pages > 0, "the reads left no pages past the first two");
        } else {
            assert!(released > 0, "no buffer past the first two carried a reply");
            assert_eq!(
                pages, 0,
                "pages left in queue {cpu}'s buffers past the first two"
            );
        }
        umount_and_join_within(bg, Duration::from_secs(10)).unwrap();
        drop(rings);
        m.finish();
    }

    /// `umount_and_join` that fails instead of wedging the test binary when teardown hangs
    fn umount_and_join_within(bg: BackgroundSession, timeout: Duration) -> io::Result<()> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(bg.umount_and_join());
        });
        rx.recv_timeout(timeout)
            .unwrap_or_else(|_| panic!("umount_and_join did not return within {timeout:?}"))
    }

    /// The kernel refusing one of a session's REGISTERs (the test hook), at each place it
    /// can. Before every queue has an entry (the first, the next queue's first, one mid-queue,
    /// the last queue's first) the connection never goes live and the kernel serves it over
    /// /dev/fuse, and so does the session: mode `Off`, one warning, no ring thread left, a
    /// mount that serves and unmounts cleanly. After (one mid-way through the last queue, and
    /// the last) `Session::new` fails with `IoUringRefused`, leaving nothing mounted and no
    /// ring thread. With a ring for each queue, and with one ring for all of them.
    #[test]
    fn a_refused_register_falls_back_to_dev_fuse_until_the_queues_are_live() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping a_refused_register_falls_back_to_dev_fuse: {why}");
            return;
        }
        let queues = usize::from(crate::uring::possible_cpus().unwrap());
        if queues < 2 {
            eprintln!("skipping a_refused_register_falls_back_to_dev_fuse: one possible CPU");
            return;
        }
        const DEPTH: u32 = 4;
        let depth = DEPTH as usize;
        let of = queues * depth;
        let last = (queues - 1) * depth;
        let cases = [
            ("the first", 1, false),
            ("the next queue's first", depth + 1, false),
            ("one mid-queue", depth + 3, false),
            ("the last queue's first", last + 1, false),
            ("one mid-way through the last queue", last + 3, true),
            ("the last", of, true),
        ];
        let fallback = "before every queue had an entry, so the kernel serves the connection";
        for rings in [queues, 1] {
            for (what, nth, live) in cases {
                let case = format!("{what} (REGISTER {nth} of {of}, {rings} rings)");
                let config = Config {
                    io_uring_queue_depth: DEPTH,
                    io_uring_rings: Some(rings),
                    ..ring_config()
                };
                let m = Mounted::new();
                let warned = logged(log::Level::Warn, fallback).len();
                crate::uring::REFUSE_REGISTER.store(nth, Ordering::Relaxed);
                let started = Session::new(RingFs::default(), &m.mountpoint, &config);
                crate::uring::REFUSE_REGISTER.store(0, Ordering::Relaxed);
                if live {
                    let err = started
                        .err()
                        .unwrap_or_else(|| panic!("{case}: the session started"));
                    let refused = err
                        .get_ref()
                        .and_then(|e| e.downcast_ref::<crate::IoUringRefused>())
                        .unwrap_or_else(|| panic!("{case}: {err}"));
                    assert_eq!(
                        (refused.nth, refused.of, refused.errno, refused.live),
                        (nth, of, libc::EINVAL, true),
                        "{case}"
                    );
                    assert!(
                        err.to_string()
                            .starts_with("io_uring: the kernel refused REGISTER "),
                        "{case}: {err}"
                    );
                    assert_eq!(logged(log::Level::Warn, fallback).len(), warned, "{case}");
                    m.finish();
                    continue;
                }
                let session = started.unwrap_or_else(|err| panic!("{case}: {err}"));
                assert_eq!(session.io_uring_mode(), IoUringMode::Off, "{case}");
                assert_eq!(session.io_uring_rings(), 0, "{case}");
                let refused = session
                    .io_uring_refusal()
                    .unwrap_or_else(|| panic!("{case}: no refusal reported"));
                assert_eq!(
                    (refused.nth, refused.of, refused.errno, refused.live),
                    (nth, of, libc::EINVAL, false),
                    "{case}"
                );
                assert!(
                    refused
                        .to_string()
                        .starts_with(&format!("io_uring: the kernel refused REGISTER {nth} of ")),
                    "{case}: {refused}"
                );
                let warnings = logged(log::Level::Warn, fallback);
                assert_eq!(warnings.len(), warned + 1, "{case}: {warnings:?}");
                assert!(
                    warnings[warned].contains(&format!("REGISTER {nth} of {of} ")),
                    "{case}: {warnings:?}"
                );
                let bg = session.spawn().unwrap();
                assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO, "{case}");
                let names = std::fs::read_dir(&m.mountpoint).unwrap().count();
                assert_eq!(names, 3, "{case}");
                umount_and_join_within(bg, Duration::from_secs(5)).unwrap();
                m.finish();
            }
        }
    }

    #[test]
    fn validate_transport_rejects_what_this_build_cannot_serve() {
        assert!(validate_transport(&Config::default()).is_ok());
        assert!(validate_transport(&ring_config()).is_ok());
        let err = validate_transport(&Config {
            io_uring_queue_depth: 0,
            ..ring_config()
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "io_uring_queue_depth must be at least 1");
        // The depth and ring count are only checked once io_uring is enabled
        assert!(
            validate_transport(&Config {
                io_uring_queue_depth: 0,
                io_uring_rings: Some(0),
                ..Config::default()
            })
            .is_ok()
        );
        let err = validate_transport(&Config {
            io_uring_rings: Some(0),
            ..ring_config()
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "io_uring_rings must be at least 1");
        let err = validate_transport(&Config {
            io_uring_bufpool_buffers: Some(0),
            ..ring_config()
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            err.to_string(),
            "io_uring_bufpool_buffers must be at least 1"
        );
        assert!(
            validate_transport(&Config {
                io_uring_bufpool_buffers: Some(1),
                ..ring_config()
            })
            .is_ok()
        );
        // Zero-copy queues are pool queues
        let err = validate_transport(&Config {
            io_uring_zero_copy: true,
            io_uring_bufpool: false,
            ..ring_config()
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            err.to_string()
                .starts_with("io_uring_zero_copy needs io_uring_bufpool")
        );
        assert!(
            validate_transport(&Config {
                io_uring_zero_copy: true,
                ..ring_config()
            })
            .is_ok()
        );
        // The thread count is checked for both transports alike
        let err = validate_transport(&Config {
            n_threads: Some(0),
            ..ring_config()
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "n_threads must be at least 1");
        // Both constructors refuse before touching anything
        let tmp = tempfile::tempdir().unwrap();
        for config in [
            Config {
                io_uring_queue_depth: 0,
                ..ring_config()
            },
            Config {
                io_uring_rings: Some(0),
                ..ring_config()
            },
            Config {
                io_uring_bufpool_buffers: Some(0),
                ..ring_config()
            },
        ] {
            let err = Session::new(RingFs::default(), tmp.path(), &config)
                .err()
                .expect("zero ring depth or count must be refused");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            let fd = OwnedFd::from(File::open("/dev/null").unwrap());
            let err = Session::from_fd(RingFs::default(), fd, SessionACL::Owner, config)
                .err()
                .expect("zero ring depth or count must be refused");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    /// `io_uring_bufpool: false` keeps a buffer per entry on any kernel, and a single pool
    /// buffer per queue still serves reads where the kernel has pools
    #[test]
    fn bufpool_settings_are_honoured() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping bufpool_settings_are_honoured: {why}");
            return;
        }
        for (config, mode) in [
            (
                Config {
                    io_uring_bufpool: false,
                    ..ring_config()
                },
                IoUringMode::PerEntry,
            ),
            (
                Config {
                    io_uring_bufpool_buffers: Some(1),
                    ..ring_config()
                },
                default_ring_mode(),
            ),
        ] {
            LINES.lock().clear();
            let m = Mounted::new();
            let session = m.session(RingFs::default(), &config);
            assert_eq!(session.io_uring_mode(), mode);
            if mode == IoUringMode::Bufpool {
                let line = logged(log::Level::Debug, "io_uring: mode ");
                assert_eq!(
                    line,
                    [format!(
                        "io_uring: mode Bufpool, Pool {{ nr_bufs: 1, registered: {}, zero_copy: false }}",
                        super::register_bufpool_override()
                    )]
                );
            }
            let bg = session.spawn().unwrap();
            assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
            bg.umount_and_join().unwrap();
            m.finish();
        }
    }

    /// Covers the deferred path (getxattr), a reply from another thread (unlink) and a dropped reply
    #[test]
    fn ring_serves_a_mount() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping ring_serves_a_mount: {why}");
            return;
        }
        let m = Mounted::new();
        let destroyed = Arc::new(AtomicUsize::new(0));
        let (unlink_tx, unlink_rx) = mpsc::channel();
        let fs = RingFs {
            destroyed: destroyed.clone(),
            unlink_reply: Some(unlink_tx),
            ..RingFs::default()
        };
        let session = m.session(fs, &ring_config());
        assert_threads("fuser-ring-", 1);
        let created = logged(log::Level::Debug, "queues over 1 rings, depth 8");
        assert_eq!(created.len(), 1, "{created:?}");
        let queues = crate::uring::possible_cpus().unwrap();
        assert!(
            created[0].starts_with(&format!("io_uring: {queues} queues")),
            "{created:?}"
        );
        let registered = wait_logged(log::Level::Debug, "ring 0 registered", 1);
        assert_eq!(
            registered,
            [format!(
                "io_uring: ring 0 registered {} entries",
                usize::from(queues) * 8
            )]
        );
        // Pools wherever the kernel has them (Linux 7.3), else a buffer per entry
        let mode = default_ring_mode();
        assert_eq!(session.io_uring_mode(), mode);
        assert_eq!(session.io_uring_refusal(), None);
        let mode_line = logged(log::Level::Debug, "io_uring: mode ");
        assert_eq!(mode_line.len(), 1, "{mode_line:?}");
        let payloads = match mode {
            IoUringMode::Bufpool => format!(
                "Pool {{ nr_bufs: 8, registered: {}, zero_copy: false }}",
                super::register_bufpool_override()
            ),
            _ => "PerEntry".to_owned(),
        };
        assert_eq!(mode_line[0], format!("io_uring: mode {mode:?}, {payloads}"));
        let bg = session.spawn().unwrap();
        assert_threads("fuser-dev", 1);

        let meta = std::fs::metadata(m.path("hello.txt")).unwrap();
        assert_eq!(meta.len(), HELLO.len() as u64);
        let mut names: Vec<String> = std::fs::read_dir(&m.mountpoint)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["big.bin", "hello.txt", "other.txt"]);
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        let big = std::fs::read(m.path("big.bin")).unwrap();
        assert_eq!(big.len(), BIG_LEN);
        assert!(big.iter().enumerate().all(|(i, b)| *b == big_byte(i)));
        std::fs::OpenOptions::new()
            .write(true)
            .open(m.path("hello.txt"))
            .unwrap()
            .write_all(b"written through the ring")
            .unwrap();
        let path = std::ffi::CString::new(m.path("hello.txt").as_os_str().as_bytes()).unwrap();
        let name = c"user.test";
        let mut buf = [0u8; 64];
        let n = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        assert_eq!(n, XATTR.len() as isize, "{}", io::Error::last_os_error());
        assert_eq!(&buf[..n as usize], XATTR);
        // The unlink is answered only once the ring thread served a later request, so it has
        // returned from `unlink` and the reply is a direct write into a `Dispatched` entry
        let (removed_tx, removed_rx) = mpsc::channel();
        let path = m.path("other.txt");
        thread::spawn(move || {
            let _ = removed_tx.send(std::fs::remove_file(path));
        });
        let unlink = unlink_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("unlink was not dispatched");
        // The root's attributes need no lock the pending unlink holds on the directory
        std::fs::metadata(&m.mountpoint).unwrap();
        unlink.ok();
        removed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("unlink was not answered")
            .unwrap();
        let err = std::fs::set_permissions(
            m.path("hello.txt"),
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));

        let started = Instant::now();
        bg.umount_and_join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(destroyed.load(Ordering::SeqCst), 1);
        assert_eq!(logged(log::Level::Debug, "ring 0 serving").len(), 1);
        let exited = logged(log::Level::Debug, "ring 0 exited");
        assert_eq!(exited.len(), 1, "{exited:?}");
        assert!(exited[0].contains("in_kernel=0"), "{exited:?}");
        // The ring unit tests run alongside and log errors for their fake rings, numbered 7
        assert!(logged(log::Level::Error, "ring 0").is_empty());
        assert!(logged(log::Level::Error, &format!("leaking {}", reserved_bytes(8))).is_empty());
        m.finish();
    }

    fn read_through_fill(m: &Mounted) {
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        let big = std::fs::read(m.path("big.bin")).unwrap();
        assert_eq!(big.len(), BIG_LEN);
        assert!(big.iter().enumerate().all(|(i, b)| *b == big_byte(i)));
        let mut tail = [0u8; 64];
        let n = std::os::unix::fs::FileExt::read_at(
            &File::open(m.path("hello.txt")).unwrap(),
            &mut tail,
            6,
        )
        .unwrap();
        assert_eq!(&tail[..n], &HELLO[6..]);
    }

    /// Every closure wrote straight into its ring entry
    #[test]
    fn fill_serves_reads() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping fill_serves_reads: {why}");
            return;
        }
        for foreign in [false, true] {
            let m = Mounted::new();
            let fills = Arc::new(AtomicUsize::new(0));
            let fs = RingFs {
                fill: true,
                foreign,
                fills: fills.clone(),
                ..RingFs::default()
            };
            let session = m.session(fs, &ring_config());
            let rings: Vec<Arc<crate::uring::ring::Ring>> =
                session.ring.as_ref().unwrap().rings().to_vec();
            let bg = session.spawn().unwrap();
            read_through_fill(&m);
            umount_and_join_within(bg, Duration::from_secs(5)).unwrap();
            // Every read above ran to EOF, so every READ was answered before the unmount;
            // the two counters are incremented at different points of a closure that may
            // run on an unjoined thread, so they are given time to agree
            let direct = || rings.iter().map(|r| r.direct_fills()).sum::<usize>();
            let filled = || fills.load(Ordering::SeqCst);
            assert!(
                wait_until(|| direct() == filled()),
                "foreign={foreign}: {} of {} fills went straight into their entry",
                direct(),
                filled()
            );
            assert!(filled() > 1, "foreign={foreign}");
            assert!(
                logged(log::Level::Error, "ring 0").is_empty(),
                "foreign={foreign}\n{}",
                session_log()
            );
            m.finish();
        }
    }

    /// `read_from` and `data()` over rings, in whichever mode the kernel and the caller's
    /// privileges give: PerEntry before Linux 7.3, else buffer pools, and as root with
    /// `io_uring_zero_copy` zero-copy, where every read arrives as the reader's pages
    #[test]
    fn read_from_serves_reads_over_rings() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping read_from_serves_reads_over_rings: {why}");
            return;
        }
        for (zero_copy, reply_data) in [(false, false), (true, false), (true, true)] {
            let case = format!("zero_copy={zero_copy} reply_data={reply_data}");
            LINES.lock().clear();
            let m = Mounted::new();
            let (fs, content) = super::test::ReadFromFs::new(reply_data);
            let (zero_copied, reads) = (fs.zero_copied.clone(), fs.reads.clone());
            let config = Config {
                io_uring_zero_copy: zero_copy,
                ..ring_config()
            };
            let session = Session::new(fs, &m.mountpoint, &config).unwrap();
            let want = match (kernel_has_bufpool(), zero_copy, geteuid().is_root()) {
                (false, _, _) => IoUringMode::PerEntry,
                (true, true, true) => IoUringMode::ZeroCopy,
                (true, _, _) => IoUringMode::Bufpool,
            };
            assert_eq!(session.io_uring_mode(), want, "{case}");
            if zero_copy && want == IoUringMode::Bufpool {
                assert_eq!(
                    logged_by(
                        "fuser-ring",
                        log::Level::Warn,
                        "zero-copy needs CAP_SYS_ADMIN"
                    )
                    .len(),
                    1,
                    "{case}"
                );
            }
            let bg = session.spawn().unwrap();
            super::test::check_read_from(&m.mountpoint, &content);
            umount_and_join_within(bg, Duration::from_secs(5)).unwrap();
            let (zero_copied, reads) = (
                zero_copied.load(Ordering::SeqCst),
                reads.load(Ordering::SeqCst),
            );
            if want == IoUringMode::ZeroCopy {
                assert!(reads > 0, "{case}");
                assert_eq!(zero_copied, reads, "{case}: every read is zero-copied");
            } else {
                assert_eq!(zero_copied, 0, "{case}");
            }
            // Scoped to the session's ring threads, which answer the reads: the ring unit tests
            // bounce too, and run alongside
            let bounced = logged_by("fuser-ring", log::Level::Warn, "bounce file").len();
            assert_eq!(
                bounced > 0,
                reply_data && want == IoUringMode::ZeroCopy,
                "{case}: {bounced} bounce warnings"
            );
            assert!(
                logged_by("fuser-ring", log::Level::Error, "").is_empty(),
                "{case}\n{}",
                session_log()
            );
            m.finish();
        }
    }

    /// A zero-copied WRITE, as a ring dispatches it, reaches `write_zero_copy` and never `write`;
    /// a filesystem that implements only `write` gets the default `write_zero_copy`, which
    /// queues the bounce of the pages instead of answering
    #[test]
    fn zero_copied_writes_are_dispatched_to_write_zero_copy() {
        use crate::uring::fetch::SplitRequest;
        use crate::uring::ring::test::entry_state;
        use crate::uring::ring::test::fetched_header;
        use crate::uring::ring::test::release;
        use crate::uring::ring::test::zero_copied_write_commit;

        type Calls = Arc<Mutex<Vec<String>>>;
        struct Overrides(Calls);
        struct Plain(Calls);
        fn write_call(calls: &Calls, offset: u64, data: &[u8], reply: ReplyWrite) {
            calls.lock().push(format!("write {offset} {}", data.len()));
            reply.error(Errno::EROFS);
        }
        impl Filesystem for Overrides {
            fn write(
                &self,
                _req: &Request,
                _ino: INodeNo,
                _fh: FileHandle,
                offset: u64,
                data: &[u8],
                _write_flags: crate::WriteFlags,
                _flags: crate::OpenFlags,
                _lock_owner: Option<crate::LockOwner>,
                reply: ReplyWrite,
            ) {
                write_call(&self.0, offset, data, reply);
            }
            fn write_zero_copy(
                &self,
                _req: &Request,
                _ino: INodeNo,
                _fh: FileHandle,
                offset: u64,
                data: crate::ZeroCopyWrite,
                _write_flags: crate::WriteFlags,
                _flags: crate::OpenFlags,
                _lock_owner: Option<crate::LockOwner>,
                reply: ReplyWrite,
            ) {
                self.0
                    .lock()
                    .push(format!("write_zero_copy {offset} {}", data.len()));
                reply.error(Errno::EROFS);
            }
        }
        impl Filesystem for Plain {
            fn write(
                &self,
                _req: &Request,
                _ino: INodeNo,
                _fh: FileHandle,
                offset: u64,
                data: &[u8],
                _write_flags: crate::WriteFlags,
                _flags: crate::OpenFlags,
                _lock_owner: Option<crate::LockOwner>,
                reply: ReplyWrite,
            ) {
                write_call(&self.0, offset, data, reply);
            }
        }
        fn event_loop<FS: Filesystem>(fs: FS) -> SessionEventLoop<FS> {
            let device = Arc::new(DevFuse::new(File::open("/dev/null").unwrap()));
            let ch = Channel::new(device);
            SessionEventLoop {
                thread_name: "test".into(),
                in_flight: Arc::new(InFlight::new([ch.sender()])),
                index: 0,
                ch,
                filesystem: Arc::new(FilesystemHolder::new(fs)),
                allowed: SessionACL::All,
                session_owner: geteuid(),
                negotiated: InitFlags::empty(),
                kernel_capabilities: InitFlags::empty(),
                kernel_abi: None,
            }
        }
        fn dispatch<FS: Filesystem>(se: &SessionEventLoop<FS>) -> &'static str {
            let commit = zero_copied_write_commit(7, 4096, 3000);
            let header = fetched_header(&commit);
            let request = SplitRequest {
                in_out: &header.in_out,
                op_in: &header.op_in,
                payload: &[],
                zero_copy_write: Some(3000),
            };
            se.handle_fetch(commit.clone(), request);
            let state = entry_state(&commit);
            release(&commit);
            state
        }

        let calls = Calls::default();
        let state = dispatch(&event_loop(Overrides(calls.clone())));
        assert_eq!(*calls.lock(), ["write_zero_copy 4096 3000"]);
        assert_eq!(state, "Pending", "the EROFS reply is committed");

        let calls = Calls::default();
        let state = dispatch(&event_loop(Plain(calls.clone())));
        assert!(
            calls.lock().is_empty(),
            "write runs after the bounce, not with no data"
        );
        assert_eq!(state, "IoQueued", "the bounce of the pages is queued");
    }

    /// Open requests over a zero-copy queue: the reply keeps `FOPEN_IO_URING_ZERO_COPY` on a
    /// read-only open, and on a writable one only for a filesystem whose `zero_copy_writes` is
    /// true
    #[test]
    fn writable_opens_keep_zero_copy_only_for_filesystems_that_ask() {
        use crate::uring::fetch::SplitRequest;
        use crate::uring::ring::test::fetched_header;
        use crate::uring::ring::test::release;
        use crate::uring::ring::test::reply_payload;
        use crate::uring::ring::test::zero_copy_queue_commit;

        struct Opens(bool);
        impl Filesystem for Opens {
            fn zero_copy_writes(&self) -> bool {
                self.0
            }
            fn open(
                &self,
                _req: &Request,
                _ino: INodeNo,
                _flags: crate::OpenFlags,
                _kill_suid_gid: bool,
                reply: crate::ReplyOpen,
            ) {
                reply.opened(FileHandle(3), crate::FopenFlags::FOPEN_IO_URING_ZERO_COPY);
            }
        }
        let kept = |opt_in: bool, access: i32| -> bool {
            let ch = Channel::new(Arc::new(DevFuse::new(File::open("/dev/null").unwrap())));
            let se = SessionEventLoop {
                thread_name: "test".into(),
                in_flight: Arc::new(InFlight::new([ch.sender()])),
                index: 0,
                ch,
                filesystem: Arc::new(FilesystemHolder::new(Opens(opt_in))),
                allowed: SessionACL::All,
                session_owner: geteuid(),
                negotiated: InitFlags::empty(),
                kernel_capabilities: InitFlags::empty(),
                kernel_abi: None,
            };
            let mut op_in = [0u8; 8];
            op_in[..4].copy_from_slice(&access.to_ne_bytes());
            let commit = zero_copy_queue_commit(
                9,
                crate::ll::fuse_abi::fuse_opcode::FUSE_OPEN as u32,
                &op_in,
            );
            let header = fetched_header(&commit);
            let request = SplitRequest {
                in_out: &header.in_out,
                op_in: &header.op_in,
                payload: &[],
                zero_copy_write: None,
            };
            se.handle_fetch(commit.clone(), request);
            // fuse_open_out: fh, open_flags, backing_id
            let out = reply_payload(&commit, 16);
            release(&commit);
            assert_eq!(u64::from_ne_bytes(out[..8].try_into().unwrap()), 3);
            let flags = u32::from_ne_bytes(out[8..12].try_into().unwrap());
            flags & crate::FopenFlags::FOPEN_IO_URING_ZERO_COPY.bits() != 0
        };
        for opt_in in [false, true] {
            assert!(kept(opt_in, libc::O_RDONLY), "read-only, opt_in={opt_in}");
            for access in [libc::O_WRONLY, libc::O_RDWR] {
                assert_eq!(kept(opt_in, access), opt_in, "access {access}");
            }
        }
    }

    /// An `AsyncFilesystem` answers ring requests from files as a `Filesystem` does: a READ,
    /// which `RequestContext::is_zero_copy` tells apart, answered with
    /// `ReadResponse::from_file` queues the fixed read into the reader's pages when
    /// zero-copied, and carries the file's bytes in the reply when copied; a zero-copied
    /// WRITE answered with `ZeroCopyWriteData::write_to` queues the fixed write, an error
    /// commits at once, and the default `write_zero_copy` queues the bounce for `write`
    #[test]
    fn async_filesystems_answer_ring_requests_from_files() {
        use crate::asynchronous::AsyncAdapter;
        use crate::asynchronous::AsyncFilesystem;
        use crate::asynchronous::ReadResponse;
        use crate::asynchronous::RequestContext;
        use crate::asynchronous::ZeroCopyWriteData;
        use crate::asynchronous::ZeroCopyWriteResponse;
        use crate::uring::fetch::SplitRequest;
        use crate::uring::ring::RingCommit;
        use crate::uring::ring::test::fetched_header;
        use crate::uring::ring::test::queued_op_file;
        use crate::uring::ring::test::release;
        use crate::uring::ring::test::reply_error;
        use crate::uring::ring::test::reply_payload;
        use crate::uring::ring::test::zero_copied_read_commit;
        use crate::uring::ring::test::zero_copied_write_commit;
        use crate::uring::ring::test::zero_copy_queue_commit;

        const CONTENT: &[u8] = b"the bytes of the backing file";
        struct Files {
            file: Arc<File>,
            refuse_writes: bool,
            /// Whether each read was zero-copied, as its context says
            zero_copy: std::sync::mpsc::Sender<bool>,
        }
        impl AsyncFilesystem for Files {
            fn zero_copy_writes(&self) -> bool {
                true
            }
            async fn read(
                &self,
                context: &RequestContext,
                _: INodeNo,
                _: FileHandle,
                offset: u64,
                size: u32,
                _: crate::OpenFlags,
                _: Option<crate::LockOwner>,
            ) -> crate::asynchronous::Result<ReadResponse> {
                self.zero_copy.send(context.is_zero_copy()).unwrap();
                Ok(ReadResponse::from_file(
                    Arc::clone(&self.file),
                    offset,
                    size,
                ))
            }
            async fn write_zero_copy(
                &self,
                _: &RequestContext,
                _: INodeNo,
                _: FileHandle,
                offset: u64,
                data: ZeroCopyWriteData,
                _: crate::WriteFlags,
                _: crate::OpenFlags,
                _: Option<crate::LockOwner>,
            ) -> crate::asynchronous::Result<ZeroCopyWriteResponse> {
                if self.refuse_writes {
                    return Err(Errno::EROFS);
                }
                Ok(data.write_to(Arc::clone(&self.file), offset))
            }
        }
        struct Defaults;
        impl AsyncFilesystem for Defaults {}

        let (zero_copy, read_zero_copied) = std::sync::mpsc::channel();
        let read_zero_copied = || read_zero_copied.recv_timeout(Duration::from_secs(10));
        let files = |refuse_writes| {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(CONTENT).unwrap();
            let fs = AsyncAdapter::new(Files {
                file: Arc::new(file),
                refuse_writes,
                zero_copy: zero_copy.clone(),
            });
            assert!(
                fs.zero_copy_writes(),
                "the adapter asks as its filesystem does"
            );
            unconnected_event_loop(fs)
        };
        fn fetch<FS: Filesystem>(
            se: &SessionEventLoop<FS>,
            commit: &RingCommit,
            zero_copy_write: Option<u32>,
        ) -> &'static str {
            let header = fetched_header(commit);
            let request = SplitRequest {
                in_out: &header.in_out,
                op_in: &header.op_in,
                payload: &[],
                zero_copy_write,
            };
            se.handle_fetch(commit.clone(), request);
            wait_answered(commit)
        }
        let commit = zero_copied_read_commit(7, &read_in(4, 100), 100);
        assert_eq!(
            fetch(&files(false), &commit, None),
            "IoQueued",
            "zero-copied read"
        );
        assert_eq!(read_zero_copied(), Ok(true));
        assert_eq!(queued_op_file(&commit), "File");
        release(&commit);

        let commit =
            zero_copy_queue_commit(7, abi::fuse_opcode::FUSE_READ as u32, &read_in(4, 100));
        assert_eq!(
            fetch(&files(false), &commit, None),
            "Pending",
            "copied read"
        );
        assert_eq!(read_zero_copied(), Ok(false));
        assert_eq!(reply_payload(&commit, CONTENT.len() - 4), CONTENT[4..]);
        release(&commit);

        let commit = zero_copied_write_commit(7, 4096, 3000);
        assert_eq!(
            fetch(&files(false), &commit, Some(3000)),
            "IoQueued",
            "write_to"
        );
        assert_eq!(queued_op_file(&commit), "File");
        release(&commit);

        let commit = zero_copied_write_commit(7, 4096, 3000);
        assert_eq!(
            fetch(&files(true), &commit, Some(3000)),
            "Pending",
            "an error"
        );
        assert_eq!(reply_error(&commit), -libc::EROFS);
        release(&commit);

        let defaults = AsyncAdapter::new(Defaults);
        assert!(!defaults.zero_copy_writes());
        let commit = zero_copied_write_commit(7, 4096, 3000);
        let state = fetch(&unconnected_event_loop(defaults), &commit, Some(3000));
        assert_eq!(state, "IoQueued", "the default bounces the pages for write");
        assert_eq!(queued_op_file(&commit), "Bounce");
        release(&commit);
    }

    fn wait_answered(commit: &RingCommit) -> &'static str {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = crate::uring::ring::test::entry_state(commit);
            if !matches!(state, "Dispatching" | "Dispatched" | "Committing")
                || Instant::now() > deadline
            {
                return state;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn read_in(offset: u64, size: u32) -> [u8; 40] {
        zerocopy::transmute!(abi::fuse_read_in {
            offset,
            size,
            ..zerocopy::FromZeros::new_zeroed()
        })
    }

    #[test]
    fn an_async_read_fills_its_ring_entry() {
        use crate::asynchronous::AsyncAdapter;
        use crate::asynchronous::AsyncFilesystem;
        use crate::asynchronous::ReadResponse;
        use crate::asynchronous::RequestContext;
        use crate::uring::fetch::SplitRequest;
        use crate::uring::ring::RingCommit;
        use crate::uring::ring::test::committed_payload;
        use crate::uring::ring::test::direct_fills;
        use crate::uring::ring::test::fetched_header;
        use crate::uring::ring::test::queued_op_file;
        use crate::uring::ring::test::release;
        use crate::uring::ring::test::reply_error;
        use crate::uring::ring::test::zero_copied_read_commit;
        use crate::uring::ring::test::zero_copy_queue_commit;

        struct Filler;
        impl Filler {
            const FULL: u64 = 0;
            const SHORT: u64 = 1;
            const ERROR: u64 = 2;
            const OVER: u64 = 3;
            const PANIC: u64 = 4;
        }
        impl AsyncFilesystem for Filler {
            async fn read(
                &self,
                _: &RequestContext,
                _: INodeNo,
                _: FileHandle,
                offset: u64,
                size: u32,
                _: crate::OpenFlags,
                _: Option<crate::LockOwner>,
            ) -> crate::asynchronous::Result<ReadResponse> {
                Ok(ReadResponse::fill(size as usize, move |buf| match offset {
                    Self::FULL => {
                        buf.fill(b'x');
                        Ok(buf.len())
                    }
                    Self::SHORT => {
                        buf[..3].copy_from_slice(b"abc");
                        Ok(3)
                    }
                    Self::ERROR => Err(Errno::ENODATA),
                    Self::OVER => Ok(buf.len() + 1),
                    _ => panic!("deliberate panic in fill"),
                }))
            }
        }

        let se = unconnected_event_loop(AsyncAdapter::new(Filler));
        let fetch = |commit: &RingCommit| {
            let header = fetched_header(commit);
            let request = SplitRequest {
                in_out: &header.in_out,
                op_in: &header.op_in,
                payload: &[],
                zero_copy_write: None,
            };
            let handled = std::panic::AssertUnwindSafe(|| se.handle_fetch(commit.clone(), request));
            let panicked = std::panic::catch_unwind(handled).is_err();
            (wait_answered(commit), panicked)
        };
        let copied = |offset| {
            let op_in = read_in(offset, 100);
            zero_copy_queue_commit(7, abi::fuse_opcode::FUSE_READ as u32, &op_in)
        };

        let commit = copied(Filler::FULL);
        assert_eq!(fetch(&commit), ("Pending", false));
        assert_eq!(committed_payload(&commit), [b'x'; 100]);
        assert_eq!(direct_fills(&commit), 1, "filled the entry's own buffer");
        release(&commit);

        let commit = copied(Filler::SHORT);
        assert_eq!(fetch(&commit), ("Pending", false));
        assert_eq!(committed_payload(&commit), b"abc");
        release(&commit);

        for (offset, errno) in [
            (Filler::ERROR, libc::ENODATA),
            (Filler::OVER, libc::EINVAL),
            (Filler::PANIC, libc::EIO),
        ] {
            let commit = copied(offset);
            let panicked = offset == Filler::PANIC && !cfg!(feature = "tokio");
            assert_eq!(fetch(&commit), ("Pending", panicked), "{offset}");
            assert_eq!(reply_error(&commit), -errno, "{offset}");
            release(&commit);
        }

        let commit = zero_copied_read_commit(7, &read_in(Filler::FULL, 100), 100);
        assert_eq!(fetch(&commit), ("IoQueued", false), "zero-copied read");
        assert_eq!(queued_op_file(&commit), "Bounce");
        release(&commit);
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn an_async_fill_runs_off_its_ring_thread() {
        use crate::asynchronous::AsyncAdapter;
        use crate::asynchronous::AsyncFilesystem;
        use crate::asynchronous::ReadResponse;
        use crate::asynchronous::RequestContext;
        use crate::asynchronous::Resume;
        use crate::uring::fetch::SplitRequest;
        use crate::uring::ring::RingCommit;
        use crate::uring::ring::test::ServedFetches;

        /// `Handle::block_on` panics on a runtime thread
        struct Filler(mpsc::Sender<thread::ThreadId>);
        impl AsyncFilesystem for Filler {
            async fn read(
                &self,
                _: &RequestContext,
                _: INodeNo,
                _: FileHandle,
                _: u64,
                size: u32,
                _: crate::OpenFlags,
                _: Option<crate::LockOwner>,
            ) -> crate::asynchronous::Result<ReadResponse> {
                tokio::task::yield_now().await;
                let filled_on = self.0.clone();
                Ok(ReadResponse::fill(size as usize, move |buf| {
                    filled_on.send(thread::current().id()).unwrap();
                    tokio::runtime::Handle::current().block_on(tokio::task::yield_now());
                    Ok(buf.len())
                }))
            }
        }

        for resume in [Resume::RingThread, Resume::Runtime] {
            let (filled_on, thread) = mpsc::channel();
            let fs = AsyncAdapter::new(Filler(filled_on)).resume_on(resume);
            let se = unconnected_event_loop(fs);
            let handler = move |commit: RingCommit, request: SplitRequest<'_>| {
                se.handle_fetch(commit, request);
            };
            let Some(served) = ServedFetches::start(1, Box::new(handler)) else {
                return;
            };
            served.fetch(0, 80, abi::fuse_opcode::FUSE_READ, &read_in(0, 10));
            assert_eq!(
                served.replied(Duration::from_secs(10)),
                Some((0, 0)),
                "{resume:?}"
            );
            assert_ne!(thread.recv().unwrap(), served.ring_thread(), "{resume:?}");
            served.finish();
        }
    }

    /// With `Resume::RingThread`, a method whose request came over a ring goes on on that
    /// ring's thread once it has waited, here for a tokio timer that a runtime thread drives.
    /// With `Resume::Runtime`, and with an adapter never given a `Resume`, it goes on on a
    /// thread of the runtime
    #[cfg(feature = "tokio")]
    #[test]
    fn a_method_that_waits_goes_on_where_its_adapter_resumes_it() {
        use crate::asynchronous::AsyncAdapter;
        use crate::asynchronous::AsyncFilesystem;
        use crate::asynchronous::AttrResponse;
        use crate::asynchronous::RequestContext;
        use crate::asynchronous::Resume;
        use crate::uring::fetch::SplitRequest;
        use crate::uring::ring::RingCommit;
        use crate::uring::ring::test::ServedFetches;

        struct Sleeper(mpsc::Sender<thread::ThreadId>);
        impl AsyncFilesystem for Sleeper {
            async fn getattr(
                &self,
                _: &RequestContext,
                _: INodeNo,
                _: Option<FileHandle>,
            ) -> crate::asynchronous::Result<AttrResponse> {
                tokio::time::sleep(Duration::from_millis(1)).await;
                self.0.send(thread::current().id()).unwrap();
                Err(Errno::ENOENT)
            }
        }

        for resume in [Some(Resume::RingThread), Some(Resume::Runtime), None] {
            let (went_on, thread) = mpsc::channel();
            let fs = AsyncAdapter::new(Sleeper(went_on));
            let fs = match resume {
                Some(resume) => fs.resume_on(resume),
                None => fs,
            };
            let se = unconnected_event_loop(fs);
            let handler = move |commit: RingCommit, request: SplitRequest<'_>| {
                se.handle_fetch(commit, request);
            };
            let Some(served) = ServedFetches::start(1, Box::new(handler)) else {
                return;
            };
            served.fetch(0, 50, abi::fuse_opcode::FUSE_GETATTR, &[0; 16]);
            assert_eq!(
                served.replied(Duration::from_secs(10)),
                Some((0, -libc::ENOENT)),
                "{resume:?}"
            );
            let on_ring = thread.recv().unwrap() == served.ring_thread();
            assert_eq!(on_ring, resume == Some(Resume::RingThread), "{resume:?}");
            served.finish();
        }
    }

    /// A method that waits on a ring's thread when its runtime shuts down is answered `EIO`
    /// once woken, as the runtime would drop it as a task of its own
    #[cfg(feature = "tokio")]
    #[test]
    fn a_method_on_a_ring_is_failed_once_its_runtime_shut_down() {
        use crate::asynchronous::AsyncAdapter;
        use crate::asynchronous::AsyncFilesystem;
        use crate::asynchronous::AttrResponse;
        use crate::asynchronous::RequestContext;
        use crate::asynchronous::Resume;
        use crate::uring::fetch::SplitRequest;
        use crate::uring::ring::RingCommit;
        use crate::uring::ring::test::ServedFetches;

        struct Waiter(Mutex<Option<tokio::sync::oneshot::Receiver<()>>>);
        impl AsyncFilesystem for Waiter {
            async fn getattr(
                &self,
                _: &RequestContext,
                _: INodeNo,
                _: Option<FileHandle>,
            ) -> crate::asynchronous::Result<AttrResponse> {
                let woken = self.0.lock().take().unwrap();
                let _ = woken.await;
                Err(Errno::ENOENT)
            }
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let (wake, woken) = tokio::sync::oneshot::channel();
        let fs =
            AsyncAdapter::with_runtime(Waiter(Mutex::new(Some(woken))), runtime.handle().clone())
                .resume_on(Resume::RingThread);
        let se = unconnected_event_loop(fs);
        let handler = move |commit: RingCommit, request: SplitRequest<'_>| {
            se.handle_fetch(commit, request);
        };
        let Some(served) = ServedFetches::start(1, Box::new(handler)) else {
            return;
        };
        served.fetch(0, 70, abi::fuse_opcode::FUSE_GETATTR, &[0; 16]);
        assert_eq!(served.replied(Duration::from_millis(50)), None, "it waits");
        drop(runtime);
        wake.send(()).unwrap();
        assert_eq!(
            served.replied(Duration::from_secs(10)),
            Some((0, -libc::EIO))
        );
        served.finish();
    }

    /// A FUSE_DESTROY over a ring while a method waits on that ring's thread: `destroy()`
    /// interrupts the method, which a runtime thread then ends, as the ring's thread waits
    /// for it in `destroy()`
    #[cfg(feature = "tokio")]
    #[test]
    fn a_destroy_over_a_ring_ends_the_methods_that_wait_on_it() {
        use crate::asynchronous::AsyncAdapter;
        use crate::asynchronous::AsyncFilesystem;
        use crate::asynchronous::AttrResponse;
        use crate::asynchronous::RequestContext;
        use crate::asynchronous::Resume;
        use crate::uring::fetch::SplitRequest;
        use crate::uring::ring::RingCommit;
        use crate::uring::ring::test::ServedFetches;

        struct Waiter;
        impl AsyncFilesystem for Waiter {
            async fn getattr(
                &self,
                _: &RequestContext,
                _: INodeNo,
                _: Option<FileHandle>,
            ) -> crate::asynchronous::Result<AttrResponse> {
                std::future::pending().await
            }
        }

        let se = unconnected_event_loop(AsyncAdapter::new(Waiter).resume_on(Resume::RingThread));
        let handler = move |commit: RingCommit, request: SplitRequest<'_>| {
            se.handle_fetch(commit, request);
        };
        let Some(served) = ServedFetches::start(2, Box::new(handler)) else {
            return;
        };
        served.fetch(0, 60, abi::fuse_opcode::FUSE_GETATTR, &[0; 16]);
        assert_eq!(served.replied(Duration::from_millis(50)), None, "it waits");
        served.fetch(1, 61, abi::fuse_opcode::FUSE_DESTROY, &[]);
        let mut replies = [(); 2].map(|()| served.replied(Duration::from_secs(10)));
        replies.sort_unstable();
        assert_eq!(replies, [Some((0, -libc::EINTR)), Some((1, 0))]);
        served.finish();
    }

    /// An event loop of a session that is not connected to a kernel, for requests that tests
    /// hand to `handle_fetch` from made-up ring commits
    fn unconnected_event_loop<FS: Filesystem>(fs: FS) -> SessionEventLoop<FS> {
        let device = Arc::new(DevFuse::new(File::open("/dev/null").unwrap()));
        let ch = Channel::new(device);
        SessionEventLoop {
            thread_name: "test".into(),
            in_flight: Arc::new(InFlight::new([ch.sender()])),
            index: 0,
            ch,
            filesystem: Arc::new(FilesystemHolder::new(fs)),
            allowed: SessionACL::All,
            session_owner: geteuid(),
            negotiated: InitFlags::empty(),
            kernel_capabilities: InitFlags::empty(),
            kernel_abi: None,
        }
    }

    /// Every way of answering a ring request takes it out of those its event loop tracks for
    /// interrupts: `data()`, `fill()`, `read_from()` and a zero-copied write's `write_to()` and
    /// `copy_to_write()`. One left in would never be let go of
    #[test]
    fn every_ring_answer_untracks_its_request() {
        use std::sync::OnceLock;

        use zerocopy::IntoBytes;

        use crate::ZeroCopyWrite;
        use crate::ll::fuse_abi::fuse_opcode;
        use crate::ll::fuse_abi::fuse_read_in;
        use crate::uring::fetch::SplitRequest;
        use crate::uring::ring::test::fetched_header;
        use crate::uring::ring::test::release;
        use crate::uring::ring::test::zero_copied_write_commit;
        use crate::uring::ring::test::zero_copy_queue_commit;

        #[derive(Clone, Copy, Debug)]
        enum Answer {
            Data,
            Fill,
            ReadFrom,
            WriteTo,
            CopyToWrite,
        }
        struct Answers {
            answer: Answer,
            in_flight: Arc<OnceLock<Arc<InFlight>>>,
            /// What the session tracked while the handler ran
            tracked: Arc<Mutex<Vec<u64>>>,
        }
        impl Answers {
            fn record(&self) {
                *self.tracked.lock() = self.in_flight.get().unwrap().tracked(0);
            }
        }
        impl Filesystem for Answers {
            fn zero_copy_writes(&self) -> bool {
                true
            }
            fn read(
                &self,
                _req: &Request,
                _ino: INodeNo,
                _fh: FileHandle,
                _offset: u64,
                _size: u32,
                _flags: crate::OpenFlags,
                _lock_owner: Option<crate::LockOwner>,
                reply: ReplyData,
            ) {
                self.record();
                match self.answer {
                    Answer::Data => reply.data(b"abc"),
                    Answer::Fill => reply.fill(3, |buf| {
                        buf.copy_from_slice(b"abc");
                        Ok(3)
                    }),
                    Answer::ReadFrom => reply.read_from(File::open("/dev/zero").unwrap(), 0, 3),
                    Answer::WriteTo | Answer::CopyToWrite => unreachable!(),
                }
            }
            fn write(
                &self,
                _req: &Request,
                _ino: INodeNo,
                _fh: FileHandle,
                _offset: u64,
                _data: &[u8],
                _write_flags: crate::WriteFlags,
                _flags: crate::OpenFlags,
                _lock_owner: Option<crate::LockOwner>,
                reply: ReplyWrite,
            ) {
                reply.error(Errno::EROFS);
            }
            fn write_zero_copy(
                &self,
                _req: &Request,
                _ino: INodeNo,
                _fh: FileHandle,
                offset: u64,
                data: ZeroCopyWrite,
                _write_flags: crate::WriteFlags,
                _flags: crate::OpenFlags,
                _lock_owner: Option<crate::LockOwner>,
                reply: ReplyWrite,
            ) {
                self.record();
                match self.answer {
                    Answer::WriteTo => {
                        data.write_to(File::open("/dev/null").unwrap(), offset, reply)
                    }
                    Answer::CopyToWrite => data.copy_to_write(reply),
                    Answer::Data | Answer::Fill | Answer::ReadFrom => unreachable!(),
                }
            }
        }

        const UNIQUE: u64 = 11;
        for answer in [
            Answer::Data,
            Answer::Fill,
            Answer::ReadFrom,
            Answer::WriteTo,
            Answer::CopyToWrite,
        ] {
            let in_flight = Arc::new(OnceLock::new());
            let tracked = Arc::new(Mutex::new(Vec::new()));
            let se = unconnected_event_loop(Answers {
                answer,
                in_flight: in_flight.clone(),
                tracked: tracked.clone(),
            });
            in_flight.set(se.in_flight.clone()).unwrap();
            let (commit, zero_copy_write) = match answer {
                Answer::Data | Answer::Fill | Answer::ReadFrom => {
                    let read_in = fuse_read_in {
                        fh: 1,
                        offset: 0,
                        size: 3,
                        read_flags: 0,
                        lock_owner: 0,
                        flags: libc::O_RDONLY,
                        padding: 0,
                    };
                    let opcode = fuse_opcode::FUSE_READ as u32;
                    (
                        zero_copy_queue_commit(UNIQUE, opcode, read_in.as_bytes()),
                        None,
                    )
                }
                Answer::WriteTo | Answer::CopyToWrite => {
                    (zero_copied_write_commit(UNIQUE, 0, 3000), Some(3000))
                }
            };
            let header = fetched_header(&commit);
            let request = SplitRequest {
                in_out: &header.in_out,
                op_in: &header.op_in,
                payload: &[],
                zero_copy_write,
            };
            se.handle_fetch(commit.clone(), request);
            release(&commit);
            assert_eq!(
                *tracked.lock(),
                [UNIQUE],
                "{answer:?}: tracked while handled"
            );
            assert!(
                se.in_flight.tracked(0).is_empty(),
                "{answer:?}: still tracked once answered"
            );
        }
    }

    /// A DESTROY fetched over a ring is answered once `destroy()` returned, as over `/dev/fuse`:
    /// the kernel completes the unmount once it has the reply
    #[test]
    fn a_ring_destroy_is_answered_after_destroy() {
        use std::sync::OnceLock;

        use crate::ll::fuse_abi::fuse_opcode;
        use crate::uring::fetch::SplitRequest;
        use crate::uring::ring::RingCommit;
        use crate::uring::ring::test::entry_state;
        use crate::uring::ring::test::fetched_header;
        use crate::uring::ring::test::release;
        use crate::uring::ring::test::zero_copy_queue_commit;

        struct Destroyed {
            commit: Arc<OnceLock<RingCommit>>,
            /// The state of the DESTROY's entry as `destroy()` ran
            seen: Arc<Mutex<Option<&'static str>>>,
        }
        impl Filesystem for Destroyed {
            fn destroy(&self) {
                if let Some(commit) = self.commit.get() {
                    *self.seen.lock() = Some(entry_state(commit));
                }
            }
        }

        let commit = zero_copy_queue_commit(13, fuse_opcode::FUSE_DESTROY as u32, &[]);
        let slot = Arc::new(OnceLock::new());
        let seen = Arc::new(Mutex::new(None));
        let se = unconnected_event_loop(Destroyed {
            commit: slot.clone(),
            seen: seen.clone(),
        });
        slot.set(commit.clone()).unwrap();
        let header = fetched_header(&commit);
        let request = SplitRequest {
            in_out: &header.in_out,
            op_in: &header.op_in,
            payload: &[],
            zero_copy_write: None,
        };
        se.handle_fetch(commit.clone(), request);
        let after = entry_state(&commit);
        release(&commit);
        assert_eq!(
            *seen.lock(),
            Some("Dispatched"),
            "not answered during destroy()"
        );
        assert_eq!(after, "Pending", "answered after destroy()");
    }

    /// Writes over rings in whichever mode the kernel and the caller's privileges give, and as
    /// root with `io_uring_zero_copy` zero-copied: every WRITE reaches `write_zero_copy`, whose
    /// `write_to` puts the pages in the file, or whose default bounces them to `write`; a
    /// filesystem whose `zero_copy_writes` is false gets every WRITE copied
    #[test]
    fn writes_over_rings() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping writes_over_rings: {why}");
            return;
        }
        for (zero_copy, write_to, opt_in) in [
            (false, true, true),
            (true, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let case = format!("zero_copy={zero_copy} write_to={write_to} opt_in={opt_in}");
            LINES.lock().clear();
            let m = Mounted::new();
            let fs = super::test::WriteFs {
                zero_copy_writes: opt_in,
                ..super::test::WriteFs::new(write_to)
            };
            let backing = Arc::clone(&fs.backing);
            let (writes, zero_copied) = (fs.writes.clone(), fs.zero_copied.clone());
            let config = Config {
                io_uring_zero_copy: zero_copy,
                ..ring_config()
            };
            let session = Session::new(fs, &m.mountpoint, &config).unwrap();
            let zc_mode = session.io_uring_mode() == IoUringMode::ZeroCopy;
            assert_eq!(
                zc_mode,
                zero_copy && kernel_has_bufpool() && geteuid().is_root(),
                "{case}"
            );
            let bg = session.spawn().unwrap();
            super::test::check_writes(&m.mountpoint, &backing);
            umount_and_join_within(bg, Duration::from_secs(5)).unwrap();
            let (writes, zero_copied) = (
                writes.load(Ordering::SeqCst),
                zero_copied.load(Ordering::SeqCst),
            );
            match (zc_mode && opt_in, write_to) {
                // Every WRITE came zero-copied, and only the bounce calls `write`
                (true, true) => assert!(
                    zero_copied > 0 && writes == 0,
                    "{case}: {zero_copied} {writes}"
                ),
                (true, false) => assert!(
                    zero_copied > 0 && writes == zero_copied,
                    "{case}: {zero_copied} {writes}"
                ),
                // Without the opt-in the file is opened without the flag: every WRITE is copied
                (false, _) => assert!(
                    zero_copied == 0 && writes > 0,
                    "{case}: {zero_copied} {writes}"
                ),
            }
            assert!(
                logged_by("fuser-ring", log::Level::Error, "").is_empty(),
                "{case}\n{}",
                session_log()
            );
            m.finish();
        }
    }

    #[test]
    fn panic_in_fill_on_a_ring_thread_answers_eio() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping panic_in_fill_on_a_ring_thread_answers_eio: {why}");
            return;
        }
        let m = Mounted::new();
        let fs = RingFs {
            panic_fill: Arc::new(AtomicBool::new(true)),
            ..RingFs::default()
        };
        let session = m.session(fs, &ring_config());
        let abort_path = super::test::fusectl_abort_path(&m.mountpoint);
        let abort = || {
            if let Some(path) = &abort_path {
                let _ = std::fs::write(path, b"1");
            }
        };
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || tx.send(session.run()).unwrap());

        let (read_tx, read_rx) = mpsc::channel();
        let path = m.path("hello.txt");
        thread::spawn(move || read_tx.send(std::fs::read(path).map(drop)).unwrap());
        let Ok(read) = read_rx.recv_timeout(Duration::from_secs(5)) else {
            abort();
            panic!("the read the panicking closure owed was never answered");
        };
        assert_eq!(read.unwrap_err().raw_os_error(), Some(libc::EIO));
        let Ok(reply) = rx.recv_timeout(Duration::from_secs(5)) else {
            abort();
            panic!("run did not return after the panic");
        };
        assert_eq!(reply.unwrap_err().to_string(), THREAD_PANICKED);
        if !wait_ring_threads_gone(Duration::from_secs(5)) {
            abort();
            panic!("threads still running: {:?}", thread_names());
        }
        // The unwind guard answered, and the ring left with nothing in the kernel
        let guarded = wait_logged_by(
            "fuser-ring-0",
            log::Level::Warn,
            "reply closure for unique",
            1,
        );
        assert!(!guarded.is_empty(), "{}", session_log());
        let exited = wait_logged(log::Level::Debug, "ring 0 exited, in_kernel=0", 1);
        assert_eq!(exited.len(), 1, "{}", session_log());
        assert!(
            logged_by("fuser-ring-0", log::Level::Warn, "Reply not sent").is_empty(),
            "{}",
            session_log()
        );
        assert!(
            logged_by("fuser-ring-0", log::Level::Error, "").is_empty(),
            "{}",
            session_log()
        );
        m.finish();
    }

    /// Only here does the guard's re-arming matter, because the session survives the panic
    #[test]
    fn panic_in_fill_on_a_foreign_thread_keeps_the_ring_serving() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping panic_in_fill_on_a_foreign_thread_keeps_the_ring_serving: {why}");
            return;
        }
        let m = Mounted::new();
        let panic_fill = Arc::new(AtomicBool::new(true));
        let fs = RingFs {
            fill: true,
            foreign: true,
            panic_fill: panic_fill.clone(),
            ..RingFs::default()
        };
        // One entry per queue, so the re-armed entry is the one that serves again
        let config = Config {
            io_uring_queue_depth: 1,
            ..ring_config()
        };
        let bg = m.session(fs, &config).spawn().unwrap();
        let (read_tx, read_rx) = mpsc::channel();
        let path = m.path("hello.txt");
        thread::spawn(move || read_tx.send(std::fs::read(path).map(drop)).unwrap());
        let read = read_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the read the panicking closure owed was never answered");
        assert_eq!(read.unwrap_err().raw_os_error(), Some(libc::EIO));
        // The guard ran on the filesystem's replier thread, not on the ring thread; the kernel
        // may retry the failed READ, so there can be more than one such line
        let guarded = wait_logged_by(REPLIER, log::Level::Warn, "reply closure for unique", 1);
        assert!(!guarded.is_empty(), "{}", session_log());
        assert!(logged_by("fuser-ring-", log::Level::Warn, "reply closure").is_empty());

        panic_fill.store(false, Ordering::SeqCst);
        read_through_fill(&m);
        umount_and_join_within(bg, Duration::from_secs(5)).unwrap();
        let exited = wait_logged(log::Level::Debug, "ring 0 exited, in_kernel=0", 1);
        assert_eq!(exited.len(), 1, "{}", session_log());
        assert!(
            logged(log::Level::Error, "ring 0").is_empty(),
            "{}",
            session_log()
        );
        // The guard's reply was the only one: the replier thread, where a reply object
        // dropped after the panic would speak up, logged nothing else
        assert!(
            logged_by(REPLIER, log::Level::Warn, "Reply not sent").is_empty(),
            "{}",
            session_log()
        );
        assert!(
            logged_by(REPLIER, log::Level::Error, "").is_empty(),
            "{}",
            session_log()
        );
        m.finish();
    }

    #[test]
    fn two_rings_share_the_queues() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping two_rings_share_the_queues: {why}");
            return;
        }
        let m = Mounted::new();
        let config = Config {
            n_threads: Some(2),
            ..ring_config()
        };
        let session = m.session(RingFs::default(), &config);
        assert_threads("fuser-ring-", 2);
        let created = logged(log::Level::Debug, "queues over 2 rings, depth 8");
        assert_eq!(created.len(), 1, "{created:?}");
        let queues = crate::uring::possible_cpus().unwrap();
        for (index, qids) in crate::uring::partition(queues, 2).iter().enumerate() {
            let text = format!("ring {index} registered");
            assert_eq!(
                wait_logged(log::Level::Debug, &text, 1),
                [format!("io_uring: {text} {} entries", qids.len() * 8)]
            );
        }
        let bg = session.spawn().unwrap();
        assert_threads("fuser-dev", 1);
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        assert_eq!(std::fs::read(m.path("other.txt")).unwrap(), OTHER);
        bg.umount_and_join().unwrap();
        assert_eq!(
            logged(log::Level::Debug, "ring 0 exited, in_kernel=0").len(),
            1
        );
        assert_eq!(
            logged(log::Level::Debug, "ring 1 exited, in_kernel=0").len(),
            1
        );
        m.finish();
    }

    /// The CPUs each thread named `prefix<n>` may run on, by `n`
    fn thread_affinities(prefix: &str) -> Vec<(usize, Vec<usize>)> {
        let mut found: Vec<(usize, Vec<usize>)> = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|task| {
                let task = task.ok()?;
                let name = std::fs::read_to_string(task.path().join("comm")).ok()?;
                let index = name.trim().strip_prefix(prefix)?.parse().ok()?;
                let tid: i32 = task.file_name().to_str()?.parse().ok()?;
                let set = nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(tid)).ok()?;
                let cpus = (0..nix::sched::CpuSet::count())
                    .filter(|&cpu| set.is_set(cpu).unwrap_or(false))
                    .collect();
                Some((index, cpus))
            })
            .collect();
        found.sort();
        found
    }

    /// The CPUs this process may run on
    fn own_cpus() -> Vec<usize> {
        let set = nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(0)).unwrap();
        (0..nix::sched::CpuSet::count())
            .filter(|&cpu| set.is_set(cpu).unwrap_or(false))
            .collect()
    }

    /// A ring for every queue serves one CPU's requests, so its thread runs on that CPU
    #[test]
    fn a_ring_for_every_cpu_runs_on_its_cpu() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping a_ring_for_every_cpu_runs_on_its_cpu: {why}");
            return;
        }
        let queues = usize::from(crate::uring::possible_cpus().unwrap());
        if own_cpus() != (0..queues).collect::<Vec<_>>() {
            eprintln!("skipping a_ring_for_every_cpu_runs_on_its_cpu: not every CPU is ours");
            return;
        }
        let m = Mounted::new();
        let config = Config {
            n_threads: Some(queues),
            ..ring_config()
        };
        let session = m.session(RingFs::default(), &config);
        assert_eq!(session.io_uring_rings(), queues);
        assert_threads("fuser-ring-", queues);
        let pinned: Vec<(usize, Vec<usize>)> = (0..queues).map(|cpu| (cpu, vec![cpu])).collect();
        assert_eq!(thread_affinities("fuser-ring-"), pinned);
        let bg = session.spawn().unwrap();
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        bg.umount_and_join().unwrap();
        m.finish();
    }

    /// Ring pinning narrows only to CPUs already permitted by `sched_getaffinity`, so a
    /// `taskset`-restricted process keeps its rings within its allowed mask
    #[test]
    fn rings_respect_inherited_cpu_affinity() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping rings_respect_inherited_cpu_affinity: {why}");
            return;
        }
        let queues = usize::from(crate::uring::possible_cpus().unwrap());
        let own = own_cpus();
        if queues < 2 || own.len() < 2 {
            eprintln!("skipping rings_respect_inherited_cpu_affinity: fewer than 2 allowed CPUs");
            return;
        }
        let allowed: Vec<usize> = if own.len() >= 3 {
            vec![own[0], own[1]]
        } else {
            vec![own[0]]
        };
        let expected_skipped = queues - allowed.len();
        thread::spawn(move || {
            let mut mask = nix::sched::CpuSet::new();
            for &cpu in &allowed {
                mask.set(cpu).unwrap();
            }
            nix::sched::sched_setaffinity(nix::unistd::Pid::from_raw(0), &mask).unwrap();
            let m = Mounted::new();
            let config = Config {
                io_uring_rings: Some(queues),
                ..ring_config()
            };
            let session = m.session(RingFs::default(), &config);
            assert_eq!(session.io_uring_rings(), queues);
            assert_threads("fuser-ring-", queues);
            let expected: Vec<(usize, Vec<usize>)> = (0..queues)
                .map(|cpu| {
                    if allowed.contains(&cpu) {
                        (cpu, vec![cpu])
                    } else {
                        (cpu, allowed.clone())
                    }
                })
                .collect();
            assert_eq!(thread_affinities("fuser-ring-"), expected);
            assert_eq!(
                logged_by("fuser-ring-", log::Level::Debug, "not in allowed CPU mask").len(),
                expected_skipped
            );
            let bg = session.spawn().unwrap();
            assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
            bg.umount_and_join().unwrap();
            m.finish();
        })
        .join()
        .unwrap();
    }

    /// `io_uring_rings` sizes the ring pool without raising the `/dev/fuse` fallback thread count
    #[test]
    fn io_uring_rings_sizes_rings_without_raising_dev_fuse_fallback_threads() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!(
                "skipping io_uring_rings_sizes_rings_without_raising_dev_fuse_fallback_threads: \
                 {why}"
            );
            return;
        }
        let queues = usize::from(crate::uring::possible_cpus().unwrap());
        if queues < 2 {
            eprintln!(
                "skipping io_uring_rings_sizes_rings_without_raising_dev_fuse_fallback_threads: \
                 one CPU"
            );
            return;
        }
        let dev_threads = if queues >= 3 { 2 } else { 1 };

        // When rings succeed, `io_uring_rings` overrides `n_threads`.
        let m = Mounted::new();
        let config = Config {
            n_threads: Some(dev_threads),
            io_uring_rings: Some(queues),
            ..ring_config()
        };
        let session = m.session(RingFs::default(), &config);
        assert_eq!(session.io_uring_rings(), queues);
        assert_threads("fuser-ring-", queues);
        let bg = session.spawn().unwrap();
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        bg.umount_and_join().unwrap();
        m.finish();

        // When ring creation fails and falls back to `/dev/fuse`, `n_threads` governs the readers.
        let m = Mounted::new();
        let fallback_config = Config {
            n_threads: Some(dev_threads),
            io_uring_rings: Some(queues),
            io_uring_queue_depth: (crate::uring::ring::IORING_MAX_ENTRIES + 1) as u32,
            ..ring_config()
        };
        let session = Session::new(RingFs::default(), &m.mountpoint, &fallback_config).unwrap();
        assert_eq!(session.io_uring_rings(), 0);
        assert_eq!(session.io_uring_mode(), IoUringMode::Off);
        let bg = session.spawn().unwrap();
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        assert_eq!(count_threads("fuser-ring-"), 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while thread_affinities("fuser-").len() != dev_threads {
            assert!(
                Instant::now() < deadline,
                "expected {dev_threads} /dev/fuse reader threads, have {:?}",
                thread_names()
            );
            thread::sleep(Duration::from_millis(5));
        }
        bg.umount_and_join().unwrap();
        m.finish();
    }

    /// A ring that serves several CPUs' queues stays wherever the scheduler puts it
    #[test]
    fn fewer_rings_than_cpus_are_not_pinned() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping fewer_rings_than_cpus_are_not_pinned: {why}");
            return;
        }
        let queues = usize::from(crate::uring::possible_cpus().unwrap());
        if queues < 2 {
            eprintln!("skipping fewer_rings_than_cpus_are_not_pinned: one CPU");
            return;
        }
        let m = Mounted::new();
        let session = m.session(RingFs::default(), &ring_config());
        assert_eq!(session.io_uring_rings(), 1);
        assert_threads("fuser-ring-", 1);
        assert_eq!(thread_affinities("fuser-ring-"), [(0, own_cpus())]);
        let bg = session.spawn().unwrap();
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        bg.umount_and_join().unwrap();
        m.finish();
    }

    /// With a ring there is one `/dev/fuse` reader, so `clone_fd` has nothing to apply to
    #[test]
    fn clone_fd_is_ignored_with_a_ring() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping clone_fd_is_ignored_with_a_ring: {why}");
            return;
        }
        let m = Mounted::new();
        let config = Config {
            n_threads: Some(2),
            clone_fd: true,
            ..ring_config()
        };
        let bg = m.session(RingFs::default(), &config).spawn().unwrap();
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        assert_threads("fuser-dev", 1);
        assert_threads("fuser-ring-", 2);
        assert_eq!(
            logged(log::Level::Debug, "clone_fd has no effect with io_uring").len(),
            1
        );
        bg.umount_and_join().unwrap();
        m.finish();
    }

    #[test]
    fn replying_thread_may_exit_before_the_next_request() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping replying_thread_may_exit_before_the_next_request: {why}");
            return;
        }
        let m = Mounted::new();
        let fs = RingFs {
            foreign: true,
            ..RingFs::default()
        };
        let bg = m.session(fs, &ring_config()).spawn().unwrap();

        let (tx, rx) = mpsc::channel();
        let mountpoint = m.mountpoint.clone();
        thread::spawn(move || {
            // Pin this thread to one CPU so every request lands on the same queue
            let cpu = (0..usize::from(crate::uring::possible_cpus().unwrap()))
                .find(|&cpu| pin_to_cpu(cpu))
                .expect("no CPU accepts this thread");
            for round in 0..5 {
                let meta = std::fs::metadata(mountpoint.join("hello.txt")).unwrap();
                assert_eq!(meta.len(), HELLO.len() as u64);
                let mut file = File::open(mountpoint.join("hello.txt")).unwrap();
                let mut buf = Vec::new();
                file.read_to_end(&mut buf).unwrap();
                assert_eq!(buf, HELLO, "round {round} on cpu {cpu}");
                // Drop the page cache so the next round reads through the ring again
                unsafe {
                    libc::posix_fadvise(
                        std::os::fd::AsRawFd::as_raw_fd(&file),
                        0,
                        0,
                        libc::POSIX_FADV_DONTNEED,
                    )
                };
            }
            tx.send(cpu).unwrap();
        });
        let cpu = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("a request after a replying thread exited must still complete");
        eprintln!("five stat+read rounds completed pinned to cpu {cpu}");
        bg.umount_and_join().unwrap();
        m.finish();
    }

    /// The queues were registered by the ring threads, not by the constructing thread
    #[test]
    fn session_built_on_a_thread_that_exited_still_serves() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping session_built_on_a_thread_that_exited_still_serves: {why}");
            return;
        }
        let m = Mounted::new();
        let mountpoint = m.mountpoint.clone();
        let session = thread::spawn(move || {
            Session::new(RingFs::default(), &mountpoint, &ring_config()).unwrap()
        })
        .join()
        .unwrap();
        assert!(session.ring.is_some());
        let bg = session.spawn().unwrap();
        assert_eq!(std::fs::metadata(&m.mountpoint).unwrap().len(), 0);
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        std::fs::OpenOptions::new()
            .write(true)
            .open(m.path("hello.txt"))
            .unwrap()
            .write_all(b"x")
            .unwrap();
        bg.umount_and_join().unwrap();
        m.finish();
    }

    /// A reply made while the ring thread is inside a callback goes out when the callback returns
    #[test]
    fn foreign_reply_is_batched_behind_the_ring_thread() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping foreign_reply_is_batched_behind_the_ring_thread: {why}");
            return;
        }
        // Idle ring: the reply lands as soon as the replier makes it
        let m = Mounted::new();
        let fs = RingFs {
            delay_other: Duration::from_millis(100),
            ..RingFs::default()
        };
        let bg = m.session(fs, &ring_config()).spawn().unwrap();
        let started = Instant::now();
        assert_eq!(std::fs::read(m.path("other.txt")).unwrap(), OTHER);
        let took = started.elapsed();
        assert!(
            took < Duration::from_millis(600),
            "idle-ring wake took {took:?}"
        );
        bg.umount_and_join().unwrap();
        m.finish();

        // Busy ring: other.txt's read returns at once and its replier waits until hello.txt's
        // read has been dispatched, which parks the ring thread inside `read`. The reply
        // committed into the parked ring only goes out when `read` returns
        let park = Duration::from_millis(500);
        let m = Mounted::new();
        let (hello_tx, hello_rx) = mpsc::channel();
        let (other_tx, other_rx) = mpsc::channel();
        let (release_tx, gate_rx) = mpsc::channel();
        let (replied_tx, replied_rx) = mpsc::channel();
        let fs = RingFs {
            park_hello: park,
            hello_read: Some(hello_tx),
            other_read: Some(other_tx),
            other_gate: Mutex::new(Some(gate_rx)),
            release_other: Some(release_tx),
            other_replied: Some(replied_tx),
            ..RingFs::default()
        };
        let bg = m.session(fs, &ring_config()).spawn().unwrap();
        // Warm the lookups so the timed reads are the only requests in flight
        std::fs::metadata(m.path("other.txt")).unwrap();
        std::fs::metadata(m.path("hello.txt")).unwrap();
        let read_at = |name: &str| {
            let path = m.path(name);
            thread::spawn(move || {
                std::fs::read(path).unwrap();
                Instant::now()
            })
        };
        let other = read_at("other.txt");
        other_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let hello = read_at("hello.txt");
        let hello_dispatched = hello_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let other_replied = replied_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let other_done = other.join().unwrap();
        let hello_done = hello.join().unwrap();
        // The reply was made into the parked ring, or the run says nothing
        let replied_after = other_replied.duration_since(hello_dispatched);
        assert!(
            replied_after < park,
            "other.txt was replied {replied_after:?} after hello.txt parked the ring thread for {park:?}"
        );
        let waited = other_done.duration_since(hello_dispatched);
        eprintln!(
            "other.txt replied {replied_after:?} after hello.txt parked; done {waited:?} later"
        );
        assert!(
            waited >= park - Duration::from_millis(100),
            "other.txt completed {waited:?} after hello.txt parked the ring thread for {park:?}"
        );
        assert!(
            other_done.saturating_duration_since(hello_done) < Duration::from_millis(500),
            "other.txt completed {:?} after hello.txt returned",
            other_done.saturating_duration_since(hello_done)
        );
        bg.umount_and_join().unwrap();
        m.finish();
    }

    #[test]
    fn requests_before_run_wait_for_run() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping requests_before_run_wait_for_run: {why}");
            return;
        }
        let m = Mounted::new();
        let session = m.session(RingFs::default(), &ring_config());
        let (tx, rx) = mpsc::channel();
        let path = m.path("hello.txt");
        thread::spawn(move || tx.send(std::fs::metadata(path).map(|m| m.len())).unwrap());
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "nothing serves the mount before run"
        );
        let bg = session.spawn().unwrap();
        let len = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("run must serve the waiting request")
            .unwrap();
        assert_eq!(len, HELLO.len() as u64);
        bg.umount_and_join().unwrap();
        m.finish();
    }

    /// A request fetched before the drop is answered EIO
    #[test]
    fn dropped_session_unmounts_and_drains() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping dropped_session_unmounts_and_drains: {why}");
            return;
        }
        let m = Mounted::new();
        let destroyed = Arc::new(AtomicUsize::new(0));
        let fs = RingFs {
            destroyed: destroyed.clone(),
            ..RingFs::default()
        };
        let session = m.session(fs, &ring_config());
        let (tx, rx) = mpsc::channel();
        let path = m.path("hello.txt");
        thread::spawn(move || {
            let _ = tx.send(std::fs::metadata(path).map(drop));
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "nothing serves the mount before run"
        );
        drop(session);
        assert_eq!(destroyed.load(Ordering::SeqCst), 1);
        let err = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the fetched request was not answered")
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO), "{err}");
        m.finish();
        // The ring unit tests log the same line for their fake rings, which are numbered 7
        assert_eq!(
            logged(
                log::Level::Error,
                "ring 0 serving EIO until the connection ends"
            )
            .len(),
            1
        );
        assert_eq!(
            logged(log::Level::Debug, "ring 0 exited, in_kernel=0").len(),
            1
        );
        assert!(logged(log::Level::Error, &format!("leaking {}", reserved_bytes(8))).is_empty());
    }

    #[test]
    fn dropped_from_fd_session_aborts_the_connection() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping dropped_from_fd_session_aborts_the_connection: {why}");
            return;
        }
        if !geteuid().is_root() {
            eprintln!(
                "skipping dropped_from_fd_session_aborts_the_connection: mount(2) needs root"
            );
            return;
        }
        /// Detaches the hand-made mount however the test ends
        struct Detach(std::path::PathBuf);
        impl Drop for Detach {
            fn drop(&mut self) {
                let _ = nix::mount::umount2(&self.0, nix::mount::MntFlags::MNT_DETACH);
            }
        }
        let tmp = ManuallyDrop::new(tempfile::tempdir().unwrap());
        let mountpoint = tmp.path().canonicalize().unwrap();
        // A plain file rather than a `DevFuse`, so that the session takes the only descriptor
        let device = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(DevFuse::PATH)
            .unwrap();
        let options = format!(
            "fd={},rootmode=40000,user_id={},group_id={}",
            std::os::fd::AsRawFd::as_raw_fd(&device),
            nix::unistd::getuid(),
            nix::unistd::getgid()
        );
        nix::mount::mount(
            Some("/dev/fuse"),
            &mountpoint,
            Some("fuse"),
            nix::mount::MsFlags::MS_NOSUID | nix::mount::MsFlags::MS_NODEV,
            Some(options.as_str()),
        )
        .unwrap();
        let detach = Detach(mountpoint.clone());
        let fd = OwnedFd::from(device);
        let session =
            Session::from_fd(RingFs::default(), fd, SessionACL::Owner, ring_config()).unwrap();
        assert!(session.ring.is_some());
        let before = wait_logged(log::Level::Debug, "ring 0 registered", 1);
        assert_eq!(before.len(), 1, "{before:?}");
        drop(session);

        // Nothing serves the mount any more, so a stat either fails once the connection is
        // aborted or blocks. While the ring's commands are being cancelled, a request the
        // kernel hands to one of them ends with ECANCELED (`fuse_uring_send_in_task`), so that
        // is retried until the abort answers
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut cancelled = 0;
        let err = loop {
            let (tx, rx) = mpsc::channel();
            let path = mountpoint.clone();
            thread::spawn(move || tx.send(std::fs::metadata(path).map(drop)).unwrap());
            let left = deadline.saturating_duration_since(Instant::now());
            let err = rx
                .recv_timeout(left)
                .unwrap_or_else(|_| {
                    panic!("the connection was not aborted ({cancelled} ECANCELED before)")
                })
                .expect_err("a stat with nothing serving the mount succeeded");
            if err.raw_os_error() != Some(libc::ECANCELED) {
                break err;
            }
            cancelled += 1;
            thread::sleep(Duration::from_millis(10));
        };
        assert!(
            matches!(
                err.raw_os_error(),
                Some(libc::ENOTCONN | libc::ECONNABORTED)
            ),
            "{err} after {cancelled} ECANCELED"
        );
        if cancelled > 0 {
            eprintln!("the abort answered {err} after {cancelled} ECANCELED stats");
        }
        assert!(wait_ring_threads_gone(Duration::from_secs(5)));
        // The ring unit tests log the same lines for their fake rings, which are numbered 7
        let abandoned = wait_logged(log::Level::Error, "ring 0 abandoning", 1);
        assert_eq!(abandoned.len(), 1, "{abandoned:?}");
        assert!(abandoned[0].contains("from_fd session was dropped before it was run"));
        let leaked = format!("leaking {} bytes", reserved_bytes(8));
        assert_eq!(wait_logged(log::Level::Error, &leaked, 1).len(), 1);
        drop(detach);
        assert_not_mounted(&mountpoint);
        ManuallyDrop::into_inner(tmp);
    }

    /// Pins the calling thread to `cpu`; false when that CPU cannot run it (offline)
    fn pin_to_cpu(cpu: usize) -> bool {
        // SAFETY: a zeroed cpu_set_t is valid, and the libc macros only touch it.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu, &mut set);
            libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &set) == 0
        }
    }

    /// The ring modes a session can be asked for, with the mode it must then report
    fn ring_modes() -> [(IoUringMode, Config); 4] {
        [
            (
                IoUringMode::PerEntry,
                Config {
                    io_uring_bufpool: false,
                    ..ring_config()
                },
            ),
            (IoUringMode::Bufpool, ring_config()),
            (
                IoUringMode::Bufpool,
                Config {
                    io_uring_register_bufpool: true,
                    ..ring_config()
                },
            ),
            (
                IoUringMode::ZeroCopy,
                Config {
                    io_uring_zero_copy: true,
                    ..ring_config()
                },
            ),
        ]
    }

    /// Dropping a session while the filesystem holds requests, in every ring mode: the drop
    /// detaches the mount, which the held clients keep alive, so it stops waiting for the
    /// connection to end after `UNMOUNT_WAIT` and leaves the session serving them; once they
    /// are answered the connection ends, and so must the session, with no ring thread left
    #[test]
    fn dropping_a_session_with_requests_in_flight_leaves_no_ring_thread() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping dropping_a_session_with_requests_in_flight: {why}");
            return;
        }
        const CLIENTS: usize = 4;
        for (want, config) in ring_modes() {
            let m = Mounted::new();
            let held = Arc::new(Mutex::new(Vec::new()));
            let fs = RingFs {
                hold_getattr: Some(held.clone()),
                ..RingFs::default()
            };
            let session = m.session(fs, &config);
            let mode = session.io_uring_mode();
            let bg = session.spawn().unwrap();
            if mode != want {
                // Pools need Linux 7.3, zero-copy CAP_SYS_ADMIN as well
                eprintln!("skipping {want:?}: the session got {mode:?}");
                umount_and_join_within(bg, Duration::from_secs(5)).unwrap();
                m.finish();
                continue;
            }
            let stats: Vec<_> = (0..CLIENTS)
                .map(|_| {
                    let path = m.mountpoint.clone();
                    thread::spawn(move || std::fs::metadata(path).map(drop))
                })
                .collect();
            let deadline = Instant::now() + Duration::from_secs(10);
            while held.lock().len() < CLIENTS {
                assert!(
                    Instant::now() < deadline,
                    "{mode:?}: {} of {CLIENTS} requests arrived",
                    held.lock().len()
                );
                thread::sleep(Duration::from_millis(10));
            }

            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                drop(bg);
                let _ = tx.send(());
            });
            rx.recv_timeout(UNMOUNT_WAIT + Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("{mode:?}: dropping the session blocked"));
            for reply in held.lock().drain(..) {
                reply.attr(&Duration::ZERO, &RingFs::attr(INodeNo::ROOT));
            }
            for stat in stats {
                stat.join().unwrap().unwrap();
            }
            super::test::detach(&m.mountpoint);
            m.finish();
        }
    }

    /// A `statx` of `file` that asks the filesystem past the kernel's attributes: a `GETATTR`
    /// with its handle
    fn fstatx_forced(file: &std::fs::File) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: an open descriptor, an empty C string, and a `statx` buffer the call fills.
        let statted = unsafe {
            let mut buf = std::mem::zeroed::<libc::statx>();
            libc::statx(
                file.as_raw_fd(),
                c"".as_ptr(),
                libc::AT_EMPTY_PATH | libc::AT_STATX_FORCE_SYNC,
                libc::STATX_BASIC_STATS,
                &mut buf,
            )
        };
        if statted == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// How long a `GETATTR` of `file` from a thread pinned to `cpu` took, `None` past `wait`;
    /// one still waiting is left to end in `stuck`
    fn probe_getattr(
        cpu: usize,
        file: &Arc<std::fs::File>,
        wait: Duration,
        stuck: &mut Vec<thread::JoinHandle<()>>,
    ) -> Option<Duration> {
        let (tx, rx) = mpsc::channel();
        let file = Arc::clone(file);
        let probe = thread::spawn(move || {
            assert!(pin_to_cpu(cpu), "pinning to CPU {cpu}");
            let start = Instant::now();
            fstatx_forced(&file).unwrap();
            let _ = tx.send(start.elapsed());
        });
        match rx.recv_timeout(wait) {
            Ok(took) => {
                probe.join().unwrap();
                Some(took)
            }
            Err(_) => {
                stuck.push(probe);
                None
            }
        }
    }

    /// The bursts of `a_burst_held_below_the_depth_holds_back_no_other_request_of_its_cpu`
    const BURSTS: [usize; 4] = [4, 8, 16, 24];

    /// The queue depth that test serves with: `FUSER_TEST_BURST_DEPTH`, else 32, past every
    /// burst and the two requests sent beside it
    fn burst_depth() -> u32 {
        std::env::var("FUSER_TEST_BURST_DEPTH").map_or(32, |depth| {
            depth
                .trim()
                .parse()
                .expect("FUSER_TEST_BURST_DEPTH is a queue depth")
        })
    }

    /// A request the filesystem holds keeps its ring entry until it is answered, and the kernel
    /// queues a request of a CPU whose queue has no entry left behind that queue's earlier
    /// ones, even one the filesystem answers at once. A burst of `GETATTR`s from one CPU that
    /// the filesystem holds, of fewer requests than the queue's depth, so leaves an entry for a
    /// `GETATTR` the filesystem answers at once: one sent from that CPU amid the burst, one sent
    /// from it once the burst is held, and one from another CPU. For bursts of 4, 8, 16 and 24,
    /// a buffer per entry, at the depth `FUSER_TEST_BURST_DEPTH` (32 by default). At a depth no
    /// deeper than a burst, as fuser's default of 8 is for all but the first, that CPU's
    /// `GETATTR`s wait until one of the held is answered, and the test fails.
    #[test]
    fn a_burst_held_below_the_depth_holds_back_no_other_request_of_its_cpu() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!(
                "skipping a_burst_held_below_the_depth_holds_back_no_other_request_of_its_cpu: \
                 {why}"
            );
            return;
        }
        let allowed = nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(0)).unwrap();
        let cpus: Vec<usize> = (0..nix::sched::CpuSet::count())
            .filter(|&cpu| allowed.is_set(cpu).unwrap_or(false))
            .collect();
        if cpus.len() < 2 {
            eprintln!(
                "skipping a_burst_held_below_the_depth_holds_back_no_other_request_of_its_cpu: \
                 one CPU"
            );
            return;
        }
        let (same, other) = (cpus[0], cpus[1]);
        let depth = burst_depth();
        let answered_within =
            |took: Option<Duration>| took.is_some_and(|took| took < Duration::from_secs(1));
        let mut failures = Vec::new();
        for burst in BURSTS {
            let m = Mounted::new();
            let held = Arc::new(Mutex::new(Vec::new()));
            let fs = RingFs {
                hold_getattr: Some(held.clone()),
                hold_getattr_of: Some(HELLO_INO),
                ..RingFs::default()
            };
            let config = Config {
                io_uring_bufpool: false,
                io_uring_queue_depth: depth,
                ..ring_config()
            };
            let session = m.session(fs, &config);
            assert_eq!(session.io_uring_mode(), IoUringMode::PerEntry);
            let bg = session.spawn().unwrap();
            let hello = Arc::new(std::fs::File::open(m.path("hello.txt")).unwrap());
            let answered = Arc::new(std::fs::File::open(m.path("other.txt")).unwrap());
            let go = Arc::new(std::sync::Barrier::new(burst + 2));
            let parked: Vec<_> = (0..burst)
                .map(|_| {
                    let hello = Arc::clone(&hello);
                    let go = Arc::clone(&go);
                    thread::spawn(move || {
                        assert!(pin_to_cpu(same), "pinning to CPU {same}");
                        go.wait();
                        fstatx_forced(&hello)
                    })
                })
                .collect();
            // Sent with the burst, from its CPU, once some of it has gone out
            let (tx, rx) = mpsc::channel();
            let amid = {
                let answered = Arc::clone(&answered);
                let go = Arc::clone(&go);
                thread::spawn(move || {
                    assert!(pin_to_cpu(same), "pinning to CPU {same}");
                    go.wait();
                    for _ in 0..burst / 2 {
                        thread::yield_now();
                    }
                    let start = Instant::now();
                    fstatx_forced(&answered).unwrap();
                    let _ = tx.send(start.elapsed());
                })
            };
            go.wait();
            let amid_took = rx.recv_timeout(Duration::from_secs(3)).ok();
            let deadline = Instant::now() + Duration::from_secs(10);
            while held.lock().len() < burst.min(depth as usize) {
                assert!(
                    Instant::now() < deadline,
                    "burst {burst}: {} of the held requests arrived",
                    held.lock().len()
                );
                thread::sleep(Duration::from_millis(10));
            }
            // The rest of the burst, past the depth, waits in the kernel
            thread::sleep(Duration::from_millis(500));
            let held_at_probe = held.lock().len();
            let mut stuck = Vec::new();
            let same_took = probe_getattr(same, &answered, Duration::from_secs(3), &mut stuck);
            let other_took = probe_getattr(other, &answered, Duration::from_secs(3), &mut stuck);
            eprintln!(
                "depth {depth}, a burst of {burst} from CPU {same}, {held_at_probe} held: a \
                 GETATTR amid it took {amid_took:?}, after it {same_took:?}, from CPU {other} \
                 {other_took:?}"
            );
            for (what, took) in [
                (format!("amid it from CPU {same}"), amid_took),
                (format!("after it from CPU {same}"), same_took),
                (format!("from CPU {other}"), other_took),
            ] {
                if !answered_within(took) {
                    failures.push(format!(
                        "depth {depth}, a burst of {burst} held: a GETATTR {what} took {took:?}"
                    ));
                }
            }
            // Each answer lets a queued request into an entry, which is held in turn
            let mut done = 0;
            let deadline = Instant::now() + Duration::from_secs(20);
            while done < burst || !stuck.iter().all(|t| t.is_finished()) || !amid.is_finished() {
                assert!(
                    Instant::now() < deadline,
                    "burst {burst}: the held requests never ended"
                );
                for reply in held.lock().drain(..) {
                    reply.attr(&Duration::ZERO, &RingFs::attr(HELLO_INO));
                    done += 1;
                }
                thread::sleep(Duration::from_millis(10));
            }
            for parked in parked {
                parked.join().unwrap().unwrap();
            }
            amid.join().unwrap();
            for probe in stuck {
                probe.join().unwrap();
            }
            // Open files would keep the connection, and so the session, alive past the unmount
            drop((hello, answered));
            umount_and_join_within(bg, Duration::from_secs(5)).unwrap();
            m.finish();
        }
        assert!(failures.is_empty(), "held back:\n{}", failures.join("\n"));
    }

    /// With depth 1 and a request held on every queue nothing of the ring's is in the kernel
    #[test]
    fn teardown_ends_a_ring_whose_entries_are_all_held() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping teardown_ends_a_ring_whose_entries_are_all_held: {why}");
            return;
        }
        let Some(_fusectl) = super::test::Fusectl::ensure() else {
            eprintln!("skipping teardown_ends_a_ring_whose_entries_are_all_held: no fusectl");
            return;
        };
        let m = Mounted::new();
        let held = Arc::new(Mutex::new(Vec::new()));
        let fs = RingFs {
            hold_getattr: Some(held.clone()),
            ..RingFs::default()
        };
        let config = Config {
            io_uring_queue_depth: 1,
            ..ring_config()
        };
        let bg = m.session(fs, &config).spawn().unwrap();
        let abort_path =
            super::test::fusectl_abort_path(&m.mountpoint).expect("fusectl is mounted");

        // Held requests are only ever ended by the abort; a failure before it would leave
        // their threads unkillable and this process unable to exit
        let abort = || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&abort_path)
                .unwrap()
                .write_all(b"1")
                .unwrap();
        };

        // One unanswered request from every CPU, so that every queue's single entry is held
        let n_queues = usize::from(crate::uring::possible_cpus().unwrap());
        let (tx, rx) = mpsc::channel();
        let stats: Vec<_> = (0..n_queues)
            .map(|cpu| {
                let path = m.mountpoint.clone();
                let tx = tx.clone();
                thread::spawn(move || {
                    let pinned = pin_to_cpu(cpu);
                    tx.send(pinned).unwrap();
                    pinned.then(|| std::fs::metadata(path).map(drop))
                })
            })
            .collect();
        let pinned = rx.iter().take(n_queues).filter(|ok| *ok).count();
        if pinned < n_queues {
            eprintln!(
                "{} of {n_queues} CPUs are offline; their entries stay in the kernel",
                n_queues - pinned
            );
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while held.lock().len() < pinned {
            if Instant::now() > deadline {
                let arrived = held.lock().len();
                abort();
                panic!("only {arrived} of {pinned} requests arrived");
            }
            thread::sleep(Duration::from_millis(10));
        }

        // Abort the connection: the held requests fail, and no CQE reaches the ring
        abort();
        umount_and_join_within(bg, Duration::from_secs(5)).unwrap();
        for stat in stats {
            // Threads that could not be pinned made no request
            let Some(result) = stat.join().unwrap() else {
                continue;
            };
            let err = result.unwrap_err();
            assert!(
                matches!(
                    err.raw_os_error(),
                    Some(libc::ENOTCONN | libc::ECONNABORTED)
                ),
                "{err}"
            );
        }
        let exited = logged(log::Level::Debug, "ring 0 exited");
        assert_eq!(exited.len(), 1, "{exited:?}");
        assert_eq!(
            exited[0],
            format!("io_uring: ring 0 exited, in_kernel=0 outstanding={pinned}")
        );
        // The replies come too late and are dropped quietly
        held.lock().clear();
        let dropped = logged(log::Level::Debug, "dropping reply for unique");
        assert_eq!(
            dropped
                .iter()
                .filter(|l| l.ends_with("after ring 0 exited"))
                .count(),
            pinned
        );
        // A ring refusal of the late replies; a /dev/fuse test running alongside may log the
        // same prefix with a different cause
        assert!(
            logged(
                log::Level::Error,
                "Failed to send FUSE reply: duplicate reply"
            )
            .is_empty()
        );
        assert!(
            logged(
                log::Level::Error,
                "Failed to send FUSE reply: reply after the connection ended"
            )
            .is_empty()
        );
        assert!(logged(log::Level::Error, &format!("leaking {}", reserved_bytes(1))).is_empty());

        // The dead mount stays in the table after an abort, as after any abort
        super::test::detach(&m.mountpoint);
        m.finish();
    }

    /// The ring twin of `test::panic_in_callback_ends_the_session`
    #[test]
    fn panic_on_a_ring_thread_ends_the_session() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping panic_on_a_ring_thread_ends_the_session: {why}");
            return;
        }
        let m = Mounted::new();
        let destroyed = Arc::new(AtomicUsize::new(0));
        let fs = RingFs {
            panic_getattr: true,
            destroyed: destroyed.clone(),
            ..RingFs::default()
        };
        let session = m.session(fs, &ring_config());
        // Ends the connection if the session fails to, so a failure here cannot wedge the host
        let abort_path = super::test::fusectl_abort_path(&m.mountpoint);
        let abort = || {
            if let Some(path) = &abort_path {
                let _ = std::fs::write(path, b"1");
            }
        };
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || tx.send(session.run()).unwrap());

        // The dropped reply answers with EIO, so this returns once the panic has happened
        let (stat_tx, stat_rx) = mpsc::channel();
        let path = m.mountpoint.clone();
        thread::spawn(move || stat_tx.send(std::fs::metadata(path).map(drop)).unwrap());
        let Ok(stat) = stat_rx.recv_timeout(Duration::from_secs(5)) else {
            abort();
            panic!("the request the panicking callback owed was never answered");
        };
        assert_eq!(stat.unwrap_err().raw_os_error(), Some(libc::EIO));
        let Ok(reply) = rx.recv_timeout(Duration::from_secs(5)) else {
            abort();
            panic!("run did not return after the panic");
        };
        assert_eq!(reply.unwrap_err().to_string(), THREAD_PANICKED);
        if !wait_ring_threads_gone(Duration::from_secs(5)) {
            abort();
            panic!("threads still running: {:?}", thread_names());
        }
        // The detached threads finish their exit work after `run` returned
        assert!(
            wait_until(|| destroyed.load(Ordering::SeqCst) == 1),
            "destroyed {} times\n{}",
            destroyed.load(Ordering::SeqCst),
            session_log()
        );
        assert_eq!(unwound_replies(), 1, "{}", session_log());
        let exited = wait_logged(log::Level::Debug, "ring 0 exited, in_kernel=0", 1);
        assert_eq!(exited.len(), 1, "{}", session_log());
        m.finish();
    }

    /// Scoped by thread because the `/dev/fuse` panic test logs the same line from its reader
    fn unwound_replies() -> usize {
        wait_logged_by(
            "fuser-ring-0",
            log::Level::Warn,
            "Reply not sent for operation",
            1,
        )
        .len()
    }

    /// A mount nobody answers fails the test instead of wedging it
    fn stat_within(path: &Path, timeout: Duration) -> io::Result<()> {
        let (tx, rx) = mpsc::channel();
        let target = path.to_path_buf();
        thread::spawn(move || tx.send(std::fs::metadata(target).map(drop)));
        rx.recv_timeout(timeout)
            .unwrap_or_else(|_| panic!("stat {} was not answered", path.display()))
    }

    #[test]
    fn spawned_ring_session_answers_eio_after_a_panic() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping spawned_ring_session_answers_eio_after_a_panic: {why}");
            return;
        }
        let m = Mounted::new();
        let fs = RingFs {
            panic_getattr: true,
            ..RingFs::default()
        };
        let bg = m.session(fs, &ring_config()).spawn().unwrap();
        let stat = stat_within(&m.mountpoint, Duration::from_secs(5));
        assert_eq!(stat.unwrap_err().raw_os_error(), Some(libc::EIO));
        assert!(
            wait_until(|| bg.guard.as_ref().unwrap().is_finished()),
            "run did not return after the panic\n{}",
            session_log()
        );
        let stat = stat_within(&m.mountpoint, Duration::from_secs(5));
        assert_eq!(stat.unwrap_err().raw_os_error(), Some(libc::EIO));
        assert_eq!(
            unwound_replies(),
            1,
            "the second stat reached the filesystem\n{}",
            session_log()
        );
        let err = umount_and_join_within(bg, Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.to_string(), THREAD_PANICKED);
        m.finish();
    }

    #[test]
    fn oversized_depth_falls_back_to_dev_fuse() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping oversized_depth_falls_back_to_dev_fuse: {why}");
            return;
        }
        let m = Mounted::new();
        let queues = usize::from(crate::uring::possible_cpus().unwrap());
        let depth = (crate::uring::ring::IORING_MAX_ENTRIES / queues + 1) as u32;
        let config = Config {
            io_uring_queue_depth: depth,
            ..ring_config()
        };
        let session = Session::new(RingFs::default(), &m.mountpoint, &config).unwrap();
        assert!(session.ring.is_none());
        assert!(!session.negotiated.contains(InitFlags::FUSE_OVER_IO_URING));
        let warned = logged(log::Level::Warn, "io_uring requested but");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert_eq!(
            warned[0],
            format!(
                "io_uring requested but {queues} queues x depth {depth} exceed the 32768 entries \
                 an io_uring holds (lower io_uring_queue_depth or raise io_uring_rings); using \
                 /dev/fuse"
            )
        );
        assert!(
            logged(log::Level::Debug, "queues over").is_empty(),
            "no ring was created"
        );
        let bg = session.spawn().unwrap();
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        assert_eq!(count_threads("fuser-ring-"), 0);
        bg.umount_and_join().unwrap();
        m.finish();
    }

    #[test]
    fn late_reply_after_the_connection_ended_is_not_an_error() {
        let _serial = serial();
        let send = |conn_dead: bool| {
            let commit = crate::uring::ring::test::refused_commit(conn_dead);
            <ReplyRaw as Reply>::new(ll::RequestId(7), ReplySender::ring(commit))
                .send_ll(&ResponseEmpty);
        };
        // Scoped to the ring's causes: a /dev/fuse test running alongside may log the same
        // prefix at error
        let demoted = "Failed to send FUSE reply: reply after the connection ended";
        let duplicate = "Failed to send FUSE reply: duplicate reply";
        send(true);
        assert_eq!(logged(log::Level::Debug, demoted).len(), 1);
        assert!(logged(log::Level::Error, demoted).is_empty());
        send(false);
        assert_eq!(logged(log::Level::Error, duplicate).len(), 1);
        assert!(logged(log::Level::Debug, duplicate).is_empty());
    }

    /// The ring twin of `test::session_ends_cleanly_after_abort`
    #[test]
    fn ring_session_ends_cleanly_after_abort() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping ring_session_ends_cleanly_after_abort: {why}");
            return;
        }
        let Some(_fusectl) = super::test::Fusectl::ensure() else {
            eprintln!("skipping ring_session_ends_cleanly_after_abort: no fusectl");
            return;
        };
        let m = Mounted::new();
        let fs = RingFs {
            abort_error: true,
            ..RingFs::default()
        };
        let session = m.session(fs, &ring_config());
        assert!(session.negotiated.contains(InitFlags::FUSE_ABORT_ERROR));
        let bg = session.spawn().unwrap();
        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        let abort_path =
            super::test::fusectl_abort_path(&m.mountpoint).expect("fusectl is mounted");
        std::fs::write(abort_path, b"1").unwrap();
        umount_and_join_within(bg, Duration::from_secs(5))
            .expect("session must end cleanly after the connection was aborted");
        let exited = logged(log::Level::Debug, "ring 0 exited");
        assert_eq!(
            exited,
            ["io_uring: ring 0 exited, in_kernel=0 outstanding=0"]
        );
        assert!(logged(log::Level::Error, "ring 0").is_empty());
        // The dead mount stays in the table after an abort, as after any abort
        super::test::detach(&m.mountpoint);
        m.finish();
    }

    /// A mounted `AsyncFilesystem` with `Resume::RingThread`: a read that waits for a tokio
    /// timer goes on on its ring's thread and answers, and a session whose method waits on a
    /// ring's thread when the connection is aborted ends cleanly
    #[cfg(feature = "tokio")]
    #[test]
    fn a_ring_session_resumes_methods_on_its_ring_threads_and_ends_after_abort() {
        use crate::asynchronous::AsyncAdapter;
        use crate::asynchronous::AsyncFilesystem;
        use crate::asynchronous::AttrResponse;
        use crate::asynchronous::EntryResponse;
        use crate::asynchronous::ReadResponse;
        use crate::asynchronous::RequestContext;
        use crate::asynchronous::Resume;

        const TTL: Duration = Duration::from_secs(1);
        /// Reads `hello.txt` after a timer, and never answers a read of `other.txt`
        struct Waiting(Mutex<mpsc::Sender<String>>);
        impl AsyncFilesystem for Waiting {
            async fn lookup(
                &self,
                _: &RequestContext,
                _: INodeNo,
                name: &OsStr,
            ) -> crate::asynchronous::Result<EntryResponse> {
                let ino = RingFs::ino_of(name).ok_or(Errno::ENOENT)?;
                Ok(EntryResponse::new(
                    TTL,
                    TTL,
                    RingFs::attr(ino),
                    Generation(0),
                ))
            }
            async fn getattr(
                &self,
                _: &RequestContext,
                ino: INodeNo,
                _: Option<FileHandle>,
            ) -> crate::asynchronous::Result<AttrResponse> {
                Ok(AttrResponse::new(TTL, RingFs::attr(ino)))
            }
            async fn read(
                &self,
                _: &RequestContext,
                ino: INodeNo,
                _: FileHandle,
                offset: u64,
                size: u32,
                _: crate::OpenFlags,
                _: Option<crate::LockOwner>,
            ) -> crate::asynchronous::Result<ReadResponse> {
                if ino == OTHER_INO {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
                let name = thread::current().name().unwrap_or("?").to_string();
                self.0.lock().send(name).unwrap();
                Ok(ReadResponse::new(RingFs::content(ino, offset, size)))
            }
        }

        let _serial = serial();
        let test = "a_ring_session_resumes_methods_on_its_ring_threads_and_ends_after_abort";
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping {test}: {why}");
            return;
        }
        let Some(_fusectl) = super::test::Fusectl::ensure() else {
            eprintln!("skipping {test}: no fusectl");
            return;
        };
        let m = Mounted::new();
        let (went_on, threads) = mpsc::channel();
        let fs = AsyncAdapter::new(Waiting(Mutex::new(went_on))).resume_on(Resume::RingThread);
        let session = Session::new(fs, &m.mountpoint, &ring_config()).unwrap();
        assert!(session.ring.is_some(), "the kernel offered the ring");
        let bg = session.spawn().unwrap();

        assert_eq!(std::fs::read(m.path("hello.txt")).unwrap(), HELLO);
        let went_on = threads.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(went_on.starts_with("fuser-ring-"), "went on on {went_on}");

        let other = m.path("other.txt");
        let reader = thread::spawn(move || std::fs::read(other));
        thread::sleep(Duration::from_millis(200));
        assert!(!reader.is_finished(), "the read of other.txt waits");
        let abort_path =
            super::test::fusectl_abort_path(&m.mountpoint).expect("fusectl is mounted");
        std::fs::write(abort_path, b"1").unwrap();
        assert!(reader.join().unwrap().is_err(), "the aborted read fails");
        umount_and_join_within(bg, Duration::from_secs(5))
            .expect("session must end cleanly after the connection was aborted");
        super::test::detach(&m.mountpoint);
        m.finish();
    }

    /// The kernel sends the interrupt of a request that came over a ring through `/dev/fuse`,
    /// and it reaches the filesystem as it does over `/dev/fuse` alone
    #[test]
    fn interrupt_of_a_ring_request_reaches_the_filesystem() {
        let _serial = serial();
        if let Some(why) = uring_unavailable() {
            eprintln!("skipping interrupt_of_a_ring_request_reaches_the_filesystem: {why}");
            return;
        }
        super::test::check_interrupt_reaches_the_filesystem(&ring_config());
    }

    /// Where the kernel advertises the transport the runtime tests must have run, not skipped
    #[test]
    fn fuse_over_io_uring_tests_ran() {
        let advertised = std::fs::read_to_string("/sys/module/fuse/parameters/enable_uring")
            .is_ok_and(|v| v.trim() == "Y");
        if !advertised {
            eprintln!("skipping fuse_over_io_uring_tests_ran: fuse.enable_uring is not Y");
            return;
        }
        if let Some(why) = uring_unavailable() {
            panic!("the kernel advertises FUSE_OVER_IO_URING but the ring tests skipped: {why}");
        }
    }

    /// `Session::from_fd` over a socketpair standing in for the kernel; `close_peer` closes the
    /// kernel end first so the INIT reply cannot be written
    fn from_fd_over_socketpair(
        flags: InitFlags,
        close_peer: bool,
        config: Config,
    ) -> (io::Result<Session<RingFs>>, OwnedFd) {
        from_fd_over_socketpair_with(RingFs::default(), flags, close_peer, config)
    }

    /// `from_fd_over_socketpair` serving `fs`
    fn from_fd_over_socketpair_with(
        fs: RingFs,
        flags: InitFlags,
        close_peer: bool,
        config: Config,
    ) -> (io::Result<Session<RingFs>>, OwnedFd) {
        use std::os::fd::AsRawFd;

        use zerocopy::IntoBytes;

        use crate::ll::fuse_abi::fuse_in_header;
        use crate::ll::fuse_abi::fuse_init_in;
        use crate::ll::fuse_abi::fuse_opcode;
        use crate::uring::fetch::test::in_header;

        let (kernel, daemon) = nix::sys::socket::socketpair(
            nix::sys::socket::AddressFamily::Unix,
            nix::sys::socket::SockType::Stream,
            None,
            nix::sys::socket::SockFlag::SOCK_CLOEXEC,
        )
        .unwrap();
        let (flags_lo, flags_hi) = (flags | InitFlags::FUSE_INIT_EXT).pair();
        let len = (size_of::<fuse_in_header>() + size_of::<fuse_init_in>()) as u32;
        let header = in_header(len, fuse_opcode::FUSE_INIT as u32, 1);
        let arg = fuse_init_in {
            major: 7,
            minor: 45,
            max_readahead: 65536,
            flags: flags_lo,
            flags2: flags_hi,
            unused: [0; 11],
        };
        let request = [&header[..], arg.as_bytes()].concat();
        // Queued bytes stay readable after the writer closes; the daemon's write then fails
        nix::unistd::write(&kernel, &request).unwrap();
        let kernel = if close_peer {
            // Shut down, not only closed: a child that another test forks meanwhile holds a
            // copy of the descriptor until it execs, and would keep the socket writable
            nix::sys::socket::shutdown(kernel.as_raw_fd(), nix::sys::socket::Shutdown::Both)
                .unwrap();
            drop(kernel);
            // A stand-in for the closed end, so the caller's binding is the same either way
            OwnedFd::from(File::open("/dev/null").unwrap())
        } else {
            kernel
        };
        (
            Session::from_fd(fs, daemon, SessionACL::Owner, config),
            kernel,
        )
    }

    /// A failed `init` answers INIT with the errno of its error's kind, and `Session::from_fd`
    /// returns that error
    #[test]
    fn a_failed_init_answers_with_the_errno_of_its_cause() {
        let _serial = serial();
        for (kind, errno) in [
            (io::ErrorKind::InvalidInput, libc::EINVAL),
            (io::ErrorKind::PermissionDenied, libc::EACCES),
            (io::ErrorKind::OutOfMemory, libc::ENOMEM),
            (io::ErrorKind::Other, libc::EIO),
        ] {
            let fs = RingFs {
                init_error: Some(kind),
                ..RingFs::default()
            };
            let (session, kernel) = from_fd_over_socketpair_with(
                fs,
                InitFlags::FUSE_ASYNC_READ,
                false,
                Config::default(),
            );
            let Err(err) = session else {
                panic!("{kind:?}: the session started");
            };
            assert_eq!(err.kind(), kind);
            assert_eq!(err.to_string(), "deliberate init failure");
            let mut reply = [0u8; 64];
            let n = nix::unistd::read(&kernel, &mut reply).unwrap();
            assert_eq!(n, 16, "{kind:?}: an error reply is a bare fuse_out_header");
            let error = i32::from_ne_bytes(reply[4..8].try_into().unwrap());
            assert_eq!(error, -errno, "{kind:?}");
        }
    }

    #[test]
    fn kernel_without_the_flag_falls_back_to_dev_fuse() {
        let _serial = serial();
        let (session, kernel) =
            from_fd_over_socketpair(InitFlags::FUSE_ASYNC_READ, false, ring_config());
        let session = session.unwrap();
        assert!(session.ring.is_none());
        assert!(!session.negotiated.contains(InitFlags::FUSE_OVER_IO_URING));
        assert_eq!(
            logged(log::Level::Warn, "io_uring requested but"),
            [
                "io_uring requested but the kernel did not advertise FUSE_OVER_IO_URING \
                 (fuse.enable_uring=N or kernel < 6.14); using /dev/fuse"
            ]
        );
        // fuse_out_header (16) then fuse_init_out; flags2 is at offset 32 of the latter
        let mut reply = [0u8; 256];
        let n = nix::unistd::read(&kernel, &mut reply).unwrap();
        assert!(n >= 16 + 36, "short INIT reply of {n} bytes");
        let flags2 = u32::from_ne_bytes(reply[16 + 32..16 + 36].try_into().unwrap());
        let (_, io_uring_hi) = InitFlags::FUSE_OVER_IO_URING.pair();
        assert_eq!(flags2 & io_uring_hi, 0);
        assert_eq!(count_threads("fuser-ring-"), 0);
    }

    #[test]
    fn unwritable_init_reply_fails_only_a_ring_session() {
        let _serial = serial();
        if let Err(e) = RingIo::open(8, 16) {
            eprintln!("skipping unwritable_init_reply_fails_only_a_ring_session: {e}");
            return;
        }
        let config = Config {
            io_uring_queue_depth: 1,
            ..ring_config()
        };
        // The INIT reply is sent on this thread. Other threads may fail to send a reply too:
        // the /dev/fuse session tests run alongside
        let this_thread = thread::current().name().unwrap_or_default().to_string();
        let broken_pipe = || {
            logged_by(
                &this_thread,
                log::Level::Error,
                "Failed to send FUSE reply: Broken pipe",
            )
        };
        let (session, _kernel) =
            from_fd_over_socketpair(InitFlags::FUSE_OVER_IO_URING, true, config);
        let err = session.err().expect("a ring session cannot go on");
        assert_eq!(err.raw_os_error(), Some(libc::EPIPE), "{err}");
        assert_eq!(
            logged(log::Level::Debug, "queues over 1 rings, depth 1").len(),
            1
        );
        assert!(wait_ring_threads_gone(Duration::from_secs(5)));
        assert_eq!(
            wait_logged(log::Level::Debug, "detaching 1 ring threads", 1).len(),
            1
        );
        assert!(logged(log::Level::Debug, "ring 0 registered").is_empty());
        assert!(logged(log::Level::Error, &format!("leaking {}", reserved_bytes(1))).is_empty());
        assert!(broken_pipe().is_empty());

        let (session, _kernel) =
            from_fd_over_socketpair(InitFlags::FUSE_OVER_IO_URING, true, Config::default());
        assert!(
            session.is_ok(),
            "a /dev/fuse session is failed by its event loop"
        );
        assert_eq!(broken_pipe().len(), 1);
    }
}
