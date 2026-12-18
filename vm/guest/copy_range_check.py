"""copy_file_range(2) on a fuser mount, for copy_range.sh.

`large MNT`: a 5 GiB sparse file with marks at both ends is copied in one call, which must
copy all of it, and then 8 KiB of its end to past 6 GiB of another file. `fallback MNT`:
three 1 MiB copies of random bytes on a filesystem without copy_file_range, which the kernel
does by reading and writing.
"""

import os
import sys

GIB = 1 << 30


def check(what, got, want):
    if got != want:
        sys.exit(f"{what}: got {got!r}, want {want!r}")


def large(mnt):
    size = 5 * GIB
    src = os.open(f"{mnt}/src", os.O_RDWR | os.O_CREAT, 0o644)
    os.pwrite(src, b"HEAD", 0)
    os.pwrite(src, b"TAIL", size - 4)
    dst = os.open(f"{mnt}/dst", os.O_RDWR | os.O_CREAT, 0o644)
    # More than 4 GiB in one call: one request of 5 GiB, answered whole
    check("5 GiB copy", os.copy_file_range(src, dst, size, 0, 0), size)
    check("size of the copy", os.fstat(dst).st_size, size)
    check("start of the copy", os.pread(dst, 4, 0), b"HEAD")
    check("end of the copy", os.pread(dst, 4, size - 4), b"TAIL")
    # Offsets past 4 GiB on both sides
    far = os.open(f"{mnt}/far", os.O_RDWR | os.O_CREAT, 0o644)
    check("copy past 4 GiB", os.copy_file_range(src, far, 8192, size - 8192, 6 * GIB), 8192)
    check("end of the far copy", os.pread(far, 4, 6 * GIB + 8188), b"TAIL")
    for fd in (src, dst, far):
        os.close(fd)
    print("large copies ok")


def fallback(mnt):
    data = os.urandom(1 << 20)
    with open(f"{mnt}/src", "wb") as f:
        f.write(data)
    src = os.open(f"{mnt}/src", os.O_RDONLY)
    for i in range(3):
        dst = os.open(f"{mnt}/dst{i}", os.O_RDWR | os.O_CREAT | os.O_TRUNC, 0o644)
        check(f"copy {i}", os.copy_file_range(src, dst, len(data), 0, 0), len(data))
        os.close(dst)
        with open(f"{mnt}/dst{i}", "rb") as f:
            check(f"bytes of copy {i}", f.read() == data, True)
    os.close(src)
    print("fallback copies ok")


if __name__ == "__main__":
    {"large": large, "fallback": fallback}[sys.argv[1]](sys.argv[2])
