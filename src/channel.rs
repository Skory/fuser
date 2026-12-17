use std::io;
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;
use std::sync::Arc;

use nix::errno::Errno;

use crate::dev_fuse::DevFuse;
use crate::passthrough::BackingId;

/// A raw communication channel to the FUSE kernel driver
#[derive(Debug, Clone)]
pub(crate) struct Channel(Arc<Readers>);

/// The device as the event loops of a session share it, each through its [`Channel`]. It
/// outlives them where others hold it, as a `BackgroundSession` does: once the last of them
/// has gone, also by a panic, nothing reads its requests
#[derive(Debug)]
struct Readers(Arc<DevFuse>);

impl Drop for Readers {
    fn drop(&mut self) {
        self.0.readers_gone();
    }
}

impl AsFd for Channel {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.device_ref().as_fd()
    }
}

impl Channel {
    /// Create a new communication channel to the kernel driver by mounting the
    /// given path. The kernel driver will delegate filesystem operations of
    /// the given path to the channel.
    pub(crate) fn new(device: Arc<DevFuse>) -> Self {
        Self(Arc::new(Readers(device)))
    }

    fn device_ref(&self) -> &Arc<DevFuse> {
        &self.0.0
    }

    /// Receives data up to the capacity of the given buffer (can block).
    fn receive(&self, buffer: &mut [u8]) -> nix::Result<usize> {
        let device = self.device_ref();
        #[cfg(fuser_macfuse_fskit)]
        if let Some(channel) = &device.mf_channel {
            return channel.receive(buffer);
        }
        #[cfg(any(fuser_mount_impl = "nfs", test))]
        if let Some(transport) = &device.transport {
            return transport.receive(buffer);
        }
        nix::unistd::read(device, buffer)
    }

    /// Receives data up to the capacity of the given buffer (can block),
    /// retrying on errors that are safe to retry (ENOENT, EINTR, EAGAIN).
    ///
    /// - ENOENT: Operation interrupted. According to FUSE, this is safe to retry.
    /// - EINTR: Interrupted system call, retry.
    /// - EAGAIN: Explicitly instructed to try again.
    pub(crate) fn receive_retrying(&self, buffer: &mut [u8]) -> nix::Result<usize> {
        loop {
            match self.receive(buffer) {
                Ok(size) => return Ok(size),
                Err(Errno::ENOENT | Errno::EINTR | Errno::EAGAIN) => continue,
                Err(err) => return Err(err),
            }
        }
    }

    /// Returns the FUSE device of this channel.
    pub(crate) fn device(&self) -> Arc<DevFuse> {
        self.device_ref().clone()
    }

    /// Returns a sender object for this channel. The sender object can be
    /// used to send to the channel. Multiple sender objects can be used
    /// and they can safely be sent to other threads.
    pub(crate) fn sender(&self) -> ChannelSender {
        // Since write/writev syscalls are threadsafe, we can simply create
        // a sender by using the same file and use it in other threads.
        ChannelSender(self.device_ref().clone())
    }

    /// Clone the FUSE device fd using FUSE_DEV_IOC_CLONE ioctl.
    ///
    /// This creates a new fd that can read FUSE requests independently,
    /// enabling true parallel request processing. The kernel distributes
    /// requests across all cloned fds.
    ///
    /// Requires Linux 4.5+. Returns an error on older kernels or non-Linux.
    #[cfg(target_os = "linux")]
    pub(crate) fn clone_fd(&self) -> io::Result<Channel> {
        use std::os::fd::AsRawFd;

        let new_dev = DevFuse::open()?;

        let mut source_fd = self.device_ref().as_raw_fd() as u32;
        // SAFETY: fuse_dev_ioc_clone is a valid ioctl for /dev/fuse
        unsafe {
            crate::ll::ioctl::fuse_dev_ioc_clone(new_dev.as_raw_fd(), &mut source_fd)?;
        }

        Ok(Channel::new(Arc::new(new_dev)))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ChannelSender(Arc<DevFuse>);

impl ChannelSender {
    /// Sends through `device`, as a channel reading it would
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    pub(crate) fn new(device: Arc<DevFuse>) -> Self {
        Self(device)
    }

    pub(crate) fn send(&self, bufs: &[io::IoSlice<'_>]) -> io::Result<()> {
        #[cfg(fuser_macfuse_fskit)]
        if let Some(channel) = &self.0.mf_channel {
            channel.send(bufs)?;
            return Ok(());
        }
        #[cfg(any(fuser_mount_impl = "nfs", test))]
        if let Some(transport) = &self.0.transport {
            return transport.send(bufs);
        }
        #[cfg(not(target_os = "netbsd"))]
        let rc = nix::sys::uio::writev(&self.0, bufs)?;
        #[cfg(target_os = "netbsd")]
        let rc = retry_on_emsgsize(bufs, || nix::sys::uio::writev(&self.0, bufs))?;
        // writev is atomic, so do not need to check how many bytes are written.
        // libfuse does not do it either
        // https://github.com/libfuse/libfuse/blob/6278995cca991978abd25ebb2c20ebd3fc9e8a13/lib/fuse_lowlevel.c#L267
        debug_assert_eq!(bufs.iter().map(|b| b.len()).sum::<usize>(), rc);
        Ok(())
    }

    pub(crate) fn open_backing(&self, fd: BorrowedFd<'_>) -> std::io::Result<BackingId> {
        BackingId::create(&self.0, fd)
    }

    pub(crate) unsafe fn wrap_backing(&self, id: u32) -> BackingId {
        unsafe { BackingId::wrap_raw(&self.0, id) }
    }

    /// Whether both send through the same device
    #[cfg(test)]
    pub(crate) fn same_device(&self, other: &ChannelSender) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Answers READ `unique` with up to `len` bytes of `file` from `offset`, fewer only where
    /// it ends, spliced through this thread's pipe to the device: the kernel then copies the
    /// file's pages once, into the reader's request, where `pread` and `writev` copy twice.
    /// `Ok(false)` when nothing was sent and the reply needs a buffer instead: the file cannot
    /// be spliced, or the pipe cannot grow to hold the reply (`/proc/sys/fs/pipe-max-size`
    /// for a process without `CAP_SYS_RESOURCE`).
    #[cfg(target_os = "linux")]
    pub(crate) fn send_spliced(
        &self,
        unique: u64,
        file: BorrowedFd<'_>,
        offset: u64,
        len: usize,
    ) -> io::Result<bool> {
        // A connection within the process has no device to splice to
        #[cfg(any(fuser_mount_impl = "nfs", test))]
        if self.0.transport.is_some() {
            return Ok(false);
        }
        splice::send(self.0.as_fd(), unique, file, offset, len)
    }
}

/// On NetBSD the device is a `SOCK_SEQPACKET` socket to perfused. A send there fails with
/// `EMSGSIZE`, rather than blocking, while perfused has not read enough of the earlier replies
/// for this one to fit, and `poll(2)` reports the socket writable all the same. Dropping the
/// reply would hang its caller forever, so retry after a short sleep, as perfused does for its
/// own writes.
#[cfg(any(target_os = "netbsd", test))]
fn retry_on_emsgsize(
    bufs: &[io::IoSlice<'_>],
    mut write: impl FnMut() -> nix::Result<usize>,
) -> nix::Result<usize> {
    let mut retries: u32 = 0;
    loop {
        match write() {
            Err(Errno::EMSGSIZE) => {
                retries += 1;
                if retries == 1000 {
                    log::warn!(
                        "FUSE reply of {} bytes still does not fit in perfused's socket buffer \
                         after {retries} tries; retrying",
                        bufs.iter().map(|b| b.len()).sum::<usize>()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod test {
    use std::io::IoSlice;

    use nix::errno::Errno;

    use super::retry_on_emsgsize;

    #[test]
    fn emsgsize_is_retried_until_the_reply_fits() {
        let bufs = [IoSlice::new(b"reply")];
        let mut calls = 0;
        let result = retry_on_emsgsize(&bufs, || {
            calls += 1;
            if calls <= 3 {
                Err(Errno::EMSGSIZE)
            } else {
                Ok(5)
            }
        });
        assert_eq!(result, Ok(5));
        assert_eq!(calls, 4);
    }

    #[test]
    fn other_errors_are_not_retried() {
        let bufs = [IoSlice::new(b"reply")];
        let mut calls = 0;
        let result = retry_on_emsgsize(&bufs, || {
            calls += 1;
            Err(Errno::ENOENT)
        });
        assert_eq!(result, Err(Errno::ENOENT));
        assert_eq!(calls, 1);
    }
}

/// READ replies spliced from a file to `/dev/fuse`, as libfuse does when the filesystem lets
/// it. The pipe holds the `fuse_out_header`, written for the full length, then references to
/// the file's pages; the device takes the whole message from it in one `splice`. A file that
/// ends early is the only short splice, and that reply is read back and sent with `writev`.
/// The pages go to the device without `SPLICE_F_MOVE`, which could steal them from the
/// file's page cache.
#[cfg(target_os = "linux")]
mod splice {
    use std::cell::Cell;
    use std::io;
    use std::io::IoSlice;
    use std::os::fd::AsFd;
    use std::os::fd::BorrowedFd;
    use std::os::fd::OwnedFd;

    use nix::errno::Errno;
    use nix::fcntl::FcntlArg;
    use nix::fcntl::OFlag;
    use nix::fcntl::SpliceFFlags;
    use zerocopy::IntoBytes;

    use crate::ll::fuse_abi::fuse_out_header;

    const HEADER: usize = size_of::<fuse_out_header>();

    /// One pipe per replying thread, kept between replies; `None` while one is in use, so
    /// a reply on a thread that is already splicing gets a fresh pipe.
    struct Pipe {
        read: OwnedFd,
        write: OwnedFd,
        /// Bytes the pipe holds, a whole number of pages.
        capacity: usize,
        /// The smallest capacity the kernel refused, beyond which no reply is spliced.
        refused: usize,
    }

    thread_local! {
        static PIPE: Cell<Option<Pipe>> = const { Cell::new(None) };
    }

    impl Pipe {
        fn new() -> io::Result<Self> {
            let (read, write) = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;
            let capacity = nix::fcntl::fcntl(&read, FcntlArg::F_GETPIPE_SZ)? as usize;
            Ok(Self {
                read,
                write,
                capacity,
                refused: usize::MAX,
            })
        }

        /// Grows the pipe to at least `bytes`; false if the kernel refuses.
        fn reserve(&mut self, bytes: usize) -> bool {
            if bytes <= self.capacity {
                return true;
            }
            if bytes >= self.refused {
                return false;
            }
            let granted = i32::try_from(bytes)
                .map_err(|_| Errno::EINVAL)
                .and_then(|n| nix::fcntl::fcntl(&self.read, FcntlArg::F_SETPIPE_SZ(n)));
            match granted {
                Ok(n) => {
                    self.capacity = n as usize;
                    true
                }
                Err(_) => {
                    self.refused = bytes;
                    false
                }
            }
        }
    }

    pub(super) fn send(
        device: BorrowedFd<'_>,
        unique: u64,
        file: BorrowedFd<'_>,
        offset: u64,
        len: usize,
    ) -> io::Result<bool> {
        let page = page_size::get();
        let (Ok(mut at), Ok(total)) = (i64::try_from(offset), u32::try_from(HEADER + len)) else {
            return Ok(false);
        };
        // The header's page, then every page the range touches
        let slots = 1 + ((offset as usize % page) + len).div_ceil(page);
        // Without a pipe (out of descriptors, say) nothing is sent yet, so a buffer still can
        let Some(mut pipe) = PIPE.take().or_else(|| Pipe::new().ok()) else {
            return Ok(false);
        };
        if !pipe.reserve(slots * page) {
            PIPE.set(Some(pipe));
            return Ok(false);
        }
        let header = fuse_out_header {
            len: total,
            error: 0,
            unique,
        };
        // A pipe with this much room takes the header whole; anything else leaves the pipe
        // in an unknown state, so it is dropped
        if nix::unistd::write(&pipe.write, header.as_bytes()) != Ok(HEADER) {
            return Ok(false);
        }
        let mut done = 0;
        while done < len {
            match nix::fcntl::splice(
                file,
                Some(&mut at),
                &pipe.write,
                None,
                len - done,
                SpliceFFlags::empty(),
            ) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(Errno::EINTR) => {}
                // Not a file splice can read; the pipe holds the header and is dropped
                Err(_) if done == 0 => return Ok(false),
                Err(_) => break,
            }
        }
        if done < len {
            let sent = short_reply(device, &pipe, unique, done);
            if sent.is_ok() {
                PIPE.set(Some(pipe));
            }
            return sent.map(|()| true);
        }
        let moved = nix::fcntl::splice(
            &pipe.read,
            None,
            device,
            None,
            HEADER + len,
            SpliceFFlags::empty(),
        )?;
        if moved != HEADER + len {
            return Err(io::Error::other(format!(
                "short splice to /dev/fuse: {moved} of {} bytes",
                HEADER + len
            )));
        }
        PIPE.set(Some(pipe));
        Ok(true)
    }

    /// The file ended after `done` bytes: the pipe's header names more, so the reply is
    /// read back out of the pipe and sent with the right length.
    fn short_reply(
        device: BorrowedFd<'_>,
        pipe: &Pipe,
        unique: u64,
        done: usize,
    ) -> io::Result<()> {
        let mut bytes = vec![0; HEADER + done];
        let mut got = 0;
        while got < bytes.len() {
            match nix::unistd::read(&pipe.read, &mut bytes[got..]) {
                Ok(0) => return Err(io::Error::other("splice pipe ended early")),
                Ok(n) => got += n,
                Err(Errno::EINTR) => {}
                Err(err) => return Err(err.into()),
            }
        }
        let header = fuse_out_header {
            len: (HEADER + done) as u32,
            error: 0,
            unique,
        };
        let iov = [
            IoSlice::new(header.as_bytes()),
            IoSlice::new(&bytes[HEADER..]),
        ];
        nix::sys::uio::writev(device.as_fd(), &iov)?;
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod splice_test {
    use std::fs::File;
    use std::io::Read;
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::sync::Arc;

    use super::ChannelSender;
    use crate::dev_fuse::DevFuse;

    /// A sender whose "device" is a pipe, and the pipe's other end to read the replies from.
    fn pipe_sender() -> (ChannelSender, File) {
        let (read, write) = nix::unistd::pipe().unwrap();
        let sender = ChannelSender(Arc::new(DevFuse::new(File::from(write))));
        (sender, File::from(read))
    }

    /// The reply as the device saw it: `(len, error, unique)` and the payload.
    fn read_reply(device: &mut File) -> ((u32, i32, u64), Vec<u8>) {
        let mut header = [0; 16];
        device.read_exact(&mut header).unwrap();
        let len = u32::from_ne_bytes(header[0..4].try_into().unwrap());
        let error = i32::from_ne_bytes(header[4..8].try_into().unwrap());
        let unique = u64::from_ne_bytes(header[8..16].try_into().unwrap());
        let mut payload = vec![0; len as usize - 16];
        device.read_exact(&mut payload).unwrap();
        ((len, error, unique), payload)
    }

    fn file_of(len: usize) -> (File, Vec<u8>) {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 7 + i / 4096) as u8).collect();
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&bytes).unwrap();
        (file, bytes)
    }

    /// A spliced reply carries exactly the file's bytes, at any offset, again and again on one
    /// thread's pipe, and fewer where the file ends
    #[test]
    fn spliced_replies_carry_the_file_bytes() {
        let (sender, mut device) = pipe_sender();
        let (file, bytes) = file_of(5 * 4096 + 123);
        for (unique, offset, len) in [(1, 0, 8192), (2, 100, 8192), (3, 4096, 12288)] {
            assert!(
                sender
                    .send_spliced(unique, file.as_fd(), offset, len)
                    .unwrap()
            );
            let (header, payload) = read_reply(&mut device);
            assert_eq!(header, (16 + len as u32, 0, unique), "offset {offset}");
            assert_eq!(payload, bytes[offset as usize..][..len], "offset {offset}");
        }
        // 4219 bytes are left from here
        let offset = 4 * 4096;
        assert!(sender.send_spliced(4, file.as_fd(), offset, 8192).unwrap());
        let (header, payload) = read_reply(&mut device);
        assert_eq!(header, (16 + 4219, 0, 4));
        assert_eq!(payload, bytes[offset as usize..]);
        // At the end, an empty reply; and the pipe still works after it
        assert!(
            sender
                .send_spliced(5, file.as_fd(), bytes.len() as u64, 8192)
                .unwrap()
        );
        assert_eq!(read_reply(&mut device), ((16, 0, 5), vec![]));
        assert!(sender.send_spliced(6, file.as_fd(), 0, 8192).unwrap());
        assert_eq!(read_reply(&mut device).1, bytes[..8192]);
    }

    /// Nothing reaches the device for a file splice cannot read, or an offset pread would
    /// refuse; the caller replies through a buffer instead
    #[test]
    fn unspliceable_reads_send_nothing() {
        let (sender, device) = pipe_sender();
        let dir = File::open(std::env::temp_dir()).unwrap();
        assert!(!sender.send_spliced(1, dir.as_fd(), 0, 8192).unwrap());
        let (file, _) = file_of(8192);
        assert!(
            !sender
                .send_spliced(2, file.as_fd(), u64::MAX, 8192)
                .unwrap()
        );
        drop(sender);
        let mut rest = Vec::new();
        (&device).read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"", "nothing was sent");
    }
}
