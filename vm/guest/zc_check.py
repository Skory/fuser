#!/usr/bin/env python3
"""Compares every file under a mount with its backing file, byte for byte.

    zc_check.py BACKING MOUNT

For each regular file: sha256 through a buffered read, an O_DIRECT read into a page-aligned
and into an unaligned buffer, and mmap; then preads at unaligned offsets and lengths, across
page and request boundaries and past the end, buffered and O_DIRECT. Exits 1 on the first
difference, naming the file, the reader and the range.
"""

import hashlib
import mmap
import os
import random
import sys

CHUNK = 1 << 20
PAGE = mmap.PAGESIZE


def fail(msg):
    print(f"FAIL: {msg}", flush=True)
    sys.exit(1)


def sha_buffered(path):
    h = hashlib.sha256()
    with open(path, "rb", buffering=0) as f:
        while True:
            b = f.read(CHUNK)
            if not b:
                return h.hexdigest()
            h.update(b)


def sha_direct(path, skew):
    """O_DIRECT reads of CHUNK into an anonymous (page-aligned) mapping at `skew` bytes."""
    h = hashlib.sha256()
    buf = mmap.mmap(-1, CHUNK + PAGE)
    view = memoryview(buf)[skew : skew + CHUNK]
    fd = os.open(path, os.O_RDONLY | os.O_DIRECT)
    try:
        offset = 0
        while True:
            n = os.preadv(fd, [view], offset)
            if n == 0:
                return h.hexdigest()
            h.update(view[:n])
            offset += n
    finally:
        os.close(fd)
        view.release()
        buf.close()


def sha_mmap(path):
    size = os.path.getsize(path)
    if size == 0:
        return hashlib.sha256().hexdigest()
    with open(path, "rb") as f, mmap.mmap(f.fileno(), size, prot=mmap.PROT_READ) as m:
        return hashlib.sha256(m).hexdigest()


def pread_direct(fd, buf_map, skew, length, offset):
    view = memoryview(buf_map)[skew : skew + length]
    try:
        n = os.preadv(fd, [view], offset)
        return bytes(view[:n])
    finally:
        view.release()


def ranges(size, rng):
    """Offsets and lengths that straddle pages, 128 KiB readahead windows and the end."""
    picks = [(0, 1), (1, 4095), (4095, 2), (4096, 4096), (4097, 8191), (size, 10), (size + 4096, 1)]
    if size:
        picks += [(size - 1, 1), (max(size - 100, 0), 4096), (max(size - 4097, 0), 8194)]
    for _ in range(24):
        offset = rng.randrange(0, size + 8192)
        picks.append((offset, rng.choice([1, 3, 511, 4095, 4096, 4097, 65537, 131073, 1 << 20])))
    return picks


def check_file(name, backing, mounted, rng):
    want = hashlib.sha256(open(backing, "rb").read()).hexdigest()
    for reader, got in [
        ("buffered", sha_buffered(mounted)),
        ("O_DIRECT aligned", sha_direct(mounted, 0)),
        ("O_DIRECT skew 3", sha_direct(mounted, 3)),
        ("mmap", sha_mmap(mounted)),
    ]:
        if got != want:
            fail(f"{name}: {reader} sha256 {got} != backing {want}")
    data = open(backing, "rb").read()
    size = len(data)
    buf_map = mmap.mmap(-1, (1 << 20) + 2 * PAGE)
    dfd = os.open(mounted, os.O_RDONLY | os.O_DIRECT)
    bfd = os.open(mounted, os.O_RDONLY)
    try:
        for offset, length in ranges(size, rng):
            want = data[offset : offset + length]
            got = os.pread(bfd, length, offset)
            if got != want:
                fail(f"{name}: buffered pread [{offset}, +{length}) got {len(got)} bytes")
            for skew in (0, 5):
                got = pread_direct(dfd, buf_map, skew, length, offset)
                if got != want:
                    fail(f"{name}: O_DIRECT skew {skew} pread [{offset}, +{length}) got {len(got)} bytes")
    finally:
        os.close(dfd)
        os.close(bfd)
        buf_map.close()
    print(f"ok {name} ({size} bytes)", flush=True)


def main():
    backing, mount = sys.argv[1], sys.argv[2]
    rng = random.Random(0xE4)
    count = 0
    for root, _, files in os.walk(backing):
        for f in sorted(files):
            path = os.path.join(root, f)
            rel = os.path.relpath(path, backing)
            check_file(rel, path, os.path.join(mount, rel), rng)
            count += 1
    if count == 0:
        fail("no files")
    print(f"zc_check: {count} files identical through {mount}", flush=True)


if __name__ == "__main__":
    main()
