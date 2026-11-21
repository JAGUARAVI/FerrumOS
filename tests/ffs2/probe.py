#!/usr/bin/env python3
"""Independent FerrumFS2 superblock/magic/CRC probe.

This file intentionally shares no code with the Rust core. It parses the
documented byte layout directly and computes CRC32C with the reflected
Castagnoli polynomial. It also compares its findings with `ffs2-read super`.
"""

import argparse
import json
import struct
import subprocess
import sys

BLOCK = 4096
MAGIC = b"FFS2\r\n\0\0"
VERSION = 2
SUPER_CRC_OFF = 176
SUPER_CRC_SEED = 0xFFFFFFFF


def crc32c(data: bytes, seed: int = SUPER_CRC_SEED) -> int:
    crc = seed
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ 0x82F63B78 if crc & 1 else crc >> 1
    return crc ^ 0xFFFFFFFF


def u16(b, o):
    return struct.unpack_from("<H", b, o)[0]


def u32(b, o):
    return struct.unpack_from("<I", b, o)[0]


def u64(b, o):
    return struct.unpack_from("<Q", b, o)[0]


def parse_slot(block: bytes) -> dict:
    assert len(block) == BLOCK
    stored = u32(block, SUPER_CRC_OFF)
    zeroed = block[:SUPER_CRC_OFF] + b"\0\0\0\0" + block[SUPER_CRC_OFF + 4 :]
    computed = crc32c(zeroed)
    label = block[40:104].split(b"\0", 1)[0]
    return {
        "magic": block[:8],
        "version": u32(block, 8),
        "block_size": u32(block, 12),
        "total_blocks": u64(block, 16),
        "uuid": block[24:40].hex(),
        "label": label.decode("utf-8"),
        "features_compat": u64(block, 104),
        "features_ro": u64(block, 112),
        "features_incompat": u64(block, 120),
        "generation": u64(block, 128),
        "sequence": u64(block, 136),
        "oldest_live_gen": u64(block, 144),
        "root_tree": u64(block, 152),
        "backup_lba": u64(block, 160),
        "checksum_seed": u32(block, 168),
        "flags": u32(block, 172),
        "stored_crc": stored,
        "computed_crc": computed,
        "crc_ok": stored == computed,
    }


def uuid_text(raw: bytes) -> str:
    h = raw.hex()
    return f"{h[0:8]}-{h[8:12]}-{h[12:16]}-{h[16:20]}-{h[20:32]}"


def probe(image_path: str, reader: str | None) -> dict:
    with open(image_path, "rb") as f:
        data = f.read()
    assert len(data) % BLOCK == 0, "image is not block aligned"
    blocks = len(data) // BLOCK
    assert len(data) >= 8 * BLOCK, "image is too small for the superblock ring"
    slot0 = parse_slot(data[0:BLOCK])
    assert slot0["magic"] == MAGIC, f"bad magic {slot0['magic']!r}"
    assert slot0["version"] == VERSION, slot0["version"]
    assert slot0["block_size"] == BLOCK, slot0["block_size"]
    total = slot0["total_blocks"]
    assert 8 <= total <= blocks, (total, blocks)
    assert slot0["backup_lba"] == total - 4, slot0["backup_lba"]
    assert slot0["crc_ok"], "slot 0 CRC mismatch"
    assert slot0["root_tree"] >= 8
    assert slot0["root_tree"] < total - 256

    primary = [parse_slot(data[i * BLOCK : (i + 1) * BLOCK]) for i in range(4)]
    backup_lba = total - 4
    backup = [
        parse_slot(data[(backup_lba + i) * BLOCK : (backup_lba + i + 1) * BLOCK])
        for i in range(4)
    ]
    for i, s in enumerate(primary + backup):
        assert s["magic"] == MAGIC, f"slot {i}: magic"
        assert s["version"] == VERSION, f"slot {i}: version"
        assert s["block_size"] == BLOCK, f"slot {i}: block_size"
        assert s["total_blocks"] == total, f"slot {i}: total_blocks"
        assert s["crc_ok"], f"slot {i}: CRC"
        assert s["uuid"] == slot0["uuid"], f"slot {i}: uuid"
        assert s["features_incompat"] == slot0["features_incompat"], f"slot {i}: features"
        assert s["checksum_seed"] == slot0["checksum_seed"], f"slot {i}: seed"
    assert [s["sequence"] for s in primary] == [0, 1, 2, 3], "primary sequences"
    for i in range(4):
        assert primary[i] == backup[i], f"backup slot {i} is not a byte mirror"

    latest = max(primary + backup, key=lambda s: s["sequence"])
    result = {
        "image": image_path,
        "size_bytes": len(data),
        "blocks": blocks,
        "uuid": uuid_text(bytes.fromhex(slot0["uuid"])),
        "label": slot0["label"],
        "version": slot0["version"],
        "block_size": slot0["block_size"],
        "total_blocks": total,
        "backup_lba": slot0["backup_lba"],
        "generation": latest["generation"],
        "latest_sequence": latest["sequence"],
        "root_tree": slot0["root_tree"],
        "checksum_seed": slot0["checksum_seed"],
        "slot_crcs": [s["computed_crc"] for s in primary + backup],
        "slot_sequences": [s["sequence"] for s in primary + backup],
    }

    if reader:
        out = subprocess.run(
            [reader, "--image", image_path, "super"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout
        lines = out.splitlines()
        got_slot_crcs = []
        for line in lines:
            if line.startswith("slot "):
                parts = line.split()
                got_slot_crcs.append(int(parts[parts.index("crc") + 1], 16))
        assert got_slot_crcs == result["slot_crcs"], (
            got_slot_crcs,
            result["slot_crcs"],
        )
        fields = {}
        for line in lines:
            if ": " in line:
                k, v = line.split(": ", 1)
                fields[k] = v
        assert fields["magic"] == "FFS2", fields.get("magic")
        assert int(fields["version"]) == result["version"]
        assert int(fields["block_size"]) == result["block_size"]
        assert int(fields["total_blocks"]) == result["total_blocks"]
        assert fields["uuid"] == result["uuid"], (fields.get("uuid"), result["uuid"])
        assert int(fields["checksum_seed"], 16) == result["checksum_seed"]
        result["reader_agrees"] = True

    return result


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("image")
    ap.add_argument("--reader")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()
    result = probe(args.image, args.reader)
    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        print(
            "PROBE PASS: magic=FFS2 version=%d block_size=%d total_blocks=%d "
            "uuid=%s slots=%d/%d crc=0x%08x"
            % (
                result["version"],
                result["block_size"],
                result["total_blocks"],
                result["uuid"],
                len(result["slot_crcs"]),
                len(result["slot_crcs"]),
                result["slot_crcs"][result["latest_sequence"]],
            )
        )
        if args.reader:
            print("PROBE PASS: ffs2-read super agrees on magic/version/CRC/geometry")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        print(f"PROBE FAIL: {exc}", file=sys.stderr)
        raise
