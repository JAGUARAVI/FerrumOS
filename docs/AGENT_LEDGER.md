# Agent ledger

This tracks every subagent that returned a result, its evidence, its honest
gaps, and whether it is merged. Update it when a new report arrives. The
priority plan is [ROADMAP.md](ROADMAP.md).

Status: `merged` = in the main git tree and tested; `isolated` = tested in a
subagent copy but not merged; `running`; `design`; `superseded`.

| # | Workstream | Status | Evidence | Main gaps / follow-up |
|---|---|---|---|---|
| A1 | Absolute input + browser regression | merged | 28/28 browser checks; cursor landed at 122,277 via virtio-tablet QMP; PS/2 fallback | QMP `input-send-event` required; test retries under slow TCG |
| A2 | Linux high mmap | merged | 64 MiB anon + 2 MiB file map above 4 GiB; 6/6 Linux ABI | Eager pages; no demand paging/munmap release/MAP_SHARED |
| A3 | FerrumFS large files/image | merged | 384 MiB FS, 256 MiB file cap, 8 MiB reboot + hostfs sha256, 12/12 BIOS/UEFI | No journal/permissions/timestamps; large in-guest write is host-side |
| A4 | In-tree browser JS | merged | ES5 subset; `JS-OK 42353`; 760 KiB ELF; 28/28 browser | No event loop/closures/prototypes/external scripts |
| A5 | Desktop upgrade | merged | 55 GUI checks, 27 screenshots: taskbar, workspaces, resize, controls, launcher | Native desktop, not Wayland; no PTY/clipboard/Unicode |
| A6 | Linux pthreads | merged | `THREADS-OK 40000`, TLS/condvar/timedwait; 7/7 | Signals still stubs; futex bounded 64; no fork/exec |
| A7 | xHCI USB HID | merged | BIOS+UEFI: kb/mouse/tablet HID; inputtest 35 keys/5 mouse; no-USB boot | Root ports only; no hubs/hotplug/EHCI/UHCI/storage |
| A8 | NVMe | merged | info/selftest/read/write, 64-bit LBA, UEFI high-BAR; host verified | Shell-only, not VFS; one queue; no interrupts/hotplug |
| A9 | AHCI SATA | merged | identify/read/write, host LBA verification; 12/12 | Shell-only, not VFS; no NCQ/hotplug/ATAPI |
| A10 | QuickJS on Linux ABI | merged | ES2020 full probe, promises/typed array 16 MiB, 2.17 MiB static | Not browser-embedded; no Intl/HTTPS |
| A11 | Boa on Linux ABI | merged | ES2024 14 checks, 3.93 MiB static | Boa needs std; not no_std |
| A12 | Native Boa + DOM | merged | 3.05 MiB `/disk/bin/js` no ABI; M0–M3; `test-nativejs`/`test-dom` | M4 live page scripts partial (file DOM bridge); no Intl/Temporal/TLS |
| A13 | ABI vs native perf | merged | Linux open −45%, write1 −38%, read −27%, clock −37%; native SYS_OPEN bug fixed | Native still slower than Linux raw syscalls; A17 follows |
| A14 | VFS mount + FAT32 + block layer | **merged** | 18 mount tests; FAT32 rw/LFN; `/disk`+`/esp`+`/mnt/fs2`+`/mnt/fat`; AHCI/NVMe mount; fsck.vfat clean; GPT+backup and FAT32 rename added later | No journal/crash; ext2/exFAT unsupported; VFS names 64 bytes |
| A15 | FerrumFS2 design review | merged (design) | 35 findings; v2 design corrected | None; doc only |
| A16 | FFS2 host core | merged | mkfs/reader/fsck, CRC/B-tree/extents, 21 corruption checks | No kernel mount, write/COW/crash, snapshots, permissions |
| A17 | Native fast syscalls + vDSO | merged | vDSO getpid 17–58× cheaper; raw v2 ≈ Linux; `int 0x80` still 2.7–5.1× slower | ABI v2 wrappers; vDSO page layout; raw int cannot beat syscall |
| A18 | SMP/AP bring-up | **merged** | 16 MiB/A14/A30/A21/A31: xAPIC, INIT-SIPI-SIPI trampoline, per-CPU GDT/TSS/IDT/timer/IPIs, per-CPU scheduler, work stealing; `-smp 1/2/4` BIOS and `-smp 4` UEFI PASS; 12/12, Linux/threads/FS/FFS2/browser/Boa PASS | Ring-3 pinned CPU0; no x2APIC/IOAPIC/MSI/hotplug/load-balancing policy; cooperative kernel preemption; no SMP speedup claim |
| A19 | Memory >8 GiB | **merged, high map fixed** | 12 GiB tested, 4 GiB high pages, 64 GiB cap, 1 GiB pages; Linux PML4 now maps 1..64 GiB; ABI high-mmap PASS at 12 GiB; alloc_contig 256 MiB | 64 GiB untested; no NUMA/hotplug |
| A20 | Compressed initrd | merged | initrd 1.38 MiB→277 KiB; kernel 2.13→0.97 MiB; 12/12, browser/GUI | Raw initrd 16 MiB cap; harnesses reading v1 must decompress |
| A21 | fork/exec/signals/epoll | **merged** (`174a20b`) | fork/vfork deep copy, execve static/PIE/ld.so/#!, wait4/pgroups, dynamic-table fd inheritance/CLOEXEC, pipe2/dup/sendfile/SIGPIPE/O_APPEND, signals, epoll/eventfd/timerfd; process 8/8 PASS, real PIE dash pipelines/external PASS; ABI/fdtable/IPC/threads/FS/browser/Boa PASS | No COW/demand paging, tty job control/termios signal delivery, rusage/waitid; epoll level-triggered only; deterministic AT_RANDOM |
| A22 | Unix sockets/memfd/PTY | **merged via A30** | 129 IPC checks; SCM_RIGHTS; shared memfd; PTY/termios; poll readiness | No filesystem socket inode; PTY signal delivery still absent |
| A23 | Firefox Linux ABI + headless | **merged** (`64088c49`) | Real Mozilla Firefox 160.0.1 `firefox-bin --version` exits 0 on BIOS+UEFI; headless writes a real 1366x768 RGBA PNG (`/disk/ff.png`, 5763 bytes) for `about:blank`; Chromium IPC 17-iov/65,600-byte message fixed by raising the AF_UNIX iov/queue cap to 1 MiB and fd cap to 200; VMA/mprotect/proc/self/waitid/clone fixes; rebased onto permissions/evdev/locks/statfs/inotify; boot 12/12, Linux/IPC, threads, FS, FFS2 (17+53), evdev, USB, browser, Boa, DOM, SMP, verify PASS | `about:blank` only (white PNG); arbitrary page rendering/window/X11/Wayland/audio not claimed; glxtest child still times out; Mozilla launcher `firefox` at 0x200000 still fails, `firefox-bin` is the entry point; PCID untested under TCG |
| A24 | Process/file API v2 design | merged (design) | 2,500 lines: dynamic fdtable, spawn_ex, io_uring-like rings, page cache, Linux mapping | Found current fd bugs; implementation A25 |
| A25 | Dynamic fd table | **merged via A30** | 1024/65536, shared OpenFile, dup/close_range/CLOEXEC, 200 fds; fork/exec inheritance added by A21 | No quotas/OOM-kill policy |
| A26 | Kernel relocation >16 MiB | merged | kernel @0x1000000, 64 MiB bound; BIOS/UEFI 12/12, Linux/threads/browser/FS/nativeJS/DOM PASS | OVMF staging path exercised; direct claim path not observed; stale docs outside scope |
| A27 | FFS2 COW writes/crash | merged (host) | 17/17 write checks; 229 crash images old-or-new clean; refcounts, ring, ENOSPC/corruption; 69 MiB/s host write | No kernel/VFS integration; snapshots refused; no permissions; no full fsck repair |
| A28 | FFS2 metadata/snapshots | merged (host) | 11 new core tests; 21/21 host suite; permissions/ACLs/quotas/xattrs/snapshot/refcount codecs, zero-write read fixture | No persistent metadata trees in mkfs/reader/fsck, no write/COW/GC integration, no kernel/VFS/syscalls |
| A29 | Merge A14 VFS/FAT32 | merged | A14 stack cherry-picked onto 16 MiB main; 12/12 BIOS/UEFI, FS/mount/AHCI/NVMe, Linux, threads, browser, nativeJS/DOM all PASS | No remaining merge blocker |
| A30 | Merge A22 IPC + A25 fdtable | **merged** | 1024/65536 refcounted fd table, 7/7 fdtable + 129 IPC checks; AF_UNIX/SCM_RIGHTS/memfd/PTY/poll; BIOS/UEFI/FS/threads/browser/Boa PASS | No fork/exec/wait4/signals/epoll; PTY raw, no interactive dash |
| A31 | Security review remediation | **merged** | Rebased K-01..K-17 + U-01/U-11..U-15 onto 16 MiB/A14/A30; security PoCs PASS, 12/12 BIOS/UEFI, Linux/fdtable/IPC/threads/FS/net/browser/Boa PASS | K-08 quotas, K-18, K-21, U-02.. and residual TCP hardening remain (K-10 fixed in L15) |
| A32 | Kernel FFS2 read-only mount | **merged** | ATA/partitioned/AHCI/NVMe mounts; inline/multi-block/subdir/sparse reads match host; EROFS writes; malformed images rejected; boot disk unchanged | No kernel write/COW/snapshot/permissions/fsck/mmap; VFS 64-byte names; not auto-mounted |
| A33 | Lazy FPU + PCID | **merged** (`ba2739cd`) | Rebased onto A18/A21/A26/A30/A31/A32/A34/A36: lazy `#NM`/`CR0.TS`, per-PML4 PCID/INVPCID with PGE fallback, per-CPU PCIDE/TLB shootdown, fork/exec FPU handling; integer switch **2.65× paired / 4.39× med-of-min**, x87 neutral; 12/12 BIOS+UEFI, Linux/process/dash/threads/FS/FFS2/USB/browser/Boa, SMP 1/2/4 + UEFI PASS | PCID untestable under TCG (no claim); test-dom flake not reproduced on this base |
| A34 | Console glyph cache/blit | **merged** | 86× print 16 KiB, 250× 1000 lines, 201× scroll; scroll smear fixed (0/6144 mismatched cells); 12/12, browser PASS | `clear` no stable TCG win; text shadow <=256x96 cells |
| A36 | Huge-page heap | **merged** | 2 MiB-aligned 4/64 MiB allocations, 256 MiB contig cap, 64-entry tracker; fragmentation/fallback/ENOMEM PASS; 12/12/FS/Linux/threads | TCG shows no bandwidth win; 64 MiB copy host-stall dominated; 4 KiB fallback kept |
| A37 | FFS2 kernel read-write M1 + snapshots M2 | **merged** (`fd9051e1`) | `kernel/src/ffs2_rw`: COW commit (data/metadata/superblock barriers), write/offset/truncate/create/mkdir/rename/unlink/rmdir, strict rw mount cross-checks; `tests/fs/ffs2_rw_test.py` 16/16 PASS incl. 5-stage power-cut matrix; host fsck/read/ffs2-write after every scenario. Snapshots M2: persistent tree-8 records with labels/CRC, `ffs2snap create|list|delete`, read-only `mount ffs2 ata1s@name /mnt/snap ro`, generation pinning through COW, atomic create/delete crash matrix, host `fsck.ffs2`/`ffs2-read --snapshot`; `tests/fs/ffs2_snapshot_test.py` **53/53 PASS**; rebased onto AF_INET/K-10, boot 12/12 BIOS+UEFI, Linux ABI/K-10/AF_INET/threads PASS | No rollback, writable snapshots/clones, reflink, parent chains, resumable delete, permissions/ACLs/quotas, hard links/symlinks, fallocate, mmap/page cache or kernel fsck repair; VFS 64-byte names / u32 offsets |
| L22 | AF_UNIX credential propagation | Endpoint/sender uid+gid captured at creation/message time; `SO_PEERCRED` and `SCM_CREDENTIALS` return them; non-root perm probe checks 1234/5678; IPC P2P/dgram/passcred assertions extended; `make test-linux` PASS | Sender-supplied SCM_CREDENTIALS overrides are still ignored; no `SO_PEERSEC`/pidfd |
| L23 | AF_INET server sockets | **merged** (`9406e597`) | TCP `bind`/`listen`/`accept`/`accept4` with bounded backlog and SYN-ACK/ACK child handshake, exact child demux, `EADDRINUSE`, ephemeral skip; UDP `bind`/recv/sendto; Linux `SO_ACCEPTCONN`, nonblocking EAGAIN, poll/select readiness, shutdown; guest loopback and QEMU hostfwd/curl tested. `make test-tcp-server` **PASS** (6 host connections, 200/404/keep-alive), boot 12/12, Linux ABI/IPC, client sockets PASS | 16 sockets, backlog 4, IPv4 only, no SYN cookies/TIME_WAIT/window scaling/SACK, no SO_REUSEPORT groups, blocking accept bounded 60 s, polled e1000, TCG-only |
| L24 | Symlinks + hard links | **merged** (`38b9da1a`) | VFS component resolver with relative/absolute/`..` links, ELOOP, `O_NOFOLLOW`/`AT_SYMLINK_NOFOLLOW`; Linux `symlink`/`readlink`/`link`/`*at`/`statx`; FerrumFS1 regular-file payload + existing inode link count, FFS2 inline/extent targets + COW nlink, memfs shared inodes, FAT32 `EOPNOTSUPP`; native shell `ln`/`readlink`/`ls -l`; `link_probe` and `links_test` PASS, boot 12/12, Linux ABI/IPC, FS, FFS2 (17+53), evdev PASS | FerrumFS1 links are not crash-atomic (no journal); paths/targets 512 bytes; `open(O_CREAT)` through dangling link is `ENOENT`; no `AT_EMPTY_PATH`/`O_PATH`/`openat2`/`RENAME_EXCHANGE`; FAT32 has no links; hostfs cannot read link payloads |
| P1 | POSIX PTY controlling terminal + job control | **merged** (`0b173f64`) | `Task.session`/stop/continue state; `setsid`/`getsid`, controlling PTY acquisition (`O_NOCTTY`/`TIOCSCTTY`/`TIOCNOTTY`), `/dev/tty`; foreground pgrp `TIOCGPGRP`/`TIOCSPGRP`; `ISIG` INTR/QUIT/SUSP, background SIGTTIN/TOSTOP SIGTTOU; real SIGSTOP/SIGTSTP/SIGCONT with `wait4(WUNTRACED|WCONTINUED)`/`waitid`; `TIOCSWINSZ` SIGWINCH; master close SIGHUP/slave EIO; `make test-ptyjob` and `make test-dash-job` PASS (dash `-i`, `jobs`, `kill %1`), boot 12/12 BIOS+UEFI, Linux ABI/IPC PASS | Linux-ABI only; native `int 0x80` still lacks controlling-terminal/termios/ioctl/signal-action exposure, so the native Rust shell cannot use it yet. No TIOCPKT/TIOCGSID/TIOCGPTPEER/TIOCSTI, orphaned-pgrp EIO rule, IXON/IXOFF, console ctty, or per-task multiple terminals. |
| K-22 | IOAPIC + NVMe MSI/MSI-X | **merged** (`64dc92d1`) | MADT IOAPIC/GSI overrides, masked init, ISA IRQ1/4/12 routes, single LAPIC EOI; PCI MSI/MSI-X capability walk and NVMe completion vector with hlt wait + bounded polling fallback (`nvme irq on/off`); `irq` diagnostics/self-IPI/reset; `make test-irq` PASS BIOS+UEFI, `nvme_test --lba64` PASS, boot 12/12, Linux ABI/IPC, security K-01..K-04, SMP 4 BIOS/UEFI, verify 20/20 | QEMU TCG only, no physical IRQ routing validation; x2APIC/IOMMU interrupt remapping absent; one vector/queue, no steering/coalescing; AHCI/xHCI still polled; AHCI has no MSI; firmware MTRRs must mark IOAPIC/LAPIC uncached |
| A44 | DRM/KMS virtio-gpu M1 | **merged** (`5e13e1c6`) | Virtio-gpu 1.0 `/dev/dri/card0`, control queue, GETRESOURCES/GETCONNECTOR/GETCRTC/GETENCODER, CREATE/MAP/DESTROY_DUMB, SETCRTC/DIRTYFB/synchronous PAGE_FLIP; QMP screenshot 1280x800 quadrants verified; VBE fallback with card0 ENOENT; `make test-drm` PASS plus boot/Linux/evdev/FS/FFS2/USB/browser/JS/SMP/verify on the rebased source | No GBM/EGL/GLES/Vulkan, Wayland/libinput/libxkbcommon/X11/GTK, DRM master/auth, hotplug or physical-GPU claim; M1 in isolated tree |
| A43 | devtmpfs + evdev | **merged** (`2114fb5e`) | `d514d713` rebased to `2114fb5e`: `/dev` synthetic devtmpfs (`null/zero/full/random/urandom/tty/console/ptmx/pts`), `/dev/input/event0..5` PS/2 + virtio + USB HID, EVIOCG* ioctls, per-open sequence cursors, poll/FIONREAD/EAGAIN; `make test-evdev` PASS both virtio-tablet and xHCI boots; PML4 supervisor MMIO window fix for Linux tasks; rebased onto permissions/inotify/cwd/locks/4Kn; boot 12/12 BIOS+UEFI, Linux ABI/IPC, FS `MOUNTTEST 18/18`, FFS2 RW 17/17 + snapshots 53/53, USB storage, browser, Boa, DOM, SMP 1/2/4+UEFI 4 and `make verify` 20/20 PASS | No udev/netlink hotplug, libinput, DRM, GTK; `/dev/tty` ENXIO (no controlling terminal); fixed 0666 modes; USB devices aggregated per class |
| A42 | Credentials + VFS permissions (K-18 M1) | **merged** | Per-task uid/euid/suid/fsuid, gid/egid/sgid/fsgid, 16 groups, umask; Linux get/set*id/groups/umask/chmod/chown syscalls; VFS mode/uid/gid with X on path components, R/W on open, X on exec, W+X on parents, owner/root chmod/chown, sticky `/tmp`, root R/W bypass but execute-bit check; FerrumFS1 uid/gid in inode `0x4c`/`0x50` (old images = root), FFS2 mode/uid/gid via COW, FAT32 no persistence. Rebased onto inotify/cwd/locks/statfs/4Kn: `test-linux` `PERM-OK` PASS, boot 12/12 BIOS+UEFI, FS PASS, FFS2 RW **17/17**, snapshots **53/53** | No capabilities/ACLs/xattrs/quotas/login/user DB; `access` uses effective creds for both forms; FAT32 metadata not persisted; memfs/initrd volatile; `SO_PEERCRED`/`SCM_CREDENTIALS` now carry real uid/gid (L22); setgroups cap 16; no setfsuid/setfsgid syscalls; `test-security` second crash PoC does not return to shell on pristine base |
| A41 | Pipe wait queues (O5) | **merged** (`9f1baac0`) | Bounded 8+8 per-pipe reader/writer wait queues, no lost-wakeup registration under `PIPE_LOCK`, wait on data/space/EOF/EPIPE, teardown wake; `pipewait legacy\|waitq` A/B switch. Same boot/binary: 1-byte ping-pong median **174 us vs 2004 us (11.5x)**, 4 MiB stream **8.58 vs 1.95 MiB/s (4.4x)**, slowest waitq run 2.7x legacy; `make test-pipe` gate PASS; boot 12/12, Linux/IPC/threads/FS/FFS2/USB/browser/Boa/net/SMP/verify PASS | poll/select/epoll still tick-poll; PTY/AF_UNIX timed loops; 8-waiter bound; 60 s deadline returns EAGAIN; a pre-existing Linux-task-on-`-smp 4` crash (`memcpy`, `cr2=0x328`) reproduced on the unmodified base 2/3 times and is still open |
| A40 | 4Kn logical sectors | **merged** (`f2275072`) | Block layer 512/4096-byte logical sectors; NVMe/AHCI 4Kn DMA; MBR/GPT parsed in device LBAs with backup recovery; FAT32 4K BPB mount/read/write; FFS2 one 4K block per 4Kn LBA; FerrumFS1 refused on non-512 media; USB BOT 4Kn rejected. `tests/fs/4kn_test.py` **5/5 PASS** (`make test-4kn`), host `fsck.vfat`/`fsck.ffs2` clean; boot 12/12 BIOS+UEFI, FS/FFS2 (RW+53 snapshots) PASS | QEMU 8.2 cannot instantiate `ide-hd,logical_block_size=4096` (AHCI path compiled but not machine-tested); no 4Kn USB/boot/optical; 1/2 KiB sectors refused |
| A38 | USB storage + hubs | **merged** (`66c4ccda`) | BOT/SCSI `usb0` (FAT32/GPT/FerrumFS/FFS2 ro, 4Kn rejection, 2.25 TiB READ(16)); USB 2.0 hub descriptors, nested HID/storage behind hubs, xHCI TT route strings, PIT hotplug add/remove, EBUSY/OFFLINE mounted removal; `make test-usb-hub`/`test-usb-storage` PASS; boot/FS/FFS2 RW/Linux/threads/browser/Boa PASS | Polled; USB 1.1 full-speed hub only in QEMU; no SuperSpeed hubs, isochronous, UAS, multi-LUN, MSI; mounted physical unplug stays OFFLINE until reboot; QEMU-only |
| A39 | USB hubs + hotplug | superseded by A38 | The A39 scope (USB 2.0 hub class/route strings/TT fields, HID+storage behind hubs, hotplug, EBUSY/OFFLINE) landed in A38 (`66c4ccda`); `make test-usb-hub` and `make test-usb-storage` PASS. | Same A38 gaps: polled, no SuperSpeed/UAS/multi-LUN/MSI; QEMU-only |
| S1 | Independent security review | merged (doc/tasks) | 1272-line review; K-01 arbitrary physical RW PoC, K-02 lock-up PoC | **Do not expose untrusted code** until fixed; see ROADMAP P0.7 |

## Local milestones (main tree)

These were implemented and tested directly in main; they are not subagent
reports but are part of the verified baseline.

| # | Work | Evidence |
|---|---|---|
| L1 | Linux PML4 high identity map | `build_low_pml4` maps 1..64 GiB; `tests/linux/abi_test.py` at 12 GiB passes high anon/file mmap |
| L2 | DHCP + static/ARP + port reuse | `dhcp` DISCOVER/OFFER/REQUEST/ACK, `net set`, `net arp [flush]`; ephemeral ports advance 49152..65535; 3 consecutive `tests/net/net_test.py` PASS |
| L3 | GPT + backup recovery | protective MBR, primary/backup header+entry CRC, type-GUID map; `tests/fs/gpt_test.py` mounts FAT32 via GPT, recovers torn primary, rejects both-corrupt |
| L4 | VFS/FFS1/FAT32/memfs rename | `mv` + `SYS_RENAME` (42); LFN grow/shrink, cross-directory, directory `..`, replacement; `tests/fs/fat_rename_test.py`, `rename_test.py` PASS |
| L5 | Wall-clock time | CMOS RTC cached with PIT advance; Linux `CLOCK_REALTIME`/`gettimeofday`/`time`/`nanosleep`; glibc `time_probe` PASS (post-2020, monotonic distinct) |
| L6 | Linux path/dir/resource syscalls | `getdents64`, `mkdirat`/`unlinkat`/`renameat`/`renameat2`/`faccessat`, `prctl`, `getrusage`, `sysinfo`; glibc `at_probe` PASS (DIR/AT/PRCTL/RUSAGE/SYSINFO) |
| L7 | SNTP wall-clock sync | `ntp host[:port]`, mode-3 request/mode-4 reply, `rtc::set_unix`; `tests/net/ntp_test.py` fixes date to 2026-07-01 and checks `date` |
| L8 | statx/getcpu/membarrier/affinity | Linux `statx`, `getcpu`, `membarrier(QUERY)`, `sched_setaffinity`; glibc `statx_probe` PASS (`size=785456 mode=100644 mask=7ff`) |
| L9 | Desktop filesystem UX | `touch`/`mv`/`mkdir`/`rm` in the GUI terminal; Files `/etc` preview; `user/gui/test_gui.py` **PASS**. Files `r` rename code exists via `SYS_RENAME`, but its interactive GUI regression is not retained; native/Linux rename tests cover the VFS path. |
| L10 | Native clipboard | `SYS_CLIPBOARD_SET`/`GET` (43/44), bounded 4 KiB, terminal `copy`/`paste`, apitest round-trip/oversize check |
| L11 | DHCP lease/renew | Lease/server options parsed, `net` remaining lease, `dhcp renew` REQUEST/ACK; `tests/net/net_test.py` PASS |
| L12 | Linux select/pselect6 | fd_set readiness over pipes/PTYs, zero timeout, EBADF invalid fd; glibc `select_probe` PASS |
| L13 | Linux AF_INET sockets | TCP/UDP client sockets over native e1000, connect/send/recv/read/write/shutdown/sockname/options, poll/select readiness drains NIC; glibc `socket_poll_probe` against host HTTP PASS (`POLLOUT/POLLIN/SELECT`) |
| L14 | glibc resolver config | `/etc/hosts`, `/etc/resolv.conf`, `/etc/nsswitch.conf`; glibc `getaddrinfo` PASS for localhost (127.0.0.1) and example.com DNS (172.66.147.243) |
| L15 | K-10 node generations + unlink-open | generation-tagged VFS nodes pinned by `OpenFile`, `ESTALE` on stale access, POSIX deferred teardown; `unlink_open_probe` PASS; boot 12/12 BIOS+UEFI, FS/threads/socket poll/Linux ABI PASS |
| L16 | FFS2 snapshots M2 merge | `ccd6cb97` rebased to `fd9051e1`; 53/53 snapshot checks, boot 12/12 BIOS+UEFI, Linux ABI/K-10/AF_INET/threads PASS |
| L17 | K-20 kernel CSPRNG | ChaCha20 `kernel/src/random.rs`, RDRAND/TSC seed, 1 MiB reseed; `getrandom`/`SYS_RANDOM`/`AT_RANDOM`/network entropy; `random_probe` PASS (64 KiB balance/coverage, 1 MiB, fork divergence) |
| L21 | Linux inotify | Bounded 8-instance/64-watch/32-event inotify core, VFS CREATE/MODIFY/DELETE/MOVED_FROM/MOVED_TO/IGNORED hooks (file and parent directory), `inotify_init1`/`add_watch`/`rm_watch` 253/254/255/294, poll/read readiness; `inotify_probe` PASS (dir events, file watch, IN_IGNORED, EINVAL/ENOENT); full Linux ABI and boot 12/12 PASS | No recursive watches, IN_OPEN/IN_ACCESS/IN_CLOSE_* yet, 32-event ring drops to IN_Q_OVERFLOW, no fanotify |
| L20 | Linux cwd + relative paths | Per-task VFS cwd/generation, `chdir`/`fchdir`, correct raw `getcwd` length, relative resolution for `openat`/`*at` dirfds and legacy syscalls, legacy mkdir/rmdir/rename 82–84; `cwd_probe` PASS (abs/rel/dotdot/openat/fchdir/ERANGE/ENOENT); boot 12/12 BIOS+UEFI | Deep paths >16 VFS components are rejected/misresolved; CLONE_FS cwd sharing is per-task; no deleted-cwd semantics beyond node generation |
| L19 | POSIX file locks | `fcntl` F_SETLK/F_SETLKW/F_GETLK byte ranges with same-owner split/merge, `flock` SH/EX/NB/UN per open description, close/exit release; `lock_probe` PASS (conflict, disjoint range, F_GETLK pid, close release, flock conflict); boot 12/12 BIOS+UEFI | No OFD locks (`F_OFD_*`), lease/deadlock detection; blocking wait is a 2 ms retry loop |
| L18 | Linux statfs/fsync + native df/sync | `statfs`/`fstatfs` (tmpfs 0x01021994, FerrumFS1 0x4645524d, FAT32 0x4d44, FFS2 0x46465332), `fsync`/`fdatasync`/`sync`/`syncfs`; `statfs_probe` PASS; shell `df` reports root+`/disk` and `sync` flushes 2 filesystems |

## Cross-cutting findings from reports

- **Kernel size:** A20 solved the immediate 4 MiB pressure (1.16 MiB free).
  A14/A22/A25/A26 each add code; merge with `nm` checks. The permanent fix is
  A26 relocation.
- **Fd model:** A24 found `write`/`fstat` still capping at 8, `close_task_fds`
  leaking 8–15, `dup` copying offsets, and thread-leader fd closure. A25 fixes
  the model; A21/A22 must be rebased onto it.
- **Linux high memory:** A19’s Linux PML4 maps only 0–8 GiB. A17/A14/A22 must
  not trigger high allocations for Linux tasks until this is fixed.
- **Filesystem:** A14 removes the kernel-mount blocker for FFS2. A27/A28 are
  host-only and can merge independently; kernel FFS2 needs A14 + A16 core.
- **Performance claims:** A13/A17 are TCG guest cycles, not silicon. Only
  within-boot ratios and matched workloads count.
- **Linux tasks on APs:** the O5 `-smp 4` benchmark boot exposed a pre-existing
  crash in Linux tasks (`static glibc memcpy`, `cr2=0x328`), reproduced 2/3
  times on unmodified `4dbd38e` as well. Linux tasks are BSP-pinned; this is a
  real SMP/Linux-ABI gap, not a pipe regression.
- **Firefox:** no run yet. A23 is the real test; A21/A22 are prerequisites.
- **Wayland:** A22’s Unix/memfd/PTY is the foundation; DRM/evdev/EGL/GTK and
  a compositor are still missing.

## Merge queue (next)

1. A14 (mount/FAT32/block) — user-visible FS maturity.
2. A22 (IPC/PTY) — adapt to A25 fd table during/after.
3. A25 (dynamic fd table) — then A21/A22 rebase.
4. A26 (kernel relocation) — reconcile VMM/PML4/loaders.
5. A27/A28 (FFS2 host write/permissions/snapshots) as they return.
6. A21/A23/A18 as they return.
