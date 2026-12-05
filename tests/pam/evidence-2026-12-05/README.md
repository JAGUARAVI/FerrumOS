# PAM evidence — 2026-12-05 (lane `pam-full`)

All runs are BIOS + UEFI on the default QEMU machine under TCG (`/dev/kvm` is
absent), `QEMU_SLOTS=1`, one guest at a time, a fresh image copy per target.

## Gates

| Gate | Result | Log |
|---|---|---|
| `make test-pam` | **PASS** (BIOS; 30 `PAMTEST-RESULT PASS`) | `test-pam-bios.log` |
| `make test-pam-session` | **PASS** BIOS + UEFI (ABI 48 checks, real C client, DM, logind) | `pam-session-bios.log`, `pam-session-uefi.log` |
| `make test-pam-maturity` | **PASS** BIOS + UEFI (19 `PAMTEST-RESULT PASS` each) | `pam-maturity-bios.log`, `pam-maturity-uefi.log`, `pam-maturity-driver.log` |
| `make test-auth` | **PASS** BIOS + UEFI (13 checks each) | `/tmp/opencode/pam-auth.log` |
| `make test-dm` | **PASS** (greeter → PAM → desktop → loginctl → logout, power/reboot) | `/tmp/opencode/pam-dm.log` |

## Markers that prove the module behaviour

- **pam_access** — `PAMTEST-ACCT rc=0` for `192.168.5.9` and `127.0.0.1`
  (`ferrum`), `rc=6` for the CIDR deny (`expired`), the account deny
  (`blocked`) and the `ALL` deny; a tty-only allow returns `rc=0`.
- **pam_time** — `pamtime ; * ; ferrum ; Al0000-2400` allows (`rc=0`);
  `!Al0000-2400` for `blocked` denies (`rc=6`) with
  `PAM-MSG-ERROR Access denied by time policy`.
- **pam_group** — `PAMTEST-ENV PAM_GROUP_ADDED=25,29` and
  `PAMTEST-GROUPS uid=0 count=5 list=1000,10,29,1005,25`: the native
  `CRED_SET_GROUPS` grant is visible through `SYS_CRED`.
- **pam_mkhomedir** — `/home/newuser` is `mode=0o40770 uid=1004 gid=1004`
  (umask=0007) and `/home/newuser/.profile` contains `FERRUM_SKEL=1`.
- **pam_faillock** — two wrong passwords give `code=7` then `code=11`;
  after `sleep 21000` ms (`unlock_time=20`) the correct password is
  accepted (`PAMTEST-AUTH-OK`).
- **pam_unix `remember=2`** — `/disk/etc/security/opasswd` is a
  0600 root:root file with one `user:$argon2id$...` line per retained hash;
  changing straight back gives `PAMTEST-CHAUTHTOK rc=20` and
  `PAM-MSG-ERROR Password has been used recently`; a second fresh token is
  accepted and authenticates.
- **pam_pwquality** — a repeated-character token is `rc=20` with
  `Password quality check failed`.
- **control flow** — `pamjump` `[success=1]` good password `AUTH-OK`, bad
  password `code=7`; `success=reset` account stack `rc=0`; `pamjumpbad`
  (`success=9` past the end) `rc=6`; `substack` good `AUTH-OK`, bad
  `code=7`.
- **libpam data API** — the ABI audit reports
  `PAM-ABI-PASS checks=48 symbols=21 modules=21 needed=21`.

## Fixes this run required (each committed)

- `pam_unix` history used a comma-separated list, but an Argon2id PHC string
  contains commas, so `safe_hash` dropped every hash and the history file was
  never written. Now one hash per line.
- `pam_time` assumed a fixed four-character day field; the documented grammar
  is a sequence of two-character tokens (`AlFr` = all but Friday, `!WdMo` =
  Tue–Fri) and `2400` is a valid end-of-day.
- `pam_faillock`/`pam_time` read the vDSO wall clock, which a freshly spawned
  process can see stale; both now call the `clock_gettime` syscall.
- `pam_env` wrote a 17-byte `/.pam_environment` suffix into a 16-byte slice
  (a real panic after `pam_mail`).
- `pam_mkhomedir` skipped every dot-file and looked only at the initrd
  `/etc/skel`; it now copies `.profile` and prefers `/disk/etc/skel`.
- `libpam` `done` now terminates the management group unconditionally.
- `mkinitrd.py` gained an input-manifest fast path and a content-addressed
  initrd stamp, so a test run no longer relinks the kernel.

## Remaining absences (no claim)

- `login`, `su` and `passwd` still verify `/disk/etc/shadow` directly; they do
  not call libpam. Only `/bin/dm` (through `dm-auth`/`ferrum-session`) and the
  real C client `/bin/pamtest` run the PAM stack. Routing those three through
  PAM is the next step.
- No `dlopen`/Linux PAM module ABI: modules are fixed DT_NEEDED DSOs.
- No `pam_exec`, SELinux/LSM, allocating `pam_getenvlist`, variadic
  `pam_prompt`, kernel keyring, gnome-keyring daemon, netgroup lookups,
  per-task rlimits (`PAM_LIMITS_ENFORCE=0`), or recursive `/etc/skel` copy.
- `pam_systemd` is a native logind/kernel-session implementation, not
  systemd's setuid helper, and needs a privileged caller.
