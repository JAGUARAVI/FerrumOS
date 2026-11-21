#!/usr/bin/env python3
"""Host-side verification for the compressed FerrumOS initrd (v2).

Checks:
  * tools/mkinitrd.py --no-compress and the default compressed build produce
    the same archive bytes when the container is decoded;
  * build/initrd.img (if present) decodes and its file payloads match
    build/user/*.elf;
  * corrupt, truncated, and oversized containers/blocks are rejected with
    ValueError -- no panic, crash, hang, or arbitrary exception.

Usage: python3 tests/initrd/verify.py [--keep] [--skip-fuzz]
"""

from __future__ import annotations

import argparse
import importlib.util
import os
import random
import struct
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
MKINITRD = os.path.join(ROOT, "tools", "mkinitrd.py")


def load_mkinitrd():
    spec = importlib.util.spec_from_file_location("mkinitrd_verify", MKINITRD)
    if spec is None or spec.loader is None:
        raise SystemExit(f"cannot load {MKINITRD}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


failures: list[str] = []


def fail(message: str) -> None:
    failures.append(message)
    print(f"FAIL: {message}", file=sys.stderr)


def expect_value_error(name: str, fn) -> None:
    try:
        fn()
    except ValueError:
        return
    except Exception as exc:  # noqa: BLE001 - report the offending type
        fail(f"{name}: raised {type(exc).__name__}, expected ValueError: {exc}")
        return
    fail(f"{name}: input was accepted")


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true", help="keep temporary output")
    ap.add_argument("--skip-fuzz", action="store_true")
    args = ap.parse_args(argv)

    mk = load_mkinitrd()
    user_dir = os.path.join(ROOT, "build", "user")
    if not os.path.isdir(user_dir):
        raise SystemExit(f"error: {user_dir} missing; run make or ./user/build.sh")

    tmp_parent = "/tmp/opencode" if os.path.isdir("/tmp/opencode") else None
    tmp = tempfile.TemporaryDirectory(prefix="ferrum-initrd-", dir=tmp_parent)
    out_raw = os.path.join(tmp.name, "initrd.raw.img")
    out_cmp = os.path.join(tmp.name, "initrd.img")

    def run(*more: str) -> None:
        cmd = [sys.executable, MKINITRD, "--user-dir", user_dir, *more]
        proc = subprocess.run(cmd, cwd=ROOT, text=True, capture_output=True)
        if proc.returncode != 0:
            raise SystemExit(
                f"error: {' '.join(cmd)} failed:\n{proc.stdout}\n{proc.stderr}"
            )

    print("mkinitrd: building raw and compressed archives")
    run("--no-compress", "-o", out_raw)
    run("-o", out_cmp)
    raw = open(out_raw, "rb").read()
    comp = open(out_cmp, "rb").read()

    if not mk.is_compressed(comp):
        fail("default output is not a v2 container")
    header = mk.parse_container(comp)
    if header["raw_size"] != len(raw):
        fail(f"header raw_size {header['raw_size']} != raw archive {len(raw)}")
    if header["enc_size"] != len(comp) - mk.CONTAINER.size:
        fail("header enc_size does not cover the file tail")
    decoded = mk.decompress_image(comp)
    if decoded != raw:
        fail("decompressed bytes differ from --no-compress archive")
    if mk.crc32c(decoded) != header["crc32c"]:
        fail("CRC-32C mismatch after decode")

    # The archive must still parse with the existing v1 parser.
    _, entries = mk.parse_image(decoded)
    counts = {
        "files": sum(1 for e in entries if e.mode == mk.MODE_FILE),
        "dirs": sum(1 for e in entries if e.mode == mk.MODE_DIR),
    }
    print(
        f"  raw {len(raw)} B, compressed {len(comp)} B, "
        f"saved {len(raw) - len(comp)} B "
        f"({100 * len(comp) / len(raw):.1f}%), "
        f"{counts['files']} files, {counts['dirs']} dirs, "
        f"crc32c 0x{header['crc32c']:08x}"
    )

    # Decode the image the kernel will actually embed, when it exists.
    live_path = os.path.join(ROOT, "build", "initrd.img")
    if os.path.isfile(live_path):
        live = open(live_path, "rb").read()
        if mk.is_compressed(live):
            try:
                live_raw = mk.decompress_image(live)
            except ValueError as exc:
                fail(f"live build/initrd.img does not decode: {exc}")
                live_raw = b""
        else:
            live_raw = live
        if live_raw:
            try:
                _, live_entries = mk.parse_image(live_raw)
            except ValueError as exc:
                fail(f"live build/initrd.img archive is invalid: {exc}")
                live_entries = []
            by_name = {e.name: e for e in live_entries}
            checked = 0
            for filename in sorted(os.listdir(user_dir)):
                if not filename.endswith(".elf"):
                    continue
                name = "/bin/" + filename[: -len(".elf")]
                entry = by_name.get(name)
                if entry is None:
                    fail(f"live image is missing {name}")
                    continue
                payload = live_raw[entry.offset : entry.offset + entry.size]
                source = open(os.path.join(user_dir, filename), "rb").read()
                if payload != source:
                    fail(f"live image payload for {name} differs from {filename}")
                checked += 1
            print(
                f"  live build/initrd.img {len(live)} B, "
                f"{'v2 compressed' if mk.is_compressed(live) else 'v1 raw'}, "
                f"{checked} program payloads match build/user"
            )

    # ---- rejection tests -------------------------------------------------
    print("negative tests: container")
    expect_value_error("empty input", lambda: mk.decompress_image(b""))
    for cut in (1, 8, mk.CONTAINER.size - 1, mk.CONTAINER.size,
                len(comp) // 2, len(comp) - 1):
        expect_value_error(
            f"truncated to {cut} bytes",
            lambda cut=cut: mk.decompress_image(comp[:cut]),
        )

    bad = bytearray(comp)
    bad[0] ^= 0xFF
    expect_value_error("bad magic", lambda: mk.decompress_image(bytes(bad)))
    bad = bytearray(comp)
    struct.pack_into("<I", bad, 8, 999)
    expect_value_error("bad version", lambda: mk.decompress_image(bytes(bad)))
    bad = bytearray(comp)
    struct.pack_into("<I", bad, 12, 1)
    expect_value_error("bad flags", lambda: mk.decompress_image(bytes(bad)))
    bad = bytearray(comp)
    struct.pack_into("<I", bad, 36, 1)
    expect_value_error("bad reserved", lambda: mk.decompress_image(bytes(bad)))
    for raw_size in (0, 1, len(raw) + 1, mk.MAX_RAW + 1, 1 << 63):
        bad = bytearray(comp)
        struct.pack_into("<Q", bad, 16, raw_size)
        expect_value_error(
            f"raw_size {raw_size}",
            lambda bad=bad: mk.decompress_image(bytes(bad)),
        )
    for enc_size in (0, len(comp) - mk.CONTAINER.size + 1, 1 << 63):
        bad = bytearray(comp)
        struct.pack_into("<Q", bad, 24, enc_size)
        expect_value_error(
            f"enc_size {enc_size}",
            lambda bad=bad: mk.decompress_image(bytes(bad)),
        )
    bad = bytearray(comp)
    struct.pack_into("<I", bad, 32, header["crc32c"] ^ 0x8000_0000)
    expect_value_error("corrupt crc", lambda: mk.decompress_image(bytes(bad)))

    print("negative tests: lz4 blocks")
    bad_blocks = {
        "no token": (b"", 64),
        "literal zero + eof": (b"\x00", 64),
        "zero offset": (b"\x00\x00\x00", 64),
        "offset before start": (b"\x10A\x02\x00\x00", 64),
        "match without final literal": (b"\x10A\x01\x00\x00", 64),
        "truncated literal length": (b"\xf0", 64),
        "truncated match length": (b"\x0fA\x01\x00\xff", 64),
        "literal length overflow": (b"\xf0" + b"\xff" * 32, 64),
        "match length overflow": (b"\x1fA\x01\x00" + b"\xff" * 32, 64),
        "literal past input": (b"\x50abc", 64),
    }
    for name, (payload, size) in bad_blocks.items():
        expect_value_error(
            name, lambda payload=payload, size=size: mk.lz4_decompress(payload, size)
        )
    # A valid block decoded with the wrong output bound must be rejected.
    expect_value_error(
        "output bound too small",
        lambda: mk.lz4_decompress(comp[mk.CONTAINER.size :], len(raw) - 1),
    )
    expect_value_error(
        "output bound zero",
        lambda: mk.lz4_decompress(comp[mk.CONTAINER.size :], 0),
    )
    expect_value_error(
        "oversized output bound",
        lambda: mk.lz4_decompress(comp[mk.CONTAINER.size :], mk.MAX_RAW + 1),
    )

    if not args.skip_fuzz:
        print("fuzz: 64 deterministic mutations/truncations")
        rng = random.Random(0xF3A20)
        for index in range(64):
            data = bytearray(comp)
            if index % 2 == 0:
                # Flip one bit in the header or front of the payload.
                pos = rng.randrange(0, min(len(data), mk.CONTAINER.size + 256))
                data[pos] ^= 1 << rng.randrange(0, 8)
                label = f"mutation {index} @{pos}"
            else:
                # Truncate somewhere after the header.
                cut = rng.randrange(mk.CONTAINER.size, len(data))
                data = data[:cut]
                label = f"truncation {index} @{cut}"
            try:
                mk.decompress_image(bytes(data))
            except ValueError:
                pass
            except Exception as exc:  # noqa: BLE001
                fail(f"{label}: raised {type(exc).__name__}: {exc}")
            else:
                # It is acceptable for a bit flip to still decode, but only if
                # the CRC matched (i.e. it was not a payload corruption).
                pass

    if failures:
        print(f"INITRD VERIFY FAIL ({len(failures)} failures)", file=sys.stderr)
        return 1
    print("PASS")
    if args.keep:
        print(f"  kept artifacts in {tmp.name}")
        tmp._finalizer.detach()  # type: ignore[attr-defined]
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
