//! Argument decomposition for FUSE operation requests.
//!
//! Helper to decompose a request's argument bytes into multiple data structures (request
//! arguments). The bytes are one slice for `/dev/fuse` and the per-entry io_uring payload,
//! or two for a request split between the ring header's `op_in` area and a pool buffer.

use std::ffi::OsStr;
use std::mem;
use std::os::unix::ffi::OsStrExt;

use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::KnownLayout;
use zerocopy::error::ConvertError;

/// An iterator that can be used to fetch typed arguments from one or two byte slices.
///
/// The arguments are read from `data`, then from `tail` once `data` is used up. An argument
/// never spans the two: one that would is malformed, and fetching it returns `None` as a
/// short read does. The kernel never splits one, since `data` holds exactly `in_args[0]`.
/// Alignment is the caller's to keep: both slices start 8-byte aligned and `data`'s length
/// is a multiple of 8, so every argument lands as aligned as in the contiguous form.
#[derive(Debug)]
pub(crate) struct ArgumentIterator<'a> {
    data: &'a [u8],
    tail: &'a [u8],
}

impl<'a> ArgumentIterator<'a> {
    /// Create a new argument iterator for the given byte slice.
    pub(crate) fn new(data: &'a [u8]) -> ArgumentIterator<'a> {
        ArgumentIterator { data, tail: &[] }
    }

    /// Create an iterator over `head` followed by `tail`, where no argument spans the two.
    pub(crate) fn split(head: &'a [u8], tail: &'a [u8]) -> ArgumentIterator<'a> {
        ArgumentIterator { data: head, tail }
    }

    /// Returns the size of the remaining data.
    pub(crate) fn len(&self) -> usize {
        self.data.len() + self.tail.len()
    }

    /// The slice the next argument comes from: `data`, or `tail` once `data` is empty.
    ///
    /// An empty `data` stays put when `tail` is empty too: it still points into the input,
    /// where a `&[]` would be dangling and fail zerocopy's alignment check before its size
    /// check.
    fn current(&mut self) -> &'a [u8] {
        if self.data.is_empty() && !self.tail.is_empty() {
            self.data = mem::take(&mut self.tail);
        }
        self.data
    }

    /// Fetch a slice of all remaining bytes. Returns `None` if they are split between both
    /// slices.
    pub(crate) fn fetch_all(&mut self) -> Option<&'a [u8]> {
        let bytes = self.current();
        if !self.tail.is_empty() {
            return None;
        }
        self.data = &bytes[bytes.len()..];
        Some(bytes)
    }

    /// Fetch a typed argument. Returns `None` if there's not enough data left.
    pub(crate) fn fetch<T: FromBytes + KnownLayout + Immutable>(&mut self) -> Option<&'a T> {
        match zerocopy::Ref::<_, T>::from_prefix(self.current()) {
            Err(ConvertError::Alignment(_)) => {
                // Panic on alignment errors as this is under the control
                // of the programmer, we can still return None for size
                // failures as this may be caused by insufficient external
                // data.
                panic!("Data unaligned");
            }
            Err(ConvertError::Size(_)) => None,
            Err(ConvertError::Validity(infallible)) => match infallible {},
            Ok((x, rest)) => {
                self.data = rest;
                Some(zerocopy::Ref::<&[u8], T>::into_ref(x))
            }
        }
    }

    /// Fetch a slice of typed of arguments. Returns `None` if there's not enough data left.
    pub(crate) fn fetch_slice<T: FromBytes + Immutable>(
        &mut self,
        count: usize,
    ) -> Option<&'a [T]> {
        match zerocopy::Ref::<_, [T]>::from_prefix_with_elems(self.current(), count) {
            Err(ConvertError::Alignment(_)) => {
                // Panic on alignment errors as this is under the control
                // of the programmer, we can still return None for size
                // failures as this may be caused by insufficient external
                // data.
                panic!("Data unaligned");
            }
            Err(ConvertError::Size(_)) => None,
            Err(ConvertError::Validity(infallible)) => match infallible {},
            Ok((x, rest)) => {
                self.data = rest;
                Some(zerocopy::Ref::<&[u8], [T]>::into_ref(x))
            }
        }
    }

    /// Fetch a (zero-terminated) string (can be non-utf8). Returns `None` if there's not enough
    /// data left or no zero-termination could be found.
    pub(crate) fn fetch_str(&mut self) -> Option<&'a OsStr> {
        let data = self.current();
        let len = memchr::memchr(0, data)?;
        let (out, rest) = data.split_at(len);
        self.data = &rest[1..];
        Some(OsStr::from_bytes(out))
    }
}

#[cfg(test)]
pub(crate) mod tests {

    use zerocopy::FromBytes;
    use zerocopy::IntoBytes;

    use crate::ll::argument::*;
    use crate::ll::test::AlignedBuf;
    use crate::ll::test::AlignedData;
    use crate::ll::test::Rng;

    const TEST_DATA: AlignedData<[u8; 10]> =
        AlignedData([0x66, 0x6f, 0x6f, 0x00, 0x62, 0x61, 0x72, 0x00, 0x62, 0x61]);

    #[repr(C)]
    #[derive(FromBytes, KnownLayout, Immutable)]
    struct TestArgument {
        p1: u8,
        p2: u8,
        p3: u16,
    }

    #[test]
    fn all_data() {
        let mut it = ArgumentIterator::new(&*TEST_DATA);
        it.fetch_str().unwrap();
        let arg = it.fetch_all().unwrap();
        assert_eq!(arg, [0x62, 0x61, 0x72, 0x00, 0x62, 0x61]);
    }

    #[test]
    fn generic_argument() {
        let mut it = ArgumentIterator::new(&*TEST_DATA);
        let arg: &TestArgument = it.fetch().unwrap();
        assert_eq!(arg.p1, 0x66);
        assert_eq!(arg.p2, 0x6f);
        assert_eq!(arg.p3, 0x006f);
        let arg: &TestArgument = it.fetch().unwrap();
        assert_eq!(arg.p1, 0x62);
        assert_eq!(arg.p2, 0x61);
        assert_eq!(arg.p3, 0x0072);
        assert_eq!(it.len(), 2);
    }

    #[test]
    fn string_argument() {
        let mut it = ArgumentIterator::new(&*TEST_DATA);
        let arg = it.fetch_str().unwrap();
        assert_eq!(arg, "foo");
        let arg = it.fetch_str().unwrap();
        assert_eq!(arg, "bar");
        assert_eq!(it.len(), 2);
    }

    #[test]
    fn mixed_arguments() {
        let mut it = ArgumentIterator::new(&*TEST_DATA);
        let arg: &TestArgument = it.fetch().unwrap();
        assert_eq!(arg.p1, 0x66);
        assert_eq!(arg.p2, 0x6f);
        assert_eq!(arg.p3, 0x006f);
        let arg = it.fetch_str().unwrap();
        assert_eq!(arg, "bar");
        let arg = it.fetch_all().unwrap();
        assert_eq!(arg, [0x62, 0x61]);
    }

    #[test]
    fn split_reads_head_then_tail() {
        let head = AlignedData([0x66, 0x6f, 0x6f, 0x00, 0x62, 0x61, 0x72, 0x00]);
        let tail = AlignedData([0x62, 0x61, 0x7a, 0x00, 0x01, 0x02]);
        let mut it = ArgumentIterator::split(&*head, &*tail);
        assert_eq!(it.len(), 14);
        assert_eq!(it.fetch_str().unwrap(), "foo");
        assert_eq!(it.fetch_str().unwrap(), "bar");
        assert_eq!(it.fetch_str().unwrap(), "baz");
        let rest = it.fetch_all().unwrap();
        assert_eq!(rest, [0x01, 0x02]);
        assert_eq!(rest.as_ptr(), tail[4..].as_ptr(), "borrowed, not copied");
        assert_eq!(it.len(), 0);
    }

    #[test]
    fn split_argument_spanning_both_is_refused() {
        let head = AlignedData([0x66, 0x6f, 0x6f, 0x00, 0x62, 0x61, 0x72, 0x00]);
        let tail = AlignedData([0x62, 0x61, 0x7a, 0x00, 0x01, 0x02, 0x03, 0x04]);
        let mut it = ArgumentIterator::split(&head[..6], &*tail);
        assert_eq!(it.fetch_str().unwrap(), "foo");
        // "ba" + "baz\0" would be one string only if the slices were contiguous
        assert!(it.fetch_str().is_none());
        assert!(it.fetch::<[u8; 3]>().is_none());
        assert!(it.fetch_slice::<u8>(3).is_none());
        assert!(it.fetch_all().is_none());
        assert_eq!(it.len(), 10, "a refused fetch consumes nothing");
        assert_eq!(it.fetch::<[u8; 2]>().unwrap(), b"ba");
        assert_eq!(it.fetch::<u64>().unwrap(), &u64::from_ne_bytes(tail.0));
    }

    #[test]
    fn split_with_empty_segments() {
        let data = AlignedData([1u8, 2, 3, 4, 5, 6, 7, 8]);
        for (head, tail) in [(&data[..], &[][..]), (&[][..], &data[..])] {
            let mut it = ArgumentIterator::split(head, tail);
            assert_eq!(it.fetch::<u64>().unwrap(), &u64::from_ne_bytes(data.0));
            assert_eq!(it.fetch_all().unwrap(), []);
            assert!(it.fetch::<u8>().is_none());
        }
        let mut it = ArgumentIterator::split(&[], &[]);
        assert_eq!(it.len(), 0);
        assert_eq!(it.fetch_all().unwrap(), []);
        assert!(it.fetch_str().is_none());
    }

    /// One fetch of the property tests' scripts.
    #[derive(Debug, Clone, Copy)]
    enum Fetch {
        Array3,
        Array16,
        Bytes(usize),
        Str,
        All,
        Word,
        Words(usize),
        WordPair,
    }

    impl Fetch {
        /// The fetched bytes, as a slice into the iterator's input.
        fn run<'a>(self, it: &mut ArgumentIterator<'a>) -> Option<&'a [u8]> {
            match self {
                Fetch::Array3 => it.fetch::<[u8; 3]>().map(|x| x.as_bytes()),
                Fetch::Array16 => it.fetch::<[u8; 16]>().map(|x| x.as_bytes()),
                Fetch::Bytes(n) => it.fetch_slice::<u8>(n),
                Fetch::Str => it.fetch_str().map(OsStrExt::as_bytes),
                Fetch::All => it.fetch_all(),
                Fetch::Word => it.fetch::<u64>().map(|x| x.as_bytes()),
                Fetch::Words(n) => it.fetch_slice::<u64>(n).map(|x| x.as_bytes()),
                Fetch::WordPair => it.fetch::<[u64; 2]>().map(|x| x.as_bytes()),
            }
        }
    }

    /// Runs `script` over `data` whole and split at every point in `splits`, and checks
    /// the split run against the contiguous one: a fetch that lies on one side of the split
    /// returns the same bytes, borrowed from the slice that holds them; one that spans the
    /// split returns `None`, which ends the parse.
    fn check_splits(data: &[u8], script: &[Fetch], splits: impl Iterator<Item = usize>) {
        let whole = AlignedBuf::new(data);
        let whole = whole.bytes();
        for p in splits {
            let tail_buf = AlignedBuf::new(&data[p..]);
            let (head, tail) = (&whole[..p], tail_buf.bytes());
            let mut contiguous = ArgumentIterator::new(whole);
            let mut split = ArgumentIterator::split(head, tail);
            for &fetch in script {
                let start = data.len() - contiguous.len();
                let expected = fetch.run(&mut contiguous);
                let end = data.len() - contiguous.len();
                let got = fetch.run(&mut split);
                let Some(expected) = expected else {
                    assert_eq!(got, None, "{fetch:?} at {start}, split at {p}");
                    assert_eq!(split.len(), contiguous.len());
                    continue;
                };
                if start < p && p < end {
                    assert_eq!(got, None, "{fetch:?} spans {start}..{end}, split at {p}");
                    assert_eq!(split.len(), data.len() - start);
                    break;
                }
                let got = got.unwrap_or_else(|| panic!("{fetch:?} at {start}, split at {p}"));
                assert_eq!(got, expected, "{fetch:?} at {start}, split at {p}");
                // Where an empty result points is unspecified
                if !got.is_empty() {
                    let origin = if start < p {
                        head[start..].as_ptr()
                    } else {
                        tail[start - p..].as_ptr()
                    };
                    assert_eq!(got.as_ptr(), origin, "{fetch:?} at {start}, split at {p}");
                }
                assert_eq!(split.len(), contiguous.len());
            }
        }
    }

    /// Byte-aligned arguments, split anywhere, including inside them and at both ends.
    #[test]
    fn split_matches_contiguous_bytes() {
        let mut rng = Rng::new(0x5eed_0001);
        for _ in 0..if cfg!(miri) { 20 } else { 2000 } {
            let len = rng.below(48);
            // Plenty of terminators, so strings of every length occur
            let data: Vec<u8> = rng
                .bytes(len)
                .into_iter()
                .map(|b| if b % 6 == 0 { 0 } else { b })
                .collect();
            let script: Vec<Fetch> = (0..rng.below(8))
                .map(|_| match rng.below(5) {
                    0 => Fetch::Array3,
                    1 => Fetch::Array16,
                    2 => Fetch::Bytes(rng.below(12)),
                    3 => Fetch::Str,
                    _ => Fetch::All,
                })
                .collect();
            check_splits(&data, &script, 0..=len);
        }
    }

    /// 8-byte aligned arguments, split at every multiple of 8 as the ring's buffers are.
    #[test]
    fn split_matches_contiguous_words() {
        let mut rng = Rng::new(0x5eed_0002);
        for _ in 0..if cfg!(miri) { 20 } else { 2000 } {
            let len = rng.below(12) * 8;
            let data = rng.bytes(len);
            let script: Vec<Fetch> = (0..rng.below(6))
                .map(|_| match rng.below(4) {
                    0 => Fetch::Word,
                    1 => Fetch::WordPair,
                    2 => Fetch::Words(rng.below(4)),
                    _ => Fetch::All,
                })
                .collect();
            check_splits(&data, &script, (0..=len).step_by(8));
        }
    }

    #[test]
    fn out_of_data() {
        let mut it = ArgumentIterator::new(&*TEST_DATA);
        it.fetch::<u64>().unwrap();
        let arg: Option<&TestArgument> = it.fetch();
        assert!(arg.is_none());
        assert_eq!(it.len(), 2);
        let arg = it.fetch_str();
        assert!(arg.is_none());
        assert_eq!(it.len(), 2);
    }
}
