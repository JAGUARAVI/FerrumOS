# FerrumOS Security Remediation — rebased onto A14/A26/A30

This document records the security changes rebased onto the current main tree
(dynamic fd table, VFS/FAT32/block/mount, 16 MiB kernel link base). It is
**not** a security certification. FerrumOS still has no uid/gid model,
capabilities, verified boot, IOMMU, KPTI or ASLR, and the shell remains an
unauthenticated root console.

The work was done in an isolated clone (`/tmp/ferrum-a31b`) of main at
`d3d8658` (child of the requested `8105069`). The main tree was not modified.
Claims are limited to the source and commands in §5.

## 1. Threat model

- Unprivileged ring-3 code, native ABI (`int 0x80`) and Linux ABI
  (`syscall`), including malformed Linux ELFs.
- A malicious network peer on the QEMU slirp network.
- Malformed firmware input at boot (BootInfo, ACPI, PCI BARs, virtio).
- Hostile build input (stale/injected ELF, symlink, FIFO, dot name).

Out of scope: SMP, real hardware, IOMMU/secure boot, cryptographic protocol
analysis, browser/Boa sandboxing.

## 2. Status by finding

### Critical / High

| ID | Status | What changed / verified | Evidence |
|---|---|---|---|
| K-01 | **Present + hardened** | Upstream already checks `USER` at every page-table level (including huge leaves) and `TASK_SIZE_MAX`. Added the PTE `WRITE` requirement and `checked_add` in `write_user` (`linux::user_pa_checked`). The kernel is now at `0x01000000`; the PoC targets that address and the non-canonical alias `0x1_0000_0100_0000`. | `tests/security/k01.c`, `make test-security` |
| K-02 | **Present** | User fault path no longer holds `IRQ_LOCK` across `kill_current()`/`schedule()`. Two consecutive `/bin/crash` runs return to the shell. | `tests/security/security_test.py` |
| K-03 | **Present** | Native `int 0x80` and Linux `syscall` dispatch are gated by `Task.abi`. Linux `int 0x80 SYS_SHUTDOWN` returns `-ENOSYS`; native `syscall(318)` returns `-ENOSYS`. | `k01.c`, `/bin/secprobe` |
| K-04 | **Present** | A30's dynamic, refcounted `FdTable` closes remaining descriptions when the last `CLONE_FILES` reference drops. Verified with eight pipes (fds 3..18) plus `apitest` child-stdio EOF/wait. | `/bin/secfd` twice, `run /bin/apitest` |
| K-05 | **Ported** | Added `Task.group_gen`; `group_task` requires a live Linux leader with the same ABI, `tgid` and generation. Leader slots are retained while siblings exist and finalized after the last sibling; `kill_group` matches the generation. | Code in `sched.rs`/`linux.rs`; `make test-threads` |
| K-06 | **Ported** | `SYS_WAIT` calls `wait_pid(pid, current_pid)`; a non-parent or a thread target gets `ENOENT`, so no task can reap another's zombie. | Code; shell/`apitest` wait paths |
| K-07 | **Fixed by A30, verified** | `dup`/`F_DUPFD` now take an `OpenFile` reference; `socket_close` runs only when the last description is released. `socket_send`/`socket_connect`/`socket_is_eof` also check `used`. | `make test-linux` IPC suite |
| K-08 | **Partially ported** | Large Linux `write`, `read_vfs_file`, stack strings and `user::spawn` use fallible allocation and return `ENOMEM`. Bounded IPC buffers and driver `Vec`s remain infallible. | Code in `linux.rs`, `user.rs`; no OOM stress |
| K-09 | **Present + completed** | `FMASK` already clears AC. Added CPUID-gated `clac` to `isr128`, `isr_common` and the `syscall` entry via `SMAP_ACTIVE`; CPUs without SMAP do not execute `CLAC`. | Code in `cpu.rs`, `isr.s`, `linux.rs`, `vmm.rs` |

### Medium / drivers / boot

| ID | Status | What changed |
|---|---|---|
| K-10 | **Fixed** | VFS nodes carry a monotonic slot generation; every file `OpenFile` pins the generation and node open-refcount, and read/write/seek/fstat/ftruncate/mmap reject a mismatch with `ESTALE`. Unlink-while-open defers node teardown until the last close (POSIX semantics), so a reused slot can never be reached through a stale fd. `tests/linux/unlink_open_probe.c` (in `make test-linux`) verifies old bytes/size survive, the name disappears, and a replacement file is never read/written through the stale fd. |
| K-11 | **Ported** | `console::init_fb` validates bpp/width/height/pitch, `pitch >= width*4`, checked size, 52-bit bounds, a 256 MiB cap, a low-address floor, and rejects overlap with usable E820 memory. `selftest` exercises hostile dimensions. |
| K-12 | **Present + extended** | `elem.id < QSIZE` was present. Added checked capability offsets, high-BAR rejection, notification-offset bounds, and a `used.idx` resynchronisation bound. |
| K-13 | **Ported** | PCI BAR bit 0 is tested first; I/O and reserved BARs are rejected instead of being used as MMIO pointers. |
| K-14 | **Ported** | e1000/xHCI/AHCI/NVMe use checked BAR/size arithmetic, 2^52 bounds, bounded page mapping and (NVMe) a doorbell-window check. |
| K-15 | **Ported** | RSDP/XSDT/FADT/MADT/DSDT reads are bounded by `PHYS_MAX`; short FADT PM1 fields are not read; AML `_S5_` package length is checked. `selftest` exercises the extent helper. |
| K-16 | **Ported for A26** | BIOS stage2 keeps the header-supplied load address but requires it to be ≥16 MiB, caps the total at 64 MiB, caps `kernel_sectors` at 131072, and checks every chunk against `k_limit`. |
| K-17 | **Ported** | TCP SYN-ACK must ACK our SYN; RSTs are sequence-checked; ISN/ports/DNS IDs use RDRAND-or-TSC/event mixing; ephemeral ports are unique; DNS responses must be QR/opcode 0 with a matching question; TCP ACKs only buffered bytes; e1000 TX timeout 200 ms → 10 ms. Still no full TCP state machine, non-blocking TX, rate limits or CSPRNG. |

### Userland / build

| ID | Status | What changed |
|---|---|---|
| U-01 | **Ported** | Boa allocator always stores `AllocHeader` at `data - ALLOC_HDR`; prefix/suffix accounting is consistent; `grow` uses checked arithmetic. |
| U-11 | **Ported** | `mkinitrd.py` re-validates every packed ELF (ET_EXEC/x86-64, entry, phdr bounds, user window, alignment, no INTERP/DYNAMIC, no W+X, entry in executable LOAD, 1 MiB cap). |
| U-12 | **Ported** | `O_NOFOLLOW`/`lstat`, regular-file and size checks, `mkstemp`+`os.replace` output. |
| U-13 | **Ported** | `.`/`..` components and empty/dot stems are rejected. |
| U-14 | **Ported** | `user/validate.sh` enforces W^X, size, segment bounds/flags, entry-in-exec; `user/user.ld` emits separate R+X and RW segments. Boa's separate `/bin/js` image uses an 8 MiB override. |
| U-15 | **Partially ported** | Critical image/clean paths are quoted. `QEMU`/`BUILD` remain trusted make variables. |

## 3. Remaining findings

| ID | Severity | Reason |
|---|---|---|
| K-08 quotas | High (availability) | No per-process fd/task/mmap quota or OOM-kill policy; many bounded IPC/driver allocations remain infallible. |
| K-10 | **Fixed** | VFS node-index reuse is generation-checked; unlink-while-open is deferred to last close. Tested by `unlink_open_probe`. Mounted-FS inode-number reuse still relies on the VFS node handle, not an on-disk inode generation. |
| K-18 | **Partial (M1)** | Classic DAC is implemented: per-task uid/euid/suid/fsuid, gid/egid/sgid/fsgid, groups and umask; VFS mode/uid/gid checks (X/R/W, parents, sticky, owner/root chmod/chown); FFS2 persists mode/uid/gid, and xattr/POSIX-ACL storage plus default inheritance are implemented (A118), but access-ACL enforcement is not in every VFS check. Still absent: capabilities, quotas, login/user database, LSM labels, audit. |
| K-19 | Low | Global ANSI/OSC console state remains spoofable. |
| K-20 | **Fixed** | `kernel/src/random.rs` is a global ChaCha20 keystream seeded from RDRAND + TSC, reseeded every 1 MiB, with no allocation and an interrupt-safe lock. `getrandom`, native `SYS_RANDOM`, `AT_RANDOM` and network ISN/DNS/port entropy all use it; the old fixed-seed xorshift and constant `AT_RANDOM` are gone. `tests/linux/random_probe.c` checks 64 KiB bit balance/byte coverage, 1 MiB output, per-exec `AT_RANDOM`, and fork stream divergence. No entropy accounting, formal DRBG validation or `/dev/random` blocking semantics yet. |
| K-21 | Design | No KPTI/ASLR/stack canaries; kernel identity map remains writable/executable. User images are now W^X. |
| K-22 | Low | Kernel heap/slab is not a security boundary. |
| K-23 | Low | `mkdisk.py`/`verify_image.sh` layout gaps remain. |
| K-24 | Info | `linux_abi::dispatcher` validation remains dead code. |
| L-05/L-06 | Medium | `mprotect` is still a no-op; `munmap`/`madvise` are no-ops and there is no mapping tree/overlap rejection. |
| L-20 | Info | Linux ELF policy still accepts W+X/overlapping segments; `PT_INTERP` remains ignored. |
| U-02…U-09 | Medium | Browser/Boa DoS, recursion limits and `fetch` policy were out of scope. |
| U-20/U-21 | Info | Browser/GUI backbuffers remain W^X; they trust `FbInfo` geometry. |
| D-10/D-11/D-17/D-18/D-19 | Medium/Low | Further xHCI/AHCI/USB/NVMe hardening beyond BAR bounds. |

## 4. Design notes

- **A26 layout preserved:** kernel base `0x01000000`, loaders and
  `tools/mkdisk.py` header unchanged, 64 MiB image+stack bound. Linux low
  user window remains 4..16 MiB.
- **A14/A30 preserved:** VFS mount/FAT32/block layer and the dynamic
  `FdTable` are untouched except for security validation. No `[Fd; 16]`
  table was reintroduced.
- **K-05/K-06:** thread-group identity is a generation on the task slot plus
  leader retention; a future refcounted group object/fork path should replace
  it.
- **K-09:** user copies go through the identity map, so no `stac`/`clac` is
  needed around copies; `clac` at entry is defence in depth.
- **User W^X:** `user.ld` now emits R+X and RW segments; the native loader
  already applies per-page NX/WRITE.

## 5. Verification

Commands, all run in `/tmp/ferrum-a31b` on disposable images (QEMU TCG):

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make
make test-security
python3 tests/security/build_checks.py
make test            # BIOS + UEFI, 12/12 each
make test-linux      # static/dynamic glibc + fdtable/IPC suites
make test-threads
make test-fs
make test-nativejs
make test-dom
make test-browser
```

Recorded results (this copy, 2026-11-21):

| Command | Result |
|---|---|
| `make` | PASS: kernel 1,020,880 bytes at `0x01000000`; BIOS + UEFI images built |
| `make test` | PASS: BIOS 12/12 and UEFI 12/12, including extended `selftest` |
| `make test-security` | PASS: K-01 `pread=-14 alias=-14 mprot=0 after=-14 leak=-14 ok=17 intr80=-8`, K-02 two faults, K-03 gates, K-04 `pipes=8` twice |
| `python3 tests/security/build_checks.py` | PASS: symlink/FIFO/non-ELF/dot-name/oversize/W+X rejected |
| `make test-linux` | PASS: ABI (static/glibc/dynamic/PIE/high mmap) + IPC (memfd, SCM_RIGHTS, AF_UNIX, PTY, poll) |
| `make test-threads` | PASS: clone/TLS, 4×10k increments, condvar, timedwait |
| `make test-fs` | PASS: large-file persistence, multi-mount FAT32, AHCI/NVMe scratch mount, negative FAT32 |
| `make test-nativejs` | PASS: M0/M1/M2 ES2024, timers/fetch/storage, Boa DOM |
| `make test-dom` | PASS: DOM create/text/attr/events/canvas/serialize + browser paint |
| `make test-browser` | PASS: about/file/HTTP/TLS, links, scrolling, screenshots |
| `tests/net/net_test.py --http-port 8123` | PASS: netinfo, ping, HTTP, DNS, userland socket send/recv |

The full transcripts are `build/security.log`, `build/test-bios.log`,
`build/test-uefi.log`, `build/linux-abi.log`, `build/linux-ipc.log`,
`build/fs-*.log`, `build/browser-test.log`, `build/nativejs*.log` and the
Boa test logs. A test that was not run is not evidence.

Linker budget: `__kernel_start = 0x01000000`, `__stack_top = 0x01190000`
(limit `0x05000000`), so the 16 MiB link base and 64 MiB growth bound are
preserved.

## 6. Operational guidance

- Do not run untrusted native or Linux binaries where data matters; there is
  no user/permission boundary.
- Do not expose the serial console; it is root.
- Do not treat the browser/Boa engines as sandboxes.
- Do not use FerrumOS for secrets: CSPRNG maturity, lack of KPTI, and the
  bounded scope of Linux ASLR M1 (no kernel-stack/vDSO randomization, native
  images deterministic) remain.
- Run `make test-security` plus the matching subsystem suites before merging
  syscall-entry, user-copy, scheduler or ELF-loader changes.
