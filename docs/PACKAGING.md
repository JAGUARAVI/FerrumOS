# Packaging and release layer

This document owns the FerrumOS package format audit, the metadata-v2 /
repository-index design, the FFS2 install transaction model, the base-system
split and the alpha release asset manifest.  The shipped `pkg` command-line
behavior and the v1 wire grammar are still described in
[USERLAND.md](USERLAND.md); the code in `user/programs/pkg.rs` and
`tools/mkpkg.py` is the authority where this document and the code disagree.

Status vocabulary is defined in [README.md](README.md): **Implemented** means a
named gate exercises the path, **Bounded** means explicit limits, **Partial**
means some paths work, and **Design only** means no shipped implementation.

| Area | Status | Evidence / boundary |
|---|---|---|
| `.fpkg` v1 wire format and guest parser | **Implemented** | `user/programs/pkg.rs`, `tests/pkg/fpkg.py`, `make test-pkg` |
| `.fpkg` v2 (`FERRPKG2`) wire format and guest parser | **Implemented** | `tools/mkpkg.py --format 2`, `user/programs/pkg.rs`; host `test_v2_builder`, guest `make test-pkg` fixture, the 2665-entry `ferrum-gnome` install in `make test-gnome-pkg`, and the single-package toolchain install in `make test-toolchain-package` |
| installable GNOME package/session | **Bounded M1** | `tests/desktop/gnome_pkg.py`, `system/sessions/wayland-sessions/gnome.desktop`, `make test-gnome-pkg`; not a GNOME OS/GDM claim |
| v1 host builder `tools/mkpkg.py` | **Implemented** | `tests/pkg/pkg_host_test.py`, `make test-pkg-host`; the guest install matrix also installs one `mkpkg`-built fixture |
| v2 metadata sidecar (`.meta.json`) | **Implemented**; the guest consumes relation objects from the index, not the sidecar file | `tools/mkpkg.py`, `tools/mkpkgindex.py`, host tests |
| deterministic repository `index.json` | **Implemented** host artifact + **guest repository client** (`pkg repo/search/list --available/install/upgrade`) | `tools/mkpkgindex.py`, `tests/pkg/pkg_repo_test.py`, `make test-pkg-repo` |
| signatures / trust root | **Not implemented**; the tools emit `signature: null` and refuse `--sign-key` | no signing code in the tree; no fake signatures |
| HTTPS repository fetch | **Design only**; the browser has a native rustls stack, `pkg` does not link it | [BROWSER.md](BROWSER.md), `third_party/tls/` |
| atomic install/upgrade/remove | v1 transaction, backups and rollback **Implemented**; installed.db temp+rename, transaction lock, free-space precheck **Implemented**; automatic snapshot recovery **Design only** | `user/programs/pkg.rs`, `make test-pkg`, `make test-pkg-repo` |
| FFS2 crash backstop | FFS2 COW commits and `ffs2snap` **Implemented**; `pkg` does not invoke them automatically | [FILESYSTEM.md](FILESYSTEM.md), `make test-ffs2-snap` |
| release bundling | manifest and commands defined below; no `make release` target and no upload performed | this document |

## 1. Current `.fpkg` v1 audit

The tree has two wire formats.  `FERRPKG1` is the original little-endian,
uncompressed local-file format below; `FERRPKG2` (section 2.1) keeps the same
entry record and raises only the count/size/path bounds.  Both install only
local files and neither is compressed or signed.

| Element | v1 behavior |
|---|---|
| Magic / version / flags | `FERRPKG1`, version `1`, flags `0`; any other value is rejected |
| Identity | package name (1..48 bytes, starts `[a-z0-9]`, body `[a-z0-9._+-]`), version (1..32 bytes of `[A-Za-z0-9._+-]`), description (0..256 printable ASCII bytes) |
| Architecture / license / maintainer | **absent** from the wire format |
| Dependencies | at most 16 names; names only, **no version constraints**; the installer checks that a manifest with that name exists |
| Provides / conflicts / replaces | **absent** |
| Entries | at most 512; each is `path`, `u32 mode`, `u64 size`, `u32 CRC-32C`, then the raw payload bytes |
| Paths | relative, 1..200 bytes, components 1..63 bytes, `[A-Za-z0-9._+/-]`, no empty/`.`/`..` component; anything at or below `var/lib/pkg` is reserved |
| Modes | `0..0777`; `0` means the installer does **not** call `chmod`; no uid/gid, setuid/setgid/sticky bit, xattr or ACL |
| Sizes | 256 MiB per entry, 2 GiB total payload, 2 GiB + 64 MiB package file; no compression.  The raised caps carry compiler/linker payloads and shared libraries up to 208 MiB; the wire grammar is unchanged |
| Integrity | per-entry CRC-32C; no package-level digest and no SHA-256 on the wire |
| Trailer | exact `ENDP`, then exact end-of-file; trailing bytes are rejected |
| Manifest | `FPMANIFEST 1` at `<root>/var/lib/pkg/<name>.manifest`, ASCII line-oriented, at most 192 KiB; it lists name, version, description, file count/mode/size/CRC/path, created directories and dependency names |
| Install root | default `/disk`; `--root` must be a clean absolute path; package paths are always relative to that root |
| Reactions | install refuses an installed name; `--upgrade` requires a strictly greater run-based version; `--reinstall` requires equality; `--downgrade` requires a strictly lower version; `--force` only permits replacing an untracked regular file and never bypasses ownership or version checks |
| Removal | refuses while an installed database relation needs the package (including a provided virtual name and its version constraint); removes files, then the manifest and installed.db record, then directories it created (deepest first, non-empty directories left alone) |
| Database limit | per-package manifests remain (256-entry readdir scan); the authoritative `var/lib/pkg/installed.db` is a single temp+rename file with a 128-package / 2 MiB bound. There is no 31-package ceiling |
| Crash behavior | staged payloads and byte backups live in `<root>/var/lib/pkg/.txn-<pid>/`; handled failures restore replaced/obsolete files, delete new files and remove created directories; `pkg check` audits manifests against the tree.  There is no journal, database lock or crash replay |
| Durability | `pkg` does not call `fsync`; FFS2 commits every mutation through COW and its three flush barriers, so a finished mutation is already durable.  The manifest is written directly to its final name, not temp+rename (FFS2's same-boot readdir visibility forced that choice) |
| Trust | CRC-32C only.  A package is an integrity check, not an authenticated artifact.  A local package can overwrite any path under the selected root that is not reserved and not owned by another package (subject to `--force` for untracked files) |

### 1.1 Explicit v1 gaps

These are the missing features this alpha does not pretend to have:

1. no package-level or file-level SHA-256 on the v1 wire (the local repository index carries the package SHA-256 and the guest verifies it before install);
2. no architecture, license or maintainer fields in the payload (they exist in the index/sidecar);
3. no HTTPS/network repository fetch, mirror or rollback floor; repositories are local directories;
4. no signatures, key IDs, trust root, expiry or rollback protection;
5. version constraints exist only in the v3 index/sidecar relation objects; the v1 payload still carries names only;
6. no install/remove scripts or hooks, and no service/user creation;
7. no payload compression and no delta packages;
8. no files larger than 256 MiB, no payloads over 2 GiB and no package over
   2 GiB + 64 MiB;
9. no uid/gid, setuid/setgid preservation, xattrs, ACLs, file capabilities, hard links, symlinks or device nodes;
10. no multi-version installation: one installed.db record and one manifest exist per package name;
11. the transaction lock is a single O_EXCL file with a ten-minute/PID-liveness stale check; there is no resume or lock queue;
12. no automatic FFS2 snapshot creation, rollback or crash recovery in `pkg`;
13. the free-space precheck uses the mount table's `free_bytes` plus a 10% margin; it is an estimate, not an allocation reservation;
14. installed.db is bounded at 128 packages / 2 MiB; the manifest fallback still uses the 256-entry readdir window;
15. the repository index may be up to 4 MiB, matching `repo.rs`'s checked
    `MAX_INDEX_BYTES` (the 26-package toolchain index is about 1.6 MiB; a
    repository that also holds the 245 MiB `ferrum-gnome` package reaches
    1,095,224 bytes because that package alone records 3,410 file SHA-256
    entries worth 1,029,547 bytes).  `make test-pkg-repo` pins both sides and
    was run green: a 1,114,112-byte index loads (`base 1.0.0` resolves from
    `/disk/bigrepo`), while a 4,259,840-byte one is refused with
    `repository index size out of bounds` instead of being mapped;
16. no `fsync` call; a `/disk` install brackets its file operations with
    native `SYS_FS_TXN` (110), so FFS2 defers all COW metadata to one
    in-memory dirty overlay and publishes one superblock per package instead
    of one per operation (FFS2's COW commit remains the durability story);
17. no settings daemon; the Settings CLI is base, the Settings GUI ships in
    the optional desktop test image and the native editor/file tools are base.

The practical consequence is that v1 is a **local, trusted, root-run package
format**.  It is suitable for a demo package and for optional `/disk`
additions whose bytes are shipped with the release.  It is not a secure
distribution mechanism.

## 2. Metadata v2 and `.fpkg` v2 decision

### 2.1 `FERRPKG2`: same records, larger bounds

A package is one payload plus its sidecar:

```text
<name>-<version>-<arch>.fpkg          FERRPKG1 or FERRPKG2 payload
<name>-<version>-<arch>.meta.json     metadata v2 sidecar
```

The repository index is the v3 metadata the guest reads for search,
resolution and SHA-256/size verification; the per-package sidecar remains a
host artifact.  `FERRPKG2` exists because v1's 512-entry limit cannot carry a
real desktop runtime (the GNOME package has 2,665 files) or the whole in-guest
compiler toolchain (5,624 files, 1,175,632,108 payload bytes), and the 63-byte
component rule rejects real MIME names.  v1 stays the split
compiler/toolchain/desktop-part format; v2 adds 8,192 entries, 256 MiB/entry
(the same per-entry bound as v1, because real shared libraries must fit —
Ubuntu's `libLLVM.so.20.1` is 137 MiB and Mesa's radeonsi/nouveau/llvmpipe
drivers link it, and the Rust LLVM DSO is 199 MiB), 2 GiB total payload and
255-byte components.  Those v2 caps are the union of the desktop need
(~250 MiB GNOME closure) and the toolchain need (the 1.1 GiB single-package
fallback), so one package shape serves both.

| Element | v1 (`FERRPKG1`) | v2 (`FERRPKG2`) |
|---|---|---|
| Header | magic, `u32 version=1`, `u32 flags=0` | magic, `u32 version=2`, `u32 flags=0` |
| Entry record | `path`, mode, `u64 size`, CRC-32C, payload | identical |
| Entries / dirs | 512 / 384 | 8192 / 1024 |
| Entry / payload / package | 256 MiB / 2 GiB / 2 GiB + 64 MiB | 256 MiB / 2 GiB / 2304 MiB |
| Path | 200 bytes, 63-byte components | 200 bytes, 255-byte components |
| Manifest | `FPMANIFEST 1` | `FPMANIFEST 1` plus `format 2` |

The guest parser (`user/programs/pkg.rs`) selects the bound set from the
magic; v1 manifests without a `format` line are still checked against the v1
bounds.  The `Pkg` record (8192 entries / 1024 dirs, ~2.1 MiB) and the
manifest text buffer live in a bounded 16 MiB demand-zero arena, not on the
2 MiB user stack; an install holds two records (candidate and installed) at
once.  Payload staging and transaction backups use 256 KiB writes (and the
package parser 4 MiB write transactions) so one FFS2 COW commit covers many
blocks instead of one per 4 KiB.

`tools/mkpkg.py --format 2` streams the package to disk (it never holds a
1.1 GiB payload in memory), hashing each file once through the
on-demand-compiled `tools/hosthash.c` helper; `--format auto` selects v2 only
when the tree exceeds a v1 ceiling, and `mkpkg --verify` streams the same
grammar without loading the file.  `make test-toolchain-package` installs the
single `ferrum-toolchain-1.0.0-x86_64.fpkg` into a fresh 2 GiB FFS2 image and
compiles/runs from the installed tree on BIOS and UEFI.

There is still no compression, detached signature, delta package or HTTPS
fetch in v2.  The wire format is not a trust mechanism.

### 2.2 Sidecar fields

`tools/mkpkg.py` writes canonical JSON (`sort_keys=True`, two-space indent,
ASCII escapes, one trailing LF).  Fields:

| Field | Meaning |
|---|---|
| `metadata_version` | `2` |
| `package_format` | `"fpkg-v1"` or `"fpkg-v2"`; says what the payload is, not what the metadata is |
| `name`, `version`, `arch` | identity; `arch` defaults to `x86_64` |
| `license`, `description`, `maintainer` | distribution metadata; `license` and `maintainer` are required by the builder, `description` keeps the v1 printable-ASCII grammar |
| `filename` | basename of the package file in the repository |
| `size` | package file bytes |
| `sha256` | SHA-256 of the whole package file |
| `installed_size` | sum of file payload sizes, not filesystem block usage |
| `ownership_enforced` | always `false` for v1: the guest has no uid/gid in the payload |
| `files[]` | sorted `path`, octal `mode` string, `size`, `sha256`, `crc32c`, nominal `uid`/`gid` (always 0) |
| `directories[]` | sorted parent directories implied by `files`; v1 installs them as needed and records the ones it creates |
| `depends[]`, `provides[]`, `conflicts[]`, `replaces[]` | sorted name arrays for alpha; see 2.3 |
| `scripts` | always `null`; non-empty scripts are rejected by the builder |
| `signature` | always `null`; see 2.5 |
| `source_date_epoch` | deterministic integer (default `SOURCE_DATE_EPOCH`, manifest value, or 0) |
| `generator`, `generator_version` | `tools/mkpkg.py`, `1` |

The JSON sidecar is not signed and not protected against replacement by
itself.  Its `sha256` field is useful only when the index or a release
checksum file is trusted independently.

### 2.3 Relations

Sidecars and the v3 index accept either a plain name (unconstrained) or a
relation object `{ "name": ..., "op": ">=", "version": ... }` with `op` in
`>= > = < <=`.  The v1 payload still carries the unique dependency names; the
index/sidecar preserve the constraint.  Old v2 indexes with string arrays are
still readable (the guest interprets them as unconstrained relations).

* `depends` — package names that must already be installed;
* `provides` — names or virtual names this package satisfies;
* `conflicts` — names that must not be installed at the same time;
* `replaces` — names whose files this package may take over.

The builder rejects a self-conflict/self-replace, duplicate names, invalid
names, and more than 32 entries per array.  The index warns about a dependency
that no indexed package provides and about a cross-package conflict; `--strict`
turns either into an error.  The guest resolver is still v1: it checks only
that a dependency **name** has a manifest, and it has no `provides`,
`conflicts` or `replaces` logic.

The guest resolver evaluates a relation with the existing run-based version
order, installs dependencies in topological order, and detects cycles, missing
providers, conflicts and `replaces`.  There is no backtracking: if two
constraints on the same name disagree, resolution fails with a named error
rather than trying another version.

### 2.4 Install scripts

Alpha **rejects** install scripts.  `mkpkg.py` fails on a non-empty `scripts`
object, and `mkpkgindex.py` rejects a sidecar whose `scripts` is not null.  The
reasons are concrete:

* the guest has no script interpreter guarantee at install time;
* a script runs as root and can mutate anything outside the package file list;
* the v1 transaction cannot roll back arbitrary script side effects;
* there is no signature/trust root that would make root script execution a
  defensible default.

Declarative post-install actions (create user, enable service) need a separate
signed, sandboxed design.

### 2.5 Signatures and trust root

There is **no signing implementation** in this tree.  The tools do not
pretend otherwise:

* every sidecar and the index carry `"signature": null`;
* the index carries `"signed": false`;
* `mkpkgindex.py --sign-key ...` exits non-zero with
  `signing is not implemented`;
* `mkpkg.py` rejects a non-null `signature` manifest field.

`SHA256SUMS` proves transfer integrity, not authorship.  A future design:

* detached Ed25519 signature over the canonical `index.json` bytes (which
  contain every package SHA-256 and size);
* a trust root staged read-only in the base image at
  `/etc/pkg/trusted-keys.d/<key-id>.pub`, with a key-expiry/rotation policy;
* the client refuses an unsigned index unless an explicit local-development
  flag is set, and never trusts a key learned from the repository;
* package signatures are optional once the index is signed because the index
  binds the whole package hash; a detached per-package signature is useful for
  offline transfer.

None of that is implemented.  There is no claimed authenticity for any alpha
asset.

### 2.6 Repository index

`tools/mkpkgindex.py` writes `index.json`:

```json
{
  "index_version": 3,
  "signed": false,
  "signature": null,
  "repo": {
    "name": "ferrum-alpha",
    "channel": "alpha",
    "arch": "x86_64",
    "base": "ferrum-0.1.0-alpha.1",
    "generated": "2026-01-01T00:00:00Z",
    "generator": "tools/mkpkgindex.py",
    "generator_version": 1
  },
  "packages": [
    { "metadata_version": 2, "package_format": "fpkg-v1",
      "name": "ferrum-wayland", "version": "0.1.0", "arch": "x86_64",
      "filename": "ferrum-wayland-0.1.0-x86_64.fpkg",
      "size": 430069, "sha256": "...", "installed_size": 429888,
      "files": [ "..." ], "directories": [ "bin" ],
      "depends": [], "provides": [ "ferrum-wayland", "wayland" ],
      "conflicts": [], "replaces": [], "scripts": null,
      "signature": null, "source_date_epoch": 1764547200 }
  ]
}
```

The scanner re-reads every package, parses the v1 wire strictly, recomputes the
package SHA-256/size and every file SHA-256/CRC-32C, and compares the sidecar.
It rejects a missing sidecar, a sidecar that disagrees with the bytes, a
duplicate `(name, version, arch)` identity, a duplicate filename and a fake
signature.  Packages are sorted by name, then the guest's run-based version
order, then arch; JSON keys and arrays are canonical.  The same inputs and
`--generated` value produce byte-identical `index.json` independent of the
directory path or `readdir` order.

`--strict` is intended for a closed test repository: it fails on a dependency
that no indexed package provides and on a cross-package conflict.  The alpha
release repository should use `--strict --require-canonical` only after
deciding that base packages are represented in the index; base components are
currently image content, not packages (section 5).

### 2.6 Installable desktop package: `ferrum-gnome`

The first real v2 package is `ferrum-gnome-46.2-x86_64.fpkg`
(243,998,995 bytes, 2665 files, 243,818,166 bytes installed, SHA-256
`54a67592533ba70823ac6dacab6110920a1d0f17c5029140204ba1f345b4b389`).
`tests/desktop/gnome_pkg.py` builds it from the same Ubuntu 24.04 GNOME
Shell 46.0 / mutter 46.2 / GJS 1.80.2 closure as `make test-gnome` and
depends on `ferrum-session`, `ferrum-de-runtime-1` and
`ferrum-de-runtime-2`.  It installs under `/disk` with the staged layout
(`bin/`, `lib/`, `usr/share/`, `share/xkb`, `etc/fonts`), carries the
license/NOTICE files under `usr/share/doc/ferrum-gnome`, and the
`usr/share/wayland-sessions/gnome.desktop` descriptor read by
`ferrum-session` and the display-manager greeter.

The runtime packages own the shared library closure; `gnome_pkg.py` omits a
file only when the runtime package's SHA-256 is identical (86 files), and it
installs the same `/bin/sh -> /tmp/sh` patched glibc in the runtime rather
than owning a second libc.  It also removes the optional Hyprland closure,
`/usr/bin/Xwayland`, the duplicate `/usr/share/X11/xkb` tree and four
diagnostic probes.

Guest evidence (2026-12-02, TCG): a fresh BIOS image performed real
`pkg repo add` and four `pkg install` transactions (both runtime packages,
`ferrum-session` and `ferrum-gnome`), rebooted, restored the four-package
database, listed the installed `gnome.desktop` descriptor, started
`ferrum-session --session gnome`, and painted the packaged wallpaper across
the mapped 800x600 desktop in QMP (`wallpaper_red=99830`,
`wallpaper_fraction=0.8757`).  `pkg verify ferrum-gnome` returned
`pkg: verify OK name=ferrum-gnome files=2665 bytes=243818166` (exit 0,
649.4 s), and host `fsck.ffs2`/`hostfs --check` passed.  The package stages
the Ubuntu fallback under `adwaita-l.jpg`/`adwaita-d.jpg`, and its
`usr/lib/gnome-shell/libshell-14.so` carries the same-length
`Background._loadFile()` content-type fallback (SHA-256
`cf74f0a2…be52`) without recompiling the shell's 157-entry JS gresource.
See `tests/desktop/evidence-gnome-pkg-2026-11-30/final-2026-12-02/`.  The
package's v2 parser/long-component path is also covered by the small
`v2tiny` install probe (a 65-byte MIME component and a 1 MiB payload
installed and verified in-guest).

## 3. Repository model

### 3.1 Local repository (`/disk/packages`)

Alpha layout:

```text
/disk/packages/index.json
/disk/packages/<name>-<version>-<arch>.fpkg
/disk/packages/<name>-<version>-<arch>.meta.json
/disk/packages/SHA256SUMS           (optional, release convenience)
```

Rules:

* `pkg repo add NAME DIR` persists a local repository in
  `var/lib/pkg/repos.db`; `pkg install NAME` resolves it from the index and
  installs missing/unsatisfied dependencies in topological order;
* the explicit `pkg --repo DIR` / `pkg install --repo DIR NAME` form bypasses
  the persisted list; `--from-repo` requires a bare package name;
* an index update is written to a temporary name and renamed into place last,
  so a reader never sees a new index referencing a package that is not there;
* package and index files are written `0644`; installation still requires
  root because the target root is `/disk` and files may be system paths;
* the repository is data, not a mount: both
  `pkg install /disk/packages/foo.fpkg` and `pkg install foo` work; the guest
  reads `index.json` for the name form.

`tests/pkg/pkg_host_test.py` builds this layout and verifies its reproducibility.
The optional desktop/wayland packages in section 6 are real examples.

### 3.2 Future HTTPS repository

Design only; no `pkg` network code exists.  The intended reuse is the vendored
`no_std` rustls 0.23 stack already linked into the browser
(`third_party/tls`, `webpki-roots`), but it is not a standalone client library
in `pkg` today.

Requirements for the future client:

* HTTPS only, with hostname/chain/validity verification; **no plaintext
  fallback**, no `http://` base URL and no HTTPS-to-HTTP redirect;
* ALPN `http/1.1`, bounded response sizes and timeouts;
* fail closed on a missing/ambiguous clock, and refresh the clock through the
  existing NTP path before trusting certificate validity;
* index freshness: `valid_until`, a monotonic `sequence`, and a persisted
  `rollback_floor` under `/disk/var/lib/pkg/repo/`; an index older than the
  floor is refused;
* signature verification before any package download;
* package SHA-256/size verification again after download, before staging.

Rollback protection without a signature is not meaningful: an attacker who can
replace the index can also replace the sequence.  The design therefore treats
signature verification as a prerequisite for the HTTPS trust claim.  There is
no OCSP/CRL, certificate transparency, HSTS or pinning claim.

## 4. Atomic install, upgrade and remove on FFS2

### 4.1 What v1 does today (Implemented)

1. Parse the whole package twice: once before touching the root, once while
   staging under `<root>/var/lib/pkg/.txn-<pid>/`.
2. Validate every path, mode, size, CRC-32C, duplicate, reserved path,
   dependency, version direction and ownership conflict before creating the
   transaction directory.
3. Copy replaced and obsolete files into transaction backups, then rename
   staged payloads into place and `chmod` them.
4. Remove obsolete files (their backups are already in the transaction), write
   the manifest last, then remove directories the old version no longer needs.
5. On handled failure, restore backups, unlink committed new files, remove
   created directories and restore the old manifest.  `pkg remove` backs up
   every file before unlinking the first one.
6. Re-read every installed file in `pkg verify`; audit the whole database with
   `pkg check`.

The guest test injects failures at backup, install, manifest, unlink and
remove-manifest points and proves the previous package remains complete
(`make test-pkg`).

### 4.2 Alpha target sequence

The full v2 install sequence is:

| Step | Action | Status |
|---|---|---|
| 1 | Resolve filename/index entry; require `index_version 2` or `3` and a matching arch | **Implemented** (`pkg install NAME`) |
| 2 | Verify index signature, freshness and rollback floor | Design only (no signatures) |
| 3 | Verify package file SHA-256 and size, then parse and verify every file SHA-256/CRC-32C | **Implemented**: package SHA-256/size from the index, then v1 CRC/size |
| 4 | Free-space precheck using `mounts()` `free_bytes`: new payload + bytes of every replaced/obsolete backup + manifest + 10% headroom + FFS2 metadata reserve | **Implemented** as an estimate with 10% headroom; no reservation |
| 5 | Create `ffs2snap create /disk pkg-pre-<name>-<generation>` | Command Implemented; automatic use Design only |
| 6 | Stage under the same FFS2 root so the final rename is intra-filesystem | Implemented |
| 7 | Back up replaced/obsolete files; commit new payloads with rename+chmod | Implemented |
| 8 | Commit the manifest/package database atomically (temp file, directory flush, rename); remove transaction | **Implemented**: per-package manifest direct write (compatibility), installed.db temp+rename, rollback if the DB commit fails |
| 9 | Delete the pre-install snapshot after a successful commit | Design only |
| 10 | After a crash, run `pkg check`; mount the snapshot read-only if recovery is needed; never claim automatic rollback | Partial: FFS2 old/new generation and snapshot mount Implemented; automatic repair Design only |

The FFS2 layer already gives a strong backstop: each mutation is a COW
transaction with data/metadata/commit flush barriers, so a non-torn image
contains exactly the old or the new generation, and `fsck.ffs2 --check`
validates it.  That is filesystem crash consistency, **not** package database
atomicity: v1's manifest write is `O_TRUNC` followed by a write, which is two
FFS2 mutations, so a power cut between them can leave an empty manifest.  The
recovery tools are `pkg check` (detect) and a read-only snapshot mount (manual
restore).  There is no automatic rollback.

### 4.3 Permissions, ownership and no-partial-package rule

* v1 records only mode bits and calls `chmod`; new files are owned by the
  installing process (the console is root).  Replacing a file does not
  preserve a previous non-root owner.
* Sidecar `uid`/`gid` are nominal 0 and `ownership_enforced` is false.  A v2
  installer would call the native `chown` syscall (number 50) before commit,
  require root, and record `chown` failure as a transaction failure.
* The package is complete only when the manifest names every file and every
  file has the expected size/CRC.  A crash before the manifest leaves the old
  manifest (or, at the truncate/write window, no usable manifest); `pkg check`
  reports it.  A crash after the manifest but before obsolete-file cleanup
  leaves a complete new package with stale old files; the next upgrade removes
  files listed in the old manifest, while `pkg check` verifies the recorded set
  (it does not enumerate untracked leftovers).
* There is no partial-package success output: the installer prints
  `installed`/`upgraded` only after the manifest commit.

## 5. Base system versus optional packages

The base image is an immutable release artifact.  `pkg` installs below `/disk`
by default and does not update the read-only initrd/base tree; a `--root /`
install lands in volatile memfs and is not a supported base-update path.  Base
`initrd` contents are therefore updated by a new image, not by a package.

| Component | Placement at this revision | Alpha classification |
|---|---|---|
| BIOS stage1/stage2, UEFI `BOOTX64.EFI`, kernel, ESP | hybrid 512 MiB image | **Base** |
| `/bin/sh`, coreutils (`cat`, `ls`, `grep`, `head`, `tail`, `wc`, `id`, `whoami`, `date`, `uname`, `env`, `sleep`, `df`, `free`, `ps`, `hostname`, `uptime`, `mount`, `umount`), `pkg`, `svcd`/`svc`, `login`, `logind`, `loginctl`, simple framebuffer desktop | initrd | **Base**; not package-replaceable in alpha |
| `/bin/su`, `/bin/passwd` (04755), `/etc/passwd`, `/etc/group`, `/etc/shadow`, `/etc/pam.d/*` | FFS2 `/disk` seed | **Base image content**; package metadata does not create users |
| `/bin/js` (native Boa runtime), `/fonts/**`, `/etc/fonts/fonts.conf` | FFS2 `/disk` | **Base image content** |
| e1000/e1000e/virtio-net/RTL8139, bounded two-NIC + software 802.1Q (8 VLANs), IPv4/IPv6, boot DHCP/DNS/NTP, one-vector e1000e MSI-X + IPv4 checksum offload, `ifconfig`, `net`, `vlan`, `dhcp`, `ntp` | kernel + initrd | **Base**; the network stack is not an optional package |
| `/bin/settings`, `/disk/etc/ferrum/settings.conf`, native `SYS_NETCTL`/`SYS_HOSTNAME` | initrd + FFS2 seed | **Base**; no settings daemon or security boundary |
| AR9271/ath9k_htc M0 scaffold + ClearBSD firmware blob (not in the default image) | `kernel/src/wifi.rs`/`usb_wifi.rs` + `system/firmware` | **Optional/hardware-blocked**; no association or usable netdev interface |
| In-tree native browser | initrd | **Base** (the shipping `/bin/browser`), not a package |
| Native Wayland compositor, `ferrum-desktop`, native client, D-Bus suite | `build/diskbin/`, injected by tests | **Optional**; proposed `ferrum-wayland`, `ferrum-desktop`, future `ferrum-dbus` |
| Firefox 160.0.1 bundle, host-library closure, NSS profile, compositor/launcher, XKB/MIME/gconv data | 2 GiB disposable test image | **Test image only**; not a package. about:blank runs content sandbox level 3 (seccomp-bpf/broker; live `Seccomp: 2`/`NoNewPrivs: 1`); local-page stage is an explicit single-process render fallback |
| Linux-ABI compositor sessions: Sway 1.9/wlroots, Hyprland 0.42/Aquamarine + Mesa softpipe, GTK3 session client, `.desktop` descriptors | `tests/desktop/de_packages.py --hyprland` local repo; guest installs for the DE gates | **Optional**; `ferrum-session`, `ferrum-de-runtime-*`, `ferrum-gtk-session`, `ferrum-sway`, `ferrum-hyprland`, `ferrum-hyprland-runtime-*` |
| Mesa softpipe `libgallium`/drivers | `build/mesa-host`, staged into the DE test image | **Test image only**; v1 caps one entry at 256 MiB; libgallium is 42 MiB but the DE test image
  also carries the full Mesa tree, which is not packaged here. No `.fpkg` install claim for Mesa |
| GTK3/GTK4 and Blitz reference renderers | test harness / injected image | **Test only**; not base, not shipped as alpha packages |
| QuickJS/Boa Linux-ABI tests | test harness | **Test only**; native Boa `/bin/js` is base |
| Editor / basic file tools | **Base** | `/bin/edit` (nano-compatible TUI) plus `cp`, `mv`, `rm`, `mkdir`, `rmdir`, `touch`, `find`, `which` and `less`; `make test-userland` drives them through real PTYs on BIOS+UEFI |
| Settings CLI / Settings GUI | **mixed** | `/bin/settings` and `/disk/etc/ferrum/settings.conf` are base; the four-pane Settings GUI is part of the optional `ferrum-desktop` test image. No settings daemon or security boundary |

Consequences:

* alpha packages may add files under `/disk/bin`, `/disk/share` and
  `/disk/etc`; they do not upgrade the shell, libc-free userland, kernel or
  boot path;
* a bad optional package can break the optional desktop but not the boot
  console, because the base initrd and the FFS2 seed are separate;
* a future base-package split needs a writable system root, a recovery image
  and a package-owned base manifest.  That is **Design only**;
* `ferrum-wayland` and `ferrum-desktop` are real `.fpkg` v1 examples (section
  6).  `ferrum-dbus` is defined as a future package but is not built by
  `make` and is not in the alpha tarball.

## 6. Alpha release asset manifest

**Current identity is `0.1.4`, and it is not spelled out by hand anywhere.**
`tools/alpha_release.py` owns `RELEASE_VERSION` and derives `RELEASE_TAG`,
`RELEASE_TITLE`, `RELEASE_BASE` and `RELEASE_PREFIX` from it, and every asset
filename, `.fpkg` manifest version, repo `--base` and default `--tag`/`--title`
reads those constants.  The `0.1.4` asset names are therefore
`ferrum-0.1.4-bios.img.xz`, `ferrum-0.1.4-uefi.img.xz`,
`ferrum-0.1.4-full.img.xz`, `ferrum-0.1.4-packages.tar.xz`,
`ferrum-0.1.4-toolchain.tar.xz`, `ferrum-0.1.4-sdk.tar.xz` and
`ferrum-0.1.4-host-tools.tar.xz`; there is no `-alpha.N` infix.

### 6.0 All-in-one full desktop image (`tools/full_image.py`)

The 0.1.4 `ferrum-0.1.4-full.img.xz` asset is the default desktop product:
one 2178 MiB BIOS+UEFI hybrid disk whose 2 GiB FFS2 partition contains the
base system plus the combined desktop/Firefox payload, the 19 real desktop
`.fpkg` payloads (SDDM/GDM, session/Sway/GTK, Hyprland, GNOME 46, Plasma
5.27 and Qt6/QuickShell/end-4), Mesa runtime and X11 helpers, with
`/etc/sddm.enabled` set so the packaged SDDM Breeze greeter starts at boot.
The four auth-fixture accounts are removed from the release `/etc/passwd`,
`/etc/group` and `/etc/shadow`, leaving `root` and `ferrum` (alpha password
`ferrum`).  QuickShell's host libpam copy lives in `/lib/host/libpam.so.0`
while `/lib/libpam.so.0` remains the native PAM ABI used by SDDM/dm-auth.
The stale Weston descriptor is omitted from the release image because host
Weston's `wl_shm_pool.resize` calls `mremap` on a MAP_SHARED memfd mapping
that the Linux ABI rejects.

Build inputs on the release host are the current base images (`make`), the
combined desktop+Firefox image
(`tests/firefox/window_image.ensure_image(..., with_desktop=True)`),
`build/packages` from `tests/desktop/de_packages.py --hyprland --gnome` plus
`tests/desktop/plasma_pkg.py`, `build/quickshell-packages` from
`tests/desktop/quickshell_pkg.py`, Mesa under `build/mesa-host` (built by
`tests/desktop/hyprland/build.sh`), and the pinned Firefox cache under
`compat/firefox/`.  Rebuild with:

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:/usr/bin:$PATH
make
tests/desktop/de_packages.py --hyprland --gnome --out build/packages
tests/desktop/plasma_pkg.py --out build/packages --force
tests/desktop/quickshell_pkg.py --out build/quickshell-packages
python3 tools/full_image.py          # writes build/ferrum-full-{bios,uefi}.img
python3 tests/desktop/full_image_test.py --image build/ferrum-full-bios.img
```

`tools/full_image.py` writes `build/ffs2-full.img`, verifies the hybrid
layout with `tools/verify_image.sh` (21 checks) and `fsck.ffs2 --check`, and
emits byte-identical BIOS and UEFI full images (one hybrid disk).  The test
is a focused QEMU/TCG smoke: SDDM autostart, the eight available sessions,
typed PAM login to a selected session, `loginctl`, and QMP screenshots.  The
full-image smoke evidence for 0.1.4 is `docs/media/full-image-{greeter,
desktop}.png` (native desktop; Hyprland and X11 sessions were also logged in
during development).

Everything in §6.1 and §6.2 below that names a **version in a command** has been
updated to the current identity.  The measured-size table in §6.2 and the
published-hash paragraph are the **historical record of the `v0.1.0-alpha.1`
publish** and are deliberately left in that form: they describe bytes that were
actually uploaded, so rewriting them to `0.1.1` would destroy real evidence.
Re-measure every figure on the `0.1.1` tree — the UEFI loader is not
timestamp-reproducible, so identical sizes are not expected.

Historical release identity: `v0.1.0-alpha.1`, published 2026-11-25 from `7c25d4e3`.
The sizes below are the **actual published assets** (the earlier rehearsal
figures were smaller because that tree predated the editor/Settings GUI and
the final kernel).  A release rebuild must re-measure: the UEFI loader is not
timestamp-reproducible.  The base BIOS and UEFI images are byte-identical
within one build: both files carry the BIOS stage1/stage2 and the UEFI ESP,
so either firmware entry path boots the same payload.  They are still
published under both names for clarity.

| Asset | Logical bytes | Measured bytes (one build) | Contents |
|---|---:|---:|---|
| `ferrum-0.1.0-alpha.1-bios.img.xz` | 536,870,912 | 20,799,180 | hybrid MBR image: BIOS stage1/stage2, UEFI ESP, 384 MiB FFS2 `/disk`, kernel |
| `ferrum-0.1.0-alpha.1-uefi.img.xz` | 536,870,912 | 20,799,180 | same payload for UEFI/OVMF; byte-identical to the BIOS image at this build |
| `ferrum-0.1.0-alpha.1-test-desktop.img.xz` | 536,870,912 | 21,007,208 | base image plus `/bin/wayland-native` and `/bin/ferrum-desktop`; test-only |
| `ferrum-0.1.0-alpha.1-test-firefox-160.0.1.img.xz` | 2,147,483,648 | 133,944,424 | 2 GiB sparse window image: Firefox 160.0.1, host-library closure, NSS profile, compositor, launcher, fonts, XKB/MIME/gconv; test-only |
| `ferrum-0.1.0-alpha.1-packages.tar.xz` | n/a | 225,692 | `ferrum-wayland` and `ferrum-desktop` `.fpkg`s, v2 sidecars, `index.json` and `SHA256SUMS`; unsigned |
| `ferrum-0.1.0-alpha.1-host-tools.tar.xz` | n/a | 561,400 | `hostfs`, `ffs2-read`, `ffs2-write`, `fsck.ffs2` |
| `SHA256SUMS` | n/a | generated | sorted SHA-256 lines for every published asset |
| `RELEASE-NOTES.md` | n/a | generated | release body/notes; not a bootable asset |

Published set (2026-11-25, `7c25d4e3`, xz -6): the base images are
**20,799,180 B** each (`sha256 6d88e8bc…`), test-desktop **21,007,208 B**
(`d903f412…`), the 2 GiB Firefox window image **133,944,424 B**
(`ca647457…`), packages **225,692 B** (`23579199…`) and host tools
**561,400 B** (`7c88e9a6…`).  `gh release download` plus `sha256sum -c`
verified **8/8** hash entries.  The Firefox asset is far below the 2 GiB
limit.

### Published `v0.1.2` (2026-11-28, `be11eac1`)

The GitHub pre-release is
https://github.com/JAGUARAVI/FerrumOS/releases/tag/v0.1.2.  `gh release
download` plus `sha256sum -c` verified 9/9 listed hash entries (the tenth
asset is `SHA256SUMS` itself).  Measured sizes and hashes:

| Asset | Logical bytes | Measured bytes | SHA-256 (prefix) |
|---|---:|---:|---|
| `ferrum-0.1.2-bios.img.xz` | 536,870,912 | 27,742,004 | `5fcb22d2…` |
| `ferrum-0.1.2-uefi.img.xz` | 536,870,912 | 27,742,004 | `5fcb22d2…` |
| `ferrum-0.1.2-test-desktop-firefox.img.xz` | 2,147,483,648 | 140,217,228 | `9501febf…` |
| `ferrum-0.1.2-packages.tar.xz` | n/a | 11,902,328 | `ad803943…` |
| `ferrum-0.1.2-host-tools.tar.xz` | n/a | 561,400 | `7c88e9a6…` |
| `ferrum-0.1.2-toolchain.tar.xz` | n/a | 238,558,432 | `fc18b90a…` |
| `ferrum-0.1.2-sdk.tar.xz` | n/a | 961,652 | `f1dae4fe…` |

The BIOS and UEFI assets share a hash by design.  Release-gate evidence:
`make test` 36/36 BIOS + 36/36 UEFI, `make verify` 21/21 both, `make
test-procsys` PASS, `make test-de` package install/reboot/Sway+GTK/QMP
pixels PASS, and `make test-x11` PASS.  Known blockers at publish: the DE
DM chooser path does not reach a mapped toplevel; GNOME Shell and Hyprland
are blocker descriptors, not installable; the SDDM-class login-manager and
in-guest GCC/LLVM lanes are active.  The FFS2 free/refcount/checksum fix
and the Firefox network-window gate (`6be4deee`, `503ca1f5`) landed after
this asset build.

The asset set is:

| Asset | Contents |
|---|---|
| `ferrum-0.1.2-bios.img.xz`, `ferrum-0.1.2-uefi.img.xz` | base hybrid image: native userland, Linux ABI, PAM/DM (`dm`, `greeter`, `ferrum-session`, `libpam.so.0` + six modules), D-Bus broker, ALSA `/dev/snd`, DRM/EGL/GBM softpipe, NTFS/exFAT, FFS2, package client, SDK samples |
| `ferrum-0.1.2-test-desktop-firefox.img.xz` | 2 GiB test image: native desktop + Sway/GTK session + real Firefox 160.0.1; not the base product |
| `ferrum-0.1.2-toolchain.tar.xz` | `boot.img`, `ffs2.img`, `node.img`, README: in-guest Clang/LLVM 18.1.3, CPython 3.12.3, Node 18.19.1, rustc 1.100.0 through the Linux ABI |
| `ferrum-0.1.2-packages.tar.xz` | local `.fpkg` repository: real DE/session payloads, PAM/DM, toolchain metadata and the unsigned v2 index |
| `ferrum-0.1.2-sdk.tar.xz` | relocatable native C/C++/Rust SDK: `ferrum-cc`, `ferrum-c++`, `ferrum-rustc`, sysroot, musl/libc++ runtime, `elfguard.py` |
| `ferrum-0.1.2-host-tools.tar.xz` | `hostfs`, `ffs2-read`, `ffs2-write`, `fsck.ffs2` |
| `SHA256SUMS`, `RELEASE-NOTES.md`, `README-alpha.md` | integrity and instructions |

The toolchain boot image must be built from a kernel whose initrd was made
with `mkinitrd.py --no-dbus` (the Node builtin volume mounts at `/usr`); the
release command accepts prebuilt volumes with `--toolchain-boot/--toolchain-fs/
--toolchain-node`.  `make test-toolchain` is the gate that proves the set is
coherent, and `make test-sdk-full` proves the host SDK.  The package tarball is
built from the same real DE payloads the desktop gate installs; it is not a
descriptor-only repository.

### Published `v0.1.1` (2026-11-27, `138d857a`)

Measured on the tree that was actually uploaded; `gh release download` plus
`sha256sum -c` verified all 7 hash entries, and the BIOS asset re-verified
byte-for-byte through an authenticated download.

| Asset | Logical bytes | Measured bytes | SHA-256 (prefix) |
|---|---:|---:|---|
| `ferrum-0.1.1-bios.img.xz` | 536,870,912 | 28,477,248 | `c502a4b0…` |
| `ferrum-0.1.1-uefi.img.xz` | 536,870,912 | 28,477,248 | `c502a4b0…` |
| `ferrum-0.1.1-test-desktop-firefox.img.xz` | 2,147,483,648 | 141,436,064 | `da764473…` |
| `ferrum-0.1.1-packages.tar.xz` | n/a | 228,408 | `afa99090…` |
| `ferrum-0.1.1-host-tools.tar.xz` | n/a | 561,400 | `7c88e9a6…` |

The BIOS and UEFI assets share a hash **by design**: both image rules run the
same `mkdisk.py` command over the same kernel, ESP and FFS2 inputs, so each is
the same hybrid disk and boots either way.

Known red at publish: `make test-firefox-window-page` fails, so it is an
**optional** target in this release, with the limitation stated in
`RELEASE-NOTES.md` and `docs/COMPAT.md`.  All 60 required targets passed.

The desktop image xz figure uses `xz -6 -T2`; the commands below use the same
setting.  The Firefox image is exactly 2 GiB as a file, and GitHub requires a
release asset to be **under** 2 GiB, so the raw image must never be uploaded.
Compress it and check the result; if the compressed asset is still at or above
2,147,483,648 bytes, split it (see 6.3).

### 6.1 Build commands

The checked-in `tools/alpha_release.py` automates the sequence below: it builds
the base images and desktop/Firefox test images, stages the unsigned
`ferrum-wayland`/`ferrum-desktop` packages, writes `SHA256SUMS`, and can create
a pre-release with `--publish`. `tools/release_gate.py` runs the test suites
sequentially with one QEMU slot and writes `build/release-gate/summary.json`.
The manual commands remain the source of truth for the individual steps.

Base images:

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make
make build/diskbin/wayland build/diskbin/wayland-native \
     build/diskbin/wlclient-native build/diskbin/ferrum-desktop
make test
make verify
make test-pkg-host          # host builder/index tests, no QEMU
make test-pkg               # guest install/upgrade/remove matrix
xz -6 -T2 -c build/ferrum-bios.img > ferrum-0.1.2-bios.img.xz
xz -6 -T2 -c build/ferrum-uefi.img > ferrum-0.1.2-uefi.img.xz
```

0.1.2 also bundles the in-guest toolchain, the native SDK and the package
repository.  The toolchain boot image must be built with a kernel whose initrd
came from `mkinitrd.py --no-dbus` (the Node support volume mounts at `/usr`);
pass the prebuilt volumes when they are already on the KVM host:

```sh
make toolchain-image                 # boot/ffs2/node volumes
make test-toolchain                  # in-guest C/C++/LLVM/Python/Node/Rust
make sdk sdk-musl                    # relocatable native C/C++/Rust SDK
python3 tools/alpha_release.py --tag v0.1.2 \
  --packages build/packages \
  --toolchain-boot build/toolchain-boot.img \
  --toolchain-fs build/toolchain-ffs2.img \
  --toolchain-node build/toolchain-node.img \
  --tests build/release-gate/summary.txt
```

`TEST_TMPDIR=/dev/shm` is required on a host whose `/tmp` tmpfs cannot hold
the Firefox/toolchain images; the release gate honors that variable.  The
Firefox image is 2 GiB as a file, so compress it and verify the xz is under
GitHub's 2 GiB per-asset limit before publishing.

Desktop test image (base FFS2 plus the optional Wayland/desktop binaries):

```sh
cp build/ffs2.img build/desktop-ffs2.img
hostfs/target/release/hostfs --image build/desktop-ffs2.img \
  --put build/diskbin/wayland-native /bin/wayland-native \
  --put build/diskbin/ferrum-desktop /bin/ferrum-desktop
python3 tools/mkdisk.py --stage1 build/stage1.bin --stage2 build/stage2.bin \
  --kernel build/kernel.bin --efi build/efi-fat.img \
  --fs build/desktop-ffs2.img --out build/ferrum-desktop-test.img --size-mb 512
python3 tests/net/fix_layout.py --image build/ferrum-desktop-test.img \
  --kernel build/kernel.bin --esp build/efi-fat.img --size-mb 512
xz -6 -T2 -c build/ferrum-desktop-test.img > ferrum-0.1.1-test-desktop.img.xz
```

The desktop image is a **test image**: it is not covered by `make verify` and
its optional binaries are normally injected by `make test-desktop`.  Booting
it is the `test-desktop` flow, not a general-purpose desktop release claim.

Firefox test image (requires the one-time staging):

```sh
compat/firefox/fetch.sh
python3 compat/firefox/stage-libs.py
python3 compat/firefox/stage-profile.py
python3 -c 'import sys; sys.path.insert(0, "tests/firefox"); import window_image; window_image.ensure_image("build/ferrum-firefox-alpha.img")'
xz -6 -T2 -c build/ferrum-firefox-alpha.img > ferrum-0.1.1-test-firefox-160.0.1.img.xz
```

This image is **not** a package and not a Firefox parity claim.  The committed
evidence covers `about:blank` (content sandbox level 3: seccomp-bpf + broker,
live `Seccomp: 2`/`NoNewPrivs: 1`) and a local three-colour page in a real
Wayland toplevel (explicit single-process render fallback, no sandbox claim);
there is no network-page, Zen, X11, GPU or physical-hardware claim.
See [COMPAT.md](COMPAT.md) and `tests/firefox/README.md`.

Package tarball (real optional packages, built from the current binaries):

```sh
mkdir -p build/alpha-repo/stage-wayland/bin build/alpha-repo/stage-desktop/bin
cp build/diskbin/wayland-native  build/alpha-repo/stage-wayland/bin/
cp build/diskbin/wlclient-native build/alpha-repo/stage-wayland/bin/
cp build/diskbin/ferrum-desktop build/alpha-repo/stage-desktop/bin/
chmod 755 build/alpha-repo/stage-*/bin/*
cat > build/alpha-repo/wayland.json <<'EOF'
{"name":"ferrum-wayland","version":"0.1.1",
 "description":"Native wl_shm/xdg-shell compositor and client",
 "license":"MIT","maintainer":"FerrumOS authors",
 "provides":["ferrum-wayland","wayland"],"source_date_epoch":1764547200}
EOF
cat > build/alpha-repo/desktop.json <<'EOF'
{"name":"ferrum-desktop","version":"0.1.1",
 "description":"Ferrum Nocturne native desktop shell",
 "license":"MIT","maintainer":"FerrumOS authors",
 "depends":["ferrum-wayland"],"provides":["ferrum-desktop"],
 "source_date_epoch":1764547200}
EOF
tools/mkpkg.py --root build/alpha-repo/stage-wayland \
  --manifest build/alpha-repo/wayland.json \
  --out build/alpha-repo/ferrum-wayland-0.1.1-x86_64.fpkg
tools/mkpkg.py --root build/alpha-repo/stage-desktop \
  --manifest build/alpha-repo/desktop.json \
  --out build/alpha-repo/ferrum-desktop-0.1.1-x86_64.fpkg
tools/mkpkgindex.py --dir build/alpha-repo \
  --repo-name ferrum-alpha --channel alpha --base ferrum-0.1.1 \
  --generated 2026-12-01T00:00:00Z --strict --require-canonical
( cd build/alpha-repo && sha256sum *.fpkg *.meta.json index.json |
  LC_ALL=C sort -k2 > SHA256SUMS )
tar --sort=name --mtime=@1764547200 --owner=0 --group=0 --numeric-owner \
  -C build/alpha-repo -cJf ferrum-0.1.1-packages.tar.xz \
  --transform='s,^,ferrum-0.1.1-packages/,' \
  ferrum-wayland-0.1.1-x86_64.fpkg ferrum-wayland-0.1.1-x86_64.meta.json \
  ferrum-desktop-0.1.1-x86_64.fpkg ferrum-desktop-0.1.1-x86_64.meta.json \
  index.json SHA256SUMS
```

The guest installs these only by explicit filename under the current `/disk`
root, for example:

```text
pkg install /disk/packages/ferrum-wayland-0.1.1-x86_64.fpkg
pkg install /disk/packages/ferrum-desktop-0.1.1-x86_64.fpkg
```

There is no `pkg install ferrum-desktop` resolver.  `ferrum-dbus` is documented
as an optional future package but is not part of this tarball because the
D-Bus binaries are built only by `make test-dbus`.

### 6.2 Checksum and publish sequence

```sh
# Final checksums for every asset, not just the package tarball.
sha256sum ferrum-0.1.2-*.xz RELEASE-NOTES.md \
  | LC_ALL=C sort -k2 > SHA256SUMS

# Fail if any single asset is not strictly below GitHub's 2 GiB limit.
find . -maxdepth 1 -name 'ferrum-0.1.2-*' -printf '%s %f\n' |
  awk '$1 >= 2147483648 { print "TOO LARGE: " $2; bad=1 } END { exit bad }'

# Verify before publishing.
sha256sum -c SHA256SUMS

# Create the GitHub release.  `tools/alpha_release.py --publish` performs the
# same steps and verifies the remote asset sizes/digests; the explicit form
# is shown for auditability.
gh release create v0.1.2 \
  --title "FerrumOS 0.1.2" \
  --notes-file RELEASE-NOTES.md \
  ferrum-0.1.2-bios.img.xz \
  ferrum-0.1.2-uefi.img.xz \
  ferrum-0.1.2-test-desktop-firefox.img.xz \
  ferrum-0.1.2-toolchain.tar.xz \
  ferrum-0.1.2-sdk.tar.xz \
  ferrum-0.1.2-packages.tar.xz \
  ferrum-0.1.2-host-tools.tar.xz \
  SHA256SUMS
```

`gh` 2.45.0 is installed and authenticated on this workspace as
`JAGUARAVI` with the `repo` and `workflow` scopes.  GitHub allows up to 1,000
assets per release, requires each individual asset to be **under 2 GiB**, and
does not impose a total release size or bandwidth quota.  The raw Firefox
image is exactly 2 GiB and is therefore not uploadable; the `.xz` asset must be
measured.

### 6.3 If the Firefox xz is still 2 GiB or larger

Split the compressed stream into under-limit parts and publish the parts plus
a note:

```sh
split -b 1500M --numeric-suffixes=00 \
  ferrum-0.1.1-test-firefox-160.0.1.img.xz \
  ferrum-0.1.1-test-firefox-160.0.1.img.xz.part-
sha256sum ferrum-0.1.1-test-firefox-160.0.1.img.xz.part-* \
  > ferrum-0.1.1-test-firefox-160.0.1.img.xz.parts.sha256
# User side:
cat ferrum-0.1.1-test-firefox-160.0.1.img.xz.part-* \
  > ferrum-0.1.1-test-firefox-160.0.1.img.xz
```

Do not upload the sparse raw image: HTTP expands holes to zeros, so the
logical 2 GiB size (not the host `st_blocks` allocation) is what the asset
limit sees.

### 6.4 Release notes outline

`RELEASE-NOTES.md` should state, without inflation:

* BIOS and UEFI boot from the same 512 MiB hybrid image; QEMU TCG is the test
  machine, not physical-hardware validation;
* native shell, coreutils, browser, package manager, auth and FFS2 are in the
  base image; boot DHCP/netctl/hostname and the Settings CLI/store are base;
  the Wayland desktop and native Settings GUI are an optional test image;
* e1000e uses at most one shared MSI-X notification vector with a polled
  fallback and IPv4 TCP/UDP checksum offload; there is no per-queue vector,
  TSO/LRO/RSS or IPv6 checksum offload;
* AR9271/ath9k_htc is a hardware-blocked **M0** scaffold: no scan,
  association, WPA2 key installation or usable netdev interface;
* packages are **local, unsigned** v1 packages; `SHA256SUMS` is integrity, not
  authenticity;
* `ferrum-wayland`/`ferrum-desktop` are optional and not required to boot;
* the Firefox image is a test artifact, not a Firefox/Zen parity claim and not
  a daily-driver browser;
* Secure Boot must be off; images are unsigned;
* known limits: installed.db is bounded at 128 packages / 2 MiB; v1 packages
  are 512 entries / 256 MiB / 2 GiB / (2 GiB + 64 MiB), and v2 packages are
  4096 entries / 256 MiB / 512 MiB / 512 MiB with 255-byte components;
  repositories are local directories only (no HTTPS/signatures); no settings
  daemon, installer or recovery environment. The editor and Settings GUI are
  present; the final
  notes must state physical-hardware status (software 802.1Q is present;
  bridging/bonding/QinQ/hardware offload are not).

## 7. Design-only versus implemented

**Implemented and tested here**

* `tools/mkpkg.py`: v1 package builder, limit checks, deterministic bytes,
  SHA-256 sidecar, `--verify` and `--self-check`;
* `tools/mkpkgindex.py`: deterministic v2 index, package/sidecar SHA-256 and
  payload re-verification, duplicate/conflict/missing-dependency diagnostics,
  canonical-name checking, explicit unsigned output and refusal to sign;
* `tests/pkg/pkg_host_test.py`: host checks (build, determinism, corruption,
  limits, index reproducibility, relation objects, duplicate identity,
  conflicts, missing deps, fake signature rejection);
* `tests/pkg/pkg_repo_test.py`: guest local-repository gate (repo add/list/
  remove, v3 and v2 index search, SHA-256/size refusal, version-constrained
  resolver with topological dependency install, cycle/missing/constraint/
  conflict/replaces negatives, installed.db, dependency-removal refusal,
  live-lock contention and stale-lock recovery, exact bytes/modes and host
  fsck); the 33-package database list is a
  read-path check, not a 33-package install claim;
* `tests/pkg/large_read_test.py` / `make test-pkg-large-read`: the real
  ~245 MiB `FERRPKG2` `ferrum-gnome` payload in a fresh FFS2 image, three
  runtime installs followed by the full GNOME install, `pkg verify`, and an
  independent host `fsck.ffs2 --check`; it reads/hashes the package across
  the FFS2 checksum tail window (the formerly failing 93 MB offset) on BIOS;
* `make test-pkg-host`, `make test-pkg`, `make test-pkg-repo` and
  `make test-pkg-large-read`;
* one real `mkpkg`-built fixture is installed by the guest `make test-pkg`
  matrix;
* the actual `ferrum-wayland` and `ferrum-desktop` package artifacts used for
  the size figures in section 6 (built from the current `build/diskbin`
  binaries; not committed);
* `tests/desktop/gnome_pkg_test.py` / `make test-gnome-pkg`: real
  `pkg repo add` + four `pkg install` transactions for the v1 runtime/session
  and the 2665-entry v2 `ferrum-gnome` package, the installed-image reboot
  path (`--installed`), the `ferrum-session --session gnome` start path, the
  `org.gnome.Shell` bus name, the desktop wallpaper QMP frame and the full
  `pkg verify`.  The 2026-12-02 fresh run passed all of them; see
  `tests/desktop/evidence-gnome-pkg-2026-11-30/final-2026-12-02/`.
  `tests/pkg/pkg_host_test.py::test_v2_builder` pins the builder, sidecar and
  mixed v1/v2 index bytes.

**Design only, not claimed**

* `FERRPKG2` compression, delta packages and large-file streaming beyond the
  512 MiB package bound (the record format itself is implemented);
* guest signature verification or `trusted-keys.d`;
* HTTPS client in `pkg`, freshness/rollback floor, signature verification;
* automatic `ffs2snap`, automatic crash recovery, multi-version installs and
  resolver backtracking;
* base-system packages, installer, update path and recovery environment;
* Firefox, GTK, Blitz and D-Bus as installable packages.

## 8. Evidence

```sh
make test-pkg-host                  # host tests, no QEMU
make test-pkg                       # BIOS + UEFI guest install matrix
make test-pkg-repo                  # guest local-repository client (BIOS/ATA/TCG)
make test-pkg-large-read            # 245 MiB FERRPKG2 read/install + fsck (BIOS)
make test                           # base image/initrd regression (if touched)
make verify                         # image layout
make check-docs                     # documentation links
```

Source of truth: `tools/mkpkg.py`, `tools/mkpkgindex.py`,
`tests/pkg/pkg_host_test.py`, `tests/pkg/fpkg.py`, `tests/pkg/pkg_test.py`,
`user/programs/pkg.rs`, `docs/FILESYSTEM.md` and the `Makefile` targets named
above.  Sizes in section 6 are measurements, not format guarantees; re-run the
commands for a release.

### 8.1 Host CRC-32C acceleration

`tools/mkpkg.py` hashes every payload byte twice per build (once for the
`FERRPKG1` entry CRC and once for the v2 sidecar/file SHA-256 pass over the
same chunks) and `tools/mkpkgindex.py` re-verifies each file CRC again.  With
the 26-package toolchain repository at about 1 GiB, of which the Rust
`libLLVM` is 208 MiB, the pure-Python table loop was a measurable part of the
build.  `tools/crc32c.c` is a slicing-by-8 host helper compiled on demand into
`build/crc32c-host.so` and called through `ctypes`; `tools/mkpkg.py` uses it
through `crc32c()` and `crc32c_update()` whenever it is available and falls
back to the Python loop otherwise, so package bytes are identical either way.

The helper is a host build optimisation only: it is not a guest dependency and
not part of the wire format.  Measured on this workspace: 64 MiB in 0.254 s
(252 MB/s) against ~4 MB/s for the Python loop, and the accelerated value is
bit-identical to the Python loop over the same random bytes.  `--self-check`
still asserts the published `crc32c(b"123456789") == 0xE3069283` vector.

### 8.2 Whole-tree audit measurements (2026-12-02, QEMU TCG)

The whole-tree verifier was measured on a real staged in-guest toolchain
volume (Clang/LLVM, GCC, CPython, Node, rustc and their headers and shared
libraries), not on synthetic payload bytes.  The raw FFS2 volume contains
5,619 regular files totalling **1,176,000,164 bytes** (1.176 GB); 12
`FPMANIFEST 1` files of at most 512 entries each and a matching `installed.db`
were generated from the host CRC-32C of every file and written with
`hostfs --put-list`.  This is a whole-tree audit fixture; it is not an
install-transaction transcript for that volume.

```sh
# boot a no-data BIOS image with the toolchain FFS2 volume attached as vd0
run /disk/pkgcheck check
pkg: check OK packages=12 files=5619 bytes=1176000164 ms=927239 reads=12219
```

The guest process exited 0 in 1048 s wall clock.  The QEMU process read
1,188,737,024 bytes at the block layer over the run (`/proc/<qemu>/io
read_bytes` delta), or **1.01x the installed payload**; the verifier issued
12,219 payload `read` syscalls (one `open`/`fstat`/`close` plus
`ceil(size/1 MiB)` reads and one EOF probe per file).  A 128-file, 2,092,021-byte subset on the same 1.5 GB volume
measured 171.4 s and 493 MB of host `rchar` before the change, and 22.3 s and
55 MB after it (7.7x wall time, 9.0x host reads), so the improvement is not
just the large-run timeout disappearing.

Corruption: `ffs2write /disk/hello.txt 0 X` rewrites one byte in place (FFS2
recomputes its block checksum), then `pkg check` exits 5 with
`crc32c mismatch (expected 0xea933886)` and `pkg verify hello.txt` also exits
5.  An unchanged file still passes.  This distinguishes the package CRC from
the FFS2 block checksum.

Gates run on the same kernel (the five `make test-ffs2` scripts):
`tests/fs/ffs2_mount_test.py` PASS (ATA/AHCI/NVMe, 8 MiB read),
`tests/fs/ffs2_rw_test.py` 18 PASS, `tests/fs/ffs2_xattr_test.py` 9 PASS,
`tests/fs/ffs2_snapshot_test.py` 53 PASS and
`tests/fs/ffs2_fragmented_test.py` PASS.  `PKG_MATRIX=ffs2:bios
tests/pkg/pkg_test.py` PASS includes the check/verify corruption case;
`tests/pkg/pkg_host_test.py` is 111 checks, 0 failures.  The full `make
test-ffs2` target itself was not invoked because this recovery worktree has
no full userland image; each of its five scripts was run directly against the
same `build/ferrum-bios.img`.

Remaining limits: the audit is linear in installed bytes but QEMU TCG still
takes about 15.5 minutes for 1.18 GB (1.27 MB/s) because each 4 KiB data block
is CRC-checked and copied twice (kernel FFS2 checksum, then package CRC) and
every file performs a bounded extent/checksum B-tree descent.  There is no
volume-wide parsed metadata cache, no batched FFS2 read request larger than
the 64 KiB window, and no kernel-side SHA-256.  The fixture was built on the
host; a fresh guest `pkg install` of the same 1 GB tree was not re-run for
this measurement.  `O_DIRECT` audits the committed FFS2 bytes, not unflushed
dirty page-cache/mmap data; `pkg` mutations are synchronous COW commits, so
the installed tree has no such dirty data, but a third-party mmap writer
must sync before the audit.
