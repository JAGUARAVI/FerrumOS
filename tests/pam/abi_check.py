#!/usr/bin/env python3
"""Host-side audit of the native libpam.so.0 client ABI and module set.

This does not execute anything.  It checks the exported symbol set, the
DT_NEEDED module registry, each module's descriptor symbol and the real C
client's linkage.  The guest gate (`pam_session_test.py`) proves behaviour.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
PAM = os.path.join(ROOT, "build", "pam")

REQUIRED_SYMBOLS = [
    "pam_start",
    "pam_end",
    "pam_authenticate",
    "pam_setcred",
    "pam_acct_mgmt",
    "pam_open_session",
    "pam_close_session",
    "pam_chauthtok",
    "pam_get_item",
    "pam_set_item",
    "pam_get_user",
    "pam_get_authtok",
    "pam_strerror",
    "pam_getenv",
    "pam_getenvlist",
    "pam_putenv",
    "pam_error",
    "pam_info",
    "pam_ferrum_getenvlist",
    "pam_get_data",
    "pam_set_data",
]

MODULES = [
    "unix", "permit", "deny", "limits", "env", "nologin", "systemd",
    "loginuid", "securetty", "motd", "mail", "umask", "faillock",
    "pwquality", "keyinit", "gnome_keyring", "access", "time", "group",
    "faildelay", "mkhomedir",
]

def run(args: list[str]) -> str:
    r = subprocess.run(args, capture_output=True, text=True)
    if r.returncode != 0:
        raise SystemExit(f"{' '.join(args)} failed: {r.stderr}")
    return r.stdout


def dynamic_symbols(path: str) -> set[str]:
    out = run(["nm", "-D", "--defined-only", path])
    syms = set()
    for line in out.splitlines():
        parts = line.split()
        if parts:
            syms.add(parts[-1].split("@")[0])
    return syms


def dynamic_tags(path: str) -> list[tuple[str, str]]:
    out = run(["readelf", "-dW", path])
    tags = []
    for line in out.splitlines():
        m = re.search(r"\(([A-Z_]+)\).*?\[(.*?)\]", line)
        if m:
            tags.append((m.group(1), m.group(2)))
        else:
            m = re.search(r"\(([A-Z_]+)\).*?:\s*(.*)$", line)
            if m:
                tags.append((m.group(1), m.group(2).strip()))
    return tags


def main() -> int:
    checks = 0
    errors = []
    lib = os.path.join(PAM, "libpam.so.0")
    client = os.path.join(PAM, "pamtest")
    for p in [lib, client] + [os.path.join(PAM, f"libpam_{m}.so") for m in MODULES]:
        if not os.path.exists(p):
            errors.append(f"missing {p}")
    if errors:
        print("PAM-ABI-FAIL " + "; ".join(errors))
        return 1

    syms = dynamic_symbols(lib)
    for s in REQUIRED_SYMBOLS:
        if s not in syms:
            errors.append(f"missing client symbol {s}")
        checks += 1
    for banned in ("dlopen", "dlsym", "pam_sm_authenticate"):
        if banned in syms:
            errors.append(f"unexpected exported {banned}")
        checks += 1

    needed = [v for k, v in dynamic_tags(lib) if k == "NEEDED"]
    expected = {f"libpam_{m}.so" for m in MODULES}
    if set(needed) != expected or len(needed) != len(expected):
        errors.append(f"DT_NEEDED mismatch: got {sorted(needed)}")
    checks += 1

    for m in MODULES:
        path = os.path.join(PAM, f"libpam_{m}.so")
        if f"FERRUM_PAM_MODULE_{m.upper()}" not in dynamic_symbols(path):
            errors.append(f"libpam_{m}.so has no descriptor")
        checks += 1

    cl = [v for k, v in dynamic_tags(client) if k == "NEEDED"]
    if "libpam.so.0" not in cl:
        errors.append("pamtest is not linked against libpam.so.0")
    checks += 1
    interp = [v for k, v in dynamic_tags(client) if k == "NEEDED"]
    if any("libc.so" in v for v in interp):
        errors.append("pamtest unexpectedly links a Linux libc")
    checks += 1

    if errors:
        for e in errors:
            print(f"PAM-ABI-FAIL {e}")
        return 1
    print(f"PAM-ABI-PASS checks={checks} symbols={len(REQUIRED_SYMBOLS)} "
          f"modules={len(MODULES)} needed={len(needed)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
