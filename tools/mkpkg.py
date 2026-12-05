#!/usr/bin/env python3
"""Build a FerrumOS `.fpkg` v1 package and its v2 metadata sidecar.

The guest package manager (`user/programs/pkg.rs`) is the authority for the
wire format.  This tool writes exactly the format it parses, from a staged
directory tree plus a JSON manifest, and emits a separate metadata document
that the guest does not consume yet.  It never signs, compresses or invents a
v2 wire format.

Wire format (little-endian, docs/USERLAND.md):

    magic       8 bytes  b"FERRPKG1"
    u32         format version = 1
    u32         flags = 0
    string      name
    string      version
    string      description
    u32         dependency count
    string[]    dependency names
    u32         entry count
    entry[]     path, u32 mode, u64 size, u32 crc32c, payload bytes
    trailer     4 bytes  b"ENDP"

Manifest (`package.json`), all keys required unless marked optional:

    name           package name (v1 grammar, 1..48)
    version        version string (v1 grammar, 1..32)
    description    printable ASCII, 0..256
    license        SPDX-style expression (metadata only)
    maintainer     "Name <address>" or equivalent (metadata only)
    arch           optional, default "x86_64" (metadata only)
    depends        optional array of package names (v1 encodes names only)
    provides       optional array of names/virtual names (metadata only)
    conflicts      optional array of names (metadata only)
    replaces       optional array of names (metadata only)
    files          optional allowlist; when present it must match the tree
    scripts        optional; only null/{} is accepted, scripts are rejected
    signature      optional; only null is accepted, signing is not implemented
    source_date_epoch  optional integer copied to the sidecar

The sidecar is `<out-stem>.meta.json` (or --sidecar).  It contains the package
file SHA-256 and size, per-file SHA-256/CRC-32C, modes, install size and the
v2 relation fields.  It is design metadata for the alpha repository index; the
v1 guest installer ignores it.

Usage:
    tools/mkpkg.py --root STAGE --manifest package.json --out OUT.fpkg
    tools/mkpkg.py --verify OUT.fpkg [--sidecar OUT.meta.json]
    tools/mkpkg.py --self-check
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import stat
import struct
import sys
import tempfile

MAGIC = b"FERRPKG1"
MAGIC2 = b"FERRPKG2"
TRAILER = b"ENDP"
FORMAT_VERSION = 1
FORMAT_VERSION2 = 2
FLAGS = 0

MAX_NAME = 48
MAX_VERSION = 32
MAX_DESC = 256
MAX_DEPS = 16
# v1 alpha.2 resource bounds.  The original demo caps (128 entries, 8 MiB
# entry, 32 MiB payload, 40 MiB file) cannot carry a compiler toolchain; the
# wire grammar is unchanged.  The guest parser in user/programs/pkg.rs and
# tests/pkg/fpkg.py use the same numbers.
MAX_ENTRIES = 512
MAX_DIRS = 384
MAX_PATH = 200
MAX_COMPONENT = 63
MAX_COMPONENT2 = 255
MAX_ENTRY_SIZE = 256 * 1024 * 1024
MAX_TOTAL_SIZE = 2 * 1024 * 1024 * 1024
MAX_PACKAGE_FILE = MAX_TOTAL_SIZE + 64 * 1024 * 1024
MAX_RELATIONS = 32
MAX_META_FIELD = 256
METADATA_VERSION = 2
GENERATOR = "tools/mkpkg.py"
GENERATOR_VERSION = 1

# The v2 entry encoding is identical to v1; only the counts and size bounds
# grow, so one real desktop runtime (GNOME Shell + mutter + mozjs + Mesa) can
# be carried by one package.  The guest parser (user/programs/pkg.rs) accepts
# both magics and enforces the matching bound set.
FORMATS = {
    1: {
        "magic": MAGIC,
        "version": FORMAT_VERSION,
        "entries": MAX_ENTRIES,
        "dirs": MAX_DIRS,
        "component": MAX_COMPONENT,
        "entry_size": MAX_ENTRY_SIZE,
        "total_size": MAX_TOTAL_SIZE,
        "package_file": MAX_PACKAGE_FILE,
        "label": "v1",
    },
    2: {
        "magic": MAGIC2,
        "version": FORMAT_VERSION2,
        "entries": 4096,
        "dirs": 1024,
        "component": MAX_COMPONENT2,
        # Same 256 MiB per-entry bound as v1: a real shared library such as
        # libLLVM.so.20.1 (137 MiB) must fit, and the 512 MiB package total
        # is the bound that actually matters for install free space.
        "entry_size": 256 * 1024 * 1024,
        "total_size": 512 * 1024 * 1024,
        "package_file": 512 * 1024 * 1024,
        "label": "v2",
    },
}

_NAME_BYTES = set(b"abcdefghijklmnopqrstuvwxyz0123456789._+-")
_VERSION_BYTES = set(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._+-")
_PATH_BYTES = set(
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._+-/"
)


def _make_crc_table() -> list[int]:
    table = []
    for i in range(256):
        c = i
        for _ in range(8):
            c = (c >> 1) ^ (0x82F63B78 if c & 1 else 0)
        table.append(c)
    return table


_CRC_TABLE = _make_crc_table()


def _load_fast_crc():
    """Optional host CRC-32C accelerator (`tools/crc32c.c`).

    A toolchain repository is ~1 GiB and the 208 MiB Rust libLLVM alone is
    hashed on every build; the pure-Python table loop runs at a few MB/s.  The
    helper is a best-effort host-build optimisation: when no C compiler is
    available the module returns None and every caller falls back to the
    Python loop, so package bytes are identical either way.
    """
    try:
        import crc32c_fast  # tools/ is on sys.path for mkpkgindex.py
    except ImportError:
        import importlib.util

        here = os.path.dirname(os.path.abspath(__file__))
        path = os.path.join(here, "crc32c_fast.py")
        if not os.path.exists(path):
            return None
        spec = importlib.util.spec_from_file_location("crc32c_fast", path)
        if spec is None or spec.loader is None:
            return None
        mod = importlib.util.module_from_spec(spec)
        sys.modules.setdefault("crc32c_fast", mod)
        try:
            spec.loader.exec_module(mod)
        except (OSError, ImportError):
            return None
        return mod
    return crc32c_fast


_FAST_CRC = _load_fast_crc()


def crc32c(data: bytes) -> int:
    if _FAST_CRC is not None:
        fast = _FAST_CRC.crc32c(data)
        if fast is not None:
            return fast
    return crc32c_update(0xFFFFFFFF, data) ^ 0xFFFFFFFF


def crc32c_update(state: int, data: bytes) -> int:
    """Streaming CRC-32C state update (no state inversion)."""
    if _FAST_CRC is not None:
        fast = _FAST_CRC.crc32c_update(state, data)
        if fast is not None:
            return fast
    c = state
    for b in data:
        c = _CRC_TABLE[(c ^ b) & 0xFF] ^ (c >> 8)
    return c


def u32(v: int) -> bytes:
    return struct.pack("<I", v & 0xFFFFFFFF)


def u64(v: int) -> bytes:
    return struct.pack("<Q", v & 0xFFFFFFFFFFFFFFFF)


class BuildError(Exception):
    pass


def canonical_json(obj) -> bytes:
    """Stable JSON bytes: sorted keys, two-space indent, ASCII, one LF."""
    return (
        json.dumps(obj, sort_keys=True, indent=2, ensure_ascii=True) + "\n"
    ).encode("ascii")


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def valid_name(text: str) -> bool:
    if not text or len(text) > MAX_NAME:
        return False
    raw = text.encode("ascii", "replace")
    if not (raw[0:1].islower() or raw[0:1].isdigit()):
        return False
    return all(b in _NAME_BYTES for b in raw)


def valid_version(text: str) -> bool:
    if not text or len(text) > MAX_VERSION:
        return False
    return all(b in _VERSION_BYTES for b in text.encode("ascii", "replace"))


def valid_description(text: str) -> bool:
    if len(text) > MAX_DESC:
        return False
    try:
        raw = text.encode("ascii")
    except UnicodeEncodeError:
        return False
    return all(0x20 <= b <= 0x7E for b in raw)


def valid_rel_path(path: str, max_component: int = MAX_COMPONENT) -> bool:
    if not path or len(path) > MAX_PATH or path.startswith("/") or path.endswith("/"):
        return False
    if any(b not in _PATH_BYTES for b in path.encode("ascii", "replace")):
        return False
    for comp in path.split("/"):
        if not comp or comp in (".", "..") or len(comp) > max_component:
            return False
    return True


def reserved_rel_path(path: str) -> bool:
    return path == "var/lib/pkg" or path.startswith("var/lib/pkg/")


def check_name(value, field: str) -> str:
    if not isinstance(value, str):
        raise BuildError(f"{field} must be a string")
    if not valid_name(value):
        raise BuildError(
            f"invalid {field} {value!r}: v1 names are 1..{MAX_NAME} bytes, "
            "start with [a-z0-9], and use [a-z0-9._+-]"
        )
    return value


RELATION_OPS = (">=", ">", "=", "<", "<=")


def normalize_relation(item, field: str) -> dict:
    """Return one relation as {name, op, version}.

    A plain string is an unconstrained relation (op/version empty).  An object
    must carry exactly name/op/version; op is one of >= > = < <= and version
    uses the v1 version grammar.  The v1 payload still carries only names; the
    object form is metadata for the v3 index and the guest resolver.
    """
    if isinstance(item, str):
        return {"name": check_name(item, field), "op": "", "version": ""}
    if not isinstance(item, dict):
        raise BuildError(
            f"{field} entries must be a package name or an object with "
            "name/op/version"
        )
    extra = set(item) - {"name", "op", "version"}
    missing = {"name", "op", "version"} - set(item)
    if extra or missing:
        raise BuildError(
            f"{field} relation objects require exactly name/op/version"
        )
    name = check_name(item["name"], field)
    op = item["op"]
    version = item["version"]
    if op not in RELATION_OPS:
        raise BuildError(
            f"{field} relation {name}: op must be one of >= > = < <="
        )
    if not isinstance(version, str) or not valid_version(version):
        raise BuildError(
            f"{field} relation {name}: invalid version {version!r}"
        )
    return {"name": name, "op": op, "version": version}


def relation_json(rel: dict):
    """Canonical sidecar/index shape: a name for unconstrained relations."""
    if not rel["op"]:
        return rel["name"]
    return {"name": rel["name"], "op": rel["op"], "version": rel["version"]}


def relation_names(value, field: str) -> list[str]:
    """Validate a sidecar relation array and return its names."""
    if value is None:
        return []
    if not isinstance(value, list):
        raise BuildError(f"{field} must be an array")
    if len(value) > MAX_RELATIONS:
        raise BuildError(f"{field} has {len(value)} entries (limit {MAX_RELATIONS})")
    out = [normalize_relation(item, field)["name"] for item in value]
    if len(set(out)) != len(out):
        raise BuildError(f"{field} contains a duplicate name")
    return out


def check_relation_list(value, field: str) -> list[dict]:
    if value is None:
        return []
    if not isinstance(value, list):
        raise BuildError(f"{field} must be an array of package names or relations")
    if len(value) > MAX_RELATIONS:
        raise BuildError(f"{field} has {len(value)} entries (limit {MAX_RELATIONS})")
    out = [normalize_relation(item, field) for item in value]
    names = [r["name"] for r in out]
    if len(set(names)) != len(names):
        raise BuildError(f"{field} contains a duplicate name")
    out.sort(key=lambda r: (r["name"], r["op"], r["version"]))
    return out


def load_manifest(path: str) -> dict:
    try:
        with open(path, "r", encoding="utf-8") as f:
            data = json.load(f)
    except OSError as exc:
        raise BuildError(f"cannot read manifest {path}: {exc}") from exc
    except ValueError as exc:
        raise BuildError(f"manifest {path} is not valid JSON: {exc}") from exc
    if not isinstance(data, dict):
        raise BuildError("manifest root must be a JSON object")

    name = check_name(data.get("name"), "name")
    version = data.get("version")
    if not isinstance(version, str) or not valid_version(version):
        raise BuildError(
            f"invalid version {version!r}: v1 versions are 1..{MAX_VERSION} bytes "
            "of [A-Za-z0-9._+-]"
        )
    description = data.get("description", "")
    if not isinstance(description, str) or not valid_description(description):
        raise BuildError(
            f"invalid description: v1 descriptions are 0..{MAX_DESC} printable ASCII bytes"
        )
    for field in ("license", "maintainer"):
        value = data.get(field)
        if not isinstance(value, str) or not value.strip():
            raise BuildError(f"{field} is required and must be a non-empty string")
        if any(ord(c) < 0x20 for c in value):
            raise BuildError(f"{field} must not contain control characters")
        if len(value) > MAX_META_FIELD:
            raise BuildError(f"{field} exceeds {MAX_META_FIELD} characters")
    arch = data.get("arch", "x86_64")
    if not isinstance(arch, str) or not valid_name(arch):
        raise BuildError(f"invalid arch {arch!r}: use the v1 name grammar")

    depends = check_relation_list(data.get("depends"), "depends")
    if len(depends) > MAX_DEPS:
        raise BuildError(f"depends has {len(depends)} entries (v1 limit {MAX_DEPS})")
    provides = check_relation_list(data.get("provides"), "provides")
    conflicts = check_relation_list(data.get("conflicts"), "conflicts")
    replaces = check_relation_list(data.get("replaces"), "replaces")
    own = {r["name"] for r in provides} | {name}
    self_conflict = own.intersection(r["name"] for r in conflicts)
    if self_conflict:
        raise BuildError(
            f"package {name} conflicts with itself ({sorted(self_conflict)[0]})"
        )
    self_replace = own.intersection(r["name"] for r in replaces)
    if self_replace:
        raise BuildError(
            f"package {name} replaces itself ({sorted(self_replace)[0]})"
        )

    scripts = data.get("scripts")
    if scripts not in (None, {}):
        raise BuildError(
            "install scripts are not supported: v1 has no script payload and "
            "the alpha design rejects rather than executes them"
        )
    signature = data.get("signature")
    if signature is not None:
        raise BuildError(
            "signatures are not implemented: remove the signature field; "
            "mkpkg.py never emits a fake signature"
        )

    files = data.get("files")
    if files is not None:
        if not isinstance(files, list) or not all(isinstance(v, str) for v in files):
            raise BuildError("files must be an array of staged relative paths")
        if len(set(files)) != len(files):
            raise BuildError("files contains a duplicate path")
        files = list(files)

    epoch = data.get("source_date_epoch")
    if epoch is not None and (not isinstance(epoch, int) or epoch < 0):
        raise BuildError("source_date_epoch must be a non-negative integer")

    return {
        "name": name,
        "version": version,
        "description": description,
        "license": data["license"],
        "maintainer": data["maintainer"],
        "arch": arch,
        "depends": depends,
        "provides": provides,
        "conflicts": conflicts,
        "replaces": replaces,
        "files": files,
        "source_date_epoch": epoch,
    }


def collect_tree(root: str, allowlist: list[str] | None,
                 fmt: int = 1) -> list[dict]:
    """Return sorted regular-file records; reject everything v1 cannot carry.

    Symlinks, special files, setuid/setgid/sticky modes, mode 0000 and empty
    directories are rejected loudly: silently dropping them would produce a
    package that does not match the staged tree.  v2 raises only the
    count/size bounds; the entry encoding and path rules are unchanged.
    """
    lim = FORMATS[fmt]
    if not os.path.isdir(root):
        raise BuildError(f"staging root is not a directory: {root}")
    files: list[dict] = []
    empty_dirs: list[str] = []
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        rel_dir = os.path.relpath(dirpath, root)
        if rel_dir == ".":
            rel_dir = ""
        if not dirnames and not filenames:
            empty_dirs.append(rel_dir or ".")
        for dirname in list(dirnames):
            full = os.path.join(dirpath, dirname)
            if os.path.islink(full):
                raise BuildError(f"symbolic-link directory is not representable: {full}")
        for filename in filenames:
            full = os.path.join(dirpath, filename)
            rel = os.path.join(rel_dir, filename) if rel_dir else filename
            rel = rel.replace(os.sep, "/")
            st = os.lstat(full)
            if stat.S_ISLNK(st.st_mode):
                raise BuildError(f"symbolic link is not representable in v1: {rel}")
            if not stat.S_ISREG(st.st_mode):
                raise BuildError(f"not a regular file: {rel}")
            mode = stat.S_IMODE(st.st_mode)
            if mode & 0o7000:
                raise BuildError(
                    f"{rel}: special mode bits {mode:04o} cannot be encoded "
                    "(v1 mode is 0..0777)"
                )
            if mode == 0:
                raise BuildError(
                    f"{rel}: mode 0000 cannot be encoded (v1 uses mode 0 as "
                    "'do not chmod')"
                )
            if not valid_rel_path(rel, lim["component"]):
                raise BuildError(
                    f"unsafe or invalid staged path {rel!r}: {lim['label']} "
                    f"requires a relative path <= {MAX_PATH} bytes with "
                    f"components <= {lim['component']} and [A-Za-z0-9._+/-]"
                )
            if reserved_rel_path(rel):
                raise BuildError(f"staged path is inside the package database: {rel}")
            files.append({"path": rel, "mode": mode, "size": st.st_size, "host": full})
    if empty_dirs:
        raise BuildError(
            "empty directories are not representable in v1: "
            + ", ".join(sorted(empty_dirs))
        )
    files.sort(key=lambda f: f["path"].encode("ascii"))
    if len(files) > lim["entries"]:
        raise BuildError(
            f"staged tree has {len(files)} files ({lim['label']} limit {lim['entries']})"
        )
    if not files:
        raise BuildError("staged tree has no regular files")
    seen = set()
    for f in files:
        if f["path"] in seen:
            raise BuildError(f"duplicate staged path {f['path']}")
        seen.add(f["path"])
        if f["size"] > lim["entry_size"]:
            raise BuildError(
                f"{f['path']} is {f['size']} bytes "
                f"({lim['label']} per-entry limit {lim['entry_size']})"
            )
    total = sum(f["size"] for f in files)
    if total > lim["total_size"]:
        raise BuildError(
            f"payload is {total} bytes "
            f"({lim['label']} total limit {lim['total_size']})"
        )
    if allowlist is not None:
        for path in allowlist:
            if not valid_rel_path(path, lim["component"]):
                raise BuildError(f"manifest lists an unsafe path: {path!r}")
        wanted = set(allowlist)
        got = {f["path"] for f in files}
        missing = sorted(wanted - got)
        extra = sorted(got - wanted)
        if missing:
            raise BuildError("manifest lists missing staged files: " + ", ".join(missing))
        if extra:
            raise BuildError("staged tree has files not listed in manifest: " + ", ".join(extra))
    return files


def implied_directories(files: list[dict], fmt: int = 1) -> list[str]:
    lim = FORMATS[fmt]
    dirs = set()
    for f in files:
        parts = f["path"].split("/")[:-1]
        for i in range(1, len(parts) + 1):
            dirs.add("/".join(parts[:i]))
    if len(dirs) > lim["dirs"]:
        raise BuildError(
            f"package implies {len(dirs)} directories "
            f"({lim['label']} limit {lim['dirs']})"
        )
    return sorted(dirs)


def digest_file(path: str, expect_size: int) -> tuple[str, int]:
    """Stream one file once and return (sha256 hex, CRC-32C).

    A real desktop package is ~250 MiB and contains a 43 MiB DSO; holding
    every payload in a Python list doubled the builder's peak memory.  This
    keeps only one 1 MiB chunk live.
    """
    h = hashlib.sha256()
    crc = 0xFFFFFFFF
    size = 0
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
            crc = crc32c_update(crc, chunk)
            size += len(chunk)
    if size != expect_size:
        raise BuildError(f"{path} changed while it was being read")
    return h.hexdigest(), crc ^ 0xFFFFFFFF


def build_package_bytes(
    root: str,
    meta: dict,
    fmt: int = 1,
) -> tuple[bytes, list[dict], list[str]]:
    lim = FORMATS[fmt]
    files = collect_tree(root, meta["files"], fmt)
    dirs = implied_directories(files, fmt)
    for f in files:
        f["sha256"], f["crc32c"] = digest_file(f["host"], f["size"])

    out = bytearray()
    out += lim["magic"]
    out += u32(lim["version"])
    out += u32(FLAGS)
    for value in (meta["name"], meta["version"], meta["description"]):
        raw = value.encode("ascii")
        out += u32(len(raw))
        out += raw
    out += u32(len(meta["depends"]))
    for dep in meta["depends"]:
        raw = dep["name"].encode("ascii")
        out += u32(len(raw))
        out += raw
    out += u32(len(files))
    for f in files:
        path = f["path"].encode("ascii")
        out += u32(len(path))
        out += path
        out += u32(f["mode"])
        out += u64(f["size"])
        out += u32(f["crc32c"])
        with open(f["host"], "rb") as fh:
            for chunk in iter(lambda: fh.read(1024 * 1024), b""):
                out += chunk
    out += TRAILER
    if len(out) > lim["package_file"]:
        raise BuildError(
            f"package would be {len(out)} bytes "
            f"({lim['label']} file limit {lim['package_file']})"
        )
    return bytes(out), files, dirs


def make_sidecar(
    meta: dict,
    raw: bytes,
    files: list[dict],
    dirs: list[str],
    filename: str,
    source_date_epoch: int,
    fmt: int = 1,
) -> dict:
    entries = []
    for f in files:
        entries.append(
            {
                "path": f["path"],
                "mode": f"{f['mode']:04o}",
                "size": f["size"],
                "sha256": f["sha256"],
                "crc32c": f"{f['crc32c']:08x}",
                # v1 records no ownership.  These are the nominal values the
                # alpha design will use; the installer still runs as root and
                # the guest cannot chown.  Do not read this as enforcement.
                "uid": 0,
                "gid": 0,
            }
        )
    return {
        "metadata_version": METADATA_VERSION,
        "package_format": "fpkg-v2" if fmt == 2 else "fpkg-v1",
        "name": meta["name"],
        "version": meta["version"],
        "arch": meta["arch"],
        "license": meta["license"],
        "description": meta["description"],
        "maintainer": meta["maintainer"],
        "filename": filename,
        "size": len(raw),
        "sha256": sha256_bytes(raw),
        "installed_size": sum(f["size"] for f in files),
        "ownership_enforced": False,
        "files": entries,
        "directories": dirs,
        "depends": [relation_json(r) for r in meta["depends"]],
        "provides": [relation_json(r) for r in meta["provides"]],
        "conflicts": [relation_json(r) for r in meta["conflicts"]],
        "replaces": [relation_json(r) for r in meta["replaces"]],
        "scripts": None,
        "signature": None,
        "source_date_epoch": source_date_epoch,
        "generator": GENERATOR,
        "generator_version": GENERATOR_VERSION,
    }


def parse_package_bytes(raw: bytes) -> dict:
    """Strict v1/v2 parser mirroring the guest's reader."""
    # The magic decides the real bound; this pre-check must admit the larger
    # v1 package file (the Rust driver + LLVM + std closure is >512 MiB) so a
    # v1 package is not rejected as if it were a v2 one.
    if len(raw) < 32 or len(raw) > FORMATS[1]["package_file"]:
        raise BuildError("package size is outside the format bounds")
    off = 0

    def take(n: int) -> bytes:
        nonlocal off
        if n < 0 or off + n > len(raw):
            raise BuildError("truncated package")
        data = raw[off : off + n]
        off += n
        return data

    def u32read() -> int:
        return struct.unpack("<I", take(4))[0]

    def u64read() -> int:
        return struct.unpack("<Q", take(8))[0]

    def string(max_len: int, field: str) -> str:
        n = u32read()
        if n > max_len:
            raise BuildError(f"{field} length exceeds format limit")
        data = take(n)
        try:
            return data.decode("ascii")
        except UnicodeDecodeError as exc:
            raise BuildError(f"{field} is not ASCII") from exc

    magic = take(8)
    if magic == MAGIC:
        fmt = 1
    elif magic == MAGIC2:
        fmt = 2
    else:
        raise BuildError("bad package magic")
    lim = FORMATS[fmt]
    if len(raw) > lim["package_file"]:
        raise BuildError(
            f"package size {len(raw)} exceeds the {lim['label']} file limit"
        )
    if u32read() != lim["version"]:
        raise BuildError("unsupported package format version")
    if u32read() != FLAGS:
        raise BuildError("unsupported package flags")
    name = string(MAX_NAME, "name")
    if not valid_name(name):
        raise BuildError("invalid package name")
    version = string(MAX_VERSION, "version")
    if not valid_version(version):
        raise BuildError("invalid package version")
    description = string(MAX_DESC, "description")
    if not valid_description(description):
        raise BuildError("invalid package description")
    dep_count = u32read()
    if dep_count > MAX_DEPS:
        raise BuildError("too many dependencies")
    deps = []
    for _ in range(dep_count):
        dep = string(MAX_NAME, "dependency")
        if not valid_name(dep):
            raise BuildError("invalid dependency name")
        deps.append(dep)
    entry_count = u32read()
    if entry_count > lim["entries"]:
        raise BuildError(f"too many entries ({lim['label']} limit {lim['entries']})")
    files = []
    total = 0
    seen = set()
    for _ in range(entry_count):
        path = string(MAX_PATH, "entry path")
        if not valid_rel_path(path, lim["component"]):
            raise BuildError("unsafe or invalid entry path")
        if reserved_rel_path(path):
            raise BuildError("entry path is inside the package database")
        if path in seen:
            raise BuildError("duplicate entry path")
        seen.add(path)
        mode = u32read()
        if mode > 0o777:
            raise BuildError("mode has non-permission bits")
        size = u64read()
        if size > lim["entry_size"]:
            raise BuildError(f"entry size exceeds the {lim['label']} limit")
        total += size
        if total > lim["total_size"]:
            raise BuildError(f"total package payload exceeds the {lim['label']} limit")
        crc = u32read()
        data = take(size)
        got = crc32c(data)
        if got != crc:
            raise BuildError(
                f"payload CRC32C mismatch for {path}: {got:08x} != {crc:08x}"
            )
        files.append(
            {
                "path": path,
                "mode": mode,
                "size": size,
                "crc32c": crc,
                "sha256": sha256_bytes(data),
            }
        )
    if take(4) != TRAILER:
        raise BuildError("missing package trailer")
    if off != len(raw):
        raise BuildError("trailing bytes after package trailer")
    return {
        "name": name,
        "version": version,
        "description": description,
        "depends": deps,
        "format": fmt,
        "files": files,
        "size": len(raw),
        "sha256": sha256_bytes(raw),
        "installed_size": total,
    }


def sidecar_for(path: str) -> str:
    stem, _ = os.path.splitext(path)
    return stem + ".meta.json"


def write_atomic(path: str, data: bytes) -> None:
    directory = os.path.dirname(os.path.abspath(path)) or "."
    os.makedirs(directory, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=".mkpkg-", dir=directory)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
        os.chmod(tmp, 0o644)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def build(args) -> int:
    meta = load_manifest(args.manifest)
    epoch = args.source_date_epoch
    if epoch is None:
        value = os.environ.get("SOURCE_DATE_EPOCH")
        if value:
            try:
                epoch = int(value, 10)
            except ValueError as exc:
                raise BuildError(f"SOURCE_DATE_EPOCH is not an integer: {value!r}") from exc
        elif meta["source_date_epoch"] is not None:
            epoch = meta["source_date_epoch"]
        else:
            epoch = 0
    if epoch < 0:
        raise BuildError("source date epoch must be non-negative")

    if args.format not in FORMATS:
        raise BuildError(f"unsupported --format {args.format} (use 1 or 2)")
    fmt = args.format
    raw, files, dirs = build_package_bytes(args.root, meta, fmt)
    # Re-parse the bytes we are about to write: the builder must never emit a
    # package its own strict validator rejects.
    parsed = parse_package_bytes(raw)
    if parsed["format"] != fmt:
        raise BuildError("internal error: parsed format differs")
    want_deps = [r["name"] for r in meta["depends"]]
    if (parsed["name"], parsed["version"], parsed["depends"]) != (
        meta["name"],
        meta["version"],
        want_deps,
    ):
        raise BuildError("internal error: parsed package metadata differs")

    filename = os.path.basename(args.out)
    side = make_sidecar(meta, raw, files, dirs, filename, epoch, fmt)
    side_path = args.sidecar or sidecar_for(args.out)
    write_atomic(args.out, raw)
    write_atomic(side_path, canonical_json(side))
    with open(args.out, "rb") as f:
        written = f.read()
    if len(written) != len(raw) or sha256_bytes(written) != parsed["sha256"]:
        raise BuildError(f"{args.out}: write verification failed")
    with open(side_path, "rb") as f:
        if f.read() != canonical_json(side):
            raise BuildError(f"{side_path}: write verification failed")
    print(
        f"mkpkg: {args.out} ({len(raw)} bytes, {len(files)} files, "
        f"{parsed['installed_size']} payload bytes, sha256 {parsed['sha256']})"
    )
    print(
        f"mkpkg: {side_path} (metadata v2, {len(dirs)} directories, "
        f"unsigned)"
    )
    return 0


def verify(args) -> int:
    try:
        with open(args.verify, "rb") as f:
            raw = f.read(FORMATS[1]["package_file"] + 1)
    except OSError as exc:
        print(f"mkpkg: cannot read {args.verify}: {exc}", file=sys.stderr)
        return 2
    parsed = parse_package_bytes(raw)
    side_path = args.sidecar or sidecar_for(args.verify)
    if os.path.exists(side_path):
        try:
            with open(side_path, "r", encoding="utf-8") as f:
                side = json.load(f)
        except OSError as exc:
            raise BuildError(f"cannot read {side_path}: {exc}") from exc
        except ValueError as exc:
            raise BuildError(f"{side_path} is not valid JSON: {exc}") from exc
        if not isinstance(side, dict):
            raise BuildError(f"{side_path}: sidecar root is not an object")
        if side.get("scripts") not in (None, {}):
            raise BuildError(f"{side_path}: scripts are not supported")
        if side.get("signature") is not None:
            raise BuildError(f"{side_path}: signatures are not implemented")
        if side.get("metadata_version") != METADATA_VERSION:
            raise BuildError(f"{side_path}: metadata_version is not {METADATA_VERSION}")
        if side.get("sha256") != parsed["sha256"] or side.get("size") != parsed["size"]:
            raise BuildError(f"{side_path}: package size/sha256 does not match the file")
        if (side.get("name"), side.get("version")) != (
            parsed["name"],
            parsed["version"],
        ):
            raise BuildError(f"{side_path}: name/version does not match the package")
        if side.get("installed_size") != parsed["installed_size"]:
            raise BuildError(f"{side_path}: installed_size does not match")
        side_deps = relation_names(side.get("depends"), "sidecar depends")
        if side_deps != sorted(parsed["depends"]):
            raise BuildError(f"{side_path}: depends does not match the payload")
        for field in ("provides", "conflicts", "replaces"):
            relation_names(side.get(field), f"sidecar {field}")
        side_files = {f["path"]: f for f in side.get("files", [])}
        if set(side_files) != {f["path"] for f in parsed["files"]}:
            raise BuildError(f"{side_path}: file list does not match the package")
        for f in parsed["files"]:
            s = side_files[f["path"]]
            if (
                s.get("size") != f["size"]
                or s.get("sha256") != f["sha256"]
                or s.get("crc32c") != f"{f['crc32c']:08x}"
                or s.get("mode") != f"{f['mode']:04o}"
            ):
                raise BuildError(f"{side_path}: metadata differs for {f['path']}")
        check_name(side.get("name"), "sidecar name")
        check_name(side.get("arch"), "sidecar arch")
        print(f"mkpkg: verify OK {args.verify} -> {side_path}")
    else:
        print(f"mkpkg: verify OK {args.verify} (wire only; no sidecar at {side_path})")
    print(
        f"mkpkg: name={parsed['name']} version={parsed['version']} "
        f"files={len(parsed['files'])} bytes={parsed['installed_size']} "
        f"sha256={parsed['sha256']}"
    )
    return 0


def self_check() -> int:
    with tempfile.TemporaryDirectory(prefix="mkpkg-self-") as tmp:
        root = os.path.join(tmp, "root")
        os.makedirs(os.path.join(root, "bin"))
        os.makedirs(os.path.join(root, "etc"))
        with open(os.path.join(root, "bin", "t"), "wb") as f:
            f.write(b"self-check\n")
        os.chmod(os.path.join(root, "bin", "t"), 0o755)
        with open(os.path.join(root, "etc", "t.conf"), "wb") as f:
            f.write(b"mode=600\n")
        os.chmod(os.path.join(root, "etc", "t.conf"), 0o600)
        manifest = os.path.join(tmp, "package.json")
        with open(manifest, "w", encoding="utf-8") as f:
            json.dump(
                {
                    "name": "selftest",
                    "version": "1.0.0",
                    "description": "mkpkg self-check",
                    "license": "MIT",
                    "maintainer": "FerrumOS",
                    "depends": ["base"],
                },
                f,
            )
        out = os.path.join(tmp, "selftest-1.0.0-x86_64.fpkg")
        raw, files, dirs = build_package_bytes(root, load_manifest(manifest), 1)
        parsed = parse_package_bytes(raw)
        assert parsed["name"] == "selftest"
        assert parsed["depends"] == ["base"]
        assert [f["mode"] for f in parsed["files"]] == [0o755, 0o600]
        raw2, _, _ = build_package_bytes(root, load_manifest(manifest), 2)
        parsed2 = parse_package_bytes(raw2)
        assert parsed2["format"] == 2 and parsed2["name"] == "selftest"
        assert dirs == ["bin", "etc"]
        with open(out, "wb") as f:
            f.write(raw)
        assert crc32c(b"123456789") == 0xE3069283
        print(f"mkpkg: self-check OK ({len(raw)} bytes, {len(files)} files)")
    return 0


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--root", help="staged tree root")
    ap.add_argument("--manifest", help="package.json manifest")
    ap.add_argument("--out", help="output .fpkg path")
    ap.add_argument("--sidecar", help="metadata sidecar (default <stem>.meta.json)")
    ap.add_argument(
        "--format",
        type=int,
        default=1,
        help="package wire format: 1 (FERRPKG1, default) or 2 (FERRPKG2)",
    )
    ap.add_argument(
        "--source-date-epoch",
        type=int,
        default=None,
        help="deterministic timestamp for the sidecar (default $SOURCE_DATE_EPOCH or 0)",
    )
    ap.add_argument("--verify", help="parse and verify an existing .fpkg")
    ap.add_argument("--self-check", action="store_true")
    args = ap.parse_args(argv)

    try:
        if args.self_check:
            return self_check()
        if args.verify:
            if args.root or args.manifest or args.out:
                print("mkpkg: --verify cannot be combined with a build", file=sys.stderr)
                return 2
            return verify(args)
        missing = [
            name
            for name, value in (
                ("--root", args.root),
                ("--manifest", args.manifest),
                ("--out", args.out),
            )
            if not value
        ]
        if missing:
            print("mkpkg: missing " + ", ".join(missing), file=sys.stderr)
            return 2
        return build(args)
    except BuildError as exc:
        print(f"mkpkg: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
