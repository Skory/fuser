//! Buffer layout of a ring: one anonymous mapping, the entries' headers then their payloads.
//!
//! ```text
//! headers  [0, H)          entry e's fuse_uring_req_header at e * HEADER_STRIDE, iov[0]
//! payloads [H, H + E * B)  queue k's block of depth buffers at H + k * depth * B
//! ```
//!
//! `H` is the header area rounded up to a page and `B` is the payload size, a page multiple,
//! so every buffer is page aligned. Entries are numbered queue by queue, so entry `e`'s own
//! buffer, `iov[1]` of a per-entry REGISTER, is buffer `e` of the payload area. A buffer-pool
//! queue instead hands the first buffers of its block to the kernel as its pool, and the
//! kernel picks one per request.

use std::io;
use std::mem::offset_of;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::ptr::NonNull;

use nix::sys::mman::MapFlags;
use nix::sys::mman::MmapAdvise;
use nix::sys::mman::ProtFlags;

use crate::ll::fuse_abi as abi;

/// Bytes of `fuse_uring_req_header`, `iov[0]` of a REGISTER.
pub(crate) const HEADER_SZ: usize = size_of::<abi::fuse_uring_req_header>();
/// Distance between two entries' headers: the header rounded up to whole cache lines, so
/// entries replied to from different threads never share one.
pub(crate) const HEADER_STRIDE: usize = 512;
const _: () = assert!(HEADER_STRIDE >= HEADER_SZ && HEADER_STRIDE % 64 == 0);
const ENT_IN_OUT_OFFSET: usize = offset_of!(abi::fuse_uring_req_header, ring_ent_in_out);
pub(crate) const FLAGS_OFFSET: usize =
    ENT_IN_OUT_OFFSET + offset_of!(abi::fuse_uring_ent_in_out, flags);
pub(crate) const PAYLOAD_SZ_OFFSET: usize =
    ENT_IN_OUT_OFFSET + offset_of!(abi::fuse_uring_ent_in_out, payload_sz);

/// The buffers of one ring. Unmapped on drop, so the owner must only drop it once no SQE
/// naming the buffers is pending in the kernel.
#[derive(Debug)]
pub(crate) struct RingMemory {
    base: NonNull<u8>,
    len: usize,
    entries: usize,
    depth: usize,
    /// Offset of the payload area.
    payloads: usize,
    /// Bytes of one payload buffer.
    buf: usize,
}

// SAFETY: the mapping is plain memory owned by this value; the pointer is only ever used
// through the raw-pointer discipline of the ring, never as a shared Rust reference.
unsafe impl Send for RingMemory {}
unsafe impl Sync for RingMemory {}

/// The payload buffer an entry gets for `buf` bytes: `buf` rounded up to a page, which is also
/// what a registered pool pins per buffer; `None` past `payload_sz: u32`
pub(crate) fn payload_buf_size(buf: usize) -> Option<usize> {
    buf.checked_next_multiple_of(page_size::get())
        .filter(|buf| u32::try_from(*buf).is_ok())
}

impl RingMemory {
    /// Reserves address space for `queues` queues of `depth` entries with a payload buffer of
    /// `buf` bytes each. `buf` is rounded up to a page multiple and must fit `payload_sz: u32`.
    pub(crate) fn new(queues: usize, depth: usize, buf: usize) -> io::Result<Self> {
        let page = page_size::get();
        let overflow = || io::Error::other("ring buffer size overflows the address space");
        let buf = payload_buf_size(buf).ok_or_else(overflow)?;
        let entries = queues.checked_mul(depth).ok_or_else(overflow)?;
        let payloads = entries
            .checked_mul(HEADER_STRIDE)
            .and_then(|h| h.checked_next_multiple_of(page))
            .ok_or_else(overflow)?;
        let len = entries
            .checked_mul(buf)
            .and_then(|p| p.checked_add(payloads))
            .and_then(NonZeroUsize::new)
            .ok_or_else(overflow)?;
        let flags = MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS | MapFlags::MAP_NORESERVE;
        // SAFETY: an anonymous private mapping at a kernel-chosen address aliases nothing.
        let base = unsafe {
            nix::sys::mman::mmap_anonymous(
                None,
                len,
                ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
                flags,
            )
        }
        .map_err(|err| {
            io::Error::new(
                io::Error::from(err).kind(),
                format!("reserving {len} bytes for ring buffers failed ({err})"),
            )
        })?;
        let mem = Self {
            base: base.cast(),
            len: len.get(),
            entries,
            depth,
            payloads,
            buf,
        };
        // The kernel writes into these buffers on behalf of this process only
        // SAFETY: the range is the mapping just created.
        unsafe { nix::sys::mman::madvise(base, mem.len, MmapAdvise::MADV_DONTFORK)? };
        Ok(mem)
    }

    /// Bytes of one payload buffer, a page multiple.
    pub(crate) fn buf_size(&self) -> usize {
        self.buf
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Gives the pages of every payload buffer back (`MADV_DONTNEED`): a buffer reads as
    /// zeros afterwards, and is faulted in again when next written.
    ///
    /// # Safety
    ///
    /// Until this returns, nothing may read or write a payload buffer, the kernel included,
    /// and no byte in one may still be wanted. No payload buffer may be registered as an
    /// io_uring fixed buffer: its pinned pages would stay with the kernel, which would go on
    /// writing them while the mapping reads fresh ones.
    pub(crate) unsafe fn release_payloads(&self) -> io::Result<()> {
        // SAFETY: [payloads, len) is the payload area of the mapping made in `new`; the
        // caller guarantees that no one uses it meanwhile.
        unsafe {
            let area = self.base.add(self.payloads).cast();
            nix::sys::mman::madvise(area, self.len - self.payloads, MmapAdvise::MADV_DONTNEED)?;
        }
        Ok(())
    }

    /// Gives the pages of payload buffers `bufs` back (`MADV_DONTNEED`), buffer `b` being entry
    /// `b`'s own, as `release_payloads` does for all of them.
    ///
    /// # Safety
    ///
    /// As for `release_payloads`, for these buffers.
    pub(crate) unsafe fn release_bufs(&self, bufs: Range<usize>) -> io::Result<()> {
        assert!(
            bufs.end <= self.entries,
            "buffers {bufs:?} of {}",
            self.entries
        );
        if bufs.is_empty() {
            return Ok(());
        }
        // SAFETY: the buffers lie inside the payload area of the mapping made in `new`; the
        // caller guarantees that no one uses them meanwhile.
        unsafe {
            let area = self.base.add(self.payloads + bufs.start * self.buf).cast();
            nix::sys::mman::madvise(area, bufs.len() * self.buf, MmapAdvise::MADV_DONTNEED)?;
        }
        Ok(())
    }

    /// Pages of payload buffers `bufs` that are resident (`mincore`).
    #[cfg(test)]
    pub(crate) fn resident_pages(&self, bufs: Range<usize>) -> usize {
        assert!(
            bufs.end <= self.entries,
            "buffers {bufs:?} of {}",
            self.entries
        );
        if bufs.is_empty() {
            return 0;
        }
        let page = page_size::get();
        let len = bufs.len() * self.buf;
        let mut vec = vec![0u8; len.div_ceil(page)];
        // SAFETY: the range is inside the mapping made in `new`, page aligned, and `vec` has a
        // byte for each of its pages.
        let res = unsafe {
            libc::mincore(
                self.base
                    .add(self.payloads + bufs.start * self.buf)
                    .as_ptr()
                    .cast(),
                len,
                vec.as_mut_ptr(),
            )
        };
        assert_eq!(res, 0, "mincore: {}", io::Error::last_os_error());
        vec.iter().filter(|&&v| v & 1 != 0).count()
    }

    /// Entry `e`'s header.
    pub(crate) fn header(&self, e: usize) -> NonNull<u8> {
        assert!(e < self.entries, "entry {e} of {}", self.entries);
        // SAFETY: e * HEADER_STRIDE < payloads <= len, inside the mapping.
        unsafe { self.base.add(e * HEADER_STRIDE) }
    }

    /// Entry `e`'s own payload buffer, `buf_size` bytes.
    pub(crate) fn payload(&self, e: usize) -> NonNull<u8> {
        assert!(e < self.entries, "entry {e} of {}", self.entries);
        // SAFETY: payloads + (e + 1) * buf <= len, so the buffer is inside the mapping.
        unsafe { self.base.add(self.payloads + e * self.buf) }
    }

    /// The block of `depth` buffers that holds entry `e`'s queue's pool.
    pub(crate) fn queue_block(&self, e: usize) -> NonNull<u8> {
        self.payload(e - e % self.depth)
    }
}

impl Drop for RingMemory {
    fn drop(&mut self) {
        // SAFETY: base/len describe the mapping created in `new`, which nothing else unmaps.
        let _ = unsafe { nix::sys::mman::munmap(self.base.cast(), self.len) };
    }
}

#[cfg(test)]
pub(crate) mod test {
    use std::fs;

    use super::*;

    /// Held by every test that asserts a mapping is gone: where the kernel cannot name it (see
    /// `Watched`), a concurrent test's mapping of the same size would otherwise be placed
    /// exactly where the unmapped one was
    pub(crate) static UNMAP_CHECK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    /// A mapping large enough that the small mappings of concurrent tests, which the kernel
    /// places top-down in a freed hole, never reach its base. `None` (with a message) when
    /// the host refuses the reservation, as `vm.overcommit_memory=2` does
    pub(crate) fn try_big(entries: usize) -> Option<RingMemory> {
        match RingMemory::new(1, entries, 1 << 30) {
            Ok(mem) => Some(mem),
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => {
                eprintln!("skipping: cannot reserve {entries} GiB of address space: {e}");
                None
            }
            Err(e) => panic!("mmap: {e}"),
        }
    }

    /// The `/proc/self/maps` line covering `addr`, if any. Containment rather than a start
    /// address because the kernel merges adjacent anonymous mappings
    fn mapping_of(addr: usize) -> Option<String> {
        let maps = fs::read_to_string("/proc/self/maps").unwrap();
        maps.lines()
            .find(|line| {
                let range = line.split(' ').next().unwrap();
                let (start, end) = range.split_once('-').unwrap();
                let start = usize::from_str_radix(start, 16).unwrap();
                let end = usize::from_str_radix(end, 16).unwrap();
                (start..end).contains(&addr)
            })
            .map(str::to_owned)
    }

    /// A mapping that a test watches. Named after the test where the kernel names anonymous
    /// mappings (Linux 5.17), so that what concurrent tests map where it was once it is gone,
    /// which is mapped soon on a busy host, is not taken for it; otherwise found by its first
    /// byte
    pub(crate) struct Watched {
        base: usize,
        name: Option<String>,
    }

    impl Watched {
        pub(crate) fn new(mem: &RingMemory) -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let base = mem.header(0).as_ptr() as usize;
            let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let name = format!("fuser-test-{}-{next}", std::process::id());
            let c_name = std::ffi::CString::new(name.clone()).unwrap();
            // SAFETY: names the mapping that `mem` holds, which outlives the call; the kernel
            // copies the name
            let named = unsafe {
                libc::prctl(
                    libc::PR_SET_VMA,
                    libc::PR_SET_VMA_ANON_NAME as libc::c_ulong,
                    base as libc::c_ulong,
                    mem.len() as libc::c_ulong,
                    c_name.as_ptr(),
                )
            } == 0;
            Self {
                base,
                name: named.then_some(name),
            }
        }

        pub(crate) fn is_mapped(&self) -> bool {
            match &self.name {
                Some(name) => {
                    let tag = format!("[anon:{name}]");
                    let maps = fs::read_to_string("/proc/self/maps").unwrap();
                    maps.lines().any(|line| line.ends_with(&tag))
                }
                None => mapping_of(self.base).is_some(),
            }
        }
    }

    /// The `VmFlags` of the mapping covering `addr`, from one read of smaps: a concurrent
    /// test's mapping may merge with it and move its start between two reads.
    pub(crate) fn vm_flags(addr: usize) -> String {
        let smaps = fs::read_to_string("/proc/self/smaps").unwrap();
        let mut lines = smaps.lines().skip_while(|line| !covers(line, addr));
        lines.next().expect("a mapping covers addr");
        lines
            .find_map(|l| l.strip_prefix("VmFlags:"))
            .unwrap()
            .trim()
            .to_owned()
    }

    /// Whether `line` is a maps header line whose range holds `addr`.
    fn covers(line: &str, addr: usize) -> bool {
        let Some((start, end)) = line.split(' ').next().and_then(|r| r.split_once('-')) else {
            return false;
        };
        match (
            usize::from_str_radix(start, 16),
            usize::from_str_radix(end, 16),
        ) {
            (Ok(start), Ok(end)) => (start..end).contains(&addr),
            _ => false,
        }
    }

    #[test]
    fn layout_offsets() {
        assert_eq!(HEADER_SZ, 288);
        assert_eq!(FLAGS_OFFSET, 256);
        assert_eq!(PAYLOAD_SZ_OFFSET, 272);
    }

    /// Headers are packed, payload buffers page aligned and queue-major, and the mapping goes
    /// away on drop
    #[test]
    fn buffers_are_page_aligned_and_unmapped_on_drop() {
        let _serial = UNMAP_CHECK.lock();
        let page = page_size::get();
        let Some(mem) = try_big(3) else { return };
        let mapping = Watched::new(&mem);
        let base = mem.header(0).as_ptr() as usize;
        assert_eq!(base % page, 0);
        assert_eq!(mem.buf_size(), 1 << 30);
        let payloads = mem.payload(0).as_ptr() as usize;
        assert_eq!(payloads, base + page, "three headers fit in one page");
        assert_eq!(mem.len(), page + 3 * (1 << 30));
        for e in 0..3 {
            assert_eq!(mem.header(e).as_ptr() as usize, base + e * HEADER_STRIDE);
            let payload = mem.payload(e).as_ptr() as usize;
            assert_eq!(payload, payloads + e * (1 << 30));
            assert_eq!(payload % page, 0);
            assert_eq!(mem.queue_block(e).as_ptr() as usize, payloads, "one queue");
        }
        assert!(mapping.is_mapped());
        let vm_flags = vm_flags(base);
        let flags: Vec<&str> = vm_flags.split(' ').collect();
        assert!(flags.contains(&"dc"), "MADV_DONTFORK: {flags:?}");
        assert!(flags.contains(&"nr"), "MAP_NORESERVE: {flags:?}");
        drop(mem);
        assert!(!mapping.is_mapped());
    }

    /// Each queue's block starts at its first entry's buffer and holds `depth` buffers
    #[test]
    fn queue_blocks_follow_the_depth() {
        let page = page_size::get();
        let (queues, depth) = (3, 4);
        let mem = RingMemory::new(queues, depth, 8192).unwrap();
        let buf = mem.buf_size();
        assert_eq!(buf, 8192usize.next_multiple_of(page));
        let headers = (queues * depth * HEADER_STRIDE).next_multiple_of(page);
        assert_eq!(mem.len(), headers + queues * depth * buf);
        for e in 0..queues * depth {
            let block = mem.queue_block(e).as_ptr() as usize;
            assert_eq!(block, mem.payload(e / depth * depth).as_ptr() as usize);
            let own = mem.payload(e).as_ptr() as usize;
            assert_eq!(own - block, e % depth * buf, "entry {e}");
            assert!(own + buf <= mem.header(0).as_ptr() as usize + mem.len());
        }
    }

    /// Released payloads read as zeros and take writes again; the headers keep their bytes
    #[test]
    fn released_payloads_read_as_zeros_and_headers_stay() {
        let mem = RingMemory::new(1, 2, 4096).unwrap();
        let fill = |ptr: NonNull<u8>, len: usize, byte: u8| {
            // SAFETY: `ptr` is a header or a payload of `mem`, at least `len` bytes, and this
            // test is its only user.
            unsafe { ptr.as_ptr().write_bytes(byte, len) }
        };
        let read = |ptr: NonNull<u8>, len: usize| -> Vec<u8> {
            // SAFETY: as in `fill`.
            unsafe { std::slice::from_raw_parts(ptr.as_ptr(), len) }.to_vec()
        };
        for e in 0..2 {
            fill(mem.header(e), HEADER_SZ, 0xab);
            fill(mem.payload(e), mem.buf_size(), 0xcd);
        }

        // SAFETY: nothing else uses the mapping, and nothing is registered with a kernel.
        unsafe { mem.release_payloads() }.unwrap();
        for e in 0..2 {
            assert!(read(mem.payload(e), mem.buf_size()).iter().all(|&b| b == 0));
            assert!(read(mem.header(e), HEADER_SZ).iter().all(|&b| b == 0xab));
        }
        fill(mem.payload(1), 16, 0x11);
        assert_eq!(read(mem.payload(1), 16), [0x11; 16]);
    }

    /// Released buffers read as zeros; their neighbours keep their bytes
    #[test]
    fn released_bufs_read_as_zeros_and_the_rest_stay() {
        let mem = RingMemory::new(1, 4, 4096).unwrap();
        let buf = mem.buf_size();
        for b in 0..4 {
            // SAFETY: payload `b` of `mem` is `buf` bytes, and this test is its only user.
            unsafe { mem.payload(b).as_ptr().write_bytes(0xcd, buf) };
        }

        // SAFETY: nothing else uses the mapping, and nothing is registered with a kernel.
        unsafe { mem.release_bufs(1..3) }.unwrap();
        for b in 0..4 {
            // SAFETY: as above.
            let bytes = unsafe { std::slice::from_raw_parts(mem.payload(b).as_ptr(), buf) };
            let want = if (1..3).contains(&b) { 0 } else { 0xcd };
            assert!(bytes.iter().all(|&byte| byte == want), "buffer {b}");
        }
        // SAFETY: as above; an empty range releases nothing.
        unsafe { mem.release_bufs(2..2) }.unwrap();
    }

    #[test]
    fn buf_rounds_up_to_a_page() {
        let page = page_size::get();
        let mem = RingMemory::new(1, 1, 8192 + 1).unwrap();
        assert_eq!(mem.buf_size(), 8193usize.next_multiple_of(page));
        assert_eq!(RingMemory::new(1, 1, page).unwrap().buf_size(), page);
    }

    #[test]
    fn rejects_sizes_that_do_not_fit() {
        assert!(RingMemory::new(usize::MAX, 1, 4096).is_err());
        assert!(RingMemory::new(1, usize::MAX, 4096).is_err());
        assert!(RingMemory::new(0, 1, 4096).is_err());
        assert!(RingMemory::new(1, 0, 4096).is_err());
        assert!(RingMemory::new(1, 1, usize::MAX - 4096).is_err());
        assert!(
            RingMemory::new(1, 1, 1 << 32).is_err(),
            "payload_sz is a u32"
        );
    }
}
