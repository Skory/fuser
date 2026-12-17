//! Flags returned in open response.

use bitflags::bitflags;

bitflags! {
    /// Flags returned in open response.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct FopenFlags: u32 {
        /// bypass page cache for this open file
        const FOPEN_DIRECT_IO = 1 << 0;
        /// don't invalidate the data cache on open
        const FOPEN_KEEP_CACHE = 1 << 1;
        /// the file is not seekable
        const FOPEN_NONSEEKABLE = 1 << 2;
        /// allow caching this directory
        const FOPEN_CACHE_DIR = 1 << 3;
        /// the file is stream-like (no file position at all)
        const FOPEN_STREAM = 1 << 4;
        /// kernel skips sending FUSE_FLUSH on close
        const FOPEN_NOFLUSH = 1 << 5;
        /// allow multiple concurrent writes on the same direct-IO file
        const FOPEN_PARALLEL_DIRECT_WRITES = 1 << 6;
        /// the file is fd-backed (via the backing_id field)
        const FOPEN_PASSTHROUGH = 1 << 7;
        /// let the kernel hand this file's read and write pages to an io_uring zero-copy queue
        /// (ABI 7.46, `Config::io_uring_zero_copy`), where `ReplyData::read_from` fills a
        /// reader's and `Filesystem::write_zero_copy` takes a writer's; open replies drop it
        /// on any other queue or transport, and on a file open for writing unless
        /// `Filesystem::zero_copy_writes` is true
        #[cfg(all(feature = "io-uring", target_os = "linux"))]
        const FOPEN_IO_URING_ZERO_COPY = 1 << 8;
        /// purge cached attributes on open
        #[cfg(target_os = "macos")]
        const FOPEN_PURGE_ATTR = 1 << 30;
        /// purge unified buffer cache on open
        #[cfg(target_os = "macos")]
        const FOPEN_PURGE_UBC = 1 << 31;
    }
}

#[cfg(all(test, feature = "io-uring", target_os = "linux"))]
mod tests {
    use super::FopenFlags;

    /// `FOPEN_IO_URING_ZERO_COPY` of `include/uapi/linux/fuse.h` at v7.3
    #[test]
    fn io_uring_zero_copy_bit() {
        assert_eq!(FopenFlags::FOPEN_IO_URING_ZERO_COPY.bits(), 1 << 8);
    }
}
