//! Filesystem operation reply
//!
//! A reply is passed to filesystem operation implementations and must be used to send back the
//! result of an operation. The reply can optionally be sent to another thread to asynchronously
//! work on an operation and provide the result later. Also it allows replying with a block of
//! data without cloning the data. A reply *must always* be used (by calling either `ok()` or
//! `error()` exactly once).

use std::convert::AsRef;
use std::ffi::OsStr;
use std::io::IoSlice;
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::os::fd::AsRawFd;
use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::time::Duration;

use log::debug;
use log::error;
use log::warn;
use smallvec::SmallVec;

use crate::Errno;
use crate::FileAttr;
use crate::FileType;
use crate::PollEvents;
use crate::StatxAttr;
use crate::channel::ChannelSender;
use crate::interrupt::LoopRequests;
use crate::ll::Generation;
use crate::ll::INodeNo;
use crate::ll::flags::fopen_flags::FopenFlags;
use crate::ll::reply::CopyCount;
use crate::ll::reply::DirEntList;
use crate::ll::reply::DirEntOffset;
use crate::ll::reply::DirEntPlusList;
use crate::ll::reply::DirEntry;
use crate::ll::reply::DirEntryPlus;
use crate::ll::reply::Response;
use crate::ll::{self};
use crate::passthrough::BackingId;
#[cfg(all(feature = "io-uring", target_os = "linux"))]
use crate::uring::ring::RingCommit;

/// Generic reply callback to send data
#[derive(Debug, Clone)]
pub(crate) enum ReplySender {
    Channel(ChannelSender),
    /// For a request whose interrupts the session tracks, which it stops once it is answered.
    /// Sent through the device that read it, as an untracked one is
    Tracked(Arc<LoopRequests>),
    /// A request fetched over a ring, answered by committing its entry. `tracked` is as for
    /// `Tracked`: interrupts always come over `/dev/fuse`, so a ring's event loop is tracked
    /// like a reader's
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    Ring {
        commit: RingCommit,
        tracked: Option<Arc<LoopRequests>>,
    },
    #[cfg(test)]
    Assert(AssertSender),
    #[cfg(test)]
    Sync(std::sync::mpsc::SyncSender<()>),
    #[cfg(test)]
    Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>),
    /// Hands every reply's bytes to the test, one message each, so it can also see that none
    /// was sent.
    #[cfg(test)]
    Replies(std::sync::mpsc::Sender<Vec<u8>>),
}

impl ReplySender {
    /// Send data.
    pub(crate) fn send(&self, data: &[IoSlice<'_>]) -> std::io::Result<()> {
        match self {
            ReplySender::Channel(sender) => sender.send(data),
            ReplySender::Tracked(requests) => requests.sender().send(data),
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            ReplySender::Ring { commit, .. } => commit.commit(data),
            #[cfg(test)]
            ReplySender::Assert(sender) => sender.send(data),
            #[cfg(test)]
            ReplySender::Sync(sender) => {
                sender.send(()).unwrap();
                Ok(())
            }
            #[cfg(test)]
            ReplySender::Capture(sent) => {
                // As writev(2) does
                if data.len() > ll::MAX_IOVECS {
                    return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
                }
                let mut sent = sent.lock().unwrap();
                for x in data {
                    sent.extend_from_slice(x);
                }
                Ok(())
            }
            #[cfg(test)]
            ReplySender::Replies(sender) => {
                let bytes = data.iter().flat_map(|s| s.iter().copied()).collect();
                sender.send(bytes).unwrap();
                Ok(())
            }
        }
    }

    /// The sender of a reply to the request fetched as `commit`, untracked
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    pub(crate) fn ring(commit: RingCommit) -> Self {
        ReplySender::Ring {
            commit,
            tracked: None,
        }
    }

    /// This sender, for the one reply that takes its request out of `tracked` once it is
    /// answered
    pub(crate) fn tracked_by(self, tracked: Arc<LoopRequests>) -> Self {
        match self {
            ReplySender::Channel(_) => ReplySender::Tracked(tracked),
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            ReplySender::Ring { commit, .. } => ReplySender::Ring {
                commit,
                tracked: Some(tracked),
            },
            // A request's prototype is never tracked yet, and a test's answers nothing real
            ReplySender::Tracked(_) => self,
            #[cfg(test)]
            ReplySender::Assert(_)
            | ReplySender::Sync(_)
            | ReplySender::Capture(_)
            | ReplySender::Replies(_) => self,
        }
    }

    /// The requests that this one is tracked among, for its answer to take it out of
    fn tracked(&self) -> Option<&LoopRequests> {
        match self {
            ReplySender::Tracked(requests) => Some(requests),
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            ReplySender::Ring { tracked, .. } => tracked.as_deref(),
            ReplySender::Channel(_) => None,
            #[cfg(test)]
            ReplySender::Assert(_)
            | ReplySender::Sync(_)
            | ReplySender::Capture(_)
            | ReplySender::Replies(_) => None,
        }
    }

    /// The device that the request was read from, with which backing files are registered
    pub(crate) fn channel(&self) -> ChannelSender {
        match self {
            ReplySender::Channel(sender) => sender.clone(),
            ReplySender::Tracked(requests) => requests.sender().clone(),
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            ReplySender::Ring { commit, .. } => ChannelSender::new(commit.device().clone()),
            #[cfg(test)]
            ReplySender::Assert(_)
            | ReplySender::Sync(_)
            | ReplySender::Capture(_)
            | ReplySender::Replies(_) => {
                unreachable!()
            }
        }
    }

    /// The ring writes into the entry's own buffer when it can; otherwise a heap buffer is
    /// filled and sent. Exactly one reply is sent whatever `f` does.
    pub(crate) fn fill<F>(&self, unique: ll::RequestId, max_len: usize, f: F) -> std::io::Result<()>
    where
        F: FnOnce(&mut [u8]) -> Result<usize, Errno>,
    {
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        let f = match self {
            ReplySender::Ring { commit, .. } => match commit.fill(max_len, f)? {
                None => return Ok(()),
                Some(f) => f,
            },
            _ => f,
        };
        // Armed until the reply is out, so a panic while framing the count still answers EIO
        let guard = EioOnUnwind {
            sender: self,
            unique,
        };
        let mut buf = vec![0u8; max_len];
        let res = match f(&mut buf) {
            Ok(n) if n <= max_len && n <= MAX_PAYLOAD => {
                ll::ResponseSlice(&buf[..n]).with_iovec(unique, |iov| self.send(iov))
            }
            Ok(n) => {
                error!(
                    "reply for request {} claims {n} bytes in a {max_len} byte buffer; replying \
                     EINVAL",
                    unique.0
                );
                ll::ResponseErrno(Errno::EINVAL).with_iovec(unique, |iov| self.send(iov))
            }
            Err(errno) => ll::ResponseErrno(errno).with_iovec(unique, |iov| self.send(iov)),
        };
        std::mem::forget(guard);
        res
    }

    /// Whether the kernel put the reader's pages in the ring for this request, so a reply
    /// payload reaches them only through a fixed-buffer read.
    pub(crate) fn is_zero_copy(&self) -> bool {
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        if let ReplySender::Ring { commit, .. } = self {
            return commit.is_zero_copy();
        }
        false
    }

    /// Whether the request came over a zero-copy queue, the only place
    /// `FOPEN_IO_URING_ZERO_COPY` means anything.
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    fn zero_copy_queue(&self) -> bool {
        matches!(self, ReplySender::Ring { commit, .. } if commit.zero_copy_queue())
    }

    /// Replies with `extents` read one after another, stopping at the first that comes back
    /// short: by the ring straight into the reader's pages on a zero-copied request; over
    /// `/dev/fuse`, one extent of two pages or more spliced to the device; else with `pread`
    /// into the reply buffer, which is not zeroed first, as the pread reports exactly the bytes
    /// it wrote. An extent that ends beyond `i64::MAX` is answered `EINVAL`, as `pread(2)` would.
    /// Exactly one reply is sent.
    pub(crate) fn read_from(
        &self,
        unique: ll::RequestId,
        extents: Vec<Extent>,
    ) -> std::io::Result<()> {
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        if let ReplySender::Ring { commit, .. } = self {
            if commit.is_zero_copy() {
                return commit.read_from(extents);
            }
        }
        let pieces: SmallVec<[Piece<'_>; 4]> = extents.iter().map(Extent::piece).collect();
        self.read_pieces(unique, &pieces)
    }

    /// `read_from` on a request that is not zero-copied, which reads the files before it
    /// returns and so only borrows them. Exactly one reply is sent.
    pub(crate) fn read_pieces(
        &self,
        unique: ll::RequestId,
        pieces: &[Piece<'_>],
    ) -> std::io::Result<()> {
        if !pieces.iter().all(Piece::in_range) {
            return ll::ResponseErrno(Errno::EINVAL).with_iovec(unique, |iov| self.send(iov));
        }
        let len: usize = pieces.iter().map(|piece| piece.len as usize).sum();
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        if let ReplySender::Ring { commit, .. } = self {
            // The pread reports exactly the bytes it wrote, so the entry's buffer is not
            // zeroed first
            let read = |buf: &mut [u8]| pread_pieces(pieces, buf);
            if commit.fill_stale(len, read)?.is_none() {
                return Ok(());
            }
        }
        // One extent is spliced over /dev/fuse from two pages on, as libfuse does: below that
        // the two extra syscalls cost more than the copy they save
        #[cfg(target_os = "linux")]
        if let ([piece], Some(sender)) = (pieces, self.device_sender()) {
            if len >= 2 * page_size::get() {
                let (fd, offset) = (piece.fd, piece.offset);
                match sender.send_spliced(unique.0, fd, offset, len)? {
                    crate::channel::Spliced::Sent => return Ok(()),
                    crate::channel::Spliced::Declined => {}
                    crate::channel::Spliced::Partial(bytes) => {
                        return self.pread_rest(unique, fd, offset, len, bytes);
                    }
                }
            }
        }
        self.pread_reply(unique, pieces, len)
    }

    /// `read_from` after a splice that moved only `have`, the first bytes: the rest is read
    /// after them, up to `len` in all, and the reply sent. Exactly one reply is sent.
    #[cfg(target_os = "linux")]
    fn pread_rest(
        &self,
        unique: ll::RequestId,
        fd: BorrowedFd<'_>,
        offset: u64,
        len: usize,
        mut have: Vec<u8>,
    ) -> std::io::Result<()> {
        let done = have.len();
        have.reserve_exact(len - done);
        let at = offset + done as u64;
        let rest = pread_full_uninit(fd, &mut have.spare_capacity_mut()[..len - done], at);
        match rest {
            Ok(n) => {
                // SAFETY: `pread_full_uninit` initialized the `n` bytes after the first `done`.
                unsafe { have.set_len(done + n) };
            }
            // An error after some bytes ends the read with those, as `pread_full` does
            Err(_) if done > 0 => {}
            Err(errno) => {
                return ll::ResponseErrno(errno).with_iovec(unique, |iov| self.send(iov));
            }
        }
        ll::ResponseSlice(&have).with_iovec(unique, |iov| self.send(iov))
    }

    /// The `/dev/fuse` sender a reply goes out through, if this is one.
    #[cfg(target_os = "linux")]
    fn device_sender(&self) -> Option<&ChannelSender> {
        match self {
            ReplySender::Channel(sender) => Some(sender),
            ReplySender::Tracked(requests) => Some(requests.sender()),
            #[cfg(all(feature = "io-uring", target_os = "linux"))]
            ReplySender::Ring { .. } => None,
            #[cfg(test)]
            ReplySender::Assert(_)
            | ReplySender::Sync(_)
            | ReplySender::Capture(_)
            | ReplySender::Replies(_) => None,
        }
    }

    /// `read_from` through a heap buffer: the extents are read into fresh capacity, not a
    /// zeroed buffer, as only the bytes read are sent. Exactly one reply is sent.
    fn pread_reply(
        &self,
        unique: ll::RequestId,
        pieces: &[Piece<'_>],
        len: usize,
    ) -> std::io::Result<()> {
        let mut buf: Vec<u8> = Vec::with_capacity(len);
        match pread_pieces_uninit(pieces, &mut buf.spare_capacity_mut()[..len]) {
            Ok(n) if n <= MAX_PAYLOAD => {
                // SAFETY: `pread_pieces_uninit` initialized the first `n` bytes of the capacity.
                unsafe { buf.set_len(n) };
                ll::ResponseSlice(&buf).with_iovec(unique, |iov| self.send(iov))
            }
            Ok(_) => ll::ResponseErrno(Errno::EINVAL).with_iovec(unique, |iov| self.send(iov)),
            Err(errno) => ll::ResponseErrno(errno).with_iovec(unique, |iov| self.send(iov)),
        }
    }

    /// Records that a reply object was created for the request, so a transport that answers
    /// unreplied requests itself knows one is coming.
    pub(crate) fn reply_created(&self) {
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        if let ReplySender::Ring { commit, .. } = self {
            commit.reply_created();
        }
    }
}

/// Reads `buf.len()` bytes of `fd` from `offset`, fewer only at its end; an error after some
/// bytes ends the read with those, as `pread(2)` would report them.
#[cfg(all(feature = "io-uring", target_os = "linux"))]
fn pread_full(fd: BorrowedFd<'_>, buf: &mut [u8], offset: u64) -> Result<usize, Errno> {
    // SAFETY: `buf` is valid for writes of its whole length and borrowed exclusively.
    unsafe { pread_full_raw(fd, buf.as_mut_ptr(), buf.len(), offset) }
}

/// `pread_full` into memory that need not be initialized; the first `n` bytes of `buf` are
/// initialized when it returns `Ok(n)`.
fn pread_full_uninit(
    fd: BorrowedFd<'_>,
    buf: &mut [MaybeUninit<u8>],
    offset: u64,
) -> Result<usize, Errno> {
    // SAFETY: `buf` is valid for writes of its whole length and borrowed exclusively; pread
    // only writes into it.
    unsafe { pread_full_raw(fd, buf.as_mut_ptr().cast(), buf.len(), offset) }
}

/// # Safety
///
/// `buf` must be valid for writes of `len` bytes, and nothing else may access them during the
/// call.
unsafe fn pread_full_raw(
    fd: BorrowedFd<'_>,
    buf: *mut u8,
    len: usize,
    offset: u64,
) -> Result<usize, Errno> {
    let mut done = 0;
    while done < len {
        let at = offset
            .checked_add(done as u64)
            .and_then(|at| i64::try_from(at).ok())
            .ok_or(Errno::EINVAL)?;
        // SAFETY: `done < len`, so `buf + done` and the `len - done` bytes after it are inside
        // the caller's buffer, which nothing else accesses.
        let res = unsafe { libc::pread(fd.as_raw_fd(), buf.add(done).cast(), len - done, at) };
        match res {
            0 => break,
            n if n > 0 => done += n as usize,
            _ => match nix::errno::Errno::last() {
                nix::errno::Errno::EINTR => {}
                _ if done > 0 => break,
                err => return Err(Errno::from_i32(err as i32)),
            },
        }
    }
    Ok(done)
}

/// Reads `pieces` one after another into `buf`, which holds them all. A piece that comes
/// back short, or fails after earlier bytes, ends the read with the bytes before it, as one
/// `pread` of their concatenation would.
#[cfg(all(feature = "io-uring", target_os = "linux"))]
fn pread_pieces(pieces: &[Piece<'_>], buf: &mut [u8]) -> Result<usize, Errno> {
    let mut at = 0;
    for piece in pieces {
        let want = piece.len as usize;
        match pread_full(piece.fd, &mut buf[at..at + want], piece.offset) {
            Ok(n) => {
                at += n;
                if n < want {
                    break;
                }
            }
            Err(_) if at > 0 => break,
            Err(errno) => return Err(errno),
        }
    }
    Ok(at)
}

/// `pread_pieces` into memory that need not be initialized; the first `n` bytes of `buf`
/// are initialized when it returns `Ok(n)`.
fn pread_pieces_uninit(pieces: &[Piece<'_>], buf: &mut [MaybeUninit<u8>]) -> Result<usize, Errno> {
    let mut at = 0;
    for piece in pieces {
        let want = piece.len as usize;
        match pread_full_uninit(piece.fd, &mut buf[at..at + want], piece.offset) {
            Ok(n) => {
                at += n;
                if n < want {
                    break;
                }
            }
            Err(_) if at > 0 => break,
            Err(errno) => return Err(errno),
        }
    }
    Ok(at)
}

/// `len` bytes of a file from `offset`: one piece of a reply that
/// [`ReplyData::read_from_extents`] assembles from several files.
///
/// The extent owns the file, which stays open until the reply is sent: pass an `Arc<File>` or
/// an `OwnedFd` duplicate.
pub struct Extent {
    pub(crate) file: Box<dyn AsFd + Send>,
    pub(crate) offset: u64,
    pub(crate) len: u32,
}

impl Extent {
    /// `len` bytes of `file` from `offset`.
    pub fn new(file: impl AsFd + Send + 'static, offset: u64, len: u32) -> Self {
        Self {
            file: Box::new(file),
            offset,
            len,
        }
    }

    /// Whether the extent ends at or before `i64::MAX`, the largest offset `pread(2)` takes;
    /// io_uring would read at the file position for an offset of -1.
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    pub(crate) fn in_range(&self) -> bool {
        self.piece().in_range()
    }

    /// The extent's range, borrowing its file.
    fn piece(&self) -> Piece<'_> {
        Piece {
            fd: self.file.as_fd(),
            offset: self.offset,
            len: self.len,
        }
    }
}

/// An extent whose file is borrowed: what a read that is done before the reply returns
/// takes, with nothing to allocate.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Piece<'a> {
    pub(crate) fd: BorrowedFd<'a>,
    pub(crate) offset: u64,
    pub(crate) len: u32,
}

impl Piece<'_> {
    /// Whether the range ends within `i64::MAX`, as `pread(2)` requires.
    fn in_range(&self) -> bool {
        self.offset
            .checked_add(u64::from(self.len))
            .is_some_and(|end| end <= i64::MAX as u64)
    }
}

impl std::fmt::Debug for Extent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Extent")
            .field("fd", &self.file.as_fd().as_raw_fd())
            .field("offset", &self.offset)
            .field("len", &self.len)
            .finish()
    }
}

/// `extents` cut to `cap` bytes in all, in order, without empty ones.
pub(crate) fn take_extents(extents: impl IntoIterator<Item = Extent>, cap: u32) -> Vec<Extent> {
    let mut room = cap;
    let mut taken = Vec::new();
    for mut extent in extents {
        if room == 0 {
            break;
        }
        extent.len = extent.len.min(room);
        room -= extent.len;
        if extent.len > 0 {
            taken.push(extent);
        }
    }
    taken
}

/// The largest payload `fuse_out_header.len` can describe.
const MAX_PAYLOAD: usize = u32::MAX as usize - size_of::<ll::fuse_abi::fuse_out_header>();

/// Answers `EIO` if a `fill` closure unwinds, so the request gets its one reply; disarmed with
/// `mem::forget` once the reply is sent.
struct EioOnUnwind<'a> {
    sender: &'a ReplySender,
    unique: ll::RequestId,
}

impl Drop for EioOnUnwind<'_> {
    fn drop(&mut self) {
        warn!(
            "Reply closure for operation {} panicked, replying with I/O error",
            self.unique.0
        );
        let res =
            ll::ResponseErrno(Errno::EIO).with_iovec(self.unique, |iov| self.sender.send(iov));
        log_send(res);
    }
}

/// Logs a failed send; a reply after the connection ended is expected during teardown.
fn log_send(res: std::io::Result<()>) {
    match res {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotConnected => {
            debug!("Failed to send FUSE reply: {err}");
        }
        Err(err) => error!("Failed to send FUSE reply: {err}"),
    }
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct AssertSender {
    expected: Vec<u8>,
}

#[cfg(test)]
impl AssertSender {
    fn send(&self, data: &[IoSlice<'_>]) -> std::io::Result<()> {
        let mut v = vec![];
        for x in data {
            v.extend_from_slice(x);
        }
        assert_eq!(self.expected, v);
        Ok(())
    }
}

/// Generic reply trait
pub(crate) trait Reply: Send + 'static {
    /// Create a new reply for the given request
    fn new(unique: ll::RequestId, sender: ReplySender) -> Self;
}

///
/// Raw reply
///
#[derive(Debug)]
pub(crate) struct ReplyRaw {
    /// Unique id of the request to reply to
    unique: ll::RequestId,
    /// Closure to call for sending the reply
    sender: Option<ReplySender>,
}

impl Reply for ReplyRaw {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyRaw {
        ReplyRaw {
            unique,
            sender: Some(sender),
        }
    }
}

impl ReplyRaw {
    /// Reply to a request with the given error code and data. Must be called
    /// only once (the `ok` and `error` methods ensure this by consuming `self`)
    pub(crate) fn send_ll_mut(&mut self, response: &impl Response) {
        log_send(self.try_send_ll_mut(response));
    }
    fn try_send_ll_mut(&mut self, response: &impl Response) -> std::io::Result<()> {
        let sender = self.take_sender();
        response.with_iovec(self.unique, |iov| sender.send(iov))
    }

    /// The sender, for the one answer to this request: whatever answers it, its interrupts are
    /// no longer tracked from then on
    fn take_sender(&mut self) -> ReplySender {
        let sender = self.sender.take().expect("a request is answered only once");
        if let Some(requests) = sender.tracked() {
            // Before the kernel has the answer, and may give a new request the same unique
            requests.answered(self.unique.0);
        }
        sender
    }
    pub(crate) fn try_send_ll(mut self, response: &impl Response) -> std::io::Result<()> {
        self.try_send_ll_mut(response)
    }
    pub(crate) fn send_ll(mut self, response: &impl Response) {
        self.send_ll_mut(response);
    }

    /// The sender answers a panic in `f` itself, so it is taken out first and `Drop` has
    /// nothing left to do.
    pub(crate) fn send_fill<F>(mut self, max_len: usize, f: F)
    where
        F: FnOnce(&mut [u8]) -> Result<usize, Errno>,
    {
        let sender = self.take_sender();
        log_send(sender.fill(self.unique, max_len, f));
    }

    /// `ReplySender::read_from`; the sender answers on every path, so `Drop` has nothing left
    /// to do.
    pub(crate) fn send_read_from(mut self, extents: Vec<Extent>) {
        if self.sender.is_none() {
            return;
        }
        let sender = self.take_sender();
        log_send(sender.read_from(self.unique, extents));
    }

    /// `ReplySender::read_pieces`, for a request that is not zero-copied.
    pub(crate) fn send_read_pieces(mut self, pieces: &[Piece<'_>]) {
        if self.sender.is_none() {
            return;
        }
        let sender = self.take_sender();
        log_send(sender.read_pieces(self.unique, pieces));
    }

    /// `flags` without `FOPEN_IO_URING_ZERO_COPY` unless the request came over a zero-copy
    /// queue, the only place the kernel acts on it, and `zero_copy` allows it for the file
    /// (`zero_copy_allowed`).
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    fn open_flags(&self, flags: FopenFlags, zero_copy: bool) -> FopenFlags {
        if !flags.contains(FopenFlags::FOPEN_IO_URING_ZERO_COPY) {
            return flags;
        }
        let queue = self
            .sender
            .as_ref()
            .is_some_and(ReplySender::zero_copy_queue);
        if queue && zero_copy {
            return flags;
        }
        debug!(
            "dropping FOPEN_IO_URING_ZERO_COPY from the open reply for request {}: {}",
            self.unique.0,
            if queue {
                "the file is open for writing, and Filesystem::zero_copy_writes is false"
            } else {
                "the request did not come over a zero-copy queue"
            }
        );
        flags - FopenFlags::FOPEN_IO_URING_ZERO_COPY
    }

    #[cfg(not(all(feature = "io-uring", target_os = "linux")))]
    fn open_flags(&self, flags: FopenFlags, _zero_copy: bool) -> FopenFlags {
        flags
    }

    /// Reply to a request with the given error code
    pub(crate) fn error(self, err: ll::Errno) {
        self.send_ll(&ll::ResponseErrno(err));
    }
}

impl Drop for ReplyRaw {
    fn drop(&mut self) {
        if self.sender.is_some() {
            warn!(
                "Reply not sent for operation {}, replying with I/O error",
                self.unique.0
            );
            self.send_ll_mut(&ll::ResponseErrno(ll::Errno::EIO));
        }
    }
}

///
/// Empty reply
///
#[derive(Debug)]
pub struct ReplyEmpty {
    reply: ReplyRaw,
}

impl Reply for ReplyEmpty {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyEmpty {
        ReplyEmpty {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyEmpty {
    /// Reply to a request with nothing
    pub fn ok(self) {
        self.reply.send_ll(&ll::ResponseEmpty);
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Data reply
///
#[derive(Debug)]
pub struct ReplyData {
    reply: ReplyRaw,
    /// The `size` of the READ this answers, which caps `read_from` and `read_from_extents`.
    size: Option<u32>,
}

impl Reply for ReplyData {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyData {
        ReplyData {
            reply: Reply::new(unique, sender),
            size: None,
        }
    }
}

impl ReplyData {
    /// The reply to a READ of `size` bytes.
    pub(crate) fn for_read(mut self, size: u32) -> Self {
        self.size = Some(size);
        self
    }

    /// Reply to a request with the given data
    pub fn data(self, data: &[u8]) {
        self.reply.send_ll(&ll::ResponseSlice(data));
    }

    /// Reply to a request with data produced directly into the transport's reply buffer.
    ///
    /// `f` receives a zeroed buffer of exactly `max_len` bytes and returns how many bytes it
    /// filled, which is the length of the reply, or an error to reply with instead. Pass the
    /// `size` of the request as `max_len`: the kernel never asks for more than the negotiated
    /// `max_write`, which every transport can hold, whereas a `max_len` the transport cannot
    /// hold is a caller bug answered with `EINVAL` without running `f`. `f` may also be
    /// skipped once the connection has ended, when nothing is sent, as with `data()`. When `f`
    /// does run the request gets exactly one reply: the bytes it reports, its error, `EINVAL`
    /// for a count larger than `max_len` (or than a reply can carry), or `EIO` if it panics.
    ///
    /// Over io_uring the buffer is normally the ring entry's own, so the data is not copied
    /// again on its way to the kernel; over `/dev/fuse` it is a heap buffer sent with
    /// `writev(2)`, and the call behaves like `data()`.
    ///
    /// # Examples
    ///
    /// Serving a `read` request from a file without an intermediate buffer. A short count
    /// means end of file to the kernel, which is right for a regular file; a source that may
    /// return short reads before its end should loop until the buffer is full:
    ///
    /// ```
    /// use std::fs::File;
    /// use std::os::unix::fs::FileExt;
    ///
    /// use fuser::Errno;
    /// use fuser::ReplyData;
    ///
    /// fn read(file: &File, offset: u64, size: u32, reply: ReplyData) {
    ///     reply.fill(size as usize, |buf| {
    ///         file.read_at(buf, offset).map_err(Errno::from)
    ///     });
    /// }
    /// ```
    pub fn fill<F>(self, max_len: usize, f: F)
    where
        F: FnOnce(&mut [u8]) -> Result<usize, Errno>,
    {
        self.reply.send_fill(max_len, f);
    }

    /// Whether the kernel handed this request the reader's own pages (a zero-copy session,
    /// `Config::io_uring_zero_copy`, reading a file opened with
    /// `FOPEN_IO_URING_ZERO_COPY`).
    ///
    /// Such a request has no reply buffer: [`read_from`](Self::read_from) fills the pages
    /// from a file without a copy in userspace, while `data()` and `fill()` still work but
    /// copy the bytes through a bounce file first, which is slower than a copied request.
    pub fn is_zero_copy(&self) -> bool {
        self.reply
            .sender
            .as_ref()
            .is_some_and(ReplySender::is_zero_copy)
    }

    /// Reply with up to `len` bytes of `file` starting at `offset`, fewer only where the file
    /// ends, or the error of a read that returned nothing.
    ///
    /// On a zero-copied request ([`is_zero_copy`](Self::is_zero_copy)) the session's ring
    /// reads the file straight into the reader's pages with `IORING_OP_READ_FIXED` and then
    /// replies with the count: the data is never copied in userspace. The file is kept open
    /// until that read is done, which is why it is taken by value: pass an `Arc<File>` or an
    /// `OwnedFd` duplicate. The file must support `read_iter` (regular files of every common
    /// filesystem, pipes and sockets do).
    ///
    /// Over `/dev/fuse` on Linux, a read of two pages or more is spliced: the file's pages go
    /// through a pipe of the replying thread's to the device, so the kernel copies them once,
    /// into the reader's request. Each thread that replies this way keeps that pipe, two
    /// descriptors, for its lifetime, and grows it to the largest reply it spliced; pipe
    /// pages count against `/proc/sys/fs/pipe-user-pages-soft` while a reply is in it. A
    /// reply the pipe cannot grow to hold (past `/proc/sys/fs/pipe-max-size` without
    /// `CAP_SYS_RESOURCE`: a 1 MiB reply needs 257 or 258 pages against the default limit of
    /// 256), and a file that cannot be spliced, is read as below. A file that splices in short
    /// chunks has the rest read after them; the reply is never shorter than the file allows.
    ///
    /// On any other request the file is read with `pread(2)` into the reply buffer, as with
    /// [`fill`](Self::fill), on every transport.
    ///
    /// On every transport `len` is capped at the READ's `size`, so passing more (the file's
    /// length, say) is harmless, and an `offset + len` beyond `i64::MAX` is answered `EINVAL`.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::fs::File;
    /// use std::sync::Arc;
    ///
    /// use fuser::ReplyData;
    ///
    /// fn read(file: &Arc<File>, offset: u64, size: u32, reply: ReplyData) {
    ///     reply.read_from(Arc::clone(file), offset, size);
    /// }
    /// ```
    pub fn read_from(self, file: impl AsFd + Send + 'static, offset: u64, len: u32) {
        // Only a zero-copied read outlives this call and needs the file of its own; the
        // others read it here, without an `Extent`'s allocations
        if self.is_zero_copy() {
            return self.read_from_extents([Extent::new(file, offset, len)]);
        }
        let len = len.min(self.size.unwrap_or(u32::MAX));
        let piece = Piece {
            fd: file.as_fd(),
            offset,
            len,
        };
        // As `take_extents` drops an empty extent
        let pieces = if len == 0 { &[][..] } else { &[piece][..] };
        self.reply.send_read_pieces(pieces);
    }

    /// Reply with the bytes of several file ranges, one after another, as one read: each
    /// [`Extent`]'s bytes follow the previous one's in the reply.
    ///
    /// This is [`read_from`](Self::read_from) for data that is split across files, such as a
    /// file stored as chunks. On a zero-copied request the ring reads the extents at once, each
    /// straight into the reader's pages at the offset where the extents before it end, and
    /// replies once the last read is done; on any other request the extents are read with `pread(2)` into the
    /// reply buffer, on every transport, except that a single extent over `/dev/fuse` is
    /// spliced as [`read_from`](Self::read_from) describes.
    ///
    /// The reply ends at the first extent that comes back short (its file ends early) or
    /// fails after earlier bytes, so it is always a contiguous prefix of the extents; an error
    /// before any byte is the reply. On a zero-copied request the extents after that one may
    /// still be read into the reader's pages past the end of the reply, since they were in
    /// flight beside it. The extents are cut to the READ's `size` in all, and one that ends
    /// beyond `i64::MAX` is answered `EINVAL`.
    ///
    /// # Examples
    ///
    /// One reply from two files, the second continuing where the first ends:
    ///
    /// ```
    /// use std::fs::File;
    /// use std::sync::Arc;
    ///
    /// use fuser::Extent;
    /// use fuser::ReplyData;
    ///
    /// /// Reads at `offset` of a file whose first `head_len` bytes are in `head` and the rest
    /// /// in `tail`.
    /// fn read(head: &Arc<File>, head_len: u64, tail: &Arc<File>, offset: u64, size: u32,
    ///         reply: ReplyData) {
    ///     let in_head = head_len.saturating_sub(offset).min(u64::from(size)) as u32;
    ///     reply.read_from_extents([
    ///         Extent::new(Arc::clone(head), offset, in_head),
    ///         Extent::new(
    ///             Arc::clone(tail),
    ///             offset.saturating_sub(head_len),
    ///             size - in_head,
    ///         ),
    ///     ]);
    /// }
    /// ```
    pub fn read_from_extents(self, extents: impl IntoIterator<Item = Extent>) {
        let extents = take_extents(extents, self.size.unwrap_or(u32::MAX));
        self.reply.send_read_from(extents);
    }

    /// Reply to a request with data gathered from several buffers, in order.
    ///
    /// The buffers are written to the kernel as they are, without first being copied into
    /// one. A single write takes at most `IOV_MAX` buffers (1024 on Linux, macOS and the BSDs),
    /// one of which carries the reply header, so with more than that they are copied into one
    /// buffer instead.
    pub fn data_vectored(self, data: &[IoSlice<'_>]) {
        if data.len() < ll::MAX_IOVECS {
            self.reply.send_ll(&ll::ResponseIoSlices(data));
        } else {
            let mut joined = Vec::with_capacity(data.iter().map(|x| x.len()).sum());
            for x in data {
                joined.extend_from_slice(x);
            }
            self.reply.send_ll(&ll::ResponseSlice(&joined));
        }
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Entry reply
///
#[derive(Debug)]
pub struct ReplyEntry {
    reply: ReplyRaw,
}

impl Reply for ReplyEntry {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyEntry {
        ReplyEntry {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyEntry {
    /// Reply to a request with the given entry
    pub fn entry(self, ttl: &Duration, attr: &FileAttr, generation: Generation) {
        self.reply.send_ll(&ll::ResponseStruct::new_entry(
            attr.ino,
            generation,
            &attr.into(),
            *ttl,
            *ttl,
        ));
    }

    /// Reply to a request with the given entry.
    ///
    /// Use this function instead of `ReplyEntry::entry` if the
    /// entry TTL needs to be different from the attribute TTL.
    ///
    /// * `attr_ttl` - Time-to-live for the file attributes. Controls how long the
    ///   kernel will cache inode metadata (e.g., size, permissions, timestamps)
    ///   before issuing a new `GETATTR` request.
    /// * `entry_ttl` - Time-to-live for the directory entry (name-to-inode mapping).
    ///   Controls how long the kernel will cache the existence of this
    ///   path without issuing a new `LOOKUP` request.
    pub fn entry_with_ttls(
        self,
        attr_ttl: &Duration,
        entry_ttl: &Duration,
        attr: &FileAttr,
        generation: Generation,
    ) {
        self.reply.send_ll(&ll::ResponseStruct::new_entry(
            attr.ino,
            generation,
            &attr.into(),
            *attr_ttl,
            *entry_ttl,
        ));
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Attribute Reply
///
#[derive(Debug)]
pub struct ReplyAttr {
    reply: ReplyRaw,
}

impl Reply for ReplyAttr {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyAttr {
        ReplyAttr {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyAttr {
    /// Reply to a request with the given attribute
    pub fn attr(self, ttl: &Duration, attr: &FileAttr) {
        self.reply
            .send_ll(&ll::ResponseStruct::new_attr(ttl, &attr.into()));
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Statx Reply
///
#[derive(Debug)]
pub struct ReplyStatx {
    reply: ReplyRaw,
}

impl Reply for ReplyStatx {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyStatx {
        ReplyStatx {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyStatx {
    /// Reply to a request with the given attributes
    pub fn statx(self, ttl: &Duration, attr: &StatxAttr) {
        self.reply
            .send_ll(&ll::ResponseStruct::new_statx(ttl, attr));
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Open Reply
///
#[derive(Debug)]
pub struct ReplyOpen {
    reply: ReplyRaw,
    /// The file may keep `FOPEN_IO_URING_ZERO_COPY` (`zero_copy_allowed`).
    zero_copy: bool,
}

impl Reply for ReplyOpen {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyOpen {
        ReplyOpen {
            reply: Reply::new(unique, sender),
            zero_copy: false,
        }
    }
}

/// Whether a file opened with `flags` may keep `FOPEN_IO_URING_ZERO_COPY`: its reads are always
/// served zero-copied, and its writes only when the filesystem asked for them with
/// [`Filesystem::zero_copy_writes`](crate::Filesystem::zero_copy_writes), so a file open for
/// writing may keep it only then.
pub(crate) fn zero_copy_allowed(flags: crate::OpenFlags, zero_copy_writes: bool) -> bool {
    zero_copy_writes || flags.0 & libc::O_ACCMODE == libc::O_RDONLY
}

impl ReplyOpen {
    /// The reply to an open with `flags`, by a filesystem whose
    /// [`zero_copy_writes`](crate::Filesystem::zero_copy_writes) is `zero_copy_writes`; they
    /// decide whether it may keep `FOPEN_IO_URING_ZERO_COPY`.
    pub(crate) fn for_open(mut self, flags: crate::OpenFlags, zero_copy_writes: bool) -> Self {
        self.zero_copy = zero_copy_allowed(flags, zero_copy_writes);
        self
    }

    /// Reply to a request with the given open result.
    ///
    /// `FOPEN_IO_URING_ZERO_COPY` is dropped, with a debug message, unless the session's queues
    /// are zero-copy and the file is open read-only or
    /// [`Filesystem::zero_copy_writes`](crate::Filesystem::zero_copy_writes) is true, so a
    /// filesystem may set it on every open.
    /// # Panics
    /// When attempting to use kernel passthrough.
    /// Use [`opened_passthrough()`](Self::opened_passthrough) instead.
    pub fn opened(self, fh: ll::FileHandle, flags: FopenFlags) {
        assert!(!flags.contains(FopenFlags::FOPEN_PASSTHROUGH));
        self.opened_raw(fh, flags, 0);
    }

    /// Reply with `flags`, less `FOPEN_IO_URING_ZERO_COPY` where the file may not keep it (see
    /// [`opened`](Self::opened)), and with the id of a `BackingId`, which is 0 for none
    pub(crate) fn opened_raw(self, fh: ll::FileHandle, flags: FopenFlags, backing_id: u32) {
        let flags = self.reply.open_flags(flags, self.zero_copy);
        self.reply
            .send_ll(&ll::ResponseStruct::new_open(fh, flags, backing_id));
    }

    /// The device that the request was read from, with which backing files are registered
    pub(crate) fn channel(&self) -> ChannelSender {
        self.reply.sender.as_ref().unwrap().channel()
    }

    /// Registers a fd for passthrough, returning a `BackingId`.  Once you have the backing ID,
    /// you can pass it as the 3rd parameter of [`ReplyOpen::opened_passthrough()`]. This is done in
    /// two separate steps because you must reuse backing IDs for the same inode for all open file handles.
    pub fn open_backing(&self, fd: impl std::os::fd::AsFd) -> std::io::Result<BackingId> {
        // TODO: assert passthrough capability is enabled.
        self.channel().open_backing(fd.as_fd())
    }

    /// Wraps a raw FUSE `backing_id` value, returning a `BackingId`. Once you have the backing ID,
    /// you can pass it as the 3rd parameter of [`ReplyOpen::opened_passthrough()`]. This is done in
    /// two separate steps because you must reuse backing IDs for the same inode for all open file handles.
    ///
    /// This function takes ownership of the given backing ID value, automatically closing it once
    /// the returned `BackingId` is dropped. You may reobtain ownership of the backing ID by calling
    /// [`BackingId::into_raw()`].
    ///
    /// # Safety
    ///
    /// The given ID must be open and belong to this FUSE session, and may not be closed while the
    /// returned `BackingId` instance is still live.
    pub unsafe fn wrap_backing(&self, id: u32) -> BackingId {
        // TODO: assert passthrough capability is enabled.
        unsafe { self.channel().wrap_backing(id) }
    }

    /// Reply to a request with an opened backing id. Call [`ReplyOpen::open_backing()`]
    /// to get one of these.
    ///
    /// Note that you must reuse the given `BackingId` for all future [`ReplyOpen::opened_passthrough()`]
    /// invocations as long as the passed file handle stays open!
    ///
    /// The kernel reads and writes the backing file directly for most I/O on the handle, but it
    /// can still send [`Filesystem::read()`](crate::Filesystem::read) requests for it, for
    /// example to fill the page cache for `readahead(2)`. Keep enough to answer those, such as
    /// the backing file itself, while the handle is open.
    pub fn opened_passthrough(self, fh: ll::FileHandle, flags: FopenFlags, backing_id: &BackingId) {
        // TODO: assert passthrough capability is enabled.
        let flags = flags | FopenFlags::FOPEN_PASSTHROUGH;
        self.opened_raw(fh, flags, backing_id.backing_id);
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Write Reply
///
#[derive(Debug)]
pub struct ReplyWrite {
    reply: ReplyRaw,
}

impl Reply for ReplyWrite {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyWrite {
        ReplyWrite {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyWrite {
    /// Reply to a request with the number of bytes written
    pub fn written(self, size: u32) {
        self.reply.send_ll(&ll::ResponseStruct::new_write(size));
    }

    /// The reply's sender, taken out so that this reply sends nothing: the ring answers a
    /// zero-copied write itself once its fixed operation is done.
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    fn take_sender(mut self) -> ReplySender {
        self.reply.take_sender()
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

/// The data of a zero-copied WRITE: the writer's pages, which the kernel put in the session's
/// io_uring (`Config::io_uring_zero_copy`, a file opened with
/// `FOPEN_IO_URING_ZERO_COPY`).
///
/// The bytes cannot be read here; only an io_uring operation reaches them. Use them up with
/// [`write_to`](Self::write_to), which writes them to a file with no copy in userspace, or
/// [`copy_to_write`](Self::copy_to_write), which copies them into memory and calls
/// [`Filesystem::write`](crate::Filesystem::write) with them. Each takes the WRITE's
/// [`ReplyWrite`]: it is answered with the count once the bytes moved. Dropping the value
/// without either leaves the reply to the filesystem, which then answers without the data.
///
/// The reply passed in must be this WRITE's own; any other is answered `EIO`, and so is this
/// WRITE.
#[must_use = "a zero-copied WRITE's data is written only by write_to or copy_to_write"]
pub struct ZeroCopyWrite {
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    commit: crate::uring::ring::RingCommit,
    #[cfg(not(all(feature = "io-uring", target_os = "linux")))]
    never: std::convert::Infallible,
    len: u32,
}

impl std::fmt::Debug for ZeroCopyWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZeroCopyWrite")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl ZeroCopyWrite {
    /// The data of the zero-copied WRITE behind `sender`, `None` for any other request.
    pub(crate) fn new(sender: &ReplySender) -> Option<Self> {
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        if let ReplySender::Ring { commit, .. } = sender {
            let len = commit.zero_copy_write_len()?;
            return Some(Self {
                commit: commit.clone(),
                len,
            });
        }
        let _ = sender;
        None
    }

    /// Bytes to write.
    pub fn len(&self) -> u32 {
        self.len
    }

    /// Whether there are no bytes to write.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Writes the bytes to `file` at `offset` with `IORING_OP_WRITE_FIXED` and answers `reply`
    /// with the count: all of them, fewer if the file stopped taking them, or the error of a
    /// write that moved nothing. The session's ring does the write; the file is kept open until
    /// it is done, so pass an `Arc<File>` or an `OwnedFd`. The file must support `write_iter`,
    /// as regular files of every common filesystem, pipes and sockets do, and an `offset + len`
    /// beyond `i64::MAX` is answered `EINVAL`.
    pub fn write_to(self, file: impl AsFd + Send + 'static, offset: u64, reply: ReplyWrite) {
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        if self.take_reply(reply) {
            log_send(self.commit.write_to(Box::new(file), offset));
        }
        #[cfg(not(all(feature = "io-uring", target_os = "linux")))]
        {
            let _ = (file, offset, reply);
            match self.never {}
        }
    }

    /// Silences `reply` when it is this WRITE's own, since the ring answers the WRITE through
    /// the same commit; any other reply is answered `EIO`, and so is this WRITE, and `false`
    /// is returned.
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    fn take_reply(&self, reply: ReplyWrite) -> bool {
        let ours = matches!(
            &reply.reply.sender,
            Some(ReplySender::Ring { commit, .. }) if commit.same_fetch(&self.commit)
        );
        if ours {
            drop(reply.take_sender());
            return true;
        }
        error!(
            "zero-copied write {} was given the reply of request {}; replying EIO to both",
            self.commit.unique(),
            reply.reply.unique.0
        );
        reply.error(Errno::EIO);
        self.commit.commit_errno(Errno::EIO);
        false
    }

    /// Copies the bytes into memory, then calls [`Filesystem::write`](crate::Filesystem::write)
    /// with them and with `reply`, on the session's ring thread, as if the WRITE had not been
    /// zero-copied. This is what [`Filesystem::write_zero_copy`](crate::Filesystem::write_zero_copy)
    /// does by default; it copies the bytes once more than a copied WRITE, so it is slower than
    /// not asking for zero-copy.
    pub fn copy_to_write(self, reply: ReplyWrite) {
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        if self.take_reply(reply) {
            log_send(self.commit.copy_to_write());
        }
        #[cfg(not(all(feature = "io-uring", target_os = "linux")))]
        {
            let _ = reply;
            match self.never {}
        }
    }
}

///
/// Statfs Reply
///
#[derive(Debug)]
pub struct ReplyStatfs {
    reply: ReplyRaw,
}

impl Reply for ReplyStatfs {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyStatfs {
        ReplyStatfs {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyStatfs {
    /// Reply to a statfs request with filesystem information
    #[allow(clippy::too_many_arguments)]
    pub fn statfs(
        self,
        blocks: u64,
        bfree: u64,
        bavail: u64,
        files: u64,
        ffree: u64,
        bsize: u32,
        namelen: u32,
        frsize: u32,
    ) {
        self.reply.send_ll(&ll::ResponseStruct::new_statfs(
            blocks, bfree, bavail, files, ffree, bsize, namelen, frsize,
        ));
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Create reply
///
#[derive(Debug)]
pub struct ReplyCreate {
    reply: ReplyRaw,
    /// As `ReplyOpen::zero_copy`.
    zero_copy: bool,
}

impl Reply for ReplyCreate {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyCreate {
        ReplyCreate {
            reply: Reply::new(unique, sender),
            zero_copy: false,
        }
    }
}

impl ReplyCreate {
    /// As [`ReplyOpen::for_open`].
    pub(crate) fn for_open(mut self, flags: crate::OpenFlags, zero_copy_writes: bool) -> Self {
        self.zero_copy = zero_copy_allowed(flags, zero_copy_writes);
        self
    }

    /// Reply to a request with a newly created file entry and its newly open file handle.
    /// `FOPEN_IO_URING_ZERO_COPY` is kept only as [`ReplyOpen::opened`] keeps it.
    /// # Panics
    /// When attempting to use kernel passthrough. Use `opened_passthrough()` instead.
    pub fn created(
        self,
        ttl: &Duration,
        attr: &FileAttr,
        generation: Generation,
        fh: ll::FileHandle,
        flags: FopenFlags,
    ) {
        self.created_with_ttls(ttl, ttl, attr, generation, fh, flags);
    }

    /// Reply to a request with a newly created file entry and its newly open file handle.
    ///
    /// Use this function instead of `ReplyCreate::created` if the
    /// entry TTL needs to be different from the attribute TTL.
    ///
    /// * `attr_ttl` - Time-to-live for the file attributes. Controls how long the
    ///   kernel will cache inode metadata (e.g., size, permissions, timestamps)
    ///   before issuing a new `GETATTR` request.
    /// * `entry_ttl` - Time-to-live for the directory entry (name-to-inode mapping).
    ///   Controls how long the kernel will cache the existence of this
    ///   path without issuing a new `LOOKUP` request.
    /// # Panics
    /// When attempting to use kernel passthrough. Use `opened_passthrough()` instead.
    pub fn created_with_ttls(
        self,
        attr_ttl: &Duration,
        entry_ttl: &Duration,
        attr: &FileAttr,
        generation: Generation,
        fh: ll::FileHandle,
        flags: FopenFlags,
    ) {
        assert!(!flags.contains(FopenFlags::FOPEN_PASSTHROUGH));
        self.created_raw(attr_ttl, entry_ttl, attr, generation, fh, flags, 0);
    }

    /// Reply with `flags`, less `FOPEN_IO_URING_ZERO_COPY` where the file may not keep it (see
    /// [`created_with_ttls`](Self::created_with_ttls)), and with the id of a `BackingId`, which
    /// is 0 for none
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn created_raw(
        self,
        attr_ttl: &Duration,
        entry_ttl: &Duration,
        attr: &FileAttr,
        generation: Generation,
        fh: ll::FileHandle,
        flags: FopenFlags,
        backing_id: u32,
    ) {
        let flags = self.reply.open_flags(flags, self.zero_copy);
        self.reply.send_ll(&ll::ResponseStruct::new_create(
            *attr_ttl,
            *entry_ttl,
            &attr.into(),
            generation,
            fh,
            flags,
            backing_id,
        ));
    }

    /// The device that the request was read from, with which backing files are registered
    pub(crate) fn channel(&self) -> ChannelSender {
        self.reply.sender.as_ref().unwrap().channel()
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }

    /// Registers a fd for passthrough, returning a `BackingId`.  Once you have the backing ID,
    /// you can pass it as the 6th parameter of `ReplyCreate::created_passthrough()`.  This is done in
    /// two separate steps because you must reuse backing IDs for the same inode for all open file handles.
    pub fn open_backing(&self, fd: impl std::os::fd::AsFd) -> std::io::Result<BackingId> {
        self.channel().open_backing(fd.as_fd())
    }

    /// Wraps a raw FUSE `backing_id` value, returning a `BackingId`. Once you have the backing ID,
    /// you can pass it as the 3rd parameter of [`ReplyCreate::created_passthrough()`]. This is done in
    /// two separate steps because you must reuse backing IDs for the same inode for all open file handles.
    ///
    /// This function takes ownership of the given backing ID value, automatically closing it once
    /// the returned `BackingId` is dropped. You may reobtain ownership of the backing ID by calling
    /// [`BackingId::into_raw()`].
    ///
    /// # Safety
    ///
    /// The given ID must be open and belong to this FUSE session, and may not be closed while the
    /// returned `BackingId` instance is still live.
    pub unsafe fn wrap_backing(&self, id: u32) -> BackingId {
        // TODO: assert passthrough capability is enabled.
        unsafe { self.channel().wrap_backing(id) }
    }

    /// Reply to a request with an opened backing id. Call [`ReplyCreate::open_backing()`] to get one of
    /// these.
    ///
    /// Note that you must reuse the given `BackingId` for all future [`ReplyOpen::opened_passthrough()`]
    /// invocations as long as the passed file handle stays open!
    ///
    /// As with [`ReplyOpen::opened_passthrough()`], the kernel can still send
    /// [`Filesystem::read()`](crate::Filesystem::read) requests for the handle.
    pub fn created_passthrough(
        self,
        ttl: &Duration,
        attr: &FileAttr,
        generation: Generation,
        fh: ll::FileHandle,
        flags: FopenFlags,
        backing_id: &BackingId,
    ) {
        let flags = flags | FopenFlags::FOPEN_PASSTHROUGH;
        self.created_raw(ttl, ttl, attr, generation, fh, flags, backing_id.backing_id);
    }
}

///
/// Lock Reply
///
#[derive(Debug)]
pub struct ReplyLock {
    reply: ReplyRaw,
}

impl Reply for ReplyLock {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyLock {
        ReplyLock {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyLock {
    /// Reply to a request with a file lock
    pub fn locked(self, start: u64, end: u64, typ: i32, pid: u32) {
        self.reply.send_ll(&ll::ResponseStruct::new_lock(&ll::Lock {
            range: (start, end),
            typ,
            pid,
        }));
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Bmap Reply
///
#[derive(Debug)]
pub struct ReplyBmap {
    reply: ReplyRaw,
}

impl Reply for ReplyBmap {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyBmap {
        ReplyBmap {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyBmap {
    /// Reply to a request with a bmap
    pub fn bmap(self, block: u64) {
        self.reply.send_ll(&ll::ResponseStruct::new_bmap(block));
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Ioctl Reply
///
#[derive(Debug)]
pub struct ReplyIoctl {
    reply: ReplyRaw,
}

impl Reply for ReplyIoctl {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyIoctl {
        ReplyIoctl {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyIoctl {
    /// Reply to a request with an ioctl
    pub fn ioctl(self, result: i32, data: &[u8]) {
        self.reply
            .send_ll(&ll::ResponseIoctl::new_ioctl(result, &[IoSlice::new(data)]));
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Poll Reply
///
#[derive(Debug)]
pub struct ReplyPoll {
    reply: ReplyRaw,
}

impl Reply for ReplyPoll {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyPoll {
        ReplyPoll {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyPoll {
    /// Reply to a request with ready poll events
    pub fn poll(self, revents: PollEvents) {
        self.reply.send_ll(&ll::ResponseStruct::new_poll(revents));
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Directory reply
///
#[derive(Debug)]
pub struct ReplyDirectory {
    reply: ReplyRaw,
    data: DirEntList,
}

impl ReplyDirectory {
    /// Creates a new `ReplyDirectory` with a specified buffer size.
    pub(crate) fn new(unique: ll::RequestId, sender: ReplySender, size: usize) -> ReplyDirectory {
        ReplyDirectory {
            reply: Reply::new(unique, sender),
            data: DirEntList::new(size),
        }
    }

    /// Bytes still available for entries in this reply.
    ///
    /// Before any entry is added this is the buffer size the kernel asked for, which lets
    /// a filesystem size a batch of work up front rather than discovering the limit only
    /// when [`add()`](Self::add) reports the buffer full. Each entry costs its name plus a
    /// fixed header, padded for alignment, so this is a budget rather than an entry count;
    /// `add()` remains the authority on whether a particular entry fits.
    pub fn remaining_capacity(&self) -> usize {
        self.data.remaining_capacity()
    }

    /// Add an entry to the directory reply buffer. Returns true if the buffer is full.
    /// A transparent offset value can be provided for each entry. The kernel uses these
    /// value to request the next entries in further readdir calls
    #[must_use]
    pub fn add<T: AsRef<OsStr>>(
        &mut self,
        ino: INodeNo,
        offset: u64,
        kind: FileType,
        name: T,
    ) -> bool {
        let name = name.as_ref();
        self.data
            .push(&DirEntry::new(ino, DirEntOffset(offset), kind, name))
    }

    /// Reply to a request with the filled directory buffer
    pub fn ok(self) {
        let response: ll::ResponseData = self.data.into();
        self.reply.send_ll(&response);
    }

    /// Splits the reply into what answers the request and its list of entries.
    ///
    /// The async API fills in the list apart from the reply, so that the request can
    /// still be answered with an error when the list is never handed back.
    pub(crate) fn into_parts(self) -> (ReplyRaw, DirEntList) {
        (self.reply, self.data)
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// `DirectoryPlus` reply
///
#[derive(Debug)]
pub struct ReplyDirectoryPlus {
    reply: ReplyRaw,
    buf: DirEntPlusList,
}

impl ReplyDirectoryPlus {
    /// Creates a new `ReplyDirectory` with a specified buffer size.
    pub(crate) fn new(
        unique: ll::RequestId,
        sender: ReplySender,
        size: usize,
    ) -> ReplyDirectoryPlus {
        ReplyDirectoryPlus {
            reply: Reply::new(unique, sender),
            buf: DirEntPlusList::new(size),
        }
    }

    /// Bytes still available for entries in this reply.
    ///
    /// Before any entry is added this is the buffer size the kernel asked for. It matters
    /// more here than for plain readdir: each entry carries a full set of attributes, so a
    /// filesystem that must fetch them can size that work to the budget instead of
    /// preparing an entry only to find it does not fit. Each entry costs its name plus a
    /// fixed header, padded for alignment, so this is a budget rather than an entry count;
    /// [`add()`](Self::add) remains the authority on whether a particular entry fits.
    pub fn remaining_capacity(&self) -> usize {
        self.buf.remaining_capacity()
    }

    /// Add an entry to the directory reply buffer. Returns true if the buffer is full.
    /// A transparent offset value can be provided for each entry. The kernel uses these
    /// value to request the next entries in further readdir calls
    pub fn add<T: AsRef<OsStr>>(
        &mut self,
        ino: INodeNo,
        offset: u64,
        name: T,
        ttl: &Duration,
        attr: &FileAttr,
        generation: Generation,
    ) -> bool {
        self.add_with_ttls(ino, offset, name, ttl, ttl, attr, generation)
    }

    /// Add an entry to the directory reply buffer. Returns true if the buffer is full.
    ///
    /// Use this function instead of `ReplyDirectoryPlus::add` if the
    /// entry TTL needs to be different from the attribute TTL.
    ///
    /// * `attr_ttl` - Time-to-live for the file attributes. Controls how long the
    ///   kernel will cache inode metadata (e.g., size, permissions, timestamps)
    ///   before issuing a new `GETATTR` request.
    /// * `entry_ttl` - Time-to-live for the directory entry (name-to-inode mapping).
    ///   Controls how long the kernel will cache the existence of this
    ///   path without issuing a new `LOOKUP` request.
    #[allow(clippy::too_many_arguments)]
    pub fn add_with_ttls<T: AsRef<OsStr>>(
        &mut self,
        ino: INodeNo,
        offset: u64,
        name: T,
        attr_ttl: &Duration,
        entry_ttl: &Duration,
        attr: &FileAttr,
        generation: Generation,
    ) -> bool {
        let name = name.as_ref();
        self.buf.push(&DirEntryPlus::new(
            ino,
            generation,
            DirEntOffset(offset),
            name,
            *entry_ttl,
            attr.into(),
            *attr_ttl,
        ))
    }

    /// Reply to a request with the filled directory buffer
    pub fn ok(self) {
        let response: ll::ResponseData = self.buf.into();
        self.reply.send_ll(&response);
    }

    /// Splits the reply into what answers the request and its list of entries.
    ///
    /// The async API fills in the list apart from the reply, so that the request can
    /// still be answered with an error when the list is never handed back.
    pub(crate) fn into_parts(self) -> (ReplyRaw, DirEntPlusList) {
        (self.reply, self.buf)
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Xattr reply
///
#[derive(Debug)]
pub struct ReplyXattr {
    reply: ReplyRaw,
}

impl Reply for ReplyXattr {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyXattr {
        ReplyXattr {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyXattr {
    /// Reply to a request with the size of an extended attribute
    pub fn size(self, size: u32) {
        self.reply
            .send_ll(&ll::ResponseStruct::new_xattr_size(size));
    }

    /// Reply to a request with the data of an extended attribute
    pub fn data(self, data: &[u8]) {
        self.reply.send_ll(&ll::ResponseSlice(data));
    }

    /// Reply to a request with the given error code.
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

/// The reply to [`Filesystem::copy_file_range`](crate::Filesystem::copy_file_range): the
/// number of bytes copied, as 64 bits, or an error.
#[derive(Debug)]
pub struct ReplyCopy {
    reply: ReplyRaw,
    count: CopyCount,
}

impl Reply for ReplyCopy {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyCopy {
        ReplyCopy {
            reply: Reply::new(unique, sender),
            count: CopyCount::U32,
        }
    }
}

impl ReplyCopy {
    /// This reply, for a request whose count goes back in `count`
    pub(crate) fn with_count(mut self, count: CopyCount) -> Self {
        self.count = count;
        self
    }

    /// Reply with the number of bytes copied.
    ///
    /// A kernel with FUSE 7.45 or later takes the count in 64 bits. An older kernel takes it
    /// in 32 bits and never asks for more than that, so a larger count is a mistake of the
    /// filesystem: it is logged and answered with `EIO` rather than cut short, as the kernel
    /// would answer a count larger than it asked for.
    pub fn copied(self, count: u64) {
        match self.count {
            CopyCount::U64 => self.reply.send_ll(&ll::ResponseStruct::new_copy(count)),
            CopyCount::U32 => match u32::try_from(count) {
                Ok(count) => self.reply.send_ll(&ll::ResponseStruct::new_write(count)),
                Err(_) => {
                    error!("ReplyCopy: count {count} does not fit the 32-bit reply");
                    self.reply.error(Errno::EIO);
                }
            },
        }
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

///
/// Lseek Reply
///
#[derive(Debug)]
pub struct ReplyLseek {
    reply: ReplyRaw,
}

impl Reply for ReplyLseek {
    fn new(unique: ll::RequestId, sender: ReplySender) -> ReplyLseek {
        ReplyLseek {
            reply: Reply::new(unique, sender),
        }
    }
}

impl ReplyLseek {
    /// Reply to a request with seeked offset
    pub fn offset(self, offset: i64) {
        self.reply.send_ll(&ll::ResponseStruct::new_lseek(offset));
    }

    /// Reply to a request with the given error code
    pub fn error(self, err: Errno) {
        self.reply.error(err);
    }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::mpsc::sync_channel;
    use std::thread;
    use std::time::Duration;
    use std::time::UNIX_EPOCH;

    use zerocopy::Immutable;
    use zerocopy::IntoBytes;

    use crate::FileAttr;
    use crate::FileType;
    use crate::reply::*;

    #[derive(Debug, IntoBytes, Immutable)]
    #[repr(C)]
    struct Data {
        a: u8,
        b: u8,
        c: u16,
    }

    #[test]
    fn serialize_empty() {
        assert!(().as_bytes().is_empty());
    }

    #[test]
    fn serialize_slice() {
        let data: [u8; 4] = [0x12, 0x34, 0x56, 0x78];
        assert_eq!(data.as_bytes(), [0x12, 0x34, 0x56, 0x78]);
    }

    #[test]
    fn serialize_struct() {
        let data = Data {
            a: 0x12,
            b: 0x34,
            c: 0x5678,
        };
        assert_eq!(data.as_bytes(), [0x12, 0x34, 0x78, 0x56]);
    }

    #[test]
    fn reply_raw() {
        let data = Data {
            a: 0x12,
            b: 0x34,
            c: 0x5678,
        };
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x12, 0x34, 0x78, 0x56,
            ],
        });
        let reply: ReplyRaw = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.send_ll(&ll::ResponseData::new_data(data.as_bytes()));
    }

    #[test]
    fn reply_error() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x10, 0x00, 0x00, 0x00, 0xbe, 0xff, 0xff, 0xff, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00,
            ],
        });
        let reply: ReplyRaw = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.error(Errno::from_i32(66));
    }

    #[test]
    fn reply_empty() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00,
            ],
        });
        let reply: ReplyEmpty = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.ok();
    }

    #[test]
    fn reply_data() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0xde, 0xad, 0xbe, 0xef,
            ],
        });
        let reply: ReplyData = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.data(&[0xde, 0xad, 0xbe, 0xef]);
    }

    /// Runs `fill` against a `Capture` sender and returns the one reply it sent
    fn filled<F>(max_len: usize, f: F) -> Vec<u8>
    where
        F: FnOnce(&mut [u8]) -> Result<usize, Errno>,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let reply: ReplyData = Reply::new(ll::RequestId(0xdeadbeef), ReplySender::Replies(tx));
        reply.fill(max_len, f);
        let sent = rx.try_recv().expect("no reply was sent");
        assert!(rx.try_recv().is_err(), "a second reply was sent");
        sent
    }

    fn wire_data(payload: &[u8]) -> Vec<u8> {
        let mut expected = vec![
            0x10 + payload.len() as u8,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
        ];
        expected.extend_from_slice(&[0xef, 0xbe, 0xad, 0xde, 0x00, 0x00, 0x00, 0x00]);
        expected.extend_from_slice(payload);
        expected
    }

    fn errno_reply(errno: i32) -> Vec<u8> {
        let mut expected = vec![0x10, 0x00, 0x00, 0x00];
        expected.extend_from_slice(&(-errno).to_ne_bytes());
        expected.extend_from_slice(&[0xef, 0xbe, 0xad, 0xde, 0x00, 0x00, 0x00, 0x00]);
        expected
    }

    /// The same wire bytes as `data`, from a closure that fills the whole zeroed buffer
    #[test]
    fn reply_fill() {
        let sent = filled(4, |buf| {
            assert_eq!(buf, [0, 0, 0, 0]);
            buf.copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
            Ok(buf.len())
        });
        assert_eq!(sent, wire_data(&[0xde, 0xad, 0xbe, 0xef]));
    }

    /// Bytes the closure reported but did not write go out as zeros
    #[test]
    fn reply_fill_sends_the_count() {
        let sent = filled(8, |buf| {
            assert_eq!(buf.len(), 8);
            buf[..2].copy_from_slice(&[0xde, 0xad]);
            buf[2..].copy_from_slice(&[0xff; 6]);
            Ok(2)
        });
        assert_eq!(sent, wire_data(&[0xde, 0xad]));
        let sent = filled(4, |buf| {
            buf[0] = 1;
            Ok(4)
        });
        assert_eq!(sent, wire_data(&[1, 0, 0, 0]));
    }

    #[test]
    fn reply_fill_rejects_a_count_beyond_the_buffer() {
        let sent = filled(4, |buf| {
            buf.fill(0xaa);
            Ok(5)
        });
        assert_eq!(sent, errno_reply(libc::EINVAL));
    }

    #[test]
    fn reply_fill_error() {
        assert_eq!(filled(4, |_| Err(Errno::ENOENT)), errno_reply(libc::ENOENT));
    }

    #[test]
    fn reply_fill_panic_replies_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        let reply: ReplyData = Reply::new(ll::RequestId(0xdeadbeef), ReplySender::Replies(tx));
        let result = thread::spawn(move || {
            reply.fill(4, |_| -> Result<usize, Errno> {
                panic!("deliberate panic in fill")
            });
        })
        .join();
        assert!(result.is_err());
        assert_eq!(rx.try_recv().unwrap(), errno_reply(libc::EIO));
        assert!(rx.try_recv().is_err(), "a second reply was sent");
    }

    #[test]
    fn reply_entry() {
        let mut expected = if cfg!(target_os = "macos") {
            vec![
                0x98, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xaa, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x65, 0x87, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x65, 0x87,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x43, 0x00, 0x00, 0x21, 0x43, 0x00, 0x00,
                0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x22, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x78, 0x56, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00, 0x78, 0x56,
                0x00, 0x00, 0xa4, 0x81, 0x00, 0x00, 0x55, 0x00, 0x00, 0x00, 0x66, 0x00, 0x00, 0x00,
                0x77, 0x00, 0x00, 0x00, 0x88, 0x00, 0x00, 0x00, 0x99, 0x00, 0x00, 0x00,
            ]
        } else {
            vec![
                0x88, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xaa, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x65, 0x87, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x65, 0x87,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x43, 0x00, 0x00, 0x21, 0x43, 0x00, 0x00,
                0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x22, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00,
                0x78, 0x56, 0x00, 0x00, 0xa4, 0x81, 0x00, 0x00, 0x55, 0x00, 0x00, 0x00, 0x66, 0x00,
                0x00, 0x00, 0x77, 0x00, 0x00, 0x00, 0x88, 0x00, 0x00, 0x00,
            ]
        };

        expected.extend(vec![0xbb, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        expected[0] = (expected.len()) as u8;

        let sender = ReplySender::Assert(AssertSender { expected });
        let reply: ReplyEntry = Reply::new(ll::RequestId(0xdeadbeef), sender);
        let time = UNIX_EPOCH + Duration::new(0x1234, 0x5678);
        let ttl = Duration::new(0x8765, 0x4321);
        let attr = FileAttr {
            ino: INodeNo(0x11),
            size: 0x22,
            blocks: 0x33,
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 0x55,
            uid: 0x66,
            gid: 0x77,
            rdev: 0x88,
            flags: 0x99,
            blksize: 0xbb,
        };
        reply.entry(&ttl, &attr, ll::Generation(0xaa));
    }

    #[test]
    fn reply_attr() {
        let mut expected = if cfg!(target_os = "macos") {
            vec![
                0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x65, 0x87, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x43, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x22, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00, 0x78, 0x56,
                0x00, 0x00, 0x78, 0x56, 0x00, 0x00, 0xa4, 0x81, 0x00, 0x00, 0x55, 0x00, 0x00, 0x00,
                0x66, 0x00, 0x00, 0x00, 0x77, 0x00, 0x00, 0x00, 0x88, 0x00, 0x00, 0x00, 0x99, 0x00,
                0x00, 0x00,
            ]
        } else {
            vec![
                0x70, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x65, 0x87, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x43, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x22, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00,
                0x78, 0x56, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00, 0xa4, 0x81, 0x00, 0x00, 0x55, 0x00,
                0x00, 0x00, 0x66, 0x00, 0x00, 0x00, 0x77, 0x00, 0x00, 0x00, 0x88, 0x00, 0x00, 0x00,
            ]
        };

        expected.extend_from_slice(&[0xbb, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        expected[0] = expected.len() as u8;

        let sender = ReplySender::Assert(AssertSender { expected });
        let reply: ReplyAttr = Reply::new(ll::RequestId(0xdeadbeef), sender);
        let time = UNIX_EPOCH + Duration::new(0x1234, 0x5678);
        let ttl = Duration::new(0x8765, 0x4321);
        let attr = FileAttr {
            ino: INodeNo(0x11),
            size: 0x22,
            blocks: 0x33,
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 0x55,
            uid: 0x66,
            gid: 0x77,
            rdev: 0x88,
            flags: 0x99,
            blksize: 0xbb,
        };
        reply.attr(&ttl, &attr);
    }

    #[test]
    fn reply_open() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x22, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x33, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00,
            ],
        });
        let reply: ReplyOpen = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.opened(ll::FileHandle(0x1122), FopenFlags::from_bits_retain(0x33));
    }

    #[test]
    fn reply_write() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x22, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ],
        });
        let reply: ReplyWrite = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.written(0x1122);
    }

    /// A reply whose count is 64 bits carries it whole
    #[test]
    fn reply_copied_64() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x44, 0x33, 0x22, 0x11, 0x05, 0x00, 0x00, 0x00,
            ],
        });
        let reply: ReplyCopy = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.with_count(CopyCount::U64).copied(0x5_1122_3344);
    }

    /// A count that a 32-bit reply cannot hold is answered with `EIO`, not cut short
    #[test]
    fn reply_copied_32() {
        let reply = |expected: Vec<u8>| -> ReplyCopy {
            let sender = ReplySender::Assert(AssertSender { expected });
            Reply::new(ll::RequestId(0xdeadbeef), sender)
        };
        reply(vec![
            0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
            0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00,
        ])
        .copied(u64::from(u32::MAX));
        reply(vec![
            0x10, 0x00, 0x00, 0x00, 0xfb, 0xff, 0xff, 0xff, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
            0x00, 0x00,
        ])
        .copied(1 << 32);
    }

    #[test]
    fn reply_statfs() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x22, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x44, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x55, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x66, 0x00, 0x00, 0x00, 0x77, 0x00, 0x00, 0x00, 0x88, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ],
        });
        let reply: ReplyStatfs = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.statfs(0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88);
    }

    #[test]
    fn reply_create() {
        let mut expected = if cfg!(target_os = "macos") {
            vec![
                0xa8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xaa, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x65, 0x87, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x65, 0x87,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x43, 0x00, 0x00, 0x21, 0x43, 0x00, 0x00,
                0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x22, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x78, 0x56, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00, 0x78, 0x56,
                0x00, 0x00, 0xa4, 0x81, 0x00, 0x00, 0x55, 0x00, 0x00, 0x00, 0x66, 0x00, 0x00, 0x00,
                0x77, 0x00, 0x00, 0x00, 0x88, 0x00, 0x00, 0x00, 0x99, 0x00, 0x00, 0x00, 0xbb, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]
        } else {
            vec![
                0x98, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xaa, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x65, 0x87, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x65, 0x87,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x43, 0x00, 0x00, 0x21, 0x43, 0x00, 0x00,
                0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x22, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x33, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x34, 0x12,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00, 0x78, 0x56, 0x00, 0x00,
                0x78, 0x56, 0x00, 0x00, 0xa4, 0x81, 0x00, 0x00, 0x55, 0x00, 0x00, 0x00, 0x66, 0x00,
                0x00, 0x00, 0x77, 0x00, 0x00, 0x00, 0x88, 0x00, 0x00, 0x00, 0xbb, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]
        };

        let insert_at = expected.len() - 16;
        expected.splice(
            insert_at..insert_at,
            vec![0xdd, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        );
        expected[0] = (expected.len()) as u8;

        let sender = ReplySender::Assert(AssertSender { expected });
        let reply: ReplyCreate = Reply::new(ll::RequestId(0xdeadbeef), sender);
        let time = UNIX_EPOCH + Duration::new(0x1234, 0x5678);
        let ttl = Duration::new(0x8765, 0x4321);
        let attr = FileAttr {
            ino: INodeNo(0x11),
            size: 0x22,
            blocks: 0x33,
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 0x55,
            uid: 0x66,
            gid: 0x77,
            rdev: 0x88,
            flags: 0x99,
            blksize: 0xdd,
        };
        reply.created(
            &ttl,
            &attr,
            ll::Generation(0xaa),
            ll::FileHandle(0xbb),
            FopenFlags::from_bits_retain(0x0c),
        );
    }

    /// The `entry_valid` and `attr_valid` pairs of the `fuse_entry_out` that starts `at` bytes
    /// into a reply, as (secs, nsecs)
    fn entry_out_ttls(sent: &[u8], at: usize) -> ((u64, u32), (u64, u32)) {
        let u64_at = |i: usize| u64::from_ne_bytes(sent[at + i..at + i + 8].try_into().unwrap());
        let u32_at = |i: usize| u32::from_ne_bytes(sent[at + i..at + i + 4].try_into().unwrap());
        ((u64_at(16), u32_at(32)), (u64_at(24), u32_at(36)))
    }

    fn capture() -> (ReplySender, Arc<Mutex<Vec<u8>>>) {
        let sent = Arc::new(Mutex::new(vec![]));
        (ReplySender::Capture(sent.clone()), sent)
    }

    /// What `data()` sends for the given bytes
    fn data_reply(data: &[u8]) -> Vec<u8> {
        let (sender, sent) = capture();
        let reply: ReplyData = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.data(data);
        sent.lock().unwrap().clone()
    }

    #[test]
    fn reply_data_vectored() {
        let (sender, sent) = capture();
        let reply: ReplyData = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.data_vectored(&[
            IoSlice::new(b"he"),
            IoSlice::new(b"llo"),
            IoSlice::new(b""),
            IoSlice::new(b" world"),
        ]);
        assert_eq!(*sent.lock().unwrap(), data_reply(b"hello world"));
    }

    /// More buffers than one write takes are copied into one rather than refused
    #[test]
    fn reply_data_vectored_beyond_iovec_limit() {
        let bytes: Vec<u8> = (0..2 * ll::MAX_IOVECS).map(|i| i as u8).collect();
        let slices: Vec<IoSlice<'_>> = bytes.chunks(1).map(IoSlice::new).collect();
        let (sender, sent) = capture();
        let reply: ReplyData = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.data_vectored(&slices);
        assert_eq!(*sent.lock().unwrap(), data_reply(&bytes));
    }

    fn test_attr() -> FileAttr {
        FileAttr {
            ino: INodeNo(0x11),
            size: 0,
            blocks: 0,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            flags: 0,
            blksize: 512,
        }
    }

    #[test]
    fn reply_create_with_ttls() {
        let (sender, sent) = capture();
        let reply: ReplyCreate = Reply::new(ll::RequestId(0xdeadbeef), sender);
        let attr_ttl = Duration::new(1, 2);
        let entry_ttl = Duration::new(3600, 4);
        reply.created_with_ttls(
            &attr_ttl,
            &entry_ttl,
            &test_attr(),
            ll::Generation(0),
            ll::FileHandle(0),
            FopenFlags::empty(),
        );
        // fuse_entry_out follows the 16-byte fuse_out_header
        let (entry, attr) = entry_out_ttls(&sent.lock().unwrap(), 16);
        assert_eq!(entry, (3600, 4));
        assert_eq!(attr, (1, 2));
    }

    #[test]
    fn reply_directory_plus_add_with_ttls() {
        let (sender, sent) = capture();
        let mut reply = ReplyDirectoryPlus::new(ll::RequestId(0xdeadbeef), sender, 4096);
        let attr_ttl = Duration::new(1, 2);
        let entry_ttl = Duration::new(3600, 4);
        assert!(!reply.add_with_ttls(
            INodeNo(0x11),
            1,
            "hello",
            &attr_ttl,
            &entry_ttl,
            &test_attr(),
            ll::Generation(0),
        ));
        reply.ok();
        // The first fuse_direntplus, which starts with its fuse_entry_out, follows the
        // 16-byte fuse_out_header
        let (entry, attr) = entry_out_ttls(&sent.lock().unwrap(), 16);
        assert_eq!(entry, (3600, 4));
        assert_eq!(attr, (1, 2));
    }

    #[test]
    fn reply_lock() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x22, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x33, 0x00, 0x00, 0x00, 0x44, 0x00, 0x00, 0x00,
            ],
        });
        let reply: ReplyLock = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.locked(0x11, 0x22, 0x33, 0x44);
    }

    #[test]
    fn reply_bmap() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ],
        });
        let reply: ReplyBmap = Reply::new(ll::RequestId(0xdeadbeef), sender);
        reply.bmap(0x1234);
    }

    #[test]
    fn reply_directory() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x50, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xef, 0xbe, 0xad, 0xde, 0x00, 0x00,
                0x00, 0x00, 0xbb, 0xaa, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x68, 0x65,
                0x6c, 0x6c, 0x6f, 0x00, 0x00, 0x00, 0xdd, 0xcc, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x08, 0x00,
                0x00, 0x00, 0x77, 0x6f, 0x72, 0x6c, 0x64, 0x2e, 0x72, 0x73,
            ],
        });
        let mut reply = ReplyDirectory::new(ll::RequestId(0xdeadbeef), sender, 4096);
        assert!(!reply.add(INodeNo(0xaabb), 1, FileType::Directory, "hello"));
        assert!(!reply.add(INodeNo(0xccdd), 2, FileType::RegularFile, "world.rs"));
        reply.ok();
    }

    #[test]
    fn reply_directory_remaining_capacity() {
        let (tx, _rx) = sync_channel::<()>(1);
        let mut reply = ReplyDirectory::new(ll::RequestId(0xdeadbeef), ReplySender::Sync(tx), 4096);
        // Starts out as the size the kernel asked for
        assert_eq!(reply.remaining_capacity(), 4096);

        assert!(!reply.add(INodeNo(1), 1, FileType::Directory, "hello"));
        let after_first = reply.remaining_capacity();
        assert!(after_first < 4096);

        assert!(!reply.add(INodeNo(2), 2, FileType::RegularFile, "world.rs"));
        assert!(reply.remaining_capacity() < after_first);
        reply.ok();
    }

    /// The budget must agree with `add()`: entries keep fitting while capacity remains,
    /// and the entry that is finally refused needed more room than was left.
    #[test]
    fn reply_directory_capacity_agrees_with_add() {
        let (tx, _rx) = sync_channel::<()>(1);
        let mut reply = ReplyDirectory::new(ll::RequestId(0xdeadbeef), ReplySender::Sync(tx), 256);
        let mut added = 0;
        let mut before_full = reply.remaining_capacity();
        for i in 0..100u64 {
            before_full = reply.remaining_capacity();
            if reply.add(INodeNo(i + 1), i + 1, FileType::RegularFile, "some-name") {
                break;
            }
            added += 1;
            assert!(reply.remaining_capacity() < before_full);
        }
        // The buffer filled before the entries ran out, and the refused entry did not fit
        // in what remained
        assert!(added > 0 && added < 100);
        assert!(before_full < 256);
        reply.ok();
    }

    #[test]
    fn reply_directory_plus_remaining_capacity() {
        let (tx, _rx) = sync_channel::<()>(1);
        let mut reply =
            ReplyDirectoryPlus::new(ll::RequestId(0xdeadbeef), ReplySender::Sync(tx), 4096);
        assert_eq!(reply.remaining_capacity(), 4096);

        let attr = FileAttr {
            ino: INodeNo(1),
            size: 0,
            blocks: 0,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            flags: 0,
            blksize: 512,
        };
        assert!(!reply.add(
            INodeNo(1),
            1,
            "hello",
            &Duration::ZERO,
            &attr,
            ll::Generation(0)
        ));
        // An entry here carries a full set of attributes, so it costs far more than a
        // plain readdir entry
        assert!(reply.remaining_capacity() < 4096 - 100);
        reply.ok();
    }

    #[test]
    fn reply_xattr_size() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xEF, 0xBE, 0xAD, 0xDE, 0x00, 0x00,
                0x00, 0x00, 0x78, 0x56, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00,
            ],
        });
        let reply = ReplyXattr::new(ll::RequestId(0xdeadbeef), sender);
        reply.size(0x12345678);
    }

    #[test]
    fn reply_xattr_data() {
        let sender = ReplySender::Assert(AssertSender {
            expected: vec![
                0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xEF, 0xBE, 0xAD, 0xDE, 0x00, 0x00,
                0x00, 0x00, 0x11, 0x22, 0x33, 0x44,
            ],
        });
        let reply = ReplyXattr::new(ll::RequestId(0xdeadbeef), sender);
        reply.data(&[0x11, 0x22, 0x33, 0x44]);
    }

    #[test]
    fn async_reply() {
        let (tx, rx) = sync_channel::<()>(1);
        let reply: ReplyEmpty = Reply::new(ll::RequestId(0xdeadbeef), ReplySender::Sync(tx));
        thread::spawn(move || {
            reply.ok();
        });
        rx.recv().unwrap();
    }

    /// `FOPEN_IO_URING_ZERO_COPY` survives only on a zero-copy queue, and on a file open for
    /// writing only when the filesystem asked for zero-copied writes
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    #[test]
    fn open_replies_keep_zero_copy_only_where_it_is_served() {
        use crate::uring::ring::test::pool_commit;
        let zc = FopenFlags::FOPEN_IO_URING_ZERO_COPY | FopenFlags::FOPEN_KEEP_CACHE;
        let kept = |sender: ReplySender, access: i32, writes: bool| {
            let reply: ReplyOpen = Reply::new(ll::RequestId(7), sender);
            let mut reply = reply.for_open(crate::OpenFlags(access | libc::O_CLOEXEC), writes);
            let flags = reply.reply.open_flags(zc, reply.zero_copy);
            reply.reply.sender = None;
            assert!(
                flags.contains(FopenFlags::FOPEN_KEEP_CACHE),
                "other flags stay"
            );
            flags.contains(FopenFlags::FOPEN_IO_URING_ZERO_COPY)
        };
        let zero_copy_queue = || ReplySender::ring(pool_commit(true, false));
        for writes in [false, true] {
            assert!(kept(zero_copy_queue(), libc::O_RDONLY, writes), "{writes}");
            for access in [libc::O_WRONLY, libc::O_RDWR] {
                assert_eq!(kept(zero_copy_queue(), access, writes), writes, "{access}");
            }
            for access in [libc::O_RDONLY, libc::O_RDWR] {
                assert!(!kept(
                    ReplySender::ring(pool_commit(false, false)),
                    access,
                    writes
                ));
                let (tx, _rx) = std::sync::mpsc::channel();
                assert!(!kept(ReplySender::Replies(tx), access, writes));
            }
        }
        // A reply built without `for_open` keeps nothing
        let mut reply: ReplyOpen = Reply::new(ll::RequestId(7), zero_copy_queue());
        assert!(!reply.zero_copy);
        reply.reply.sender = None;
        // Create replies follow the same rule
        for (access, writes, want) in [
            (libc::O_RDWR, false, false),
            (libc::O_RDWR, true, true),
            (libc::O_RDONLY, false, true),
        ] {
            let reply: ReplyCreate = Reply::new(ll::RequestId(7), zero_copy_queue());
            let mut reply = reply.for_open(crate::OpenFlags(access), writes);
            assert_eq!(
                reply
                    .reply
                    .open_flags(zc, reply.zero_copy)
                    .contains(FopenFlags::FOPEN_IO_URING_ZERO_COPY),
                want,
                "{access} {writes}"
            );
            reply.reply.sender = None;
        }
    }

    /// A zero-copied WRITE answers only through its own reply: given another request's, both
    /// are answered `EIO` and nothing is written
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    #[test]
    fn zero_copied_writes_take_only_their_own_reply() {
        use crate::uring::ring::test::{
            entry_state, release, reply_error, zero_copied_write_commit, zero_copied_write_pair,
        };
        let data = |commit: &RingCommit| ZeroCopyWrite::new(&ReplySender::ring(commit.clone()));
        let reply = |unique: u64, sender: ReplySender| -> ReplyWrite {
            Reply::new(ll::RequestId(unique), sender)
        };
        let file = || std::sync::Arc::new(tempfile::tempfile().unwrap());
        type Answer = fn(ZeroCopyWrite, ReplyWrite, std::sync::Arc<std::fs::File>);
        let answers: [(&str, Answer); 2] = [
            ("write_to", |data, reply, file| {
                data.write_to(file, 0, reply)
            }),
            ("copy_to_write", |data, reply, _| data.copy_to_write(reply)),
        ];
        for (name, answer) in answers {
            // Its own reply: the write is queued, and the reply sends nothing
            let a = zero_copied_write_commit(7, 0, 100);
            answer(
                data(&a).unwrap(),
                reply(7, ReplySender::ring(a.clone())),
                file(),
            );
            assert_eq!(entry_state(&a), "IoQueued", "{name}");
            release(&a);

            // Another WRITE's reply, on another ring, with another unique or the same one:
            // both answered EIO
            for other in [8, 7] {
                let (a, b) = (
                    zero_copied_write_commit(7, 0, 100),
                    zero_copied_write_commit(other, 0, 100),
                );
                answer(
                    data(&a).unwrap(),
                    reply(other, ReplySender::ring(b.clone())),
                    file(),
                );
                for commit in [&a, &b] {
                    assert_eq!(entry_state(commit), "Pending", "{name} {other}");
                    assert_eq!(reply_error(commit), -libc::EIO, "{name} {other}");
                    release(commit);
                }
            }

            // The other entry's reply on the same ring, with another unique or the same one:
            // both answered EIO
            for uniques in [[7, 8], [7, 7]] {
                let [a, b] = zero_copied_write_pair(uniques, 100);
                answer(
                    data(&a).unwrap(),
                    reply(uniques[1], ReplySender::ring(b.clone())),
                    file(),
                );
                for commit in [&a, &b] {
                    assert_eq!(entry_state(commit), "Pending", "{name} {uniques:?}");
                    assert_eq!(reply_error(commit), -libc::EIO, "{name} {uniques:?}");
                }
                release(&a);
                release(&b);
            }

            // A reply with the same unique that does not come from the WRITE's ring
            let a = zero_copied_write_commit(7, 0, 100);
            let (tx, rx) = std::sync::mpsc::channel();
            answer(
                data(&a).unwrap(),
                reply(7, ReplySender::Replies(tx)),
                file(),
            );
            assert_eq!(reply_error(&a), -libc::EIO, "{name}");
            let sent = rx.try_recv().expect("the foreign reply is answered");
            assert_eq!(&sent[4..8], (-libc::EIO).to_ne_bytes(), "{name}");
            release(&a);
        }
    }

    /// `is_zero_copy` follows the fetch, and `read_from` on a copied request is `fill`
    #[cfg(all(feature = "io-uring", target_os = "linux"))]
    #[test]
    fn read_from_on_a_copied_request_preads_into_the_reply() {
        use crate::uring::ring::test::pool_commit;
        let reply: ReplyData =
            Reply::new(ll::RequestId(7), ReplySender::ring(pool_commit(true, true)));
        assert!(reply.is_zero_copy());
        let mut reply = reply;
        reply.reply.sender = None;
        let reply: ReplyData = Reply::new(
            ll::RequestId(7),
            ReplySender::ring(pool_commit(true, false)),
        );
        assert!(!reply.is_zero_copy());
        let mut reply = reply;
        reply.reply.sender = None;

        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, b"0123456789").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reply: ReplyData = Reply::new(ll::RequestId(0xdeadbeef), ReplySender::Replies(tx));
        assert!(!reply.is_zero_copy());
        let file = std::sync::Arc::new(file);
        reply.read_from(std::sync::Arc::clone(&file), 3, 100);
        let bytes = rx.recv().unwrap();
        assert_eq!(&bytes[16..], b"3456789", "to the end of the file");
        assert_eq!(u32::from_ne_bytes(bytes[0..4].try_into().unwrap()), 16 + 7);
    }

    /// A file that cannot be read is answered with the read's error
    #[test]
    fn read_from_answers_the_read_error() {
        let dir = std::fs::File::open(std::env::temp_dir()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reply: ReplyData = Reply::new(ll::RequestId(0xdeadbeef), ReplySender::Replies(tx));
        reply.read_from(dir, 0, 16);
        assert_eq!(rx.recv().unwrap(), errno_reply(libc::EISDIR));
    }

    /// A copied `read_from_extents` (every transport but a zero-copied read) is one pread of
    /// the extents' concatenation: cut to the READ's size, ended by the first extent that
    /// comes back short or fails after earlier bytes, an error before any byte as the reply,
    /// and `EINVAL` for an extent past `i64::MAX` wherever it is
    #[test]
    fn read_from_extents_on_a_copied_request_joins_its_files() {
        let file = |bytes: &[u8]| {
            let mut file = tempfile::tempfile().unwrap();
            std::io::Write::write_all(&mut file, bytes).unwrap();
            std::sync::Arc::new(file)
        };
        let (a, b, c) = (file(b"0123456789"), file(b"abcde"), file(b"VWXYZ"));
        let unreadable = std::fs::File::options()
            .write(true)
            .open(format!("/proc/self/fd/{}", a.as_raw_fd()))
            .unwrap();
        let unreadable = std::sync::Arc::new(unreadable);
        let ext = |file: &std::sync::Arc<std::fs::File>, offset, len| {
            Extent::new(std::sync::Arc::clone(file), offset, len)
        };
        // (error, payload) of the reply to a READ of `size` bytes
        let send = |size: u32, extents: Vec<Extent>| -> (i32, Vec<u8>) {
            let (tx, rx) = std::sync::mpsc::channel();
            let reply: ReplyData = Reply::new(ll::RequestId(9), ReplySender::Replies(tx));
            reply.for_read(size).read_from_extents(extents);
            let bytes = rx.recv().unwrap();
            assert_eq!(
                u32::from_ne_bytes(bytes[0..4].try_into().unwrap()) as usize,
                bytes.len()
            );
            let error = i32::from_ne_bytes(bytes[4..8].try_into().unwrap());
            (error, bytes[16..].to_vec())
        };
        let ok = |bytes: &[u8]| (0, bytes.to_vec());

        assert_eq!(
            send(
                100,
                vec![ext(&a, 7, 3), ext(&b, 0, 0), ext(&b, 1, 4), ext(&c, 2, 3)]
            ),
            ok(b"789bcdeXYZ")
        );
        assert_eq!(send(5, vec![ext(&a, 7, 3), ext(&b, 0, 5)]), ok(b"789ab"));
        // The middle file ends early, or the middle extent starts past its end
        assert_eq!(
            send(100, vec![ext(&a, 8, 2), ext(&b, 3, 10), ext(&c, 0, 5)]),
            ok(b"89de")
        );
        assert_eq!(
            send(100, vec![ext(&a, 8, 2), ext(&b, 9, 1), ext(&c, 0, 5)]),
            ok(b"89")
        );
        assert_eq!(send(100, vec![]), ok(b""));
        assert_eq!(
            send(
                100,
                vec![ext(&a, 8, 2), ext(&unreadable, 0, 5), ext(&c, 0, 5)]
            ),
            ok(b"89")
        );
        assert_eq!(
            send(100, vec![ext(&unreadable, 0, 5), ext(&c, 0, 5)]),
            (-libc::EBADF, vec![])
        );
        assert_eq!(
            send(
                100,
                vec![
                    ext(&a, 0, 2),
                    ext(&b, 0, 2),
                    ext(&c, i64::MAX as u64 - 1, 2)
                ]
            ),
            (-libc::EINVAL, vec![])
        );
    }

    /// `read_from` caps `len` at the READ's size, and a copied read refuses an `offset + len`
    /// past `i64::MAX` (`pread` and `rw_verify_area`), as the zero-copy path does in `ring`
    #[test]
    fn read_from_caps_len_and_refuses_huge_offsets() {
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, b"0123456789").unwrap();
        let file = std::sync::Arc::new(file);
        let send = |reply: ReplyData, offset: u64, len: u32| {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut reply = reply;
            reply.reply.sender = Some(ReplySender::Replies(tx));
            reply.read_from(std::sync::Arc::clone(&file), offset, len);
            rx.recv().unwrap()
        };
        let new = || -> ReplyData {
            let (tx, _) = std::sync::mpsc::channel();
            Reply::new(ll::RequestId(9), ReplySender::Replies(tx))
        };
        // A READ of 4 bytes asked for with the file's length, or far more
        for len in [10, u32::MAX] {
            let bytes = send(new().for_read(4), 2, len);
            assert_eq!(&bytes[16..], b"2345", "{len}");
        }
        for offset in [u64::MAX, i64::MAX as u64, i64::MAX as u64 - 2] {
            let bytes = send(new().for_read(4), offset, 4);
            let error = i32::from_ne_bytes(bytes[4..8].try_into().unwrap());
            assert_eq!((bytes.len(), error), (16, -libc::EINVAL), "{offset}");
        }
    }
}
