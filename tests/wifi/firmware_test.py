#!/usr/bin/env python3
"""Verify the vendored AR9271 firmware and its redistribution license.

This is a provenance/integrity check only: it does not load the firmware and
cannot validate the HTC/WMI protocol (QEMU has no AR9271 model and this host
has no WiFi card).
"""

from __future__ import annotations

import hashlib
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
DIR = ROOT / "system" / "firmware" / "ath9k_htc"
FW = DIR / "htc_9271-1.4.0.fw"
SHA = DIR / "SHA256SUMS"
LIC = DIR / "LICENCE.open-ath9k-htc-firmware"
README = DIR / "README.md"

EXPECTED_SIZE = 51_008
EXPECTED_SHA = "78f7d592a95b419a02fde7440f30c606fc31a871cf0ce150ced40d4857173eb0"


def main() -> int:
    failures = 0

    def check(name: str, ok: bool) -> None:
        nonlocal failures
        print(f"[{'PASS' if ok else 'FAIL'}] {name}")
        if not ok:
            failures += 1

    check("firmware file exists", FW.is_file())
    check("license file exists", LIC.is_file())
    check("checksum file exists", SHA.is_file())
    check("README exists", README.is_file())
    if not FW.is_file():
        print(f"FIRMWARE-TEST-RC failures={failures}")
        return 1

    data = FW.read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    check(f"firmware size {EXPECTED_SIZE}", len(data) == EXPECTED_SIZE)
    check(f"firmware SHA-256 {EXPECTED_SHA[:16]}...", digest == EXPECTED_SHA)
    check("firmware is not empty/zero-filled", len(set(data)) > 32)
    check(
        "firmware contains the ath9k_htc marker",
        b"_wmi_cmd_rsp" in data[:256],
    )

    sums = SHA.read_text(encoding="utf-8").strip()
    check(
        "SHA256SUMS matches the vendored image",
        sums == f"{EXPECTED_SHA}  htc_9271-1.4.0.fw",
    )

    lic = LIC.read_text(encoding="utf-8", errors="replace")
    check(
        "license is the open-ath9k-htc ClearBSD/NOTICE text",
        "Copyright (c) 2013 Qualcomm Atheros, Inc." in lic
        and "Redistribution and use in source and binary forms" in lic
        and "NO EXPRESS OR IMPLIED LICENSES TO ANY PARTY'S PATENT RIGHTS" in lic
        and "eCos" in lic
        and "Tensilica" in lic,
    )
    check(
        "README records the source, hash and license",
        "78f7d592" in README.read_text(encoding="utf-8")
        and "open-ath9k-htc-firmware" in README.read_text(encoding="utf-8")
        and "ClearBSD" in README.read_text(encoding="utf-8"),
    )

    print(f"FIRMWARE-TEST-RC failures={failures}")
    return 0 if failures == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
