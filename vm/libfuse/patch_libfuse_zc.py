#!/usr/bin/env python3
"""Two fixes that let the libfuse zero-copy draft (jk/zero_copy_v7 at 42950a86, after
patch_passthrough_hp.py) serve zero-copied I/O on mainline 7.3.9. Found by verify-E6
(reviews/E6.md, finding 1); each edit must match exactly, so a changed upstream fails the
image build.

1. example/passthrough_hp.cc: do_read and do_write_buf test fi->zerocopy, but the example sets
   that bit only in the fuse_file_info of the OPEN reply, and the READ and WRITE requests' fi
   has it 0. So the example copied through the pool, while the kernel, which saw
   FOPEN_IO_URING_ZERO_COPY on the open, had registered the client's pages and skipped the
   copy: O_DIRECT reads returned zeros and writes stored pool garbage. The edit tests the
   session's zero-copy mode (fuse_should_do_zero_copy), which is what put the flag on every
   open.
2. lib/fuse_uring.c: fuse_uring_queue_handle_cqes passes a failed ring command's CQE (the
   kernel ends them with -ENOTCONN at unmount) to fuse_uring_handle_cqe as if it carried a
   request; its commit_id is 0, so the draft abort()ed at every unmount. The edit handles
   only CQEs with a result of 0 or more.

    patch_libfuse_zc.py LIBFUSE_ZC_TREE
"""
import sys

root = sys.argv[1]


def edit(rel, old, new, count=1):
    path = f"{root}/{rel}"
    src = open(path).read()
    n = src.count(old)
    if n != count:
        sys.exit(f"{path}: {n} matches for {old!r}, wanted {count}")
    open(path, "w").write(src.replace(old, new))


edit("example/passthrough_hp.cc", "\tif (fi->zerocopy) {",
     "\tif (fuse_should_do_zero_copy(req)) {", 2)
edit("lib/fuse_uring.c", "\t\t\tfuse_uring_handle_cqe(queue, cqe);\n",
     "\t\t\tif (err >= 0)\n\t\t\t\tfuse_uring_handle_cqe(queue, cqe);\n")
print(f"patched {root} (zero-copy test per request, failed CQEs skipped)")
