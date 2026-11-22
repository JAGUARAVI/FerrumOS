# Native IPC and device ABI (AF_UNIX, SCM_RIGHTS, memfd, DRM/evdev/PTY)

Status: **implemented and tested on BIOS and UEFI** by
`make test-nativeabi`.  This is the native ABI (`Task.abi == 0`, `int 0x80`
or the native branch of the shared `syscall` entry), not the Linux ABI.

The native Wayland compositor previously had to run as a Linux-ABI task
because `AF_UNIX`/`SCM_RIGHTS`, `memfd`, shared mappings and `/dev` ioctl/poll
were only reachable from `kernel/src/linux.rs`.  The work below removes that
dependency: the kernel reuses the existing `unix_socket`, `memfd`, `drm`,
`evdev`, `pty`, `devfs`, `pipe` and `fdtable` cores instead of adding a second
implementation.

## Syscall numbers

The native PTY/termios/job-control block owns 58..=67 (`ioctl`, `setsid`,
`getpgrp`, `getsid`, `sigaction`, `sigreturn`, `sigprocmask`,
`wait_status`, retired 66, `setpgid`).  **58 is the single native `ioctl`
syscall**: it serves PTY termios/winsize/job control, `EVIOC*` on evdev, the
bounded DRM set, console `TIOCGWINSZ` and `FIONREAD`.  The IPC/device block
therefore starts at 68 and has no separate ioctl number.  Terminal layouts
and signal semantics remain in `docs/NATIVE_TERMINAL.md`.

| nr | name | args (`rdi`, `rsi`, `rdx`, `r10`, `r8`) | returns |
|---:|------|------------------------------------------|---------|
| 68 | socketpair | domain (1=AF_UNIX), type, proto (0), `[i32;2]*` | 0 / -errno |
| 69 | bind | fd, `sockaddr_un*`, len | 0 / -errno |
| 70 | listen | fd, backlog | 0 / -errno |
| 71 | accept | fd, addr (0=ignore), lenptr (0=ignore) | new fd / -errno |
| 72 | sendmsg | fd, `msghdr*`, flags (`MSG_DONTWAIT`) | bytes / -errno |
| 73 | recvmsg | fd, `msghdr*`, flags (`MSG_DONTWAIT`,`MSG_CMSG_CLOEXEC`) | bytes / -errno |
| 74 | memfd_create | name, name_len, flags | fd / -errno |
| 75 | mmap_fd | fd, len, prot, flags, offset | user VA / -errno |
| 76 | poll | `pollfd*`, nfds (max 1024), timeout_ms | ready count / -errno |

`int 0x80` supplies five argument registers (`rdi`,`rsi`,`rdx`,`r10`,`r8`);
every syscall above fits.  The native `syscall` entry accepts the same
argument order.  `SYS_MMAP_FD` is a separate call rather than an extension of
`SYS_MMAP` (23, `len,prot`) so existing anonymous callers keep their ABI.

`SYS_SOCKET` (33) also accepts `domain=1` (AF_UNIX) with
`SOCK_STREAM=1`, `SOCK_DGRAM=2` or `SOCK_SEQPACKET=5`, optionally ORed with
the Linux-valued `SOCK_NONBLOCK=0o4000` / `SOCK_CLOEXEC=0o2000000`.
`SYS_CONNECT` (34) dispatches on the descriptor kind: AF_INET stays on the
e1000 path, AF_UNIX uses `unix_socket::connect`.

Errnos are the native table in `docs/SYSCALL_ABI.md` (`-1 EINVAL`,
`-2 ENOMEM`, `-3 ENOENT`, `-4 EBADF`, `-5 EFAULT`, `-6 EAGAIN`,
`-13 EACCES`, `-19 ENODEV`).  The shared unix/memfd/pty/devfs/drm cores return
Linux-numbered errors internally; `syscall::native_err()` translates them at
the native boundary.  Driver-specific failures (for example a bad DRM ioctl)
therefore do not leak Linux errno numbers into the native ABI.

## Wire structures

All structures are little-endian x86_64, packed by the ABI, and line up with
the Linux definitions where that costs nothing.

```c
struct sockaddr_un {           // 110 bytes
    u16 sun_family;            // 1 = AF_UNIX
    u8  sun_path[108];         // abstract: leading NUL + name bytes
};

struct iovec {                 // 16 bytes
    u64 base;
    u64 len;
};

struct msghdr {                // 56 bytes (same layout as Linux x86_64)
    u64 name;                  // sockaddr_un* or 0
    u32 namelen;
    u32 _pad;
    u64 iov;                   // iovec*
    u64 iovlen;                // max 64
    u64 control;
    u64 controllen;            // max 1024
    u32 flags;                 // msg_flags out for recvmsg
    u32 _pad2;
};

struct cmsghdr {               // 16 bytes + data, 8-byte aligned
    u64 cmsg_len;
    i32 cmsg_level;            // SOL_SOCKET = 1
    i32 cmsg_type;             // SCM_RIGHTS = 1
    /* u32 fds[] follows */
};

struct pollfd {                // 8 bytes
    i32 fd;
    i16 events;                // POLLIN=1, POLLOUT=4
    i16 revents;               // POLLERR=8, POLLHUP=0x10, POLLNVAL=0x20
};

struct drm_version {           // 64 bytes
    i32 major, minor, patchlevel;
    u64 name_len;  u8 *name;
    u64 date_len;  u8 *date;
    u64 desc_len;  u8 *desc;
};

struct drm_get_cap {           // 16 bytes
    u64 capability;
    u64 value;
};

struct input_event {           // 24 bytes
    i64 sec, usec;
    u16 type, code;
    i32 value;
};
```

`memfd_create` flags: `MFD_CLOEXEC=1`, `MFD_ALLOW_SEALING=2`; other bits are
`EINVAL`.  Sealing still uses the existing `memfd` implementation
(`F_SEAL_*`), not a new inode type.

`mmap_fd` flags: exactly one of `MAP_SHARED=1` / `MAP_PRIVATE=2`; prot bits
are `PROT_READ=1`, `PROT_WRITE=2`, `PROT_EXEC=4`.  Mappings are allocated from
the existing native upward arena (`USER_MMAP_BASE .. USER_VDSO_BASE`), not
from the Linux downward arena.

## Capability matrix

| capability | native ABI | mechanism |
|------------|-----------|-----------|
| AF_UNIX stream/dgram/seqpacket socket | yes | `unix_socket::create/pair` |
| `socketpair` | yes | nr 68 |
| `bind`/`connect`/`listen`/`accept` | yes | nrs 69–71, abstract and pathname names |
| `send`/`recv` (no ancillary) | yes | existing 35/36 now dispatch on fd kind; `read` discards received fds like Linux |
| `sendmsg`/`recvmsg` + `SCM_RIGHTS` | yes | nrs 72/73, up to 200 fds per message |
| `SCM_CREDENTIALS` | ignored | not produced by the native path |
| `poll` on pipe/socket/memfd/evdev/DRM/PTY | yes | nr 76, real readiness, capped at 60 s |
| `memfd_create` | yes | nr 74, existing `memfd` object |
| `ftruncate`/`fstat`/`lseek`/`read`/`write` on memfd | yes | existing 45–47 plus the fd-kind arms |
| `mmap(MAP_SHARED)` of memfd | yes | nr 75, `memfd::page_for` + `vmm::SHARED` |
| `mmap(MAP_PRIVATE)` of memfd/regular file | yes | eager private copy |
| `mmap(MAP_SHARED)` of a regular file | yes (shared cache; not a probe case) | existing file page cache (`memfd::file_page`) |
| `munmap` | yes | nr 24; shared leaves are unmapped but not freed |
| open `/dev/dri/card0` | yes | `FD_DEV`, DRM core |
| DRM_IOCTL_VERSION / GET_CAP / GETRESOURCES (bounded set) | yes | ioctl 58 → `drm::ioctl_dev` |
| open `/dev/input/event0..5` | yes | `FD_DEV`; evdev `EVIOC*` |
| `read` evdev returns `input_event[]` | yes | `devfs::read` → `evdev::read_events` |
| open `/dev/ptmx`, `/dev/pts/N` | yes | `FD_PTY_MASTER` / `FD_PTY_SLAVE` |
| PTY read/write/poll and `TCGETS`/`TIOCGWINSZ`/`TIOCGPTN`/`TIOCSPTLCK` | yes | `pty` core |
| native DRM dumb-buffer `mmap` | yes (code path; probe covers VERSION/GET_CAP only) | `mmap_fd` with a DRM fd and the `MAP_DUMB` offset token |

## Device open and read/poll/ioctl behaviour

* `SYS_OPEN` resolves real devtmpfs nodes and installs `FD_DEV` with the
  devfs table id.  It no longer returns `ENODEV` for every device.  Evdev
  descriptions start at the current sequence, so a new open sees only later
  events.  A PTY path is allocator-backed: `/dev/ptmx` creates a master,
  `/dev/pts/N` opens an existing unlocked slave.  A native task has no
  controlling terminal, so `/dev/tty` returns `ENODEV`.
* `SYS_READ` on `FD_DEV` executes the same `devfs::read` contract as the
  Linux ABI: zero/full/random/console/evdev, 24-byte evdev records, bounded
  blocking with a 60 s ceiling.  DRM read returns `EINVAL` (the DRM core is an
  ioctl/mmap interface, matching the Linux path).
* `SYS_IOCTL` (58) calls the same `devfs::ioctl` handler for both ABIs.  The
  `EVIOC*` handler now lives in `kernel/src/evdev.rs`; `drm::ioctl_dev` was
  already shared.  Supported DRM commands are exactly the bounded set in
  `kernel/src/drm.rs`: VERSION, GET_CAP, MODE_GETRESOURCES/GETCRTC/SETCRTC/
  GETENCODER/GETCONNECTOR/PAGE_FLIP/DIRTYFB/CREATE_DUMB/MAP_DUMB/DESTROY_DUMB.
* `SYS_POLL` reads the 8-byte `pollfd` array, asks
  `fdtable::open_readiness` (the same helper the Linux `poll`/`select` path
  now calls for common kinds), writes `revents` for every entry and sleeps
  with `sched::sleep_ms(2)` between scans.  A timeout, including the `-1`
  "infinite" form, is capped at 60 s so a lost wakeup cannot hang the only
  CPU.
* `SYS_FSTAT` reports memfds as kind 0 and devices/PTYs as kind 2 with size 0.
  `SYS_FTRUNCATE`/`SYS_LSEEK` handle memfds; pipes/sockets still `ESPIPE`.

## Shared mapping lifetime

`mmap_fd(MAP_SHARED)` maps the memfd's physical pages with the software
`vmm::SHARED` PTE bit and registers the mapping through
`memfd::add_mapping`.  `SYS_MUNMAP` and native address-space teardown both
check that bit: they remove the PTE but never return the page to the PMM.
Teardown then calls `memfd::unmap_space(pml4)` and `drm::release_pml4(pml4)`
once, which drops the object-level mapping references; only after both the
last fd reference and the last mapping reference are gone does the memfd free
its pages.  A mapping that outlives its descriptor therefore stays valid, and
closing the descriptor after `munmap` cannot double-free.

Anonymous native `mmap` pages have no `SHARED` bit and are still freed by
`munmap`.  Regular-file `MAP_SHARED` uses the existing page cache; its pages
are boot-lifetime cache entries and are never freed by a process.

## Exact test commands

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make            # rebuild userland, initrd, kernel and both images
make test-nativeabi     # BIOS + UEFI, q35 + virtio-gpu + virtio-tablet
```

`tests/nativeabi/nativeabi_test.py` builds disposable FerrumFS images with
`/disk/bin/nativeabi`, boots both firmware paths, waits for
`NATIVEABI-WAIT-KEY`, injects one QMP key event, and requires every
`NATIVEABI-OK ...` marker, `NATIVEABI-RESULT PASS`, and
`run: pid N exited (0)`.

## Explicit non-claims

* No netlink, udev, devtmpfs hotplug policy, device permissions/groups,
  `SCM_CREDENTIALS` emission, `SO_PEERCRED`, or socket permission model
  beyond the existing `unix_socket` code.
* No Linux `AF_INET` changes beyond dispatching `SYS_CONNECT` by fd kind; the
  native network ABI remains TCP/UDP as documented, not POSIX sockets.
* No DRM master/authentication, render nodes, sync objects, fences, GEM
  handles or the full DRM ioctl surface; only the bounded commands in
  `kernel/src/drm.rs`.
* No dmabuf, GBM, EGL, Vulkan, hardware composing, page-flip events or
  multi-plane KMS.  `mmap_fd` on a DRM fd only maps the existing dumb buffer.
* No libinput/udev integration, device grab, isochronous endpoints, USB HID
  hotplug ioctl, or `SYN_DROPPED` synthesis.
* No PTY job control, `setsid`, `TIOCSCTTY`, `SIGWINCH`, `SIGTTIN`/`SIGTTOU`
  or terminal signal delivery from the native path.  `TIOCSPGRP`/`TIOCGPGRP`
  still require a Linux session.
* The ABI pieces above now carry a **native** build of the bounded
  `user/wayland/` `wl_shm`/xdg-shell core (`/bin/wayland-native`,
  `make test-wayland-native`): AF_UNIX + `SCM_RIGHTS`, memfd `mmap_fd`, DRM
  dumb buffer and evdev input all run through `int 0x80`/native `syscall`.
  That is still not Weston, Sway, Hyprland, GNOME, KDE, GTK or a libwayland
  toolkit host; see `docs/WAYLAND.md` for the exact scope and non-claims.
* No `fork`; a child process sees shared pages only through `mmap_fd` of the
  same memfd (fd passing through `SCM_RIGHTS` is the tested delivery path).
* No 6-argument native `int 0x80`; all added calls use at most five.
