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
    /// `Declined` when the reply needs a buffer instead: the connection has no device to
    /// splice to (an in-process transport, which `send` uses), the file cannot be spliced, or
    /// the pipe cannot grow to hold the reply (past `/proc/sys/fs/pipe-max-size` without
    /// `CAP_SYS_RESOURCE`: a 1 MiB reply needs 257 or 258 pages, one more than the default
    /// 1 MiB limit). `Partial` with the first bytes when the pipe filled first.
    #[cfg(target_os = "linux")]
    pub(crate) fn send_spliced(
        &self,
        unique: u64,
        file: BorrowedFd<'_>,
        offset: u64,
        len: usize,
    ) -> io::Result<Spliced> {
        #[cfg(any(fuser_mount_impl = "nfs", test))]
        if self.0.transport.is_some() {
            return Ok(Spliced::Declined);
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
pub(crate) use splice::Spliced;

#[cfg(target_os = "linux")]
mod splice {
    use std::cell::Cell;
    use std::io;
    use std::os::fd::BorrowedFd;
    use std::os::fd::OwnedFd;

    use nix::errno::Errno;
    use nix::fcntl::FcntlArg;
    use nix::fcntl::OFlag;
    use nix::fcntl::SpliceFFlags;
    use zerocopy::IntoBytes;

    use crate::ll::fuse_abi::fuse_out_header;

    const HEADER: usize = size_of::<fuse_out_header>();

    /// What `ChannelSender::send_spliced` did.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum Spliced {
        /// The whole reply went to the device.
        Sent,
        /// Nothing was sent; the reply needs a buffer instead.
        Declined,
        /// Nothing was sent, and these are the reply's first bytes: the pipe filled before
        /// the read did, or the file ended or failed after them. The caller reads the rest
        /// and sends the reply.
        Partial(Vec<u8>),
    }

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
    ) -> io::Result<Spliced> {
        let page = page_size::get();
        let (Ok(mut at), Ok(total)) = (i64::try_from(offset), u32::try_from(HEADER + len)) else {
            return Ok(Spliced::Declined);
        };
        // The header's page, then every page the range touches
        let slots = 1 + ((offset as usize % page) + len).div_ceil(page);
        // Without a pipe (out of descriptors, say) nothing is sent yet, so a buffer still can
        let Some(mut pipe) = PIPE.take().or_else(|| Pipe::new().ok()) else {
            return Ok(Spliced::Declined);
        };
        if !pipe.reserve(slots * page) {
            PIPE.set(Some(pipe));
            return Ok(Spliced::Declined);
        }
        let header = fuse_out_header {
            len: total,
            error: 0,
            unique,
        };
        // A pipe with this much room takes the header whole; anything else leaves the pipe
        // in an unknown state, so it is dropped
        if nix::unistd::write(&pipe.write, header.as_bytes()) != Ok(HEADER) {
            return Ok(Spliced::Declined);
        }
        // Nonblocking on the pipe's side, as libfuse splices: a file that splices in short
        // chunks (a seq_file such as /proc/cpuinfo, about 2.9 KB a call) fills the pipe's
        // slots before `len` bytes, and a blocking splice would wait on it forever
        let mut done = 0;
        while done < len {
            match nix::fcntl::splice(
                file,
                Some(&mut at),
                &pipe.write,
                None,
                len - done,
                SpliceFFlags::SPLICE_F_NONBLOCK,
            ) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(Errno::EINTR) => {}
                // Not a file splice can read; the pipe holds the header and is dropped
                Err(_) if done == 0 => return Ok(Spliced::Declined),
                // The pipe is full, the file ended, or an error ended the read with what it had
                Err(_) => break,
            }
        }
        if done < len {
            let read = read_back(&pipe, done);
            if read.is_ok() {
                PIPE.set(Some(pipe));
            }
            return read.map(Spliced::Partial);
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
        Ok(Spliced::Sent)
    }

    /// Empties the pipe, which holds the header and then `done` bytes of the file, and
    /// returns those bytes.
    fn read_back(pipe: &Pipe, done: usize) -> io::Result<Vec<u8>> {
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
        bytes.drain(..HEADER);
        Ok(bytes)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod splice_test {
    use std::fs::File;
    use std::io::Read;
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::sync::Arc;
    use std::time::Duration;

    use super::ChannelSender;
    use super::Spliced;
    use crate::dev_fuse::DevFuse;
    use crate::ll::RequestId;
    use crate::reply::Extent;
    use crate::reply::ReplySender;

    /// A sender whose "device" is a pipe, and the pipe's other end to read the replies from.
    /// The pipe holds 1 MiB: unlike `/dev/fuse` it takes a splice only as far as it has room.
    fn pipe_sender() -> (ChannelSender, File) {
        let (read, write) = nix::unistd::pipe().unwrap();
        nix::fcntl::fcntl(&read, nix::fcntl::FcntlArg::F_SETPIPE_SZ(1 << 20)).unwrap();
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

    /// Runs `f` on a thread of its own, whose splice pipe starts at the default 16 pages,
    /// failing after 10 s instead of hanging the test run.
    fn on_fresh_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(f()).unwrap());
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the splice did not return")
    }

    /// A spliced reply carries exactly the file's bytes, at any offset, again and again on one
    /// thread's pipe; where the file ends first, nothing is sent and the bytes there are
    #[test]
    fn spliced_replies_carry_the_file_bytes() {
        let (sender, mut device) = pipe_sender();
        let (file, bytes) = file_of(5 * 4096 + 123);
        for (unique, offset, len) in [(1, 0, 8192), (2, 100, 8192), (3, 4096, 12288)] {
            assert_eq!(
                sender
                    .send_spliced(unique, file.as_fd(), offset, len)
                    .unwrap(),
                Spliced::Sent
            );
            let (header, payload) = read_reply(&mut device);
            assert_eq!(header, (16 + len as u32, 0, unique), "offset {offset}");
            assert_eq!(payload, bytes[offset as usize..][..len], "offset {offset}");
        }
        // 4219 bytes are left from here
        let offset = 4 * 4096;
        assert_eq!(
            sender.send_spliced(4, file.as_fd(), offset, 8192).unwrap(),
            Spliced::Partial(bytes[offset as usize..].to_vec())
        );
        assert_eq!(
            sender
                .send_spliced(5, file.as_fd(), bytes.len() as u64, 8192)
                .unwrap(),
            Spliced::Partial(Vec::new())
        );
        // The pipe still works after them
        assert_eq!(
            sender.send_spliced(6, file.as_fd(), 0, 8192).unwrap(),
            Spliced::Sent
        );
        assert_eq!(read_reply(&mut device).1, bytes[..8192]);
    }

    /// At an unaligned offset the range touches one page more than its length: a fresh
    /// pipe grows to 17 slots for 15 pages at offset 100, and the reply goes out whole
    #[test]
    fn an_unaligned_range_gets_its_extra_slot() {
        let (sender, mut device) = pipe_sender();
        let (file, bytes) = file_of(20 * 4096);
        let len = 15 * 4096;
        let sent = on_fresh_thread(move || sender.send_spliced(1, file.as_fd(), 100, len).unwrap());
        assert_eq!(sent, Spliced::Sent);
        assert_eq!(read_reply(&mut device).1, bytes[100..][..len]);
    }

    /// A file that splices in short chunks (a seq_file) fills the pipe's slots before the
    /// read is done: the splice returns what it has instead of waiting on the full pipe, and
    /// `read_from` reads the rest, so the reply is never short
    #[test]
    fn short_chunks_neither_hang_nor_shorten_the_reply() {
        // About 2.9 KB a splice: 21 chunks for 15 pages, in a pipe of 16 slots
        const SOURCE: &str = "/proc/cpuinfo";
        let want = std::fs::read(SOURCE).unwrap();
        let len = 15 * 4096;
        if want.len() <= len {
            eprintln!("skipping: {SOURCE} has only {} bytes here", want.len());
            return;
        }
        let (sender, _device) = pipe_sender();
        let first = on_fresh_thread(move || {
            let file = File::open(SOURCE).unwrap();
            sender.send_spliced(1, file.as_fd(), 0, len).unwrap()
        });
        match first {
            Spliced::Partial(bytes) => assert_eq!(bytes, want[..bytes.len()]),
            other => panic!("{other:?}, not a partial splice"),
        }
        let (sender, mut device) = pipe_sender();
        on_fresh_thread(move || {
            ReplySender::Channel(sender)
                .read_from(
                    RequestId(2),
                    vec![Extent::new(File::open(SOURCE).unwrap(), 0, len as u32)],
                )
                .unwrap();
        });
        let (header, payload) = read_reply(&mut device);
        assert_eq!(header, (16 + len as u32, 0, 2));
        assert_eq!(payload, want[..len]);
    }

    /// Over /dev/fuse a reply of one extent is spliced, and one of several is read into a
    /// buffer: either way the device gets the extents' bytes one after another, whole
    #[test]
    fn extents_reach_the_device_whole() {
        let (a, a_bytes) = file_of(3 * 4096);
        let (b, b_bytes) = file_of(2 * 4096 + 7);
        let (a, b) = (Arc::new(a), Arc::new(b));
        let (sender, mut device) = pipe_sender();
        let reply = ReplySender::Channel(sender);
        reply
            .read_from(RequestId(1), vec![Extent::new(Arc::clone(&a), 100, 8192)])
            .unwrap();
        assert_eq!(
            read_reply(&mut device),
            ((16 + 8192, 0, 1), a_bytes[100..][..8192].to_vec())
        );
        reply
            .read_from(
                RequestId(2),
                vec![
                    Extent::new(Arc::clone(&a), 4096, 4096),
                    Extent::new(Arc::clone(&b), 5, 10_000),
                ],
            )
            .unwrap();
        let want = [&a_bytes[4096..8192], &b_bytes[5..]].concat();
        assert_eq!(
            read_reply(&mut device),
            ((16 + want.len() as u32, 0, 2), want)
        );
    }

    /// Nothing reaches the device for a file splice cannot read, or an offset pread would
    /// refuse; the caller replies through a buffer instead
    #[test]
    fn unspliceable_reads_send_nothing() {
        let (sender, device) = pipe_sender();
        let dir = File::open(std::env::temp_dir()).unwrap();
        assert_eq!(
            sender.send_spliced(1, dir.as_fd(), 0, 8192).unwrap(),
            Spliced::Declined
        );
        let (file, _) = file_of(8192);
        assert_eq!(
            sender
                .send_spliced(2, file.as_fd(), u64::MAX, 8192)
                .unwrap(),
            Spliced::Declined
        );
        drop(sender);
        let mut rest = Vec::new();
        (&device).read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"", "nothing was sent");
    }

    /// A file declined after the header went into the pipe takes the pipe with it: the
    /// thread's next splice carries only its own header and bytes
    #[test]
    fn a_declined_splice_leaves_no_header_behind() {
        let (file, bytes) = file_of(4 * 4096);
        let next = on_fresh_thread(move || {
            let (sender, mut device) = pipe_sender();
            let dir = File::open(std::env::temp_dir()).unwrap();
            let declined = sender.send_spliced(1, dir.as_fd(), 0, 8192).unwrap();
            assert_eq!(declined, Spliced::Declined);
            let sent = sender.send_spliced(2, file.as_fd(), 0, 8192).unwrap();
            assert_eq!(sent, Spliced::Sent);
            read_reply(&mut device)
        });
        assert_eq!(next, ((16 + 8192, 0, 2), bytes[..8192].to_vec()));
    }

    /// A splice to the device that fails leaves the pipe holding the reply, so the pipe is
    /// dropped: the thread's next reply carries only its own bytes
    #[test]
    fn a_failed_reply_leaves_nothing_for_the_next() {
        let (file, bytes) = file_of(4 * 4096);
        let next = on_fresh_thread(move || {
            let (broken, device) = pipe_sender();
            drop(device);
            assert!(broken.send_spliced(1, file.as_fd(), 0, 8192).is_err());
            let (sender, mut device) = pipe_sender();
            assert_eq!(
                sender.send_spliced(2, file.as_fd(), 4096, 8192).unwrap(),
                Spliced::Sent
            );
            read_reply(&mut device)
        });
        assert_eq!(next, ((16 + 8192, 0, 2), bytes[4096..][..8192].to_vec()));
    }
}
