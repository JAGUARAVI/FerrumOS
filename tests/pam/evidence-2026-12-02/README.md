# PAM full-session evidence (2026-12-02)

Branch: `pam-full`, based on main `a2612432`.

## Commands actually run in this worktree

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
export QEMU_SLOTS=1 TEST_TMPDIR=/tmp/opencode/pam-full
make -j"$(nproc)"
python3 tests/pam/abi_check.py
python3 tests/pam/pam_session_test.py --mode bios
python3 tests/pam/pam_session_test.py --mode uefi
```

`pam_session_test.py` runs the host ABI audit first and then, per firmware,
boots a disposable copy of `build/ferrum-{bios,uefi}.img` with the current
libpam/module DSOs and `/bin/pamtest` injected into FFS2.

## Result

| Target | Result |
|---|---|
| host ABI audit | **PASS** — `checks=41 symbols=19 modules=16 needed=16` |
| BIOS focused session gate | **PASS** |
| UEFI focused session gate | **PASS** |

Each firmware transcript proves, in order:

1. `pam_get_item(PAM_AUTHTOK/OLDAUTHTOK)` is `PAM_BAD_ITEM` for an
   application; `pam_set_item(PAM_CONV, NULL)` is `PAM_PERM_DENIED`;
   `pam_putenv("NAME")` unsets; `pam_getenvlist` returns NULL and the native
   `pam_ferrum_getenvlist` is non-empty; `pam_strerror(7)` is
   "Authentication failure"; `PAM_SERVICE` is normalized to lower case.
2. The real dynamically linked C client against `gdm-password`: wrong
   password `PAM_AUTH_ERR` (7), successful uid-1000 authentication and
   account management.
3. A held `pam_open_session` makes `loginctl list-sessions` show one
   uid-1000 session with `service=gdm-password`, `state=active`; the PAM
   environment (`XDG_SESSION_ID`, `XDG_SESSION_PATH`, `FERRUM_PAM_ENV`,
   `PAM_KEYINIT=unavailable`, `PAM_GNOME_KEYRING=unavailable`,
   `PAM_LIMITS_NOFILE`, `PAM_UMASK`) reaches the client, and close leaves
   count=0.
4. `pam_chauthtok` rejects `abc` through `pam_pwquality` (20), writes
   `newpass9` through `pam_unix`/Argon2id, rejects the old token, changes
   back to `oldpass9`, and authenticates with it.
5. The real `/disk/bin/dm` greeter rejects a wrong password
   (`DM-AUTH-FAIL`, `GREETER-FAIL code=7`), logs in `ferrum` as uid 1000,
   registers the logind session through the worker's `pam_systemd`, receives
   `FERRUM_PAM_ENV=1` and `PAM_KEYINIT=unavailable` in the real
   `ferrum-session` process, shows count=1 through `loginctl`, logs out with
   Meta+Q, and leaves count=0.

## ABI / module coverage

Exported client symbols checked: `pam_start`, `pam_end`, `pam_authenticate`,
`pam_setcred`, `pam_acct_mgmt`, `pam_open_session`, `pam_close_session`,
`pam_chauthtok`, `pam_get_item`, `pam_set_item`, `pam_get_user`,
`pam_get_authtok`, `pam_strerror`, `pam_getenv`, `pam_getenvlist`,
`pam_putenv`, `pam_error`, `pam_info`, and the native
`pam_ferrum_getenvlist`.

DT_NEEDED modules (16): `pam_unix`, `pam_permit`, `pam_deny`, `pam_limits`,
`pam_env`, `pam_nologin`, `pam_systemd`, `pam_loginuid`, `pam_securetty`,
`pam_motd`, `pam_mail`, `pam_umask`, `pam_faillock`, `pam_pwquality`,
`pam_keyinit`, `pam_gnome_keyring`.

Real stacks exercised: `gdm-password` (with `common-auth`/`common-account`/
`common-password`/`common-session`), `ferrum-dm`, and the real DM.  `sddm`,
`polkit-1` and `ferrum-dm-x11` are seeded and parsed but are not DM/QMP
targets in this gate.

## Remaining gaps (unchanged non-claims)

- No allocating Linux-PAM `pam_getenvlist` because the native ABI has no
  shared `free(3)`; the handle-owned `pam_ferrum_getenvlist` is a native
  extension.
- No kernel keyring, gnome-keyring-daemon or secret service: `pam_keyinit`
  and `pam_gnome_keyring` return `PAM_IGNORE` and publish "unavailable".
- No `dlopen`/Linux module ABI, `pam_exec`, LSM, PolicyKit, GDM/SDDM source
  compatibility, VT switching, multi-seat or remote login.
- `pam_limits` publishes `PAM_LIMITS_*` with `PAM_LIMITS_ENFORCE=0`; the
  native scheduler has no per-task rlimits.
- The PAM session worker's logind leader is the worker, not the user session
  process; logind still tracks leaders only (no cgroups/process trees).
- QEMU BIOS/UEFI only; no physical-hardware claim.

Raw transcripts: `pam-session-bios.log`, `pam-session-uefi.log`;
host ABI output: `pam-abi.txt`.
