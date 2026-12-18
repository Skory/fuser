#!/usr/bin/env python3
"""Patches libfuse's example/passthrough_hp.cc for transport-bench:

- --backing-buffered opens backing files without O_DIRECT even when the client opened the
  FUSE file with it. Unpatched, a client's O_DIRECT read becomes an O_DIRECT read of the
  backing file, while bench_fs reads its backing file through the page cache, so the two
  servers' direct-read rows would measure different backing I/O (verify-E4, P8).
- On trees without it (the zero-copy draft), --max-write N sets conn->max_write, which the
  draft fixes at 4 MiB, so every server runs with the same request size.

Every edit must match exactly once, so a changed upstream file fails the image build
instead of being half patched.

    patch_passthrough_hp.py LIBFUSE_TREE
"""
import sys

path = sys.argv[1] + "/example/passthrough_hp.cc"
src = open(path).read()


def edit(old, new):
    global src
    n = src.count(old)
    if n != 1:
        sys.exit(f"{path}: {n} matches for {old!r}")
    src = src.replace(old, new)


has_max_write = '"max-write"' in src
edit("\tbool direct_io;\n",
     "\tbool direct_io;\n\tbool backing_buffered;\n"
     + ("" if has_max_write else "\tsize_t max_write;\n"))
edit('"direct-io", "enable fuse kernel internal direct-io")',
     '"direct-io", "enable fuse kernel internal direct-io")\n'
     '\t\t("backing-buffered", "open backing files without O_DIRECT, even when the "\n'
     '\t\t\t\t     "client opened with it")'
     + ("" if has_max_write else
        '\n\t\t("max-write", "Maximum write size in bytes",\n'
        '\t\tcxxopts::value<size_t>()->default_value("4194304"))'))
edit('\tfs.direct_io = options.count("direct-io");\n',
     '\tfs.direct_io = options.count("direct-io");\n'
     '\tfs.backing_buffered = options.count("backing-buffered");\n'
     + ("" if has_max_write else '\tfs.max_write = options["max-write"].as<size_t>();\n'))
if has_max_write:
    edit("\t\tfd = open(path, fi->flags & ~O_NOFOLLOW);",
         "\t\tfd = open(path, fi->flags & ~(O_NOFOLLOW |\n"
         "\t\t\t\t\t      (fs.backing_buffered ? O_DIRECT : 0)));")
else:
    edit("\t\treturn open(buf, fi->flags & ~O_NOFOLLOW);",
         "\t\treturn open(buf, fi->flags & ~(O_NOFOLLOW |\n"
         "\t\t\t\t\t       (fs.backing_buffered ? O_DIRECT : 0)));")
    edit("\tconn->max_write = 4 * 1024 * 1024;", "\tconn->max_write = fs.max_write;")
open(path, "w").write(src)
print(f"patched {path} (max-write {'kept' if has_max_write else 'added'})")
