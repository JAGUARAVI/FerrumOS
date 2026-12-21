#!/usr/bin/env python3
"""Build a deterministic FerrumOS package repository index (metadata v2).

The alpha repository is a directory of v1 `.fpkg` files plus one
`<stem>.meta.json` sidecar per package (see tools/mkpkg.py).  This tool
re-verifies every package file and its sidecar, then writes `index.json`:

    {
      "index_version": 3,
      "signed": false,
      "signature": null,
      "repo": {
        "name": "ferrum-alpha", "channel": "alpha", "arch": "x86_64",
        "base": "ferrum-0.1.0-alpha.1", "generated": "...",
        "generator": "tools/mkpkgindex.py", "generator_version": 1
      },
      "packages": [ <metadata v2 objects, sorted by name/version/arch> ]
    }

There is no signing implementation in the tree.  The index is explicitly
unsigned and `--sign-key` fails instead of emitting a fake signature.  This
is integrity metadata, not an authenticity claim; a `SHA256SUMS` file has the
same limitation.

All package paths in the index are relative filenames.  Bytes are stable for
the same input bytes, `--generated` value and package set: packages are sorted
by name, then the guest's run-based version order, then arch, and JSON keys are
sorted.

Usage:
    tools/mkpkgindex.py --dir build/packages
    tools/mkpkgindex.py --dir build/packages --out build/packages/index.json \
        --repo-name ferrum-alpha --channel alpha --base ferrum-0.1.0-alpha.1 \
        --generated 2026-01-01T00:00:00Z --strict --require-canonical
"""

from __future__ import annotations

import argparse
import datetime
import functools
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mkpkg  # noqa: E402

INDEX_VERSION = 3
GENERATOR = "tools/mkpkgindex.py"
GENERATOR_VERSION = 1
DEFAULT_GENERATED = "1970-01-01T00:00:00Z"


class IndexError_(Exception):
    pass


def rel_name(path: str) -> str:
    return os.path.basename(path)


def canonical_filename(name: str, version: str, arch: str) -> str:
    return f"{name}-{version}-{arch}.fpkg"


def load_sidecar(path: str) -> dict:
    try:
        with open(path, "r", encoding="utf-8") as f:
            data = json.load(f)
    except OSError as exc:
        raise IndexError_(f"cannot read sidecar {path}: {exc}") from exc
    except ValueError as exc:
        raise IndexError_(f"sidecar {path} is not valid JSON: {exc}") from exc
    if not isinstance(data, dict):
        raise IndexError_(f"sidecar {path} root is not an object")
    return data


def string_field(side: dict, field: str, allow_empty: bool = False) -> str:
    value = side.get(field)
    if not isinstance(value, str) or (not allow_empty and not value):
        raise IndexError_(f"{field} is missing or not a string")
    if any(ord(c) < 0x20 for c in value):
        raise IndexError_(f"{field} contains a control character")
    return value


def relation_list(side: dict, field: str, name: str, provides: list[str]) -> list:
    """Validate one relation array and return its canonical index shape.

    v3 accepts a plain name (unconstrained) or {name, op, version}; the
    canonical index keeps the input shape so an old v2 string-only index and a
    v3 constrained index share the same reader.  Names are unique.
    """
    value = side.get(field)
    if value is None:
        value = []
    if not isinstance(value, list):
        raise IndexError_(f"{field} must be an array")
    try:
        rels = [mkpkg.normalize_relation(item, field) for item in value]
    except mkpkg.BuildError as exc:
        raise IndexError_(str(exc)) from exc
    names = [r["name"] for r in rels]
    if len(names) > mkpkg.MAX_RELATIONS:
        raise IndexError_(f"{field} exceeds {mkpkg.MAX_RELATIONS} entries")
    if len(set(names)) != len(names):
        raise IndexError_(f"{field} contains a duplicate name")
    own = set(provides) | {name}
    if field == "conflicts" and own.intersection(names):
        raise IndexError_(f"{name}: conflicts names itself")
    if field == "replaces" and own.intersection(names):
        raise IndexError_(f"{name}: replaces names itself")
    rels.sort(key=lambda r: (r["name"], r["op"], r["version"]))
    return [mkpkg.relation_json(r) for r in rels]


def validate_sidecar(side: dict, path: str, parsed: dict) -> dict:
    if side.get("metadata_version") != mkpkg.METADATA_VERSION:
        raise IndexError_(f"{path}: metadata_version is not {mkpkg.METADATA_VERSION}")
    side_format = side.get("package_format")
    if side_format not in ("fpkg-v1", "fpkg-v2"):
        raise IndexError_(f"{path}: package_format is not fpkg-v1/fpkg-v2")
    # The sidecar and the wire must agree: a v2 package is indexed as v2.
    wire_format = "fpkg-v2" if parsed.get("format", 1) == 2 else "fpkg-v1"
    if side_format != wire_format:
        raise IndexError_(
            f"{path}: sidecar says {side_format} but the payload is {wire_format}")
    name = string_field(side, "name")
    if not mkpkg.valid_name(name) or name != parsed["name"]:
        raise IndexError_(f"{path}: sidecar name does not match the package")
    version = string_field(side, "version")
    if not mkpkg.valid_version(version) or version != parsed["version"]:
        raise IndexError_(f"{path}: sidecar version does not match the package")
    arch = string_field(side, "arch")
    if not mkpkg.valid_name(arch):
        raise IndexError_(f"{path}: invalid arch")
    for field in ("license", "maintainer"):
        value = string_field(side, field)
        if len(value) > mkpkg.MAX_META_FIELD:
            raise IndexError_(f"{path}: {field} exceeds {mkpkg.MAX_META_FIELD} characters")
    description = string_field(side, "description", allow_empty=True)
    if not mkpkg.valid_description(description):
        raise IndexError_(f"{path}: description exceeds the v1 description grammar")

    filename = string_field(side, "filename")
    if filename != rel_name(path) or "/" in filename or filename in (".", ".."):
        raise IndexError_(f"{path}: sidecar filename {filename!r} does not match the package file")
    if side.get("size") != parsed["size"]:
        raise IndexError_(f"{path}: sidecar size {side.get('size')} != {parsed['size']}")
    if side.get("sha256") != parsed["sha256"]:
        raise IndexError_(f"{path}: sidecar sha256 does not match the package bytes")
    if side.get("installed_size") != parsed["installed_size"]:
        raise IndexError_(f"{path}: sidecar installed_size does not match the payload")
    if side.get("ownership_enforced") is not False:
        raise IndexError_(f"{path}: v1 does not enforce ownership; ownership_enforced must be false")
    if side.get("scripts") not in (None, {}):
        raise IndexError_(f"{path}: scripts are not supported")
    if side.get("signature") is not None:
        raise IndexError_(f"{path}: signatures are not implemented")
    if not isinstance(side.get("source_date_epoch"), int) or side["source_date_epoch"] < 0:
        raise IndexError_(f"{path}: source_date_epoch must be a non-negative integer")
    if side.get("generator") != mkpkg.GENERATOR:
        raise IndexError_(f"{path}: unexpected generator")
    if side.get("generator_version") != mkpkg.GENERATOR_VERSION:
        raise IndexError_(f"{path}: unexpected generator_version")

    provides = relation_list(side, "provides", name, [])
    depends = relation_list(side, "depends", name, provides)
    conflicts = relation_list(side, "conflicts", name, provides)
    replaces = relation_list(side, "replaces", name, provides)
    dep_names = [mkpkg.normalize_relation(r, "depends")["name"] for r in depends]
    if len(dep_names) != len(parsed["depends"]) or dep_names != sorted(parsed["depends"]):
        raise IndexError_(f"{path}: sidecar depends does not match the v1 dependency list")

    side_files = side.get("files")
    if not isinstance(side_files, list):
        raise IndexError_(f"{path}: files must be an array")
    if len(side_files) != len(parsed["files"]):
        raise IndexError_(f"{path}: file count does not match the package")
    by_path = {}
    # FERRPKG2 raises the per-component path bound from 63 to 255 bytes (the
    # shared-mime-info database has 65-byte MIME names such as
    # vnd.openxmlformats-officedocument.presentationml.presentation.xml).
    component_max = (mkpkg.MAX_COMPONENT2 if side_format == "fpkg-v2"
                     else mkpkg.MAX_COMPONENT)
    for f in side_files:
        if not isinstance(f, dict):
            raise IndexError_(f"{path}: file entry is not an object")
        p = f.get("path")
        if not isinstance(p, str) or not mkpkg.valid_rel_path(p, component_max):
            raise IndexError_(f"{path}: invalid file path")
        if p in by_path:
            raise IndexError_(f"{path}: duplicate file {p}")
        by_path[p] = f
    if set(by_path) != {f["path"] for f in parsed["files"]}:
        raise IndexError_(f"{path}: sidecar file list does not match the package")
    for f in parsed["files"]:
        s = by_path[f["path"]]
        if s.get("size") != f["size"]:
            raise IndexError_(f"{path}: size mismatch for {f['path']}")
        if s.get("sha256") != f["sha256"]:
            raise IndexError_(f"{path}: sha256 mismatch for {f['path']}")
        if s.get("crc32c") != f"{f['crc32c']:08x}":
            raise IndexError_(f"{path}: crc32c mismatch for {f['path']}")
        if s.get("mode") != f"{f['mode']:04o}":
            raise IndexError_(f"{path}: mode mismatch for {f['path']}")
        if s.get("uid") != 0 or s.get("gid") != 0:
            raise IndexError_(f"{path}: v1 cannot carry uid/gid; expected 0/0 for {f['path']}")

    dirs = side.get("directories")
    if not isinstance(dirs, list) or not all(isinstance(d, str) for d in dirs):
        raise IndexError_(f"{path}: directories must be an array of strings")
    if dirs != sorted(dirs):
        raise IndexError_(f"{path}: directories are not sorted")
    expected_dirs = set()
    for f in parsed["files"]:
        parts = f["path"].split("/")[:-1]
        for i in range(1, len(parts) + 1):
            expected_dirs.add("/".join(parts[:i]))
    if set(dirs) != expected_dirs:
        raise IndexError_(f"{path}: directories do not match the payload paths")

    return {
        "metadata_version": 2,
        "package_format": "fpkg-v2" if parsed.get("format", 1) == 2 else "fpkg-v1",
        "name": name,
        "version": version,
        "arch": arch,
        "license": side["license"],
        "description": description,
        "maintainer": side["maintainer"],
        "filename": filename,
        "size": parsed["size"],
        "sha256": parsed["sha256"],
        "installed_size": parsed["installed_size"],
        "ownership_enforced": False,
        "files": [
            {
                "path": s["path"],
                "mode": s["mode"],
                "size": s["size"],
                "sha256": s["sha256"],
                "crc32c": s["crc32c"],
                "uid": 0,
                "gid": 0,
            }
            for s in sorted(side_files, key=lambda x: x["path"].encode("ascii"))
        ],
        "directories": list(dirs),
        "depends": depends,
        "provides": provides,
        "conflicts": conflicts,
        "replaces": replaces,
        "scripts": None,
        "signature": None,
        "source_date_epoch": side["source_date_epoch"],
        "generator": mkpkg.GENERATOR,
        "generator_version": mkpkg.GENERATOR_VERSION,
    }


def version_cmp(a: str, b: str) -> int:
    """The guest's run-based version order (docs/USERLAND.md)."""
    ab, bb = a.encode("ascii"), b.encode("ascii")
    ia = ib = 0
    while ia < len(ab) or ib < len(bb):
        if ia >= len(ab):
            return -1
        if ib >= len(bb):
            return 1
        na = ab[ia : ia + 1].isdigit()
        nb = bb[ib : ib + 1].isdigit()
        sa, sb = ia, ib
        while ia < len(ab) and ab[ia : ia + 1].isdigit() == na:
            ia += 1
        while ib < len(bb) and bb[ib : ib + 1].isdigit() == nb:
            ib += 1
        ra, rb = ab[sa:ia], bb[sb:ib]
        if na and nb:
            va, vb = int(ra), int(rb)
            if va != vb:
                return -1 if va < vb else 1
        elif not na and not nb:
            if ra != rb:
                return -1 if ra < rb else 1
        elif na:
            return 1
        else:
            return -1
    return 0


def scan(directory: str, strict: bool, require_canonical: bool,
         compact: bool = False) -> tuple[list[dict], list[str]]:
    if not os.path.isdir(directory):
        raise IndexError_(f"package directory not found: {directory}")
    warnings: list[str] = []
    packages: list[dict] = []
    names = sorted(n for n in os.listdir(directory) if n.endswith(".fpkg"))
    if not names:
        raise IndexError_(f"no .fpkg files in {directory}")
    seen_id = {}
    seen_file = set()
    for filename in names:
        path = os.path.join(directory, filename)
        if filename in seen_file:
            raise IndexError_(f"duplicate package filename {filename}")
        seen_file.add(filename)
        side_path = mkpkg.sidecar_for(path)
        if not os.path.exists(side_path):
            raise IndexError_(f"{filename}: missing metadata sidecar {os.path.basename(side_path)}")
        try:
            with open(path, "rb") as f:
                raw = f.read(mkpkg.MAX_PACKAGE_FILE + 1)
        except OSError as exc:
            raise IndexError_(f"cannot read {path}: {exc}") from exc
        parsed = mkpkg.parse_package_bytes(raw)
        side = load_sidecar(side_path)
        entry = validate_sidecar(side, path, parsed)
        if entry["size"] != len(raw) or entry["sha256"] != mkpkg.sha256_bytes(raw):
            raise IndexError_(f"{filename}: package changed while indexing")
        key = (entry["name"], entry["version"], entry["arch"])
        if key in seen_id:
            raise IndexError_(
                f"duplicate package identity {entry['name']} {entry['version']} "
                f"{entry['arch']} ({seen_id[key]} and {filename})"
            )
        seen_id[key] = filename
        want = canonical_filename(entry["name"], entry["version"], entry["arch"])
        if filename != want:
            if require_canonical:
                raise IndexError_(f"{filename}: expected canonical name {want}")
            warnings.append(f"{filename}: non-canonical package filename (expected {want})")
        packages.append(entry)

    def cmp_pkg(a: dict, b: dict) -> int:
        if a["name"] != b["name"]:
            return -1 if a["name"].encode("ascii") < b["name"].encode("ascii") else 1
        c = version_cmp(a["version"], b["version"])
        if c:
            return c
        if a["arch"] != b["arch"]:
            return -1 if a["arch"].encode("ascii") < b["arch"].encode("ascii") else 1
        return 0

    packages.sort(key=functools.cmp_to_key(cmp_pkg))

    # Repository-level relation checks.
    provided: dict[str, set[str]] = {}
    for p in packages:
        names = {mkpkg.normalize_relation(r, "provides")["name"] for r in p["provides"]}
        for n in names | {p["name"]}:
            provided.setdefault(n, set()).add(p["name"])
    available = set(provided)
    for p in packages:
        for dep in p["depends"]:
            dep_name = mkpkg.normalize_relation(dep, "depends")["name"]
            if dep_name not in available:
                msg = f"{p['name']} depends on {dep_name}, which is not provided by this repository"
                if strict:
                    raise IndexError_(msg)
                warnings.append(msg)
        for rel in p["conflicts"]:
            rel_name = mkpkg.normalize_relation(rel, "conflicts")["name"]
            targets = provided.get(rel_name, set()) - {p["name"]}
            if targets:
                msg = f"{p['name']} conflicts with {rel_name} (provided by {', '.join(sorted(targets))})"
                if strict:
                    raise IndexError_(msg)
                warnings.append(msg)
    if compact:
        # A compact index omits the per-file arrays.  The guest resolver only
        # reads name/version/description/size/installed_size/depends (the
        # per-file arrays are skipped), and the per-package `.meta.json`
        # sidecars remain the authoritative integrity manifest.  The full
        # index is 2.5 MiB for the Plasma closure while the guest parser
        # bounds index.json at 1 MiB; metadata-only is ~47 KiB.
        for p in packages:
            p.pop("files", None)
            p.pop("directories", None)
    return packages, warnings


def default_generated() -> str:
    value = os.environ.get("SOURCE_DATE_EPOCH")
    if value:
        try:
            epoch = int(value, 10)
        except ValueError as exc:
            raise IndexError_(f"SOURCE_DATE_EPOCH is not an integer: {value!r}") from exc
        if epoch < 0:
            raise IndexError_("SOURCE_DATE_EPOCH must be non-negative")
        return datetime.datetime.utcfromtimestamp(epoch).strftime("%Y-%m-%dT%H:%M:%SZ")
    return DEFAULT_GENERATED


def build(args) -> int:
    if args.sign_key:
        raise IndexError_(
            "signing is not implemented; refusing to emit a pretend signature. "
            "The index will carry signature: null and signed: false"
        )
    generated = args.generated or default_generated()
    packages, warnings = scan(args.dir, args.strict, args.require_canonical,
                              compact=args.compact)
    if args.arch:
        bad = [p["filename"] for p in packages if p["arch"] != args.arch]
        if bad:
            raise IndexError_(f"packages do not match --arch {args.arch}: {', '.join(bad)}")
    index = {
        "index_version": INDEX_VERSION,
        "signed": False,
        "signature": None,
        "repo": {
            "name": args.repo_name,
            "channel": args.channel,
            "arch": args.arch or "x86_64",
            "base": args.base,
            "generated": generated,
            "generator": GENERATOR,
            "generator_version": GENERATOR_VERSION,
        },
        "packages": packages,
    }
    out = args.out or os.path.join(args.dir, "index.json")
    mkpkg.write_atomic(out, mkpkg.canonical_json(index))
    for w in warnings:
        print(f"mkpkgindex: warning: {w}", file=sys.stderr)
    print(
        f"mkpkgindex: {out} ({len(packages)} packages, "
        f"{sum(p['size'] for p in packages)} package bytes, unsigned)"
    )
    if warnings:
        print(f"mkpkgindex: {len(warnings)} warning(s); use --strict to fail", file=sys.stderr)
    return 0


def self_check() -> int:
    assert version_cmp("1.0.10", "1.0.9") > 0
    assert version_cmp("1.1.0", "1.0.0") > 0
    assert version_cmp("1.0.0", "1.0") > 0
    assert version_cmp("1.01", "1.1") == 0
    print("mkpkgindex: self-check OK")
    return 0


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--dir", help="directory containing .fpkg and .meta.json files")
    ap.add_argument("--out", help="output index.json (default DIR/index.json)")
    ap.add_argument("--repo-name", default="ferrum-alpha")
    ap.add_argument("--channel", default="alpha")
    ap.add_argument("--arch", default="x86_64")
    ap.add_argument("--base", default="ferrum-0.1.0-alpha.1")
    ap.add_argument("--generated", help="index timestamp (default $SOURCE_DATE_EPOCH or epoch)")
    ap.add_argument("--strict", action="store_true", help="fail on missing deps/cross-package conflicts")
    ap.add_argument("--require-canonical", action="store_true")
    ap.add_argument("--sign-key", help="not implemented; always rejected")
    ap.add_argument("--compact", action="store_true",
                    help="omit per-file arrays from index.json (the package "
                         "sidecars remain the integrity manifest)")
    ap.add_argument("--self-check", action="store_true")
    args = ap.parse_args(argv)
    try:
        if args.self_check:
            return self_check()
        if not args.dir:
            print("mkpkgindex: --dir is required", file=sys.stderr)
            return 2
        return build(args)
    except (IndexError_, mkpkg.BuildError) as exc:
        print(f"mkpkgindex: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
