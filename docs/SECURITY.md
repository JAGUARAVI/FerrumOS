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
  implement the transition rules. `PR_SET_NO_NEW_PRIVS`,
  `PR_SET_KEEPCAPS`/`GET`, securebits and ambient are tracked and inherited.
  The VFS `AuthView` provider installed by `linux::init` observes the live
  effective set, so `capset`-dropped DAC capabilities are enforced.
- `/etc/passwd`, `/etc/group` and NSS `files` are read-only initrd data.

### Auth M1 (native identity, set-ID exec, local shadow)

Implemented and covered by `make test-auth` plus the existing Linux probes:

- Native `Principal` (immutable login identity with a 64-bit `audit_id`),
  `ProcessCred` (thread-group POSIX ids/groups/umask/session), `ThreadCred`
  (fsuid/fsgid/nnp/dumpable) and first-class attenuable `Authority` handles
  live in bounded side tables keyed by `(tgid, group_gen)`/`(pid,
  group_gen)`, so a recycled task slot cannot inherit stale state
  (`kernel/src/cred.rs`, `authority.rs`, `session.rs`, `audit.rs`).
- Native 98-101: `SYS_CRED` GET/SET/DERIVE/REVOKE/LIST, `SYS_SESSION`,
  `SYS_AUDIT` and `SYS_PEERCRED`.  `SYS_PEERCRED` returns the endpoint's real
  pid/uid/gid (and principal/audit id when the peer attached one); it never
  fabricates a principal.
- Linux and native `exec` apply S_ISUID/S_ISGID with real
  `AT_UID/EUID/GID/EGID/AT_SECURE`; scripts never elevate; `no_new_privs` and
  `nosuid` suppress the bits.  `/disk/bin/{su,passwd}` are 04755 root:root and
  their native spawn transition is tested.
- VFS `AuthView` is the single DAC/ACL/capability path: mount `ro` before DAC,
  `nosuid`/`noexec`, directory `X`, ACL-or-mode, corrupt-ACL denial,
  CAP_FOWNER/CHOWN/DAC rules, default-ACL-before-umask and setgid inheritance.
  Linux `mount` accepts `MS_RDONLY|MS_NOSUID|MS_NOEXEC`.
- `/disk/etc` is the writable auth seed: `shadow` 0600 root:root with Argon2id
  v19 (m=31 MiB, t=3, p=1 under TCG), `/etc/pam.d`-shaped data, `passwd`,
  `group` and `hostname`.  `login`, `su` and `passwd` (native, static,
  freestanding) use it.  `/etc` itself is still the read-only initrd; this
  image does not mount `/disk/etc` over it.
- The authenticated user and configured `/etc/hostname` drive the native
  `\u@\h` prompt; an inherited `USER`/`HOSTNAME` cannot spoof it, and an
  explicit `PS1` still wins.  `/etc/profile` sets a POSIX `\u@\h:\w\$`
  prompt for interactive dash/BusyBox when `ENV=/etc/profile`.
- Sessions and the kernel audit ring have bounded lifetime; process/thread
  credential rows and authorities are revoked on the last thread exit.
- **Native libpam-compatible stack** (`/disk/lib/libpam.so.0`): `pam_start`,
  `pam_end`, `pam_authenticate`, `pam_setcred`, `pam_acct_mgmt`,
  `pam_open_session`, `pam_close_session`, `pam_chauthtok`, items,
  conversation, `pam_get_user`, `pam_get_authtok`, `pam_strerror`,
  `pam_getenv`/`pam_putenv`, fixed-message `pam_error`/`pam_info`, and
  Linux-PAM's module-private `pam_get_data`/`pam_set_data` (cleanup runs at
  `pam_end` in reverse registration order).  The item layer follows Linux-PAM
  where it is observable: `PAM_AUTHTOK` and `PAM_OLDAUTHTOK` are
  module-private (an application gets `PAM_BAD_ITEM`), clearing `PAM_CONV` is
  `PAM_PERM_DENIED`, `pam_putenv("NAME")` unsets, `pam_set_item(PAM_SERVICE)`
  lower-cases and reloads the service, `PAM_FAIL_DELAY` is exposed only to a
  running module, and a missing result pointer is `PAM_PERM_DENIED`.  The
  allocating `pam_getenvlist` remains unimplemented (returns NULL) because the
  native ABI has no shared `free(3)`; the native `pam_ferrum_getenvlist`
  returns handle-owned pointers and is what `dm-auth` uses to forward the
  complete PAM environment.  The configuration parser accepts
  `type control module [args]`,
  `required`/`requisite`/`sufficient`/`optional`, Linux-PAM bracketed controls
  such as `[success=done new_authtok_reqd=done default=ignore]` (ignore/ok/
  done/bad/die/reset and numeric jumps), `@include`, `type include` and
  `type substack` with type filtering, module paths under `/lib`/`/disk/lib`,
  and reports an unregistered module as `PAM_MODULE_UNKNOWN` instead of
  skipping it.  `done` terminates the management group, `die` stops it with
  the accumulated status, `reset` clears a prior impression and a numeric jump
  past the last entry is `PAM_PERM_DENIED` like Linux-PAM's "bad jump in
  stack".  Twenty-one native module DSOs are DT_NEEDED dependencies:
  `pam_unix`, `pam_permit`, `pam_deny`, `pam_limits`, `pam_env`,
  `pam_nologin`, `pam_systemd`, `pam_loginuid`, `pam_securetty`, `pam_motd`,
  `pam_mail`, `pam_umask`, `pam_faillock`, `pam_pwquality`, `pam_keyinit`,
  `pam_gnome_keyring`, `pam_access`, `pam_time`, `pam_group`,
  `pam_faildelay` and `pam_mkhomedir`.  `pam_keyinit` and
  `pam_gnome_keyring` are honest no-ops: FerrumOS has no
  kernel keyring and no gnome-keyring-daemon, so they return `PAM_IGNORE` and
  publish `PAM_KEYINIT=unavailable` / `PAM_GNOME_KEYRING=unavailable` rather
  than fabricating an unlocked keyring.  Debian/Ubuntu-shaped
  `common-auth`/`common-account`/`common-password`/`common-session` plus
  `gdm-password`, `sddm` and `polkit-1` stacks are seeded alongside `login`,
  `su`, `passwd`, `sshd`, `ferrum-dm` and `ferrum-dm-x11`; a `pamtest`
  service exercises include/substack/bracketed controls against the real
  modules.  `pam_unix` uses the same Argon2id shadow database and strict
  nine-field parser as native `login`/`su`/`passwd`, handles
  account/password expiry and a text `/var/log/lastlog`, and implements
  `remember=N` reuse rejection through a root-only `opasswd`-shaped PHC
  history file (the plaintext is never stored).  `pam_nologin` checks
  the target account, so a root greeter cannot bypass the maintenance lock.
  `pam_systemd` creates a real `org.freedesktop.login1` session over the
  native D-Bus broker and a kernel `SYS_SESSION`, publishes
  `XDG_SESSION_ID`/`XDG_SESSION_PATH`/`XDG_SESSION_TYPE`/`XDG_SEAT`/
  `XDG_RUNTIME_DIR`, and releases both at close.  The display manager's
  `ferrum-dm`/`ferrum-dm-x11` stacks run `pam_systemd` with `kernel=0` in a
  session worker that stays alive until logout; dm uses the worker's real
  logind id instead of creating a second session, applies the worker's
  `pam_umask` value to the session credentials and passes the complete PAM
  environment to `ferrum-session`.  `pam_loginuid` publishes the immutable
  kernel Principal `audit_id` and appends a kernel audit record;
  `pam_securetty` restricts root to `/etc/securetty`; `pam_faillock` keeps a
  bounded, persistent failure tally with `deny`/`unlock_time` (including
  `unlock_time=never`, `root_unlock_time`, `dir=` and `admin_group=`) lockout,
  and an expired lock resets the failure window instead of extending it;
  `pam_pwquality` enforces length/class/credit/`difok` (multiset edit
  distance)/`maxrepeat`/`maxclassrepeat`/`gecoscheck`/dictionary policy
  before any token write; `pam_access` and `pam_time` read their real
  `/etc/security` policy files (the former fail-closed, first match decides);
  `pam_group` performs a real supplementary-group grant through native
  `CRED_SET_GROUPS`; `pam_faildelay` sets a real `PAM_FAIL_DELAY` that
  `pam_authenticate` honours after a failure; and `pam_mkhomedir` creates and
  owns the account home directory with a bounded `/etc/skel` copy.
  A real dynamically linked C client (`/bin/pamtest`)
  exercises the API, including a password change, failed-auth lockout,
  expired accounts, root-on-TTY policy, session registration visible through
  `loginctl`, and motd/mail/umask/keyring-marker effects.
  `make test-pam-session` runs that client and the real DM on BIOS and UEFI;
  `make test-pam-maturity` covers the module-policy surfaces above.
  There is no `dlopen`: the module set is fixed and loaded by the native
  dynamic loader, not discovered by name at runtime.  The parser/loader does
  not implement Linux PAM's `.so`/`pam_sm_*` module ABI, `pam_exec`,
  SELinux or the variadic
  `pam_prompt`/conversation `free(3)` contract.
- **Native D-Bus policy M1** (`dbusd --system|--session`): the broker derives
  caller uid/gid from `SO_PEERCRED` and supplementary groups from the live
  `/proc/<pid>/status` `Groups:` line, then applies an ordered `.busconfig`
  subset (`<policy user=...|group=...>`, `allow`/`deny` for `own`, `send` and
  `receive`, last match wins). This is not PolicyKit, an LSM or a capability
  boundary: the serial console and shipped desktop are root, group policy
  falls back to `/etc/group` if `/proc` is unreadable, include directives and
  `send_requested_reply`/`receive_requested_reply` are not implemented, and
  the broker is a single-user M1 service. The notification, settings and
  network services do their own validation, but the bus policy is the only
  caller gate.

- **Graphical display manager M1** (`/bin/dm`, `/bin/greeter`,
  `/bin/ferrum-session`, `/bin/dm-auth`): an opt-in boot service
  (`/disk/etc/ferrum/dm.enabled` or the `dm` shell command) starts one
  Wayland compositor, an unprivileged greeter (uid 999) with a typed account
  field, masked password field, installed-session chooser/list and error
  text, and a short-lived PAM session worker.  dm independently re-parses
  and re-validates the selected descriptor (including `TryExec`) before PAM.
  On success dm creates a kernel session, registers it with
  `org.freedesktop.login1` (`loginctl` shows it), forks a leader, applies the
  account uid/gid/groups/Principal, and execs `ferrum-session` as the user;
  the selected installed session starts a nested compositor and client as
  uid 1000 (the gates run Sway 1.9 and Hyprland 0.42 + GTK3, and the
  first-party desktop/kiosk use the same launcher).  Session exit — including
  a client fault — releases the logind session and returns to a fresh
  greeter; dm also asks the shared parent compositor to drop the session's
  Wayland clients and repaint, so a Linux-ABI thread that outlives the
  session leader cannot leave a stale nested surface over the greeter.
  The greeter's Power off/Reboot controls are forwarded by root dm
  to logind `PowerOff`/`Reboot` (`--allow-power`); the unprivileged greeter
  never opens the D-Bus socket itself.  The parent DM compositor still runs
  as root because it owns the firmware framebuffer and DRM master; devtmpfs
  now applies the declared node modes (`/dev/dri/renderD128` and `card0`
  0666, console 0600, evdev 0644), so the logged-in uid can open the render
  node and select virgl.  The greeter and session clients are separate
  unprivileged clients, but this is not GDM's per-session compositor
  isolation.
  `pam_limits` parses `limits.conf` (and `limits.d/*.conf` in lexical order)
  and publishes `PAM_LIMITS_*` in the PAM environment; the native ABI has no
  `setrlimit`, so it reports
  `PAM_LIMITS_ENFORCE=0` rather than claiming enforcement.  The greeter has
  no lock screen, VT switching, remote login, concurrent multi-user
  sessions, or compositor peer-credential sandbox.
- **Packaged SDDM and GDM-shaped greeters** (`ferrum-sddm`, `ferrum-gdm`):
  `/bin/sddm` and `/bin/gdm` are separate, opt-in boot services
  (`/disk/etc/sddm.enabled` / `/disk/etc/gdm.enabled`; the legacy
  `dm.enabled` wins if both are present, so exactly one display manager owns
  the seat).  They reuse the same native PAM session worker, the same
  `ferrum-session` launcher and the same logind registration; the SDDM lane
  uses `/etc/pam.d/ferrum-sddm` and the GDM lane
  `/etc/pam.d/gdm-password`.  Security-relevant boundaries that are real:
  the greeter is unprivileged (uid 999) and never reads `/disk/etc/shadow`;
  sddm publishes only passwd fields through a root-owned bounded manifest;
  the selected session id is re-validated by root dm against a fresh
  descriptor parse with `TryExec` filtering; the remembered account/session
  (`/disk/etc/sddm/state`, `/disk/etc/gdm/state`) is presentation state only
  and cannot authenticate anything; and the Power/Lock controls are forwarded
  to logind by root dm, never opened by the greeter.  `LockSessions` reports
  `SDDM-LOCK-NONE`/`GDM-LOCK-NONE` when no session exists instead of
  pretending a lock screen appeared.  The theme is native code, not a
  sandboxed QML interpreter: a malicious theme file cannot execute, but a
  malformed `sddm.conf`/theme name only changes presentation and is ignored
  if unknown.  Non-claims: no Qt/QML/`sddm-helper` compatibility, no GDM or
  gnome-session source compatibility, no lock screen beyond logind's
  `LockedHint`/`Lock` signal, no VT switching, no PolicyKit gate on power
  actions (root dm is the caller), and no physical-hardware validation.

**Absent or incomplete**

- No `dlopen`, arbitrary `.so` module discovery, `pam_exec`, Linux PAM
  binary/module compatibility, allocating `pam_getenvlist`, variadic
  `pam_prompt`, PAM conversation-response `free(3)` contract, or a real
  `/etc/pam.d` SELinux/keyring implementation.  `pam_keyinit` and
  `pam_gnome_keyring` are explicit no-ops: no kernel keyring, no keyring
  daemon, no secret-service collection and no key isolation are claimed.
  `pam_systemd` is a native logind/kernel-session implementation, not
  systemd's setuid helper: it needs a privileged caller for
  `CreateSession`/`SYS_SESSION` and uses `/tmp/run-user-<uid>` because this
  image has no `/run` tmpfs.  The kernel login identity is immutable, so
  `pam_loginuid` publishes/audits it rather than writing a Linux
  `/proc/self/loginuid`.  `pam_faillock` uses a bounded FerrumOS text record,
  not the Linux tally binary format.  `pam_pwquality` implements the
  libpwquality rule set but is not libcrack/libpwquality binary ABI and does
  not ship cracklib's dictionary.  `pam_access` and `pam_time` implement the
  documented Linux-PAM grammar, but netgroup lookups (`(host,user,domain)`)
  are not supported — a netgroup token matches nothing.  `pam_group` grants
  only when the caller is already privileged (`uid 0`), because the kernel's
  `CRED_SET_GROUPS` rejects a non-root group change; an unprivileged session
  worker gets `PAM_IGNORE` instead of a fabricated group list.  `pam_limits`
  still publishes `PAM_LIMITS_*` and `PAM_LIMITS_ENFORCE=0`; the native
  scheduler has no per-task rlimits.  `pam_mkhomedir` copies one level of
  `/etc/skel` (16 files, 64 KiB each), not a recursive tree, and `pam_mail`
  understands mbox plus a bounded Maildir `new/` check, not the full Maildir
  index.  `pam_systemd` is a native logind/kernel-session implementation, not
  systemd's setuid helper.
  `gdm-password`/`sddm`/`polkit-1` are PAM policy fixtures, not GDM, SDDM or
  PolicyKit binaries.  A PAM conversation function must keep response
  storage alive until `pam_end`.
- No LSM (SELinux/AppArmor/TCC), user namespaces, file capabilities,
  `security.capability` exec, TPM/keychain, quotas, audit netlink or
  tamper-proof audit.  The audit ring/log is bounded kernel and userland
  evidence that root can rewrite, not an append-only log.
- The native ABI has no `fsync`/`fdatasync`/directory-fsync; `passwd` uses
  tmp+rename and reports that FFS2 COW is the crash backstop, not a proven
  power-loss durability path.  COW snapshots can retain old hashes; no secure
  erase claim.
- The serial console still starts as an unauthenticated root shell by
  default.  The graphical DM is opt-in; `login` is explicit and tested on a
  PTY.  The kernel shell is not a login boundary and no multi-tenant
  isolation is claimed.
- `CAP_DAC_OVERRIDE`/`CAP_DAC_READ_SEARCH` are general VFS bypasses only for
  the live thread set; synthetic credential views (e.g. `access(2)` real uid)
  deliberately fall back to the classic fsuid/euid model.  Many other kernel
  privileged checks still test `euid == 0`.
- No full POSIX ACL matrix for every filesystem operation; the VFS helper and
  FFS2 storage/inheritance tests are the current evidence.
- No KPTI/code signing/signed binaries, so native `Authority` scoping is not
  an OS-level sandbox.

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

## eBPF (bounded)

- `bpf(2)` implements array/hash maps and the `SOCKET_FILTER` program type
  with an interpreter, not a JIT.  The verifier rejects backward jumps, checks
  register types, 512-byte stack initialization/bounds, map-value bounds,
  pointer arithmetic and a fixed helper allowlist before a program can run.
- A program is limited to 4096 instructions and 8 maps; maps are limited to
  256 KiB each and 4 MiB total.  Programs run with interrupts disabled on the
  network receive path, so the acyclic-CFG rule is also what keeps that path
  bounded.
- The only attach path is `SO_ATTACH_BPF` on an AF_INET/AF_INET6 UDP socket.
  There is no cgroup, tracing, XDP or seccomp eBPF attachment, no BTF, no
  map-in-map/per-CPU map and no tail call.  Map freeze covers syscall
  updates and new program loads, not a program that already holds a value
  pointer; there is no BPF spin lock.  There is also no `CAP_BPF`/`CAP_SYS_ADMIN`
  check on `bpf(2)`: any task that can call it can create maps and load this
  program type.  The subsystem is not a sandbox boundary against root: it is a
  bounded packet-filter and map facility.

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
| Memory | No swap partition; bounded FFS2-file swap/reclaim; no per-process memory quotas or OOM-kill policy; some bounded IPC/driver allocations are infallible |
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
