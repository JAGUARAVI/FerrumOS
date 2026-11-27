#!/usr/bin/env python3
"""Prove the bundle walk equals the pinned tarball, and excludes runtime state.

The shared cache at compat/firefox/cache is used by parallel test runs, so a
live Firefox can leave `updated/` (a full duplicate bundle), `updates/`,
`.parentlock`, `active-update.xml` and `updates.xml` behind.  None of those are
in the pinned tarball, and walking them both bloated /firefox and made the image
build abort with a racing FileNotFoundError.

Two checks:
  1. the walk yields exactly the file set of the pinned tarball (so the skip
     list never drops a shipped file -- `update-settings.ini` is shipped);
  2. no walked path is under `updated/`/`updates/` or is a skip file.

Run: python3 tests/firefox/bundle_walk_test.py [BUNDLE_DIR] [TARBALL]
"""
import importlib.util
import os
import subprocess
import sys
import tarfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
MODULE = os.path.join(ROOT, "compat", "firefox", "make_image.py")
BUNDLE = os.path.join(ROOT, "compat", "firefox", "cache", "firefox")
TARBALL = os.path.join(ROOT, "compat", "firefox", "cache",
                       "firefox-160.0.1.tar.xz")


def load_module():
    spec = importlib.util.spec_from_file_location("make_image", MODULE)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def tarball_files(path):
    """Top-level-relative member paths of the pinned bundle tarball."""
    names = set()
    try:
        with tarfile.open(path, "r:xz") as tf:
            for m in tf:
                if not m.isfile():
                    continue
                parts = m.name.lstrip("./").split("/", 1)
                if len(parts) == 2:
                    names.add(parts[1])
    except (OSError, tarfile.TarError):
        return None
    return names


def main(argv):
    bundle = argv[1] if len(argv) > 1 else BUNDLE
    tarball = argv[2] if len(argv) > 2 else TARBALL
    if not os.path.isdir(bundle):
        print("SKIP bundle_walk: no bundle at %s" % bundle)
        return 0
    mod = load_module()

    walked = {}
    for host, rel in mod.walk_files(bundle):
        walked[rel] = host
    total = sum(os.path.getsize(h) for h in walked.values())
    print("walked %d files, %.1f MiB" % (len(walked), total / 1048576.0))

    bad = [r for r in walked
           if r.replace("\\", "/").split("/")[0] in mod.BUNDLE_SKIP_DIRS
           or os.path.basename(r) in mod.BUNDLE_SKIP_FILES]
    if bad:
        print("FAIL walked %d excluded entries, e.g. %s" % (len(bad), bad[:3]))
        return 1
    print("PASS no updated/, updates/, .parentlock or update-xml")

    want = tarball_files(tarball)
    if want is None:
        print("SKIP tarball comparison (no %s)" % tarball)
        return 0
    got = set(walked)
    extra = sorted(got - want)
    missing = sorted(want - got)
    if extra or missing:
        print("FAIL walk != pinned tarball")
        print("  walked but not shipped: %s" % extra[:10])
        print("  shipped but not walked: %s" % missing[:10])
        return 1
    print("PASS walk == pinned tarball (%d files)" % len(want))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
