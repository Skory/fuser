#!/usr/bin/env python3
"""Writes files through a mount and checks that the backing directory holds those bytes.

    zc_write_check.py MOUNT BACKING

For each size of M4's set and each writer: buffered writes in uneven chunks, O_DIRECT writes
from a page-aligned and from an unaligned buffer, and stores through a shared mmap. Then
overwrites at unaligned offsets and a write far past the end, which leaves a hole. After each
file is synced, the backing file's sha256 must be that of the bytes written, and so must an
O_DIRECT read back through the mount (which bypasses the mount's page cache). Exits 1 on the
first difference, naming the file and the writer.
"""

import hashlib
import mmap
import os
import random
import sys

SIZES = [0, 1, 4095, 4096, 4097, (1 << 20) + 1, 64 << 20]
PAGE = mmap.PAGESIZE
CHUNK = 1 << 20


def fail(msg):
    print(f"FAIL: {msg}", flush=True)
    sys.exit(1)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def read_direct(path):
    """The whole file through O_DIRECT reads into an aligned buffer, so not from the cache."""
    out = bytearray()
    buf = mmap.mmap(-1, CHUNK)
    fd = os.open(path, os.O_RDONLY | os.O_DIRECT)
    try:
        while True:
            n = os.preadv(fd, [buf], len(out))
            if n == 0:
                return bytes(out)
            out += buf[:n]
    finally:
        os.close(fd)
        buf.close()


def write_buffered(path, data, rng):
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        done = 0
        while done < len(data):
            n = min(len(data) - done, rng.choice([1, 511, 4096, 4097, 65537, 300000, CHUNK]))
            done += os.write(fd, data[done : done + n])
        os.fsync(fd)
    finally:
        os.close(fd)


def write_direct(path, data, skew):
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_TRUNC | os.O_DIRECT, 0o644)
    buf = mmap.mmap(-1, CHUNK + PAGE)
    try:
        done = 0
        while done < len(data):
            n = min(len(data) - done, CHUNK)
            buf[skew : skew + n] = data[done : done + n]
            view = memoryview(buf)[skew : skew + n]
            try:
                done += os.pwritev(fd, [view], done)
            finally:
                view.release()
        os.fsync(fd)
    finally:
        os.close(fd)
        buf.close()


def write_mmap(path, data):
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        os.ftruncate(fd, len(data))
        if data:
            with mmap.mmap(fd, len(data), mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE) as m:
                m[:] = data
                m.flush()
        os.fsync(fd)
    finally:
        os.close(fd)


def check(name, mount, backing, want):
    got = open(os.path.join(backing, name), "rb").read()
    if sha(got) != sha(want):
        fail(f"{name}: backing sha256 {sha(got)} != written {sha(want)} ({len(got)} vs {len(want)} bytes)")
    back = read_direct(os.path.join(mount, name))
    if sha(back) != sha(want):
        fail(f"{name}: read back through the mount differs ({len(back)} vs {len(want)} bytes)")


def main():
    mount, backing = sys.argv[1], sys.argv[2]
    rng = random.Random(0xE5)
    count = 0
    for size in SIZES:
        data = os.urandom(size)
        for writer in ["buffered", "direct0", "direct3", "mmap"]:
            name = f"w-{writer}-{size}"
            path = os.path.join(mount, name)
            if writer == "buffered":
                write_buffered(path, data, rng)
            elif writer.startswith("direct"):
                write_direct(path, data, int(writer[-1]))
            else:
                write_mmap(path, data)
            check(name, mount, backing, data)
            count += 1
    # Overwrites at unaligned offsets, buffered and O_DIRECT, on a file of 3 MiB + 5
    model = bytearray(os.urandom((3 << 20) + 5))
    name = "w-overwrite"
    write_buffered(os.path.join(mount, name), bytes(model), rng)
    buf = mmap.mmap(-1, CHUNK + PAGE)
    bfd = os.open(os.path.join(mount, name), os.O_RDWR)
    dfd = os.open(os.path.join(mount, name), os.O_RDWR | os.O_DIRECT)
    try:
        for i in range(60):
            offset = rng.randrange(0, len(model) + 10000)
            n = rng.choice([1, 3, 4095, 4096, 4097, 131073, CHUNK])
            piece = os.urandom(n)
            if i % 2:
                os.pwrite(bfd, piece, offset)
            else:
                skew = rng.choice([0, 1, 7])
                buf[skew : skew + n] = piece
                view = memoryview(buf)[skew : skew + n]
                try:
                    if os.pwritev(dfd, [view], offset) != n:
                        fail(f"{name}: short O_DIRECT write at {offset}")
                finally:
                    view.release()
            if offset > len(model):
                model += bytes(offset - len(model))
            model[offset : offset + n] = piece
        os.fsync(bfd)
        os.fsync(dfd)
    finally:
        os.close(bfd)
        os.close(dfd)
        buf.close()
    check(name, mount, backing, bytes(model))
    count += 1
    # A write far past the end leaves a hole the backing file must read as zeros
    name = "w-sparse"
    fd = os.open(os.path.join(mount, name), os.O_RDWR | os.O_CREAT | os.O_TRUNC, 0o644)
    try:
        os.pwrite(fd, b"head", 0)
        os.pwrite(fd, b"tail", (10 << 20) + 3)
        os.fsync(fd)
    finally:
        os.close(fd)
    check(name, mount, backing, b"head" + bytes((10 << 20) + 3 - 4) + b"tail")
    count += 1
    print(f"zc_write_check: {count} files identical in {backing}", flush=True)


if __name__ == "__main__":
    main()
