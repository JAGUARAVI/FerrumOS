# Security posture

FerrumOS implements a non-trivial security surface, but it is **not** a
security-certified operating system. This document separates protections that
are implemented and tested from protections that are absent. It is a threat
model and an honest gap list, not a certification.

## Threat model

In scope:

- unprivileged ring-3 code through the native ABI (`int 0x80`/`syscall`) and
  the Linux ABI (`syscall`/`sysret`);
- malformed native and Linux ELF images, firmware handoff data (BootInfo,
  ACPI, PCI BARs) and network peers;
- hostile build input (symlinks, FIFOs, dot names, oversized or W+X images).

Out of scope: physical side channels, IOMMU/secure boot, a full cryptographic
review, a browser/JS sandbox, and multi-tenant isolation on real hardware.

## Address-space protections

**Implemented**

- SMEP, SMAP and NX are enabled when the CPU advertises them
  (`kernel/src/cpu.rs`, `kernel/src/vmm.rs`). The syscall/interrupt entry paths
  execute `clac` when SMAP is active, so kernel copies do not inherit AC from
  user mode.
- Native images are built with split R+X and R+W `PT_LOAD` segments
  (`user/user.ld`), and the loader applies per-page `WRITE`/`NX` flags. No page
  is both writable and executable. `user/validate.sh` rejects W+X segments,
  oversized images, an interpreter/dynamic section and an entry outside an
  executable segment.
- Linux user copies go through `user_pa_checked`/`copy_from_user`, which walk
  every page-table level, require the `USER` bit, reject supervisor huge
  mappings, cap addresses at `TASK_SIZE_MAX` (`0x0000_8000_0000_0000`) and
  require the `WRITE` bit for writes. `copy_to_user` uses the same validation.
- Linux task PML4s split the kernel range into supervisor 4 KiB pages: text
  RX, rodata R+NX, data/BSS/stack RW+NX. Kernel pages are never mapped `USER`.
- The syscall entries are ABI-gated: a native task cannot reach the Linux
  table and a Linux task cannot invoke the native table; both directions return
  `ENOSYS`.
- A user fault does not hold the IRQ lock across `kill_current()`/`schedule()`;
  two consecutive `/bin/crash` runs leave the shell alive.

**Linux ASLR M1**

Linux exec paths randomize the initial stack base, the high-mmap cursor, the
PIE/`ET_DYN` main-image bias and the `ld.so` base from the kernel ChaCha20
CSPRNG. The ranges are bounded and preserve the low-window/high-arena
invariants: stack in the last 1 GiB below `STACK_TOP`, mmap up to 8 GiB below
`HIGH_END`, PIE within 4 MiB of `0x400000`, and `ld.so` up to 1 MiB below
`0xE00000`. `personality(ADDR_NO_RANDOMIZE)` selects the deterministic
pre-ASLR layout; `fork`/`vfork`/thread clone inherit the parent layout and
`exec` re-randomizes. Static `ET_EXEC` images stay at `0x400000` by Linux
semantics. This is not KPTI, not kernel-stack/vDSO randomization, and not
full Linux `mmap_rnd_bits` parity; native FerrumOS images remain at fixed
addresses.

Evidence: `kernel/src/linux.rs` (exec/stack/mmap/PIE/ld.so pickers,
`personality`), `tests/linux/aslr_probe.c`, `tests/linux/aslr_test.py`,
`make test-aslr`.

**Absent or incomplete**

- No KPTI: the kernel is mapped in every Linux address space. The kernel's own
  identity map is writable/executable; only Linux task PML4s split it.
- Native images link at fixed addresses; Linux ASLR is the bounded M1 above.
  No stack canaries, no KASLR, no vDSO/kernel-stack randomization.
- No IOMMU, no verified/measured boot, unsigned boot images.
- The `mprotect`/`munmap` VMA model is real (it is not a no-op), but it is not
  a hardened W^X enforcement boundary for arbitrary Linux mappings; the ELF
  loader still accepts overlapping/W+X policy choices in some paths.

## Descriptor and object lifetime

- `kernel/src/fdtable.rs` implements a dynamic, refcounted open-file table
  (`FD_SOFT_DEFAULT = 1024`, `FD_HARD_MAX = 65536`). `dup`/`fork` share the
  description; the last reference releases the object.
- VFS nodes carry a monotonic slot generation. File descriptions pin the node
  generation and open refcount, so a stale descriptor cannot reach a reused
  slot. Unlink-while-open defers teardown until the last close (POSIX
  semantics). `tests/linux/unlink_open_probe.c` verifies old bytes/size
  survive, the name disappears and a replacement file is not reachable through
  the stale descriptor.
- Registered native poll sets pin open-file descriptions and are invalidated
  by `close`/`dup2`, `pollset_free`, `exec` and address-space destruction.
- Linux thread-group identity is generation-checked; reaping is restricted to
  the parent. `kill`/`wait` paths reject stale task slots.

Evidence: `kernel/src/fdtable.rs`, `kernel/src/vfs.rs`, `kernel/src/syscall.rs`
(pollset invalidation), `tests/linux/{fdtable,unlink_open_probe}.c`,
`make test-security`, `make test-linux`.

## Credentials and permissions

**Implemented**

- Per-task classic DAC credentials: `uid`/`euid`/`suid`/`fsuid`,
  `gid`/`egid`/`sgid`/`fsgid`, 16 supplementary groups and `umask`
  (`kernel/src/cred.rs`).
- VFS `X`/`R`/`W` checks use owner/group/other mode bits, ACL entries when
  `system.posix_acl_access` is present, sticky-directory rules and root
  execute-bit semantics (`kernel/src/vfs.rs`). A corrupt ACL denies rather
  than silently granting mode-class access.
- FFS2 persists mode/uid/gid and access/default ACLs; FAT32 cannot persist
  metadata; memfs/initrd metadata is volatile.
- Linux `set*id`/`get*id`, groups, umask, `chmod`/`chown`/`fchmod*`/`fchown*`,
  `access`/`faccessat2` and `statx` are live. `setfsuid`/`setfsgid` and
  seccomp filter installation consult the per-thread capability sets.
- Five per-thread Linux capability sets (effective, permitted, inheritable,
  bounding, ambient) over the Linux capability numbers; `capget`/`capset`
  implement the transition rules. `PR_SET_NO_NEW_PRIVS` is tracked and
  inherited.
- `/etc/passwd`, `/etc/group` and NSS `files` are read-only initrd data.

### Deferred auth M1 integration (not merged)

The users/permissions M1 (native `Principal`/`Authority`, setuid exec, local
shadow/login/su/passwd and audit identity) is designed and in progress but is
**not merged here**. The isolated `auth-core` branch (`d40cbf43`, native
credentials/authorities/session/audit, currently numbered 83-86 on that
branch), `auth-user` branch (`49e17cb4`, Argon2id/PHC/shadow/PAM-shaped
primitives) and the in-progress `auth-vfs` branch are not on main.  Main has
reserved **98-101** (`cred`, `session`, `audit`, `peercred`) for this
integration; the auth branch must renumber to that reservation. The planned
merge order is: credential/authority/session/audit core (no behavior change),
then VFS `AuthView`/ACL/ro checks, then the Linux exec transition/auxv/prctl,
then native syscalls 98-101 and userlib, then `/etc`/shadow userland, then
docs.
Conflict points the integration owner must resolve explicitly:

- `kernel/src/sched.rs` `Task` layout: `auth-core` uses side tables keyed by
  `(tgid, group_gen)` and does not extend `Task`; native fork/threads and the
  dynamic-link work are already merged and extend `Task`, so auth must keep
  the side-table ownership model and must not renumber its fields.
- `kernel/src/linux.rs` exec/argv/env/auxv: auth makes `AT_UID`/`AT_EUID`/
  `AT_GID`/`AT_EGID`/`AT_SECURE` real and adds the setuid transition. The old
  `read_str_array()` 512-byte cap was fixed by `0d8b3b6d` (128 KiB per string,
  1 MiB total); auth must preserve that bound.
- `kernel/src/vfs.rs` and `kernel/src/mount.rs`: auth adds `AuthView`, ACL
  inheritance and ro/nosuid/noexec; filesystem/ACL work also edits these.
- `kernel/src/fdtable.rs`: per-open state already carries the DRM client token
  in `offset`; auth file/session objects must not overload that token without
  a shared hook (the 12-line `open_desc`/`release_desc` contract).
- Syscall numbers 98-101 are reserved for this auth integration; 83-97 are
  live native fork/thread/dynamic entries and must not be reused.  The auth
  branch must renumber its 83-86 to 98-101 before merging.
- `tools/mkinitrd.py`, `tools/mkdisk.py`, `tests/cases.txt` and `AGENTS.md`
  are shared append-only merge points; `/etc` storage needs the image owner.
- Gates before any claim: `make test-auth`, `test-linux`, `test-security`,
  `test-ffs2`, `test-shell`, `test-browser`, `test`, plus the existing
  `PERM-OK`/`SEC-*-OK`/`PASSWD-OK`/`RANDOM-OK` probes. No auth bypass from
  env/argv/missing `/etc`; `/etc/shadow` unreadable by uid 1000; no authority
  escalation across fork/exec/revoke; `__stack_top` inside the 64 MiB bound.
  The serial shell remains an unauthenticated root console until `login` is
  the only console path and that path is tested.

**Absent or incomplete**

- Capability sets exist but do not replace classic DAC: VFS permission checks
  use `euid == 0` and mode/ACL bits, and file capabilities/user namespaces are
  absent. `CAP_DAC_OVERRIDE`/`CAP_DAC_READ_SEARCH` are not a general VFS
  bypass.
- No ACL enforcement on every path? Access ACLs are consulted by the VFS
  permission helper, but there is no full POSIX ACL test matrix for every
  filesystem operation.
- No quotas, project IDs, on-disk quota tree, audit, LSM labels, immutable
  flags, securebits or `PR_SET_KEEPCAPS`.
- No login/PAM/shadow or writable user database. The serial console and shell
  are an unauthenticated root console.
- No user namespaces; mount/UTS/PID/IPC namespaces are the implemented subset.

## seccomp

- Both modes are implemented: `SECCOMP_SET_MODE_STRICT` and
  `SECCOMP_SET_MODE_FILTER`.
- Filter programs are classic BPF, verified with forward-jump, opcode, index,
  absolute-load and `seccomp_data` bounds checks before installation.
- Return actions `KILL_PROCESS`, `KILL_THREAD`, `TRAP`, `ERRNO`, `LOG` and
  `ALLOW` are enforced. `TRACE` and `USER_NOTIF` are accepted by the verifier
  but have no delivery path: a matched call returns `ENOSYS`, and installing
  a listener (`SECCOMP_FILTER_FLAG_NEW_LISTENER`) returns `EOPNOTSUPP`.
- `SECCOMP_FILTER_FLAG_TSYNC` is implemented; `NO_NEW_PRIVS` is required for
  unprivileged filter installation and is checked exactly like Linux.
- Filters are inherited across `fork`/`clone` and preserved across `exec`; the
  verifier and action dispatch are in `kernel/src/linux.rs`.

Evidence: `tests/linux/seccomp_probe.c`, `make test-linux`;
`kernel/src/linux.rs` (`seccomp_verify`, `seccomp_run`, `seccomp_install`).

## Randomness

`kernel/src/random.rs` is a global ChaCha20 keystream seeded from RDRAND and
TSC/PIT samples, reseeding every 1 MiB of output under an interrupt-safe lock.
It serves `getrandom`, native `SYS_RANDOM`, Linux `AT_RANDOM`, TCP ISNs, DNS
transaction IDs and ephemeral ports. It is not a formally validated DRBG, has
no entropy accounting, and does not implement blocking `/dev/random`
semantics.

Evidence: `tests/linux/random_probe.c` (64 KiB balance/coverage, 1 MiB output,
per-exec `AT_RANDOM`, fork stream divergence), `make test-linux`.

## Network and driver hardening

- TCP SYN-ACK must acknowledge our SYN; RSTs are sequence-checked; DNS
  responses must have QR/opcode 0 and a matching question; TCP ACKs only cover
  buffered bytes; the e1000 TX timeout is bounded.
- PCI BARs are bounds-checked; I/O and reserved BAR types are rejected;
  e1000/xHCI/AHCI/NVMe use checked BAR/size arithmetic and bounded page
  mappings; NVMe doorbell windows are validated.
- Firmware reads (RSDP/XSDT/FADT/MADT/DSDT) are bounded by the physical
  limit; short FADT fields are not read; the AML `_S5_` package length is
  checked. BIOS stage2 caps the kernel load at 64 MiB and validates every
  chunk.
- xHCI/AHCI/USB/NVMe hardening beyond BAR/ring bounds is not complete; there
  is no IOMMU, so a malicious device can DMA over memory.

Evidence: `kernel/src/{net,pci,e1000,usb,ahci,nvme,acpi}.rs`, `boot/stage2.S`,
`tests/security/`, `make test-net`, `make test-usb`.

## Build and image validation

- `tools/mkinitrd.py` re-validates every packed ELF: `ET_EXEC`/x86-64, entry
  and program-header bounds, native user window, alignment, no
  `INTERP`/`DYNAMIC`, no W+X, entry inside an executable `LOAD`, and the
  per-image size guard. The initrd guard is 6 MiB (the browser links rustls);
  `user/validate.sh` defaults to 1 MiB per program, with the explicit 6 MiB
  browser build and an 8 MiB Boa `/bin/js` override.
- It rejects symlinks, FIFOs, non-regular files, dot names and images above
  the guard before an image can become `/bin/<name>`.
- `user/validate.sh` checks the split R+X/RW layout, segment bounds/flags and
  entry-in-executable.
- `make verify` checks the MBR/ESP/FFS2 layout, stage2 header, kernel
  non-overlap and FAT32 ESP contents for both hybrid images.

Evidence: `tests/security/build_checks.py` (host-only), `make verify`.

## Known gaps

| Area | Gap |
|---|---|
| Isolation | No KPTI, no native ASLR/KASLR, no stack canaries, kernel identity map RWX in the kernel's own PML4; Linux ASLR M1 is bounded |
| Memory | No swap/reclaim-to-disk; no per-process memory quotas or OOM-kill policy; some bounded IPC/driver allocations are infallible |
| Privilege | No file capabilities, user namespaces, securebits, LSM/audit, immutable flags or login/PAM |
| Filesystems | No quotas, fsck repair, encrypted volumes, verified snapshots or full ACL matrix |
| Devices | No IOMMU; USB/AHCI/NVMe hardening beyond descriptor/BAR bounds is incomplete |
| Browser/JS | Not a sandbox; DoS/resource limits are the caller's problem |
| Boot | Unsigned images; Secure Boot must be off |
| Console | Serial and kernel shell are unauthenticated root; ANSI/OSC console state is spoofable |

## Operational guidance

- Do not run untrusted native or Linux binaries where data matters.
- Do not expose the serial console; it is root.
- Do not treat the browser, Boa, or any JS runtime as a security boundary.
- Do not store secrets on a system without KPTI, with only bounded Linux ASLR
  M1 (no kernel-stack/vDSO randomization; native images deterministic) and an
  unauthenticated console.
- Run `make test-security`, `python3 tests/security/build_checks.py`,
  `make test-linux` and `make test-aslr` before merging changes to syscall
  entry, user copies, credentials, the ELF loader, the VFS permission helper
  or the scheduler.

**A test that was not run is not evidence.** The QEMU suites prove the paths
they exercise; they do not prove the absence of other bugs.
