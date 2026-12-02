#!/usr/bin/env python3
"""Fetch, verify and extract the pinned terminal-agent artifacts.

Downloads are cached under ``build/cli-agents/cache`` and verified against
``pins.json`` on every use.  Nothing is downloaded by the guest: the host
builds one FFS2 test image with these files and QEMU boots it offline.
"""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import tarfile
import tempfile
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
CACHE = os.path.join(BUILD, "cli-agents", "cache")
STAGE = os.path.join(BUILD, "cli-agents", "stage")
PINS_PATH = os.path.join(HERE, "pins.json")
TOOLS_STAMP = "cli-agents-artifacts-1"

# Runtime libraries that must come from the host.  The runtime is Node 22
# (Fedora 41, glibc 2.38+) and Claude Code's last Node entry point; both use
# the host's glibc 2.39 userland, the same shape the existing FerrumOS Linux
# tests stage.  Node's own libnode/libuv/c-ares/sqlite come from the Fedora
# RPMs under /cli/node/lib; the ICU/nghttp2 libraries the old Ubuntu Node 18
# package needed are not part of this runtime.
HOST_LIBS = [
    "libc.so.6", "libm.so.6", "libdl.so.2", "libpthread.so.0", "librt.so.1",
    "libresolv.so.2", "libnss_files.so.2", "libnss_dns.so.2",
    "libgcc_s.so.1", "libstdc++.so.6", "libz.so.1",
    "libbrotlidec.so.1", "libbrotlienc.so.1", "libbrotlicommon.so.1",
    "libssl.so.3", "libcrypto.so.3", "libpcre2-8.so.0",
]
HOST_LIB_DIRS = [
    "/lib/x86_64-linux-gnu", "/usr/lib/x86_64-linux-gnu",
    "/lib64", "/usr/lib64", "/lib", "/usr/lib",
]
LD_SO_CANDIDATES = [
    "/lib64/ld-linux-x86-64.so.2", "/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
    "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
]


class Fail(RuntimeError):
    pass


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def load_pins() -> dict:
    with open(PINS_PATH, "r", encoding="utf-8") as fh:
        return json.load(fh)


def _download(url: str, sha: str, dest: str, label: str) -> str:
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    if os.path.exists(dest) and sha256_file(dest) == sha:
        return dest
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    part = dest + ".part"
    print(f"cli-agents: fetch {label} ({url})", flush=True)
    try:
        req = urllib.request.Request(url, headers={
            "User-Agent": "ferrum-cli-agents/1 (+https://ferrumos.invalid)"})
        with urllib.request.urlopen(req, timeout=180) as resp, open(part, "wb") as out:
            shutil.copyfileobj(resp, out, 1 << 20)
    except Exception as exc:  # noqa: BLE001 - report URL and error
        try:
            os.unlink(part)
        except OSError:
            pass
        raise Fail(f"download failed for {url}: {exc}") from exc
    got = sha256_file(part)
    if got != sha:
        os.unlink(part)
        raise Fail(f"SHA-256 mismatch for {url}: got {got}, pinned {sha}")
    os.replace(part, dest)
    return dest


def _safe_tar_extract(tgz: str, dest: str) -> None:
    os.makedirs(dest, exist_ok=True)
    with tarfile.open(tgz, "r:gz") as tf:
        for member in tf.getmembers():
            name = member.name.replace("\\", "/")
            if name.startswith("/") or ".." in name.split("/"):
                raise Fail(f"unsafe path {member.name!r} in {tgz}")
            if member.isdir() or member.isfile() or member.issym() or member.islnk():
                tf.extract(member, dest)


def _run(cmd, cwd=None) -> None:
    r = subprocess.run(cmd, cwd=cwd, stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, text=True)
    if r.returncode != 0:
        raise Fail(f"{' '.join(cmd)} failed ({r.returncode}):\n{r.stdout[-2000:]}")


def _extract_deb(deb: str, dest: str) -> None:
    if shutil.which("dpkg-deb") is None:
        raise Fail("dpkg-deb is required to extract the Ubuntu Node/git packages")
    os.makedirs(dest, exist_ok=True)
    _run(["dpkg-deb", "-x", deb, dest])


def _extract_rpm(rpm: str, dest: str) -> None:
    if shutil.which("rpm2cpio") is None:
        raise Fail("rpm2cpio is required to extract the Fedora Node 22 packages "
                   "(install the host 'rpm2cpio' and 'cpio' packages)")
    if shutil.which("cpio") is None:
        raise Fail("cpio is required to extract the Fedora Node 22 packages")
    os.makedirs(dest, exist_ok=True)
    rpm2cpio = subprocess.Popen(["rpm2cpio", rpm], stdout=subprocess.PIPE)
    cpio = subprocess.Popen(["cpio", "-idm", "--quiet"], cwd=dest,
                            stdin=rpm2cpio.stdout, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT)
    rpm2cpio.stdout.close()
    out, _ = cpio.communicate()
    if rpm2cpio.wait() != 0 or cpio.returncode != 0:
        raise Fail(f"rpm2cpio/cpio failed for {rpm}:\n"
                   + out.decode("utf-8", "replace")[-2000:])


def _host_lib(name: str) -> str:
    env = os.environ.get("FERRUM_CLI_GLIBC_DIR")
    dirs = ([env] if env else []) + HOST_LIB_DIRS
    for d in dirs:
        p = os.path.join(d, name)
        if os.path.exists(p):
            return os.path.realpath(p)
    raise Fail(f"host runtime library {name} not found in {dirs}; the gate "
               "needs the glibc 2.39/OpenSSL/ICU userland used by the existing "
               "Linux-ABI tests (Ubuntu 24.04)")


def _ld_so() -> str:
    env = os.environ.get("FERRUM_CLI_LD_SO")
    cands = ([env] if env else []) + LD_SO_CANDIDATES
    for p in cands:
        if p and os.path.exists(p):
            return os.path.realpath(p)
    raise Fail("host ld-linux-x86-64.so.2 not found")


def glibc_version() -> str:
    out = subprocess.run(["ldd", "--version"], stdout=subprocess.PIPE,
                         stderr=subprocess.STDOUT, text=True).stdout
    # Ubuntu prints "ldd (Ubuntu GLIBC 2.39-0ubuntu8.12) 2.39"; other
    # distributions print a bare version on the first line.
    m = re.search(r"GLIBC[^0-9]*(\d+\.\d+)", out)
    if not m:
        m = re.search(r"\b(\d+\.\d+)\b", out)
    if m:
        return m.group(1)
    raise Fail("could not parse ldd --version")


class Artifacts:
    def __init__(self) -> None:
        self.pins = load_pins()
        self.cache = CACHE
        self.stage = STAGE
        self.paths: dict[str, str] = {}
        self.files: list[tuple[str, str, int]] = []  # (host, guest, mode)
        self.libs: dict[str, str] = {}

    # -- fetching -----------------------------------------------------
    def fetch(self) -> "Artifacts":
        os.makedirs(self.cache, exist_ok=True)
        os.makedirs(self.stage, exist_ok=True)
        self._fetch_opencode()
        self._fetch_claude_native()
        self._fetch_claude_js()
        self._fetch_node22()
        self._fetch_git()
        self._fetch_ripgrep()
        self._fetch_ca()
        self._host_runtime()
        return self

    def _cached(self, url: str, sha: str, label: str) -> str:
        base = os.path.basename(url.split("?")[0]) or label
        return _download(url, sha, os.path.join(self.cache, base), label)

    def _fetch_opencode(self) -> None:
        p = self.pins["opencode"]
        tgz = self._cached(p["url"], p["sha256"], "OpenCode 2.4.3 native")
        root = os.path.join(self.stage, "opencode")
        if not os.path.exists(os.path.join(root, p["binary"])):
            _safe_tar_extract(tgz, root)
        path = os.path.join(root, p["binary"])
        if sha256_file(path) != p["binary_sha256"]:
            raise Fail("OpenCode binary SHA-256 mismatch after extraction")
        self.paths["opencode"] = path

    def _fetch_claude_native(self) -> None:
        p = self.pins["claude_native"]
        tgz = self._cached(p["url"], p["sha256"], "Claude Code 2.1.332 native")
        root = os.path.join(self.stage, "claude-native")
        if not os.path.exists(os.path.join(root, p["binary"])):
            _safe_tar_extract(tgz, root)
        path = os.path.join(root, p["binary"])
        if sha256_file(path) != p["binary_sha256"]:
            raise Fail("Claude native binary SHA-256 mismatch after extraction")
        self.paths["claude_native"] = path

    def _fetch_claude_js(self) -> None:
        p = self.pins["claude_js"]
        tgz = self._cached(p["url"], p["sha256"], "Claude Code 2.1.112 cli.js")
        root = os.path.join(self.stage, "claude-js")
        if not os.path.exists(os.path.join(root, p["cli"])):
            _safe_tar_extract(tgz, root)
        path = os.path.join(root, p["cli"])
        if sha256_file(path) != p["cli_sha256"]:
            raise Fail("Claude cli.js SHA-256 mismatch after extraction")
        self.paths["claude_js"] = path

    def _fetch_node22(self) -> None:
        p = self.pins["node22"]
        root = os.path.join(self.stage, "node22")
        for pkg in p["packages"]:
            rpm = self._cached(pkg["url"], pkg["sha256"], pkg["name"])
            _extract_rpm(rpm, root)
        path = os.path.join(root, p["binary"])
        if sha256_file(path) != p["binary_sha256"]:
            raise Fail("Node 22 binary SHA-256 mismatch after extraction")
        self.paths["node22"] = path
        self.paths["node22_libnode"] = os.path.join(root, p["libnode"])
        if sha256_file(self.paths["node22_libnode"]) != p["libnode_sha256"]:
            raise Fail("Node 22 libnode SHA-256 mismatch after extraction")
        self.paths["node22_libuv"] = os.path.join(root, "usr/lib64/libuv.so.1.0.0")
        self.paths["node22_cares"] = os.path.join(root, "usr/lib64/libcares.so.2.19.4")
        self.paths["node22_sqlite"] = os.path.join(root, "usr/lib64/libsqlite3.so.0.8.6")
        self.paths["node22_icu"] = os.path.join(root, p["icu_data"])
        if sha256_file(self.paths["node22_icu"]) != p["icu_data_sha256"]:
            raise Fail("Node 22 ICU data SHA-256 mismatch after extraction")
        for key in ("node22_libuv", "node22_cares", "node22_sqlite"):
            if not os.path.exists(self.paths[key]):
                raise Fail(f"Node 22 package file missing: {self.paths[key]}")

    def _fetch_git(self) -> None:
        p = self.pins["git"]
        root = os.path.join(self.stage, "git")
        for pkg in p["packages"]:
            deb = self._cached(pkg["url"], pkg["sha256"], pkg["name"])
            _extract_deb(deb, root)
        self.paths["git"] = os.path.join(root, p["binary"])
        self.paths["git_core"] = os.path.join(root, p["core"])
        self.paths["git_templates"] = os.path.join(root, p["templates"])
        self.paths["git_pcre"] = os.path.join(root, p["pcre"])
        for key in ("git", "git_core", "git_templates", "git_pcre"):
            if not os.path.exists(self.paths[key]):
                raise Fail(f"git package file missing: {self.paths[key]}")

    def _fetch_ripgrep(self) -> None:
        p = self.pins["ripgrep"]
        tgz = self._cached(p["url"], p["sha256"], "ripgrep 16.0.0")
        root = os.path.join(self.stage, "ripgrep")
        if not os.path.exists(os.path.join(root, p["binary"])):
            _safe_tar_extract(tgz, root)
        path = os.path.join(root, p["binary"])
        if sha256_file(path) != p["binary_sha256"]:
            raise Fail("ripgrep binary SHA-256 mismatch after extraction")
        self.paths["ripgrep"] = path

    def _fetch_ca(self) -> None:
        p = self.pins["ca_bundle"]
        path = _download(p["url"], p["sha256"],
                         os.path.join(self.cache, "cacert.pem"), "Mozilla CA bundle")
        self.paths["ca"] = path

    def _host_runtime(self) -> None:
        self.paths["ld_so"] = _ld_so()
        ver = glibc_version()
        major, minor = (int(x) for x in ver.split(".")[:2])
        if (major, minor) < (2, 38):
            raise Fail(f"host glibc {ver} is older than the 2.38 required by "
                       "Ubuntu Node 18 / the staged runtime")
        self.paths["glibc_version"] = ver
        for name in HOST_LIBS:
            self.libs[name] = _host_lib(name)

    # -- staging manifest ---------------------------------------------
    def stage_manifest(self, extras: list[tuple[str, str, int]] | None = None) -> list[tuple[str, str, int]]:
        """Return (host path, guest path, mode) entries for the runtime FFS2.

        The native OpenCode/Claude Bun binaries live on their own read-only
        volume (`native_manifest`); `read_vfs_file` rejects them by size before
        reading, so keeping them out of this image makes the runtime image
        small and fast to mount.
        """
        extras = list(extras or [])
        if not self.paths:
            raise Fail("fetch() was not called")
        out: list[tuple[str, str, int]] = []

        def put(host: str, guest: str, mode: int = 0o644) -> None:
            out.append((host, guest, mode))

        # glibc loader + runtime.
        put(self.paths["ld_so"], "/lib64/ld-linux-x86-64.so.2", 0o755)
        for name, host in self.libs.items():
            put(host, f"/lib/{name}", 0o755 if name.endswith(".so.2") else 0o644)
        put(self.paths["git_pcre"], "/lib/libpcre2-8.so.0", 0o644)

        # Node 22: the runtime for the Claude Code npm entry point.
        put(self.paths["node22"], "/cli/node/bin/node", 0o755)
        put(self.paths["node22_libnode"], "/cli/node/lib/libnode.so.127", 0o644)
        put(self.paths["node22_libuv"], "/cli/node/lib/libuv.so.1", 0o644)
        put(self.paths["node22_cares"], "/cli/node/lib/libcares.so.2", 0o644)
        put(self.paths["node22_sqlite"], "/cli/node/lib/libsqlite3.so.0", 0o644)
        # Fedora splits the full-ICU data out of nodejs-libs.  Without it V8's
        # Intl.Segmenter path dereferences a null ICU object and SIGSEGVs;
        # NODE_ICU_DATA points the runtime at this file in the wrappers.
        put(self.paths["node22_icu"],
            "/usr/share/node-22/icudata/icudt77l.dat", 0o644)

        # Claude Code's last Node/npm entry point.  Stage the whole package,
        # not just cli.js: the npm tarball's package.json and vendor/ tree are
        # part of the real installation and are used by the CLI (the bundled
        # ripgrep is how `claude agents` finds user agents).
        claude_root = os.path.dirname(self.paths["claude_js"])
        for dirpath, _dirs, files in os.walk(claude_root):
            for name in sorted(files):
                host = os.path.join(dirpath, name)
                rel = os.path.relpath(host, claude_root).replace(os.sep, "/")
                mode = 0o755 if os.access(host, os.X_OK) else 0o644
                put(host, f"/cli/claude/{rel}", mode)

        # git + ripgrep.
        put(self.paths["git"], "/cli/git/bin/git", 0o755)
        for root, guest_root in ((self.paths["git_core"], "/cli/git/libexec/git-core"),
                                 (self.paths["git_templates"], "/cli/git/share/git-core/templates")):
            for dirpath, _dirs, files in os.walk(root):
                for name in files:
                    host = os.path.join(dirpath, name)
                    rel = os.path.relpath(host, root).replace(os.sep, "/")
                    put(host, f"{guest_root}/{rel}", 0o755)
        put(self.paths["ripgrep"], "/cli/bin/rg", 0o755)

        # CA bundle (public roots); the per-run test CA is appended later.
        # Ubuntu OpenSSL (also used by the staged libssl) opens its default
        # certificate directory even when SSL_CERT_FILE is set, so stage the
        # same bundle in both layouts.  Fedora Node's interest is covered too.
        put(self.paths["ca"], "/etc/ssl/certs/ca-certificates.crt", 0o644)
        put(self.paths["ca"], "/usr/lib/ssl/certs/ca-certificates.crt", 0o644)
        put(self.paths["ca"], "/etc/pki/tls/certs/ca-bundle.crt", 0o644)
        keep = os.path.join(CACHE, "home-keep")
        if not os.path.exists(keep):
            os.makedirs(CACHE, exist_ok=True)
            with open(keep, "w") as fh:
                fh.write("keep\n")
        put(keep, "/home/cli/.keep", 0o644)
        out.extend(self._guest_files())
        out.extend(extras)
        return out

    def native_manifest(self) -> list[tuple[str, str, int]]:
        """The upstream standalone agent binaries, on their own read-only FFS2.

        Both are Bun single-file ET_EXEC images at 0x200000, 275 MiB and
        384 MiB.  They are staged and executed so the gate records the exact
        kernel rejection instead of hiding them; they are not part of the
        runnable runtime volume.
        """
        return [
            (self.paths["opencode"], "/opencode", 0o755),
            (self.paths["claude_native"], "/claude", 0o755),
        ]

    def _guest_files(self) -> list[tuple[str, str, int]]:
        """Committed wrappers/probes, staged with the same modes as the repo."""
        guest_dir = os.path.join(HERE, "guest")
        # dash comes from the host; the guest/ tree holds wrappers and probes.
        wrappers = {"node", "claude", "claude-tui", "claude-fresh",
                    "claude-local", "git"}
        out: list[tuple[str, str, int]] = []
        host_dash = shutil.which("dash")
        if not host_dash:
            raise Fail("host /usr/bin/dash is required for the guest wrappers")
        out.append((os.path.realpath(host_dash), "/bin/dash", 0o755))
        for name in sorted(os.listdir(guest_dir)):
            host = os.path.join(guest_dir, name)
            if not os.path.isfile(host):
                continue
            mode = 0o755 if name.endswith((".sh", ".mjs", ".js")) else 0o644
            if name in wrappers:
                out.append((host, f"/cli/bin/{name}", 0o755))
            else:
                out.append((host, f"/cli/guest/{name}", mode))
        return out


if __name__ == "__main__":
    a = Artifacts().fetch()
    print("glibc", a.paths["glibc_version"])
    for key in ("opencode", "claude_native", "claude_js", "node22",
                "git", "ripgrep", "ca"):
        print(f"{key}: {a.paths[key]}")
