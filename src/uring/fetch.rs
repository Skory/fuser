//! What a fetched entry hands userspace: the request header, copied out of the ring, and the
//! payload buffer, either the entry's own or the one the kernel picked from the queue's pool.
//!
//! This is where kernel-written values enter: the trailer's `commit_id`, `payload_sz`,
//! `offset` and `flags` are checked here, and nothing past this module trusts them.

use std::ptr::NonNull;
use std::slice;

use crate::ll::AnyRequest;
use crate::ll::fuse_abi as abi;
use crate::ll::fuse_abi::fuse_opcode;
use crate::ll::request::RequestError;

/// A payload buffer for one fetch and its reply: `cap` bytes at `ptr`. `cap == 0` when the
/// kernel gave the request none, and then nothing may be written through `ptr`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PayloadBuf {
    ptr: NonNull<u8>,
    cap: usize,
}

// SAFETY: the pointee is plain memory in a ring's mapping, which outlives every `PayloadBuf`
// of that ring (they live in its entries and in `RingCommit`s holding the ring); writers are
// serialized by the entry state machine.
unsafe impl Send for PayloadBuf {}
unsafe impl Sync for PayloadBuf {}

impl PayloadBuf {
    /// No buffer: header-only replies.
    pub(crate) const NONE: Self = Self {
        ptr: NonNull::dangling(),
        cap: 0,
    };

    /// `cap` bytes at `ptr`, which must stay valid for as long as the value is used.
    pub(crate) fn new(ptr: NonNull<u8>, cap: usize) -> Self {
        Self { ptr, cap }
    }

    pub(crate) fn ptr(self) -> NonNull<u8> {
        self.ptr
    }

    pub(crate) fn cap(self) -> usize {
        self.cap
    }
}

/// One queue's buffer pool, as handed to the kernel with `ADD_BUFPOOL`: `nr_bufs` buffers of
/// `buf` bytes at `base`. The kernel cuts the pool at its own payload size, so `buf` must
/// be exactly that size. `zero_copy` when the queue was created with `FUSE_URING_ZERO_COPY`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pool {
    pub(crate) base: NonNull<u8>,
    pub(crate) buf: usize,
    pub(crate) nr_bufs: u32,
    pub(crate) zero_copy: bool,
}

/// A zero-copied `FUSE_READ`: the reader's `len` bytes of pages sit in the entry's slot of the
/// ring's fixed-buffer table, where only fixed-buffer operations can reach them, and the
/// request has no payload buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ZeroCopyRead {
    pub(crate) len: u32,
}

/// What the kernel put in the entry's zero-copy slot instead of the pool buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ZeroCopy {
    /// The pages a READ fills; the request has no buffer.
    Read(ZeroCopyRead),
    /// The `len` bytes of pages a WRITE takes its data from; the request's buffer only holds
    /// the reply.
    Write { len: u32 },
}

/// Where a fetch's payload buffer comes from.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PayloadSource {
    /// The entry's own buffer, registered with it.
    Own(PayloadBuf),
    /// The queue's pool; the trailer's `offset` names the buffer.
    Pool(Pool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchError {
    /// The kernel never hands out `commit_id` 0; nothing can be committed for this fetch.
    ZeroCommitId,
    /// The trailer does not describe a request this queue can carry; `commit_id` lets the
    /// caller reply `EIO` without touching any payload buffer.
    Malformed {
        commit_id: u64,
        payload_sz: u32,
        offset: u32,
        flags: u64,
    },
}

/// A fetch whose trailer was checked: `payload_sz <= payload.cap()`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Fetched {
    pub(crate) commit_id: u64,
    /// Bytes of the request's arguments in `payload`; the reply reuses the buffer.
    pub(crate) payload_sz: usize,
    pub(crate) payload: PayloadBuf,
    /// Set when the kernel registered the request's pages in the entry's slot.
    pub(crate) zero_copy: Option<ZeroCopy>,
}

impl Fetched {
    /// The request as the kernel laid it out, borrowing `header` and the payload buffer.
    ///
    /// # Safety
    ///
    /// The payload's first `payload_sz` bytes are not written while the result is live.
    pub(crate) unsafe fn request<'a>(
        &self,
        header: &'a abi::fuse_uring_req_header,
    ) -> SplitRequest<'a> {
        // SAFETY: `fetch` checked `payload_sz <= cap`, so the range is inside the buffer, which
        // the ring keeps mapped; the caller keeps writers away. A zero length with the
        // dangling pointer of `PayloadBuf::NONE` is a valid empty slice.
        let payload =
            unsafe { slice::from_raw_parts(self.payload.ptr().as_ptr(), self.payload_sz) };
        SplitRequest {
            in_out: &header.in_out,
            op_in: &header.op_in,
            payload,
            zero_copy_write: match self.zero_copy {
                Some(ZeroCopy::Write { len }) => Some(len),
                _ => None,
            },
        }
    }
}

/// A fetched request: the in header and `in_args[0]` from the ring header, the remaining
/// arguments in the payload buffer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SplitRequest<'a> {
    pub(crate) in_out: &'a [u8],
    pub(crate) op_in: &'a [u8],
    pub(crate) payload: &'a [u8],
    /// A zero-copied WRITE of this many bytes, which are in the entry's slot, not `payload`.
    pub(crate) zero_copy_write: Option<u32>,
}

impl<'a> SplitRequest<'a> {
    pub(crate) fn parse(self) -> Result<AnyRequest<'a>, RequestError> {
        match self.zero_copy_write {
            Some(len) => AnyRequest::from_split_zero_copy_write(self.in_out, self.op_in, len),
            None => AnyRequest::from_split(self.in_out, self.op_in, self.payload),
        }
    }
}

/// Checks the trailer of a fetched `header` and finds its payload buffer in `source`.
///
/// # Errors
///
/// [`FetchError::ZeroCommitId`] for `commit_id` 0, otherwise [`FetchError::Malformed`] for
/// flags this transport never asked for (`FUSE_URING_ENT_ZERO_COPY` is accepted only for a
/// READ or WRITE on a zero-copy queue), a pool offset that names no buffer, or a `payload_sz`
/// larger than the buffer.
pub(crate) fn fetch(
    header: &abi::fuse_uring_req_header,
    source: PayloadSource,
) -> Result<Fetched, FetchError> {
    let trailer = &header.ring_ent_in_out;
    let commit_id = trailer.commit_id;
    if commit_id == 0 {
        return Err(FetchError::ZeroCommitId);
    }
    let malformed = FetchError::Malformed {
        commit_id,
        payload_sz: trailer.payload_sz,
        offset: trailer.offset,
        flags: trailer.flags,
    };
    let zero_copy = match trailer.flags {
        0 => None,
        abi::FUSE_URING_ENT_ZERO_COPY => Some(zero_copied(header, source).ok_or(malformed)?),
        _ => return Err(malformed),
    };
    let payload = match source {
        // A zero-copied READ gets no buffer, though READ has out-arguments: buffer 0 may
        // belong to another entry. A zero-copied WRITE gets one, for its reply
        _ if matches!(zero_copy, Some(ZeroCopy::Read(_))) => PayloadBuf::NONE,
        PayloadSource::Own(buf) => buf,
        PayloadSource::Pool(pool) => {
            match pool_offset(&pool, opcode(header), trailer.payload_sz, trailer.offset) {
                Ok(Some(offset)) => {
                    // SAFETY: `pool_offset` keeps `offset + buf` within the pool's buffers.
                    PayloadBuf::new(unsafe { pool.base.add(offset) }, pool.buf)
                }
                Ok(None) => PayloadBuf::NONE,
                Err(()) => return Err(malformed),
            }
        }
    };
    // A zero-copied WRITE's `payload_sz` counts its pages, which are not in the buffer
    let payload_sz = match zero_copy {
        Some(ZeroCopy::Write { .. }) => 0,
        _ => trailer.payload_sz as usize,
    };
    if payload_sz > payload.cap() {
        return Err(malformed);
    }
    Ok(Fetched {
        commit_id,
        payload_sz,
        payload,
        zero_copy,
    })
}

/// What a fetch flagged `FUSE_URING_ENT_ZERO_COPY` registered, `None` when the flag cannot be
/// right for it.
///
/// The kernel zero-copies READ and WRITE on a queue created with `FUSE_URING_ZERO_COPY`
/// (`can_zero_copy_req`), and their pages hold exactly `size` bytes, which a pool buffer can
/// hold since requests are at most `max_pages`.
///
/// - A zero-copied READ has no payload and no buffer (`fuse_uring_req_has_copyable_payload`),
///   so `payload_sz` and `offset` are 0.
/// - A zero-copied WRITE gets a buffer for its `fuse_write_out`, and its `payload_sz` counts
///   the pages (`fuse_uring_args_to_ring`), so it equals `fuse_write_in.size`.
fn zero_copied(header: &abi::fuse_uring_req_header, source: PayloadSource) -> Option<ZeroCopy> {
    let PayloadSource::Pool(pool) = source else {
        return None;
    };
    if !pool.zero_copy {
        return None;
    }
    let trailer = &header.ring_ent_in_out;
    let op = opcode(header);
    if op == fuse_opcode::FUSE_READ as u32 {
        if trailer.payload_sz != 0 || trailer.offset != 0 {
            return None;
        }
        let (read_in, _) = zerocopy::FromBytes::read_from_prefix(&header.op_in[..]).ok()?;
        let read_in: abi::fuse_read_in = read_in;
        let len = read_in.size;
        return (len as usize <= pool.buf).then_some(ZeroCopy::Read(ZeroCopyRead { len }));
    }
    if op == fuse_opcode::FUSE_WRITE as u32 {
        let (write_in, _) = zerocopy::FromBytes::read_from_prefix(&header.op_in[..]).ok()?;
        let write_in: abi::fuse_write_in = write_in;
        let len = write_in.size;
        return (len == trailer.payload_sz && len as usize <= pool.buf)
            .then_some(ZeroCopy::Write { len });
    }
    None
}

/// The byte offset in `pool` of the buffer the kernel gave a request, `None` when it gave
/// none.
///
/// The kernel gives a buffer to a request with arguments after `in_args[0]` or with
/// out-arguments (`fuse_uring_req_has_copyable_payload`), and writes its offset; for a
/// request without one it writes 0, which is also buffer 0's offset. So a request
/// gets a buffer when its arguments are in one, when the offset is past buffer 0, or when
/// its opcode has out-arguments. A valid offset is a whole number of buffers below
/// `nr_bufs`, which also keeps every buffer as aligned as the pool.
fn pool_offset(
    pool: &Pool,
    opcode: u32,
    payload_sz: u32,
    offset: u32,
) -> Result<Option<usize>, ()> {
    if payload_sz == 0 && offset == 0 && !has_out_args(opcode) {
        return Ok(None);
    }
    let offset = offset as usize;
    if offset % pool.buf != 0 || offset / pool.buf >= pool.nr_bufs as usize {
        return Err(());
    }
    Ok(Some(offset))
}

/// Whether the kernel's request for `opcode` has out-arguments, as `fs/fuse` builds them in
/// Linux 7.3: the opcodes whose replies carry more than a `fuse_out_header`.
///
/// An opcode fuser does not know (`FUSE_SETUPMAPPING` and `FUSE_REMOVEMAPPING` in 7.3) is
/// treated as having none: the request then gets no buffer, and its `ENOSYS` reply needs none.
/// A reply payload for it would be refused rather than written to buffer 0, which another
/// entry of the queue may hold.
fn has_out_args(opcode: u32) -> bool {
    fuse_opcode::try_from(opcode).is_ok_and(opcode_has_out_args)
}

/// The kernel's table for the opcodes fuser knows. No wildcard arm: an opcode added to
/// `fuse_opcode` does not build until it is classified here.
fn opcode_has_out_args(opcode: fuse_opcode) -> bool {
    use fuse_opcode::*;
    match opcode {
        FUSE_LOOKUP
        | FUSE_GETATTR
        | FUSE_SETATTR
        | FUSE_READLINK
        | FUSE_SYMLINK
        | FUSE_MKNOD
        | FUSE_MKDIR
        | FUSE_LINK
        | FUSE_OPEN
        | FUSE_READ
        | FUSE_WRITE
        | FUSE_STATFS
        | FUSE_GETXATTR
        | FUSE_LISTXATTR
        | FUSE_INIT
        | FUSE_OPENDIR
        | FUSE_READDIR
        | FUSE_GETLK
        | FUSE_CREATE
        | FUSE_BMAP
        | FUSE_IOCTL
        | FUSE_POLL
        | FUSE_READDIRPLUS
        | FUSE_LSEEK
        | FUSE_COPY_FILE_RANGE
        | FUSE_COPY_FILE_RANGE_64
        | FUSE_TMPFILE
        | FUSE_STATX
        | CUSE_INIT => true,
        FUSE_FORGET | FUSE_UNLINK | FUSE_RMDIR | FUSE_RENAME | FUSE_RELEASE | FUSE_FSYNC
        | FUSE_SETXATTR | FUSE_REMOVEXATTR | FUSE_FLUSH | FUSE_RELEASEDIR | FUSE_FSYNCDIR
        | FUSE_SETLK | FUSE_SETLKW | FUSE_ACCESS | FUSE_INTERRUPT | FUSE_DESTROY
        | FUSE_NOTIFY_REPLY | FUSE_BATCH_FORGET | FUSE_FALLOCATE | FUSE_RENAME2 | FUSE_SYNCFS => {
            false
        }
    }
}

/// The opcode in a fetched header's `fuse_in_header`.
fn opcode(header: &abi::fuse_uring_req_header) -> u32 {
    u32::from_ne_bytes([
        header.in_out[4],
        header.in_out[5],
        header.in_out[6],
        header.in_out[7],
    ])
}

#[cfg(test)]
pub(crate) mod test {
    use std::mem::offset_of;

    use zerocopy::FromZeros;
    use zerocopy::IntoBytes;

    use super::*;
    use crate::ll::Operation;

    const IN_HEADER_SZ: usize = size_of::<abi::fuse_in_header>();
    use crate::ll::test::AlignedBuf;
    use crate::ll::test::Rng;

    /// `fuse_in_header` bytes: len, opcode, unique, nodeid 1, uid/gid 1000, pid 4242
    pub(crate) fn in_header(len: u32, opcode: u32, unique: u64) -> [u8; IN_HEADER_SZ] {
        let mut h = [0u8; IN_HEADER_SZ];
        h[0..4].copy_from_slice(&len.to_ne_bytes());
        h[4..8].copy_from_slice(&opcode.to_ne_bytes());
        h[8..16].copy_from_slice(&unique.to_ne_bytes());
        h[16..24].copy_from_slice(&1u64.to_ne_bytes());
        h[24..28].copy_from_slice(&1000u32.to_ne_bytes());
        h[28..32].copy_from_slice(&1000u32.to_ne_bytes());
        h[32..36].copy_from_slice(&4242u32.to_ne_bytes());
        h
    }

    /// The header the kernel writes on fetch: in header, `in_args[0]` and the trailer.
    /// `payload_len` is the bytes of the other arguments, wherever they were put
    pub(crate) fn fetch_header(
        unique: u64,
        opcode: u32,
        op_in: &[u8],
        payload_len: usize,
        offset: u32,
    ) -> abi::fuse_uring_req_header {
        let mut header = abi::fuse_uring_req_header::new_zeroed();
        let len = (IN_HEADER_SZ + op_in.len() + payload_len) as u32;
        header.in_out[..IN_HEADER_SZ].copy_from_slice(&in_header(len, opcode, unique));
        header.op_in[..op_in.len()].copy_from_slice(op_in);
        header.ring_ent_in_out.commit_id = unique;
        header.ring_ent_in_out.payload_sz = payload_len as u32;
        header.ring_ent_in_out.offset = offset;
        header
    }

    const PAGE: usize = 4096;

    /// An 8-byte aligned heap pool standing in for a queue's block, reached only through raw
    /// pointers so that Miri checks the code under test
    struct FakePool {
        words: NonNull<[u64]>,
        buf: usize,
        nr_bufs: u32,
    }

    impl FakePool {
        fn new(buf: usize, nr_bufs: u32) -> Self {
            let words: Box<[u64]> = vec![0; buf * nr_bufs as usize / 8].into_boxed_slice();
            Self {
                words: NonNull::from(Box::leak(words)),
                buf,
                nr_bufs,
            }
        }

        fn base(&self) -> NonNull<u8> {
            self.words.cast()
        }

        fn pool(&self) -> Pool {
            Pool {
                base: self.base(),
                buf: self.buf,
                nr_bufs: self.nr_bufs,
                zero_copy: false,
            }
        }

        /// The pool of a queue created with `FUSE_URING_ZERO_COPY`
        fn zero_copy_pool(&self) -> Pool {
            Pool {
                zero_copy: true,
                ..self.pool()
            }
        }

        fn len(&self) -> usize {
            self.buf * self.nr_bufs as usize
        }

        fn write(&self, offset: usize, bytes: &[u8]) {
            assert!(offset + bytes.len() <= self.len());
            // SAFETY: in bounds, and no reference into the pool is live.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    self.base().add(offset).as_ptr(),
                    bytes.len(),
                );
            }
        }
    }

    impl Drop for FakePool {
        fn drop(&mut self) {
            // SAFETY: made by Box::leak in `new`, freed only here, no reference live.
            drop(unsafe { Box::from_raw(self.words.as_ptr()) });
        }
    }

    /// The opcodes of `fs/fuse` in Linux 7.3 that set `out_numargs`, read from the source
    #[test]
    fn out_args_follow_the_kernel() {
        use fuse_opcode::*;
        let with = [
            FUSE_LOOKUP,
            FUSE_GETATTR,
            FUSE_SETATTR,
            FUSE_READLINK,
            FUSE_SYMLINK,
            FUSE_MKNOD,
            FUSE_MKDIR,
            FUSE_LINK,
            FUSE_OPEN,
            FUSE_READ,
            FUSE_WRITE,
            FUSE_STATFS,
            FUSE_GETXATTR,
            FUSE_LISTXATTR,
            FUSE_INIT,
            FUSE_OPENDIR,
            FUSE_READDIR,
            FUSE_GETLK,
            FUSE_CREATE,
            FUSE_BMAP,
            FUSE_IOCTL,
            FUSE_POLL,
            FUSE_READDIRPLUS,
            FUSE_LSEEK,
            FUSE_COPY_FILE_RANGE,
            FUSE_COPY_FILE_RANGE_64,
            FUSE_TMPFILE,
            FUSE_STATX,
            CUSE_INIT,
        ];
        let without = [
            FUSE_FORGET,
            FUSE_UNLINK,
            FUSE_RMDIR,
            FUSE_RENAME,
            FUSE_RELEASE,
            FUSE_FSYNC,
            FUSE_SETXATTR,
            FUSE_REMOVEXATTR,
            FUSE_FLUSH,
            FUSE_RELEASEDIR,
            FUSE_FSYNCDIR,
            FUSE_SETLK,
            FUSE_SETLKW,
            FUSE_ACCESS,
            FUSE_INTERRUPT,
            FUSE_DESTROY,
            FUSE_NOTIFY_REPLY,
            FUSE_BATCH_FORGET,
            FUSE_FALLOCATE,
            FUSE_RENAME2,
            FUSE_SYNCFS,
        ];
        let (with_len, without_len) = (with.len(), without.len());
        for op in with {
            let name = format!("{op:?}");
            assert!(has_out_args(op as u32), "{name}");
        }
        for op in without {
            let name = format!("{op:?}");
            assert!(!has_out_args(op as u32), "{name}");
        }
        // Every opcode fuser knows is in one list
        let known: Vec<u32> = (0..=u32::from(u16::MAX))
            .filter(|op| fuse_opcode::try_from(*op).is_ok())
            .collect();
        assert_eq!(known.len(), with_len + without_len);
        // Every opcode of the 7.3 `enum fuse_opcode` is known to fuser, or is one of those it
        // answers `ENOSYS` without a buffer: SETUPMAPPING and REMOVEMAPPING, which only
        // virtiofs sends
        let unknown = [48, 49];
        let kernel: Vec<u32> = (1..=53)
            .filter(|op| ![7, 19].contains(op))
            .chain([4096])
            .collect();
        for op in &kernel {
            assert!(
                known.contains(op) != unknown.contains(op),
                "opcode {op} of Linux 7.3: known to fuser {}, listed unknown {}",
                known.contains(op),
                unknown.contains(op)
            );
        }
        assert!(known.iter().all(|op| kernel.contains(op)), "{known:?}");
        for op in unknown.into_iter().chain([0, 54, 4097, u32::MAX]) {
            assert!(!has_out_args(op), "{op}");
        }
    }

    #[test]
    fn pool_offsets() {
        let pool = FakePool::new(8192, 4);
        let pool = pool.pool();
        let getattr = fuse_opcode::FUSE_GETATTR as u32;
        let flush = fuse_opcode::FUSE_FLUSH as u32;
        // Offset 0 is buffer 0 for a request with out-arguments or a payload, else none
        assert_eq!(pool_offset(&pool, getattr, 0, 0), Ok(Some(0)));
        assert_eq!(pool_offset(&pool, flush, 0, 0), Ok(None));
        assert_eq!(pool_offset(&pool, flush, 8, 0), Ok(Some(0)));
        // A non-zero offset always names a buffer
        assert_eq!(pool_offset(&pool, flush, 0, 8192), Ok(Some(8192)));
        assert_eq!(pool_offset(&pool, getattr, 0, 3 * 8192), Ok(Some(3 * 8192)));
        // Past the last buffer, inside a buffer, or unaligned
        assert_eq!(pool_offset(&pool, getattr, 0, 4 * 8192), Err(()));
        assert_eq!(pool_offset(&pool, getattr, 0, u32::MAX), Err(()));
        assert_eq!(pool_offset(&pool, getattr, 0, 4096), Err(()));
        assert_eq!(pool_offset(&pool, flush, 0, 4), Err(()));
    }

    #[test]
    fn fetch_refusals() {
        let mut own = [0u64; 1024];
        let own = PayloadBuf::new(NonNull::from(&mut own).cast(), 8192);
        let fake = FakePool::new(8192, 2);
        let pool = PayloadSource::Pool(fake.pool());
        let getattr = fuse_opcode::FUSE_GETATTR as u32;
        let write = fuse_opcode::FUSE_WRITE as u32;

        let header = fetch_header(0, getattr, &[0; 16], 0, 0);
        assert_eq!(
            fetch(&header, PayloadSource::Own(own)).unwrap_err(),
            FetchError::ZeroCommitId
        );
        assert_eq!(fetch(&header, pool).unwrap_err(), FetchError::ZeroCommitId);

        // payload_sz beyond the buffer, own or pooled
        let header = fetch_header(5, write, &[0; 40], 8193, 0);
        let malformed = FetchError::Malformed {
            commit_id: 5,
            payload_sz: 8193,
            offset: 0,
            flags: 0,
        };
        assert_eq!(
            fetch(&header, PayloadSource::Own(own)).unwrap_err(),
            malformed
        );
        assert_eq!(fetch(&header, pool).unwrap_err(), malformed);
        // A payload where the kernel gave no buffer
        let header = fetch_header(5, write, &[0; 40], 1, 0);
        assert!(fetch(&header, PayloadSource::Own(PayloadBuf::NONE)).is_err());

        // Offsets that name no buffer
        for offset in [1, 4096, 8191, 16384, u32::MAX] {
            let header = fetch_header(6, getattr, &[0; 16], 0, offset);
            assert_eq!(
                fetch(&header, pool).unwrap_err(),
                FetchError::Malformed {
                    commit_id: 6,
                    payload_sz: 0,
                    offset,
                    flags: 0,
                },
                "{offset}"
            );
        }

        // Flags only a zero-copy queue gets
        let mut header = fetch_header(7, getattr, &[0; 16], 0, 0);
        header.ring_ent_in_out.flags = abi::FUSE_URING_ENT_ZERO_COPY;
        assert!(matches!(
            fetch(&header, pool),
            Err(FetchError::Malformed { flags: 1, .. })
        ));
        header.ring_ent_in_out.flags = 1 << 63;
        assert!(fetch(&header, PayloadSource::Own(own)).is_err());
    }

    #[test]
    fn fetch_finds_the_buffer() {
        let fake = FakePool::new(8192, 3);
        let base = fake.base().as_ptr() as usize;
        let pool = PayloadSource::Pool(fake.pool());
        let getattr = fuse_opcode::FUSE_GETATTR as u32;
        let flush = fuse_opcode::FUSE_FLUSH as u32;
        let f = fetch(&fetch_header(9, getattr, &[0; 16], 0, 2 * 8192), pool).unwrap();
        assert_eq!(f.commit_id, 9);
        assert_eq!(f.payload_sz, 0);
        assert_eq!(f.payload.ptr().as_ptr() as usize, base + 2 * 8192);
        assert_eq!(f.payload.cap(), 8192);
        let f = fetch(&fetch_header(9, getattr, &[0; 16], 0, 0), pool).unwrap();
        assert_eq!(f.payload.ptr().as_ptr() as usize, base, "buffer 0");
        let f = fetch(&fetch_header(9, flush, &[0; 24], 0, 0), pool).unwrap();
        assert_eq!(f.payload.cap(), 0, "no buffer");

        let mut words = [0u64; 1024];
        let own = PayloadBuf::new(NonNull::from(&mut words).cast(), 8192);
        // The offset of an own-buffer queue is not read
        let header = fetch_header(10, flush, &[0; 24], 0, 12345);
        let f = fetch(&header, PayloadSource::Own(own)).unwrap();
        assert_eq!(f.payload.ptr(), own.ptr());
        assert_eq!(f.payload.cap(), 8192);
    }

    /// A request as the kernel splits it: `in_args[0]` for `op_in`, the rest for the
    /// payload, plus its contiguous form
    struct KernelRequest {
        opcode: u32,
        op_in: Vec<u8>,
        payload: Vec<u8>,
    }

    impl KernelRequest {
        fn contiguous(&self, unique: u64) -> Vec<u8> {
            let len = (IN_HEADER_SZ + self.op_in.len() + self.payload.len()) as u32;
            let mut bytes = in_header(len, self.opcode, unique).to_vec();
            bytes.extend_from_slice(&self.op_in);
            bytes.extend_from_slice(&self.payload);
            bytes
        }
    }

    fn name(rng: &mut Rng) -> Vec<u8> {
        let len = rng.below(40);
        let mut name: Vec<u8> = rng.bytes(len).iter().map(|b| b | 1).collect();
        name.push(0);
        name
    }

    fn random_request(rng: &mut Rng, max_data: usize) -> KernelRequest {
        use fuse_opcode::*;
        let (opcode, op_in, payload) = match rng.below(8) {
            0 => (FUSE_LOOKUP, vec![], name(rng)),
            1 => (
                FUSE_GETATTR,
                rng.bytes(size_of::<abi::fuse_getattr_in>()),
                vec![],
            ),
            2 => {
                let len = rng.below(max_data + 1);
                let data = rng.bytes(len);
                let mut arg = rng.bytes(size_of::<abi::fuse_write_in>());
                let at = offset_of!(abi::fuse_write_in, size);
                arg[at..at + 4].copy_from_slice(&(data.len() as u32).to_ne_bytes());
                (FUSE_WRITE, arg, data)
            }
            3 => {
                let mut payload = name(rng);
                let len = rng.below(64);
                let value = rng.bytes(len);
                let mut arg = rng.bytes(size_of::<abi::fuse_setxattr_in>());
                arg[4..8].copy_from_slice(&(value.len() as u32).to_ne_bytes());
                payload.extend_from_slice(&value);
                (FUSE_SETXATTR, arg, payload)
            }
            4 => {
                let mut payload = name(rng);
                payload.extend_from_slice(&name(rng));
                (
                    FUSE_RENAME,
                    rng.bytes(size_of::<abi::fuse_rename_in>()),
                    payload,
                )
            }
            5 => (FUSE_READ, rng.bytes(size_of::<abi::fuse_read_in>()), vec![]),
            6 => (
                FUSE_FLUSH,
                rng.bytes(size_of::<abi::fuse_flush_in>()),
                vec![],
            ),
            _ => (
                FUSE_MKNOD,
                rng.bytes(size_of::<abi::fuse_mknod_in>()),
                name(rng),
            ),
        };
        KernelRequest {
            opcode: opcode as u32,
            op_in,
            payload,
        }
    }

    /// Random requests placed in random buffers of a pool, with random valid and invalid
    /// offsets: a valid fetch parses to what the contiguous request parses to and points
    /// at the buffer it was written to, an invalid one is refused without a slice
    #[test]
    fn pooled_requests_match_their_contiguous_form() {
        let mut rng = Rng::new(0x5eed_e201);
        let rounds = if cfg!(miri) { 24 } else { 3000 };
        for round in 0..rounds {
            let buf = PAGE * (1 + rng.below(3));
            let nr_bufs = 1 + rng.below(6) as u32;
            let fake = FakePool::new(buf, nr_bufs);
            let request = random_request(&mut rng, buf.min(512));
            let unique = 1 + rng.next_u64() % 1000;
            let slot = rng.below(nr_bufs as usize);
            let offset = match rng.below(4) {
                0 => rng.next_u64() as u32,
                1 => (slot * buf + 8 * (1 + rng.below(buf / 8 - 1))) as u32,
                2 => (nr_bufs as usize * buf + slot * buf) as u32,
                _ => (slot * buf) as u32,
            };
            fake.write(slot * buf, &request.payload);
            let header = fetch_header(
                unique,
                request.opcode,
                &request.op_in,
                request.payload.len(),
                offset,
            );
            let offset = offset as usize;
            let valid = offset % buf == 0 && offset < nr_bufs as usize * buf;
            let needs = !request.payload.is_empty() || offset != 0 || has_out_args(request.opcode);
            match fetch(&header, PayloadSource::Pool(fake.pool())) {
                Ok(f) if !needs => {
                    assert_eq!(f.payload.cap(), 0, "round {round}");
                    assert!(request.payload.is_empty());
                }
                Ok(f) => {
                    assert!(valid, "round {round}: offset {offset} of {nr_bufs} x {buf}");
                    let at = f.payload.ptr().as_ptr() as usize - fake.base().as_ptr() as usize;
                    assert_eq!(at, offset, "round {round}");
                    assert_eq!(f.payload.cap(), buf);
                    assert!(at + buf <= fake.len());
                    assert_eq!(at % 8, 0);
                    if offset != slot * buf {
                        continue;
                    }
                    // SAFETY: nothing writes the pool while the request is live.
                    let split = unsafe { f.request(&header) };
                    let parsed = split.parse().unwrap();
                    let whole = AlignedBuf::new(&request.contiguous(unique));
                    let contiguous = AnyRequest::try_from(whole.bytes()).unwrap();
                    assert_eq!(parsed.unique(), contiguous.unique());
                    let op = format!("{:?}", parsed.operation());
                    assert_eq!(op, format!("{:?}", contiguous.operation()), "round {round}");
                    if let Ok(Operation::Write(w)) = parsed.operation() {
                        if !w.data().is_empty() {
                            assert_eq!(w.data().as_ptr(), f.payload.ptr().as_ptr(), "in place");
                        }
                    }
                }
                Err(FetchError::Malformed { commit_id, .. }) => {
                    assert!(needs && !valid, "round {round}: offset {offset}");
                    assert_eq!(commit_id, unique);
                }
                Err(e) => panic!("round {round}: {e:?}"),
            }
        }
    }

    /// `fuse_read_in` bytes asking for `size` bytes at `offset`
    pub(crate) fn read_in(offset: u64, size: u32) -> [u8; 40] {
        let mut arg = [0u8; 40];
        arg[8..16].copy_from_slice(&offset.to_ne_bytes());
        arg[16..20].copy_from_slice(&size.to_ne_bytes());
        arg
    }

    /// A zero-copied READ on a zero-copy queue gets no buffer, though READ has out-arguments
    /// and its offset 0 names buffer 0, and it carries the registered length
    #[test]
    fn zero_copied_read_gets_no_buffer() {
        let fake = FakePool::new(8192, 2);
        let zc = PayloadSource::Pool(fake.zero_copy_pool());
        let read = fuse_opcode::FUSE_READ as u32;
        let mut header = fetch_header(11, read, &read_in(4096, 8192), 0, 0);
        header.ring_ent_in_out.flags = abi::FUSE_URING_ENT_ZERO_COPY;
        let f = fetch(&header, zc).unwrap();
        assert_eq!(f.commit_id, 11);
        assert_eq!(f.payload.cap(), 0, "no buffer");
        assert_eq!(f.payload_sz, 0);
        assert_eq!(
            f.zero_copy,
            Some(ZeroCopy::Read(ZeroCopyRead { len: 8192 }))
        );
        // SAFETY: nothing writes the pool while the request is live.
        let split = unsafe { f.request(&header) };
        match split.parse().unwrap().operation().unwrap() {
            Operation::Read(r) => {
                assert_eq!(r.size(), 8192);
                assert_eq!(r.offset().unwrap(), 4096);
            }
            other => panic!("{other:?}"),
        }

        // The same READ without the flag is copied: buffer 0, as on any pool queue
        header.ring_ent_in_out.flags = 0;
        let f = fetch(&header, zc).unwrap();
        assert_eq!(f.payload.ptr(), fake.base());
        assert_eq!(f.payload.cap(), 8192);
        assert_eq!(f.zero_copy, None);
    }

    /// `fuse_write_in` bytes asking to write `size` bytes at `offset`
    pub(crate) fn write_in(offset: u64, size: u32) -> [u8; 40] {
        let mut arg = [0u8; 40];
        arg[8..16].copy_from_slice(&offset.to_ne_bytes());
        arg[16..20].copy_from_slice(&size.to_ne_bytes());
        arg
    }

    /// A zero-copied WRITE keeps its buffer, for the `fuse_write_out` reply, but nothing of its
    /// `payload_sz` is in it: the bytes are the writer's pages in the entry's slot. It parses
    /// as a WRITE without data
    #[test]
    fn zero_copied_write_keeps_its_buffer_for_the_reply() {
        let fake = FakePool::new(8192, 3);
        let zc = PayloadSource::Pool(fake.zero_copy_pool());
        let write = fuse_opcode::FUSE_WRITE as u32;
        for (offset, at) in [(0, 0), (2 * 8192, 2 * 8192)] {
            let mut header = fetch_header(13, write, &write_in(4096, 8000), 8000, offset);
            header.ring_ent_in_out.flags = abi::FUSE_URING_ENT_ZERO_COPY;
            let f = fetch(&header, zc).unwrap();
            assert_eq!(f.zero_copy, Some(ZeroCopy::Write { len: 8000 }));
            assert_eq!(f.payload_sz, 0, "no data in the buffer");
            assert_eq!(f.payload.cap(), 8192);
            assert_eq!(
                f.payload.ptr().as_ptr() as usize,
                fake.base().as_ptr() as usize + at
            );
            // SAFETY: nothing writes the pool while the request is live.
            let split = unsafe { f.request(&header) };
            assert!(split.payload.is_empty());
            assert_eq!(split.zero_copy_write, Some(8000));
            match split.parse().unwrap().operation().unwrap() {
                Operation::Write(w) => {
                    assert_eq!(w.zero_copy(), Some(8000));
                    assert!(w.data().is_empty());
                    assert_eq!(w.offset().unwrap(), 4096);
                }
                other => panic!("{other:?}"),
            }
        }
        // The same WRITE copied carries its data in the buffer and parses with it
        fake.write(0, &[7; 100]);
        let header = fetch_header(14, write, &write_in(0, 100), 100, 0);
        let f = fetch(&header, zc).unwrap();
        assert_eq!((f.zero_copy, f.payload_sz), (None, 100));
        // SAFETY: as above.
        match unsafe { f.request(&header) }
            .parse()
            .unwrap()
            .operation()
            .unwrap()
        {
            Operation::Write(w) => assert_eq!((w.zero_copy(), w.data()), (None, &[7; 100][..])),
            other => panic!("{other:?}"),
        }
        // Refused: a size the trailer disagrees with, a write larger than a buffer, an offset
        // that names no buffer
        for (size, payload_sz, offset) in [(100, 101, 0), (8193, 8193, 0), (100, 100, 4096)] {
            let mut header =
                fetch_header(15, write, &write_in(0, size), payload_sz as usize, offset);
            header.ring_ent_in_out.flags = abi::FUSE_URING_ENT_ZERO_COPY;
            assert!(
                matches!(
                    fetch(&header, zc),
                    Err(FetchError::Malformed { commit_id: 15, .. })
                ),
                "size {size} payload_sz {payload_sz} offset {offset}"
            );
        }
    }

    /// `FUSE_URING_ENT_ZERO_COPY` is honoured only where the kernel can set it for a read
    #[test]
    fn zero_copy_flag_refusals() {
        let fake = FakePool::new(8192, 2);
        let zc = PayloadSource::Pool(fake.zero_copy_pool());
        let plain = PayloadSource::Pool(fake.pool());
        let mut words = [0u64; 1024];
        let own = PayloadSource::Own(PayloadBuf::new(NonNull::from(&mut words).cast(), 8192));
        let read = fuse_opcode::FUSE_READ as u32;
        let write = fuse_opcode::FUSE_WRITE as u32;
        let getattr = fuse_opcode::FUSE_GETATTR as u32;
        let flagged = |opcode: u32, op_in: &[u8], payload_sz: usize, offset: u32, flags: u64| {
            let mut header = fetch_header(12, opcode, op_in, payload_sz, offset);
            header.ring_ent_in_out.flags = flags;
            header
        };
        let zc_flag = abi::FUSE_URING_ENT_ZERO_COPY;
        let cases = [
            // A queue that never asked for zero-copy
            (
                flagged(read, &read_in(0, 4096), 0, 0, zc_flag),
                plain,
                "pool queue",
            ),
            (
                flagged(read, &read_in(0, 4096), 0, 0, zc_flag),
                own,
                "own-buffer queue",
            ),
            // A zero-copied WRITE whose size disagrees with its pages
            (flagged(write, &[0; 40], 4096, 0, zc_flag), zc, "write size"),
            // Only READ and WRITE are ever zero-copied
            (flagged(getattr, &[0; 16], 0, 0, zc_flag), zc, "getattr"),
            // A zero-copied READ has no payload and no buffer
            (
                flagged(read, &read_in(0, 4096), 8, 0, zc_flag),
                zc,
                "payload",
            ),
            (
                flagged(read, &read_in(0, 4096), 0, 8192, zc_flag),
                zc,
                "buffer",
            ),
            // Larger than the kernel's reads can be
            (flagged(read, &read_in(0, 8193), 0, 0, zc_flag), zc, "size"),
            // Unknown bits
            (
                flagged(read, &read_in(0, 4096), 0, 0, zc_flag | 2),
                zc,
                "bit 1",
            ),
            (
                flagged(read, &read_in(0, 4096), 0, 0, 1 << 63),
                zc,
                "bit 63",
            ),
        ];
        for (header, source, case) in cases {
            match fetch(&header, source) {
                Err(FetchError::Malformed { commit_id, .. }) => assert_eq!(commit_id, 12, "{case}"),
                other => panic!("{case}: {other:?}"),
            }
        }
    }

    /// The header copy and the payload are separate: a reply written into the ring's header
    /// while a request is borrowed does not alias it
    #[test]
    fn request_borrows_the_copy_not_the_ring() {
        let fake = FakePool::new(PAGE, 1);
        let write = fuse_opcode::FUSE_WRITE as u32;
        let mut arg = [0u8; 40];
        arg[16..20].copy_from_slice(&3u32.to_ne_bytes());
        fake.write(0, b"abc");
        let header = fetch_header(4, write, &arg, 3, 0);
        let f = fetch(&header, PayloadSource::Pool(fake.pool())).unwrap();
        // SAFETY: nothing writes the payload while the request is live.
        let split = unsafe { f.request(&header) };
        assert_eq!(
            split.in_out.as_ptr() as usize,
            header.as_bytes().as_ptr() as usize
        );
        match split.parse().unwrap().operation().unwrap() {
            Operation::Write(w) => assert_eq!(w.data(), b"abc"),
            other => panic!("{other:?}"),
        }
    }
}
