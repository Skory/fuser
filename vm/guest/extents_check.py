#!/usr/bin/env python3
"""Checks the files of an `extents` mount against the chunks they join, byte for byte.

    extents_check.py MOUNT NAME=CHUNK[:LEN],CHUNK[:LEN],... ...

Takes the same `--join` specs the mount was given. A file whose chunks all hold their length
is read whole (buffered, O_DIRECT into a page-aligned and into an unaligned buffer, and mmap),
then with preads around every chunk boundary, buffered and O_DIRECT, at aligned and unaligned
offsets and lengths. A file with a chunk shorter than its LEN, which the mount opens with
FOPEN_DIRECT_IO, gets only the preads: each must return the contiguous prefix up to the end
of that chunk.
Exits 1 on the first difference, naming the file, the reader and the range.
"""

import hashlib
import mmap
import os
import sys

PAGE = mmap.PAGESIZE
CHUNK = 1 << 20
LENGTHS = (1, 2, 4095, 4096, 4097, 8193, (1 << 20) + 1)


def fail(msg):
    print(f"FAIL: {msg}", flush=True)
    sys.exit(1)


def parse(spec):
    """(name, [(bytes, declared length)]) of `NAME=CHUNK[:LEN],...`."""
    name, chunks = spec.split("=", 1)
    parts = []
    for chunk in chunks.split(","):
        path, _, length = chunk.rpartition(":") if ":" in chunk else (chunk, "", "")
        with open(path, "rb") as f:
            data = f.read()
        parts.append((data, int(length) if length else len(data)))
    return name, parts


def expect(parts, offset, length):
    """The reply to a read of `length` bytes at `offset`: the chunks' bytes up to the first
    chunk that ends before its declared length."""
    out, start, end = [], 0, offset + length
    for data, declared in parts:
        lo, hi = max(offset, start), min(end, start + declared)
        if lo < hi:
            got = data[lo - start : hi - start]
            out.append(got)
            if len(got) < hi - lo:
                break
        start += declared
    return b"".join(out)


def boundaries(parts):
    """Offsets around every chunk boundary of the file, including its start and end."""
    at, cuts = 0, {0}
    for _, declared in parts:
        at += declared
        cuts.add(at)
    picks = set()
    for cut in cuts:
        for delta in (-4097, -4096, -4095, -1, 0, 1, 4095):
            if cut + delta >= 0:
                picks.add(cut + delta)
    return sorted(picks)


def read_all(fd, view):
    out, offset = [], 0
    while True:
        n = os.preadv(fd, [view], offset)
        if n == 0:
            return b"".join(out)
        out.append(bytes(view[:n]))
        offset += n


def check_whole(path, want):
    with open(path, "rb", buffering=0) as f:
        got = b"".join(iter(lambda: f.read(CHUNK), b""))
    if got != want:
        fail(f"{path}: buffered read differs ({len(got)} of {len(want)} bytes)")
    buf = mmap.mmap(-1, CHUNK + PAGE)
    fd = os.open(path, os.O_RDONLY | os.O_DIRECT)
    try:
        for skew in (0, 1):
            view = memoryview(buf)[skew : skew + CHUNK]
            got = read_all(fd, view)
            view.release()
            if got != want:
                fail(f"{path}: O_DIRECT read at skew {skew} differs")
    finally:
        os.close(fd)
        buf.close()
    if want:
        with open(path, "rb") as f, mmap.mmap(f.fileno(), len(want), prot=mmap.PROT_READ) as m:
            if hashlib.sha256(m).digest() != hashlib.sha256(want).digest():
                fail(f"{path}: mmap differs")


def check_preads(path, parts, direct):
    buf = mmap.mmap(-1, LENGTHS[-1] + 2 * PAGE)
    fd = os.open(path, os.O_RDONLY | (os.O_DIRECT if direct else 0))
    try:
        for offset in boundaries(parts):
            for length in LENGTHS:
                for skew in (0, 1) if direct else (0,):
                    view = memoryview(buf)[skew : skew + length]
                    n = os.preadv(fd, [view], offset)
                    got = bytes(view[:n])
                    view.release()
                    want = expect(parts, offset, length)
                    if got != want:
                        fail(
                            f"{path}: {'O_DIRECT' if direct else 'buffered'} pread of {length} "
                            f"at {offset} (skew {skew}) gave {len(got)} bytes, want {len(want)}"
                        )
    finally:
        os.close(fd)
        buf.close()


def main():
    mount, specs = sys.argv[1], sys.argv[2:]
    for spec in specs:
        name, parts = parse(spec)
        path = os.path.join(mount, name)
        short = any(len(data) < declared for data, declared in parts)
        size = sum(declared for _, declared in parts)
        if os.path.getsize(path) != size:
            fail(f"{path}: size {os.path.getsize(path)}, want {size}")
        if not short:
            check_whole(path, b"".join(data for data, _ in parts))
        check_preads(path, parts, direct=False)
        check_preads(path, parts, direct=True)
        print(f"ok {name}: {[declared for _, declared in parts]}{' (short chunk)' if short else ''}")


if __name__ == "__main__":
    main()
