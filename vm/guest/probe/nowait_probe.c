// Which fixed-buffer operations io_uring completes inline and which it punts to io-wq, per
// target: a file on DIR (buffered), a pipe; with and without RWF_NOWAIT. Prints the result of
// each; vm/guest/nowait_probe.sh counts the punts with the io_uring_queue_async_work tracepoint.
//
//   nowait_probe FILE SIZE
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <liburing.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static struct io_uring ring;

static int fixed(int write, int fd, void *buf, unsigned len, off_t off, int nowait) {
  struct io_uring_sqe *sqe = io_uring_get_sqe(&ring);
  if (write) io_uring_prep_write_fixed(sqe, fd, buf, len, off, 0);
  else io_uring_prep_read_fixed(sqe, fd, buf, len, off, 0);
  if (nowait) sqe->rw_flags = RWF_NOWAIT;
  io_uring_submit(&ring);
  struct io_uring_cqe *cqe;
  io_uring_wait_cqe(&ring, &cqe);
  int res = cqe->res;
  io_uring_cqe_seen(&ring, cqe);
  return res;
}

int main(int argc, char **argv) {
  const char *path = argv[1];
  unsigned size = atoi(argv[2]);
  char *buf = aligned_alloc(4096, size);
  memset(buf, 'x', size);
  struct iovec iov = {buf, size};
  if (io_uring_queue_init(8, &ring, 0) || io_uring_register_buffers(&ring, &iov, 1)) {
    perror("ring"); return 1;
  }
  int fd = open(path, O_RDWR | O_CREAT, 0600);
  if (fd < 0) { perror(path); return 1; }
  if (pwrite(fd, buf, size, 0) != size) { perror("pwrite"); return 1; }
  for (int nowait = 0; nowait < 2; nowait++) {
    printf("file write nowait=%d: %d\n", nowait, fixed(1, fd, buf, size, 0, nowait));
    printf("file read  nowait=%d: %d\n", nowait, fixed(0, fd, buf, size, 0, nowait));
  }
  int p[2];
  if (pipe(p) || fcntl(p[0], F_SETPIPE_SZ, size > 65536 ? size : 65536) < 0) { perror("pipe"); return 1; }
  for (int nowait = 0; nowait < 2; nowait++) {
    printf("pipe write nowait=%d: %d\n", nowait, fixed(1, p[1], buf, size, 0, nowait));
    printf("pipe read  nowait=%d: %d\n", nowait, fixed(0, p[0], buf, size, 0, nowait));
  }
  return 0;
}
