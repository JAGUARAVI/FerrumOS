> **Historical design note:** current behavior is in `docs/LINUX_ABI.md`,
> `docs/SYSCALL_ABI.md` and the code. This file records the original design and
> may describe work that has since landed or changed.

# Linux ABI foundation: report and evidence

Date: 2026-11-21. This is the subagent report for the Linux ABI compatibility
foundation. This subagent modified no existing kernel file. During the run the
lead concurrently added `mod linux_abi;` to `kernel/src/main.rs`, applied the
8 GiB bitmap + 8 GiB `PDS` + 4..16 MiB reservation, and rebuilt the kernel. So
the module now compiles into the actual kernel, but no Linux task, loader or
handler is wired, and no Linux program has run on FerrumOS.

## 1. Delivered files

New files only:

```
kernel/src/linux_abi/mod.rs          module root; lead added `mod linux_abi;`
                                     during the run, so it now compiles into
                                     the real kernel (no handlers yet)
kernel/src/linux_abi/errno.rs        Linux errno enum + exact -errno conversion
kernel/src/linux_abi/numbers.rs      379-row x86_64 syscall table (Linux 6.13)
kernel/src/linux_abi/dispatcher.rs   LinuxSyscall, UserMemory, 137 signatures,
                                     pointer/length/fd validation, LinuxRegs
kernel/src/linux_abi/abi.rs          wire structs/constants: stat, statx,
                                     epoll_event, clone_args, rseq, sockets,
                                     mmap, futex, signals, rlimits
kernel/src/linux_abi/elf.rs          Linux ELF64 validation: ET_EXEC/ET_DYN,
                                     PT_LOAD congruence, PT_INTERP, PT_PHDR,
                                     GNU_STACK, AT_PHDR derivation
kernel/src/linux_abi/auxv.rs         AT_* keys, auxv builder, initial
                                     argc/argv/envp/auxv stack builder
kernel/src/linux_abi/layout.rs       4..16 MiB PML4 plan, bitmap/PDS math,
                                     stack/mmap/vDSO addresses, STAR/FMASK/
                                     FS-base contract
kernel/src/linux_abi/signal.rs       signal numbers, 32-byte kernel sigaction,
                                     masks/altstack, ucontext offsets
kernel/src/linux_abi/fd.rs           fd table model: dup/dup2/dup3, CLOEXEC,
                                     lowest-free, close_range
kernel/src/linux_abi/proc.rs         synthetic /proc, /sys, /dev policy

compat/hosttest.rs                   28 std tests (compiles the module by path)
compat/no_std_check.rs               compile-only x86_64-unknown-none check
compat/run-hosttest.sh               build/run tests
compat/check-no-std.sh               no_std target check
compat/linux_hello.S                 freestanding static Linux ELF at 0x400000
compat/linux_hello.ld                FILEHDR PHDRS so AT_PHDR is mapped
compat/build-fixture.sh              assemble/link/inspect/run on host
compat/kernel_layout_check.py        real nm-based 4 MiB budget projection
compat/firefox_deps.py               real Firefox ELF/dependency analyser
compat/collect_firefox_evidence.sh   host evidence reproduction
compat/syscall_names_reference.txt   Linux 6.13 syscall names for table test
compat/run-all.sh                    all host checks
compat/docs/LINUX_ABI_DESIGN.md       full ABI design
compat/docs/LOW_ADDRESS_LOADER.md    concrete 0x400000/PML4 plan and pitfalls
compat/docs/FIREFOX_FEASIBILITY.md   dependency/blocker/staging report
compat/docs/FOUNDATION_REPORT.md     this file
tests/linux/README.md                kernel-side integration gates
tests/linux/required-syscalls.txt    100-syscall host headless checklist
tests/linux/fixture-expected.txt     fixture facts/output
compat/artifacts/                    generated logs/JSON/evidence
```

No QEMU, VM, emulator or virtualization was used. The fixture was executed by
the **host Linux kernel** as a binary-validity check only.

## 2. Test output

### 2.1 Host unit tests

`compat/artifacts/hosttest.log`:

```
running 28 tests
test result: ok. 28 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;
finished in 0.18s
linux_abi host tests: 379 syscall numbers, 137 validated specs,
                      34 proc paths, 14 dev nodes
real fixture: 4856 bytes, entry=0x4000b0, load=[0x400000,0x401070),
              phdr=0x400040
real Firefox: firefox-bin 655016 bytes, 4 loads;
              libxul 189717568 bytes, span 181.6 MiB
```

The 28 tests cover: errno semantics and holes; full 379-row table sortedness
and exact match to Linux 6.13 `syscall_64.tbl` names; spec/table consistency;
unknown syscall -> `-ENOSYS`; pointer/length/fd validation; `mmap` hints and
`mprotect` unmapped ranges; user-range/canonical checks; ELF valid/invalid
cases; real fixture validation; real Firefox `firefox-bin`/`libxul.so`
validation with `LoadPolicy::LINUX_USER`; auxv keys; initial stack
argc/argv/envp/auxv/alignment/strings; bitmap/PDS arithmetic and 4 MiB
projection; PML4 index plan; STAR/FMASK; signal validation; fd table
dup/CLOEXEC/close_range; proc/sys/dev classification; ABI wire sizes.

### 2.2 `no_std` kernel-target compile

`compat/artifacts/no-std-check.log`:

```
== rustc --target x86_64-unknown-none ==
no_std compile: OK (compat/artifacts/liblinux_abi_check.rlib)
rustc 1.100.0 (0ef1bc386 2026-11-09)
```

### 2.3 Static Linux fixture

`compat/artifacts/fixture-build.log`:

```
ELF 64-bit LSB executable, x86-64, version 1 (SYSV), statically linked
Entry point address: 0x4000b0
LOAD off=0x000000 vaddr=0x0000000000400000 filesz=0x001070 memsz=0x001070 R E
LOAD off=0x001070 vaddr=0x0000000000000000 filesz=0x000000 memsz=0x000000 RW
no dynamic section: OK
FerrumOS linux ABI fixture: hello from a static Linux ELF at 0x400000
fixture: write/exit syscall path complete
host exit status: 0
```

The empty RW PT_LOAD is an `ld` artifact and is skipped by the validator. The
first load starts at file offset 0 and includes `FILEHDR PHDRS`, so
`AT_PHDR = 0x400040` is mapped. This is a valid Linux ELF, but the host run is
**not** evidence that FerrumOS can load it.

### 2.4 Kernel low-memory budget

`compat/artifacts/kernel-layout-check.log` from the final run, after the
lead's integration:

```
current __bss_end:            0x312000
current __stack_top:          0x392000
current fits below 4 MiB:     True
spare below 4 MiB:            440 KiB
PMM MAX_PHYS:                 8 GiB
BITMAP:                       256 KiB
vmm PDS:                      32 KiB (8 GiB identity map)
4..16 MiB reserved in pmm.rs: True
```

**This is the resolution of the low-memory blocker.** The tree had grown by
~700 KiB during the work (ATA/diskfs/network additions); the 16 GiB-only
projection crossed the 4 MiB boundary on consecutive builds (16–20 KiB over,
then 4 KiB spare). The lead chose the 8 GiB bitmap + 8 GiB `PDS` + 4..16 MiB
reservation, which fits with 440 KiB spare. This is no longer a blocker, but
it remains a hard invariant: re-run the checker after every kernel change and
consider adding a linker assert for `__kernel_end <= 0x400000`. The physical
low window is reserved; the virtual Linux-task PML4 is still missing.

## 3. Firefox evidence (host Linux, not FerrumOS)

* Firefox **160.0.1**, Mozilla Linux x86_64 tarball, 87 MiB archive, 331 MiB
  bundle; archive SHA-256
  `844d8a77aa4672a08ded949b6206f84d91bb82f6637c090fd58c3126e9d44119`.
* `firefox-bin`: PIE, `PT_INTERP=/lib64/ld-linux-x86-64.so.2`, 4 PT_LOADs,
  `GNU_STACK RW`, needs `GLIBC_2.17`, `GLIBCXX_3.4.19`, `CXXABI_1.3`.
* `libxul.so`: 189,717,568 bytes, 4 PT_LOADs, 181.6 MiB span, TLS 0x1678,
  49 direct `DT_NEEDED`, `GNU_RELRO`, `GNU_STACK RW`.
* `ldd libxul.so` closure: **90 libraries**, none missing on the Ubuntu 24.04
  host; system portion 47.5 MiB. Includes GTK3, GDK3, GLib/GIO, Pango, Cairo,
  gdk-pixbuf, ATK, D-Bus, X11/XCB, Wayland, XKB, fontconfig/freetype,
  harfbuzz, pixman, libstdc++/libgcc, NSS/NSPR (bundled), SQLite (bundled),
  ALSA, systemd/selinux/gcrypt.
* Host `firefox --version` works; host headless screenshot works
  (`1366x768` PNG). This is evidence about the Linux build, not FerrumOS.
* Host headless `strace -f -c`: 100 unique syscalls, including 4427 futex,
  2237 mmap, 1810 mprotect, 2167 poll, 1588 openat, 753 getrandom,
  574 recvmsg, 238 epoll_wait, 238 rename, 115 clone3, 11 clone, 6 execve,
  31 socket, 61 sendto, 279 statx. Full list:
  `tests/linux/required-syscalls.txt`.

## 4. What FerrumOS actually has / lacks

Has: single-core preemptive scheduler; ring-3 static ET_EXEC; 64 MiB native
user window; `int 0x80` native ABI 0..38; framebuffer/PS-2 desktop; initrd VFS
+ `/tmp`; pipes; ATA PIO + FFS2 (4096 inodes, 4 KiB blocks, ~4.24 MiB max
file, no journal); e1000 + ARP/IPv4/ICMP/UDP/DNS/TCP/HTTP; AF_INET TCP/UDP
socket syscalls; 8 GiB PMM/identity map, 4..16 MiB reserved, slab; SMEP/SMAP/NX.

Lacks for Firefox: `syscall` instruction entry; TLS/FS base; general
file-backed `mmap`/`mprotect`/arbitrary VA; dynamic loader/glibc rootfs;
`fork`/`execve`/threads/signals/futex; AF_UNIX + SCM_RIGHTS; epoll/eventfd/
timerfd/signalfd/memfd; POSIX VFS semantics (rename/symlink/locks/fsync/
statx); display server; GTK/fontconfig/D-Bus/NSS profile environment; seccomp/
namespaces; GPU/audio; CSPRNG/ASLR/W^X/KPTI.

## 5. Blocker list, ordered

1. ~~**Low-memory budget**~~: **solved by the lead's 8 GiB bitmap + 8 GiB
   PDS + 4..16 MiB reservation**; current kernel fits below 4 MiB with 440 KiB
   spare. Keep it as an invariant and add a linker ASSERT for
   `__kernel_end <= 4 MiB`.
2. **Native `syscall` entry + TLS**: STAR/LSTAR/FMASK, swapgs, per-task
   kernel stack, FS/GS base save/restore. Without it glibc never starts.
3. **General VM**: arbitrary/fixed/file-backed `mmap`, `mprotect`, `munmap`,
   `brk`, stack/mmap layout; the 64 MiB native window and address-ignoring
   mmap cannot hold libxul (181.6 MiB).
4. **Processes/threads/signals**: clone/clone3/fork/execve/wait4, futex,
   rt_sigaction/procmask/return, robust list, rseq, set_tid_address.
5. **FD model/IPC**: expand 8 slots; dup/fcntl/CLOEXEC; AF_UNIX, socketpair,
   SCM_RIGHTS, epoll, eventfd, timerfd, signalfd, memfd.
6. **Rootfs/storage**: 331 MiB bundle + 47.5 MiB system libs vs 128 MiB image
   and ~1.2 MiB initrd; FFS2 caps a file at ~4.24 MiB, has 4096 inodes, is
   not the POSIX VFS root, and the stock Makefile does not wire the partition.
7. **Display**: no X11 server/Wayland compositor; GTK `gtk_init` fails without
   one. Headless Firefox is the only near-term display-free target.
8. **GTK/fonts/D-Bus/NSS/profile**: fontconfig caches, certs, SQLite profile,
   `$HOME`, D-Bus session bus, accessibility, locale/timezone.
9. **Sandbox/security/GPU/audio**: seccomp/namespaces, CSPRNG, ASLR/W^X/KPTI,
   DRM/EGL/GL, ALSA. Can be disabled for a demo, but must be documented.

## 6. Integration checklist for the lead

1. ~~Apply the low-memory change and reserve 4..16 MiB~~ — **done by the lead
   during the run** (8 GiB cap, 8 GiB PDS, `pmm.rs:104`). Keep the layout
   checker green.
2. `mod linux_abi;` is now in `main.rs`; next wire `LinuxSyscall` to a
   Linux-task dispatch path and keep the native `int 0x80` path for FerrumOS
   userland.
3. Add the `syscall` entry stub, MSRs and FS-base save/restore; `arch_prctl`.
4. Add a Linux PML4 constructor per `LOW_ADDRESS_LOADER.md`; copy PML4[256]
   and high device mappings; do not copy PML4[0].
5. Generalize `copy_to_user`/`read_user` to a per-task Linux user range.
6. Implement the S1 fixture gate before glibc; then S2 static glibc, S3
   pthreads, S4 ld.so. Do not jump to Firefox.
7. Re-run `compat/run-all.sh` after every kernel change; the layout projection
   and Firefox validator are cheap regression checks.
8. **Makefile dependency gap**: `KERNEL_SRCS` currently matches
   `$(KERNEL_DIR)/src/*` only. It does not include `src/linux_abi/*`, so
   `make kernel` will not rebuild when this module changes. Add
   `$(KERNEL_DIR)/src/linux_abi/*.rs` (or a recursive wildcard) before relying
   on `make`; verify with `cargo build --release` in `kernel/` and then update
   `build/kernel.bin`. `cargo build --release` succeeds today; `make kernel`
   reported "nothing to be done" after a module edit until cargo was invoked
   directly.

## 7. Non-claims

* No Firefox or Zen process has run on FerrumOS.
* The fixture has run on the host Linux kernel only.
* The host Firefox version/headless/strace evidence is about the browser build
  on Linux, not about FerrumOS.
* The ELF validator accepting `firefox-bin`/`libxul.so` proves header/program-
  header validation, not relocation, mapping, `ld.so`, or execution.
* The syscall counts are from one host run and will vary with version,
  configuration, display backend and sandbox policy.
