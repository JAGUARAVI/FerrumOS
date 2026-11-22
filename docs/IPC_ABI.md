# Linux IPC and terminal ABI

This document describes the AF_UNIX, memfd, shared-mapping, PTY and poll
surface implemented for the FerrumOS Linux x86_64 ABI.  It is deliberately
explicit about limits: these are sufficient for the IPC patterns Wayland,
D-Bus, GTK and interactive shells use, but they are not a complete Linux IPC
implementation and no Wayland/GTK session is claimed to run.

## What is implemented

### AF_UNIX sockets

* `socket(AF_UNIX, SOCK_STREAM|SOCK_DGRAM|SOCK_SEQPACKET, 0)`, with
  `SOCK_NONBLOCK` and `SOCK_CLOEXEC` in the type argument.
* `bind`, `connect`, `listen`, `accept`, `accept4` (`SOCK_NONBLOCK`,
  `SOCK_CLOEXEC`), `getsockname`, `getpeername`, `shutdown`.
* `socketpair(AF_UNIX, ...)` for stream, datagram and seqpacket.
* `send`, `sendto`, `sendmsg`, `recv`, `recvfrom`, `recvmsg`, `read`, `write`,
  `readv`, `writev` (up to 8 iovecs and 64 KiB per call).
* `SCM_RIGHTS` descriptor passing, including passing a unix socket, a memfd or
  a PTY descriptor.  Received descriptors are installed into the CLONE_FILES
  thread-group table at the lowest free slot above 2.
* `MSG_CMSG_CLOEXEC` when receiving; `MSG_DONTWAIT`; `MSG_CTRUNC`,
  `MSG_TRUNC` flags on receive.
* `SO_PEERCRED` (`struct ucred` pid/uid/gid, uid/gid are always 0),
  `SO_PASSCRED` with `SCM_CREDENTIALS` attached by `recvmsg`, `SO_TYPE`,
  `SO_ERROR`, `SO_DOMAIN`, `SO_SNDBUF`/`SO_RCVBUF` (reported constant),
  `FIONREAD`.
* Filesystem-path and abstract (`sun_path[0] == 0`) names, up to 108 bytes of
  raw `sun_path`.  Server and client share one global name table.
* Blocking and non-blocking I/O.  Every blocking wait sleeps in the
  scheduler, is woken by the peer, and has a 60 s safety deadline.

### memfd and shared mappings

* `memfd_create(name, MFD_CLOEXEC|MFD_ALLOW_SEALING)`.
* `ftruncate`, `lseek`, `read`, `write`, `pread64`, `pwrite64`.
* `fcntl(F_ADD_SEALS/F_GET_SEALS)` with `F_SEAL_SEAL`, `F_SEAL_SHRINK`,
  `F_SEAL_GROW`, `F_SEAL_WRITE`; write/shrink/grow are enforced.
* `mmap(MAP_SHARED)` of a memfd maps the same physical pages into every
  mapping, so a write through one view or through the fd is immediately
  visible in all views.  `mmap(MAP_PRIVATE)` copies.
* `mmap(MAP_SHARED)` of a regular VFS file uses a small shared page cache, one
  physical page per `(node, page)`, so two mappings see each other's writes.
  `msync` copies cached pages back through the VFS.
* `msync` of memfd pages is a successful no-op (they are already shared).
* Pages owned by a shared mapping carry the software `vmm::SHARED` bit;
  address-space teardown skips them, and the memfd/page cache owns the free.

### PTY and termios

* `/dev/ptmx` allocates a PTY; `TIOCGPTN` returns its number,
  `TIOCSPTLCK` unlocks it, `/dev/pts/N` opens the slave.
* `TCGETS`, `TCSETS`, `TCSETSW`, `TCSETSF`, `TCFLSH`, `TIOCGWINSZ`,
  `TIOCSWINSZ`, `TIOCGPGRP`, `TIOCSPGRP`, `FIONREAD`.
* Canonical mode line buffering, `ICRNL`, `ECHO`, `ECHOE`, `ECHOK`, `ECHOCTL`
  style erase/kill editing, `VEOF`, `VWERASE`, `OPOST|ONLCR` echo conversion.
* Non-canonical mode delivers bytes immediately.
* `isatty` works because `TCGETS` succeeds; pipes and sockets return `ENOTTY`.
* Master/slave queues are 4 KiB each, bounded; writes block (or `EAGAIN`) when
  full and readers sleep until data or hangup.

### poll and readiness

`poll(2)` reports real readiness for console fds, regular files, memfds, pipes,
unix sockets and PTYs:

* `POLLIN`: queued data, listening-socket pending connections, or EOF.
* `POLLOUT`: queue space / writable target.
* `POLLHUP`: peer closed and no buffered data; `POLLNVAL` for invalid fds.
* A negative timeout blocks, but at most 60 s.  A zero timeout returns
  immediately.

## Measured evidence

`python3 tests/linux/ipc_test.py` builds `tests/linux/ipc.c` as a static glibc
binary, injects it at `/disk/bin/ipctest`, and runs `linux /disk/bin/ipctest`
under QEMU TCG.  The program uses pthreads sharing the CLONE_FILES fd table
for the IPC roles (fork/exec now exist elsewhere, but this gate intentionally
stays single-process and covers A22/A30 semantics).  It proves:

* memfd create/truncate/two shared views/seals/msync/ftruncate enforcement,
  plus `pwrite`/`pread` and fd-to-mapping coherence;
* regular-file `MAP_SHARED`: two views of `/tmp/ferrum-shared-file` see each
  other's writes, and `msync` writes the page back to the file (`pread`
  observes it);
* `socketpair` + `SCM_RIGHTS`: a thread sends a memfd descriptor, the other
  thread receives it, maps it shared, reads the sender's page and writes back
  a value the sender observes;
* AF_UNIX stream server/client over `/tmp/ferrum-ipc.sock` and over the
  abstract namespace, with `SO_PEERCRED` pid == `getpid()`;
* datagram and seqpacket message boundaries, connected datagrams
  (`connect`/`send`/`getpeername`/`SO_PEERCRED`), non-blocking `EAGAIN`,
  shutdown/EOF;
* `SO_PASSCRED`/`SCM_CREDENTIALS`;
* PTY master/slave open, `TIOCGPTN`/`TIOCSPTLCK`, termios get/set, winsize and
  pgrp ioctls, canonical read, echo and non-canonical mode; glibc
  `posix_openpt`/`grantpt`/`unlockpt`/`ptsname` also pass (the `fstat` mode
  and `/dev/ptmx` rdev satisfy `grantpt`);
* `pipe2`, `fcntl(F_GETFL/F_SETFL)` `O_NONBLOCK`, poll readiness, timeout and
  blocking wakeup.

The final run reports `IPC-RESULT failures=0`: 129 `IPC-OK` checks, no
`IPC-FAIL`.  The regression suites also pass on the same image:

```
make test           BIOS 12/12, UEFI 12/12      build/test-bios.log, build/test-uefi.log
make test-linux     6/6 PASS (static/dynamic/PIE/high-mmap)  build/linux-abi.log
make test-threads   7/7 PASS (clone/futex/TLS/condvar)       build/linux-threads.log
tests/linux/ipc_test.py  129 OK / 0 FAIL                     build/linux-ipc.log
```

## Known gaps (do not overclaim)

* **Termios does not deliver signals.**  `dash`/`bash` can now be exec'd and
  runs pipelines through `ld.so`, but an interactive shell on a PTY still
  lacks `VINTR`/`VQUIT`/`VSUSP` signal generation, `TIOCSWINSZ` → SIGWINCH and
  terminal job control.  The PTY is proven with the raw device.
* **epoll/eventfd/timerfd are implemented in `linux.rs`** on top of this IPC
  layer (level-triggered epoll, bounded objects). `poll`/`ppoll` remain the
  general readiness path; there is no `select`, `signalfd` or inotify.
* Binding a filesystem path does **not** create a socket inode.  `bind` only
  registers the name; `stat()` on the path still reports `ENOENT` and
  `unlink()` does not remove the registration (the name is released when the
  listening socket's last fd closes).  Abstract names are the closest to
  protocol-transparent.
* `SCM_CREDENTIALS` is accepted on send and ignored; only the kernel-generated
  credentials on `SO_PASSCRED` receive are provided.  `SCM_RIGHTS` outside
  `SOL_SOCKET` is ignored.
* The received control buffer is capped at 256 bytes and 8 fds per message.
  Rights are not delivered if the caller's `msg_control` is too small: the
  descriptors are closed and `MSG_CTRUNC` is set, as Linux does.
* Stream/datagram queues are bounded at 64 KiB / 64 segments / 8 descriptors.
  `SO_SNDBUF`/`SO_RCVBUF` are accepted but do not resize them.  There is no
  `MSG_PEEK`, `MSG_OOB`, `MSG_WAITALL`, `SO_REUSEADDR`/`SO_REUSEPORT`, no
  `AF_UNIX` autobind, no `SCM_SECURITY`.
* memfd limits: 16 MiB per object and 16 live objects.  `mmap` beyond the
  memfd size returns `ENOMEM` instead of succeeding and faulting with SIGBUS
  beyond EOF, even though private anonymous memory is demand-paged; the memfd
  range check is enforced at map time.  `F_SEAL_FUTURE_WRITE` is stored but
  not separately enforced.
* `MAP_SHARED` regular-file writeback is read-modify-write of the whole file
  through the VFS and is skipped for files above 2 MiB; `munmap` is still a
  no-op, so pages are released only at address-space teardown.  The file page
  cache holds at most 64 pages for the boot.  Mixing `write(2)`/`truncate`
  with an already-established shared mapping is not coherent (the mapping
  keeps the cached pages); map after writing, or use `msync`.  `msync` of a
  page beyond the original EOF extends the file with zeros.
* PTY limits: 8 PTYs, 4 KiB input/output queues, 1 KiB canonical line.  No
  `VMIN`/`VTIME` timers, no `IXON`/`IXOFF` flow control, no parity/baud
  emulation, no `TIOCSCTTY`/controlling terminals, no `/dev/tty`.  glibc
  `grantpt` succeeds because `fstat` reports `S_ISCHR` with the legacy
  `/dev/ptmx` rdev and `chmod` on `/dev/pts/N` is accepted; `unlockpt` is the
  real `TIOCSPTLCK` unlock, so the slave is only openable once unlocked.
* `poll` has no `POLLPRI` and no per-fd wait queue registration for a generic
  object; it rescans and sleeps on scheduler ticks.  The 60 s cap is a kernel
  safety policy, not Linux semantics.
* iovec processing is bounded (8 vectors, 64 KiB total) and copies through
  kernel buffers; there is no zero-copy/pipe-splice path and no recursion
  through nested iovecs.
* `fstat` reports `S_IFSOCK`, `S_IFIFO`, `S_IFCHR` (PTY, with the legacy
  `/dev/ptmx` rdev) and regular-file modes for the new fd kinds, so glibc's
  `grantpt` and type checks work.  `chmod`/`fchmodat` on `/dev/ptmx` and
  `/dev/pts/N` succeed as a no-op (they are not VFS inodes); `stat()` on those
  paths still fails.  `ttyname()`/`readlink(/proc/self/fd/N)` is not provided.
* `dup`/`dup2`/`dup3` share one `OpenFile` description, so regular-file and
  memfd offsets are shared across the duplicates as POSIX requires.  The
  underlying memfd pages and socket endpoint are shared too.
* Descriptor passing installs into the dynamic `FdTable`
  (`docs/FDTABLE.md`): 1024 soft / 65536 hard descriptors, allocated at the
  lowest free slot above 2.  The old 16-slot limit and the resulting
  `EMFILE` ceiling for `SCM_RIGHTS` are gone; `/proc/self/fd` is still absent.
* `sendmsg`/`recvmsg` cap user iovecs at 8 and 64 KiB; `recvmsg` rejects a
  larger iovec count with `EINVAL` before dequeuing a message.
* The native `int 0x80` ABI is unchanged: new fd kinds are Linux-only, and
  `/disk`, the initrd and `/tmp` keep using the existing file and pipe paths.

## Kernel budget

The `size(1)` text column (code plus rodata) is 741,516 bytes, `.bss` is
88,042 bytes, `__kernel_end = 0x217000` and `__stack_top = 0x297000`: about
1.42 MiB free below the 4 MiB limit this tree still uses.  The 16 fixed 4 KiB
pipe rings were moved from `.bss` to heap allocation on first use (saving
about 64 KiB of static BSS); Unix socket endpoints, memfds and PTYs are heap
objects with bounded tables.  No initrd asset was removed.
