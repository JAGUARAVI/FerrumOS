# Native package manager (`pkg`) and the `.fpkg` format

`pkg` is a native FerrumOS user program (`/bin/pkg`) that installs, upgrades,
downgrades, reinstalls, lists, inspects, verifies, audits and removes **local
package files**.  It uses only the native syscall ABI (`open`/`read`/`write`/
`mkdir`/`unlink`/`rename`/`stat`/`readlink`/`chmod`) and the VFS, so it works
on FFS2, FerrumFS1 and any other writable VFS root.

This is a small, honest package tool, not apt/rpm/dpkg parity.  There is **no
network access, repository, fetch, signature, trust model, compression,
dependency solver, version constraints, install script or hook**.  Packages
are local files; installation mutates the filesystem from userland only.
Version ordering and upgrade/downgrade/rollback *are* implemented and tested.

## CLI

```text
pkg install FILE [--root DIR] [--force] [--upgrade|--reinstall|--downgrade]
pkg upgrade FILE [--root DIR] [--force]
pkg reinstall FILE [--root DIR] [--force]
pkg downgrade FILE [--root DIR] [--force]
pkg list [--root DIR]
pkg info NAME [--root DIR]
pkg verify NAME [--root DIR]
pkg check [--root DIR]
pkg remove NAME [--root DIR]
pkg help
```

* The default root is `/disk`.  `--root DIR` selects a test or alternate root.
  It must be an absolute, normalized path (no `.`/`..` components).
* `pkg install FILE` rejects a package whose name is already installed and
  tells the user which explicit mode to use.
* `pkg upgrade FILE` (or `install --upgrade`) requires the candidate version
  to be **strictly greater** than the installed version.  An equal version
  says `use --reinstall`; a lower version says `use --downgrade`.
* `pkg reinstall FILE` (or `install --reinstall`) requires the candidate
  version to be **equal** to the installed version.  It rewrites every file
  from the candidate, so a same-version package with different bytes is
  observable and is not a no-op.
* `pkg downgrade FILE` (or `install --downgrade`) requires a **strictly
  lower** candidate version.  This is the package-level rollback path: the
  previously built `.fpkg` restores the old files and manifest transactionally.
  `pkg upgrade FILE` on a package that is not installed is a normal fresh
  install; `--reinstall`/`--downgrade` on an absent package exit 6.
* `--force` only permits overwriting an **untracked regular file**.  It never
  replaces a directory or symbolic link, never permits taking a file owned by
  another installed package, and never bypasses a version check.
* `pkg remove NAME` refuses while another installed manifest lists `NAME` as
  a dependency.  Missing files are skipped (reported in the summary) and paths
  that are now directories are left alone.
* `pkg verify NAME` re-reads every installed file, checks its size and
  CRC-32C, and exits non-zero on any mismatch.
* `pkg check` audits the **whole database against the filesystem**: every
  manifest is parsed and name-checked, duplicate ownership is rejected, every
  recorded file is read and CRC-checked, every recorded directory exists, and
  stale `.txn-*`/`.stage-*`/`.tmp-*` transaction names are reported as
  inconsistent.  It is read-only and prints
  `pkg: check OK packages=N files=N bytes=N`.
* `pkg list` shows `name version files=N deps=N` for each package.
* `--fault POINT[:N]` is a **test-only fault injector** used by
  `tests/pkg/pkg_test.py` to prove rollback (`backup`, `install`, `manifest`,
  `unlink`, `remove-manifest`).  It deliberately fails after the chosen point;
  it is not a feature and cannot fabricate success.

Exit statuses:

| code | meaning |
| ---: | --- |
| 0 | success |
| 1 | command-line usage / invalid name or root |
| 2 | package rejected (format, CRC, size, truncation, path), I/O failure, or injected fault |
| 3 | a declared dependency is not installed |
| 4 | conflict: already installed, version-mode mismatch, cross-package file, directory, symlink or untracked file without `--force` |
| 5 | installed database is inconsistent, removal would break a dependency, stale transaction state or verification failed |
| 6 | the named package is not installed |

Errors are printed to stderr as `pkg: ...`; normal summaries go to stdout.
The kernel shell's `run:` line is the authoritative exit status.

## Version ordering

The format carries versions as opaque strings.  `--upgrade`/`--downgrade`/
`--reinstall` need a total order, so `pkg` implements and tests this exact
rule (also implemented in `tests/pkg/fpkg.py` for fixture self-checks):

1. Split both versions into maximal runs of ASCII digits and maximal runs of
   non-digits.
2. Compare aligned runs.  Two numeric runs compare numerically: leading
   zeroes are ignored, a longer significant run wins, then byte order.
   Two non-numeric runs compare bytewise.
3. When one aligned run is numeric and the other is not, the numeric run is
   greater when the runs begin at the same position.
4. An exhausted version sorts before one with more runs (`1.0 < 1.0.0`,
   `1.0.0 < 1.0.0a`).

Examples: `1.0.10 > 1.0.9`, `2.0.0 > 1.99.99`, `1.01 == 1.1`.  This is not
dpkg/rpm semantics: there are no epochs, revisions, `~`, architecture
qualifiers or distribution-specific special cases, and the `.fpkg` grammar
does not allow those characters anyway.

## `.fpkg` wire format (version 1)

All integers are little-endian.  A *string* is a `u32` byte length followed by
exactly that many bytes.  There is no alignment or padding anywhere.

```text
offset  size        field
0       8           magic = "FERRPKG1"
8       4           format version = 1
12      4           flags = 0 (all other values rejected)
16      4           name length N
20      N           package name bytes
        4           version length V
        V           version bytes
        4           description length D
        D           description bytes
        4           dependency count K
        K times:    4 length + dependency-name bytes
        4           entry count E
        E times:
          4         relative path length P
          P         relative path bytes
          4         mode (permission bits only, 0..0777)
          8         payload size S
          4         payload CRC-32C (Castagnoli)
          S         payload bytes, immediately following the entry header
        4           trailer = "ENDP"
```

The final trailer must be followed by end-of-file exactly; trailing bytes are
rejected.  Every declared length is checked against both the format limit and
the bytes remaining in the file **before** a buffer is touched or allocated.
Payloads are streamed in 4 KiB chunks and never loaded whole, so a large
package costs a bounded amount of user stack, not a package-sized allocation.
The format has no timestamps, random nonces or compression, so the same
inputs produce the same bytes; `tests/pkg/fpkg.py` is the deterministic
reference builder.

Limits and validation (version 1):

| item | limit / rule |
| --- | --- |
| package name | 1..48 bytes, `[a-z0-9][a-z0-9._+-]*` |
| version | 1..32 bytes, `[A-Za-z0-9][A-Za-z0-9._+-]*`; ordered by the rule above |
| description | 0..256 printable ASCII bytes (including space, excluding newline/control) |
| dependencies | 0..16 names, each a valid package name; no version constraints |
| entries | 0..128 |
| created directories | at most 128 recorded per manifest; an install that would create more fails and rolls back |
| relative path | 1..200 bytes; no leading/trailing slash; no empty, `.` or `..` component; each component 1..63 bytes; bytes `[A-Za-z0-9._+/-]` only; no spaces, backslash or NUL |
| reserved paths | any path equal to `var/lib/pkg` or below it is rejected (no package may forge the database) |
| mode | 0..0777; 0 means "do not chmod" (the VFS default applies) |
| per-entry size | <= 8 MiB |
| total payload | <= 32 MiB |
| package file | <= 40 MiB |
| duplicate entries | rejected by exact path |
| CRC | CRC-32C over the payload bytes only; empty payload has CRC 0 |
| truncation | any short fixed field, short payload, missing trailer or leftover bytes is rejected |

Directories are implicit: installing `share/demo/readme.txt` creates
`share/` and `share/demo/` when absent.  Directory permission bits are not in
the format (the VFS default applies); only regular-file modes are set.
Symlinks, hard links, devices, sockets and sparse files are not representable.

### Example

A package named `demo` version `1.0.0` depending on `libdemo` with three
payloads starts:

```text
46 45 52 52 50 4b 47 31   "FERRPKG1"
01 00 00 00               format version
00 00 00 00               flags
04 00 00 00 64 65 6d 6f   "demo"
05 00 00 00 31 2e 30 2e 30   "1.0.0"
...
```

The host-side reference builder used by the tests is
`tests/pkg/fpkg.py`; `docs` and that file must be changed together.

## Transactions: install, upgrade, downgrade and reinstall

Every operation uses one transaction directory:

```text
<root>/var/lib/pkg/.txn-<pid>/
    f<N>          new payloads staged from the candidate (streamed + CRC-checked)
    b<N>          byte backup of an installed file replaced by new entry N
    o<N>          byte backup of an obsolete file from old entry N
    old.manifest  copy of the manifest being replaced (upgrade only)
```

1. Parse the package once with **no writes**: magic, version, flags, bounded
   fields, path safety, duplicate paths, sizes, then every payload length and
   CRC-32C.
2. Read the installed manifest if present and enforce the explicit version
   mode.  The candidate name must match the installed name.
3. Check every candidate dependency against readable installed manifests.  A
   self-dependency is satisfied only when the package is already installed
   (the upgrade case).  There is no solver and no version constraint.
4. Preflight every target before creating the root, database or transaction:
   reject final symlinks, symbolic-link parents, existing directories, files
   owned by a different package, and untracked files unless `--force`.
   Files owned by the same package are legitimate replacement targets.
5. Preflight files the old version owned but the candidate drops: still
   owned by this package, not a symlink, not a directory.  Refuse before
   writing rather than deleting somebody else's data.
6. Create the transaction, stream the candidate a second time into `f<N>`
   (rechecking length and CRC), copy the old manifest to `old.manifest`, and
   carry forward old recorded directories that the candidate still uses.
7. **Back up** every installed file the transaction will replace (`b<N>`) and
   every obsolete old file (`o<N>`) before changing the tree.  A failed
   backup therefore leaves the installed files untouched.
8. Install each staged file with `rename` (parent directories are created and
   recorded) and apply its mode with `chmod`.
9. Remove files that only the old version shipped.  Their bytes remain in
   `o<N>` until the manifest commit.
10. Write the new manifest **directly** to its final `<name>.manifest` path
    after the old one has been copied to `old.manifest`.  A failed or partial
    write is restored from that copy (fresh installs unlink the partial
    file).  This is deliberate: FFS2's VFS `readdir` does not expose a name
    created by `rename` until the volume is remounted, so a temp+rename
    manifest would make `pkg list`, ownership checks and the dependency scan
    blind to the package in the same boot.  A crash during this direct write
    can leave a partial manifest; `pkg check` reports it and the old copy is
    still in the transaction directory.
11. Only after a successful manifest commit are obsolete recorded
    directories removed (`rmdir`; non-empty directories stay) and the
    transaction directory deleted.

Any failure after step 6 calls the rollback path:

* every replaced file is restored from `b<N>` (mode from the old manifest),
* every committed new file without a backup is unlinked,
* every obsolete file that was already removed is restored from `o<N>`,
* directories created by this transaction are removed deepest-first,
* the saved old manifest is renamed back if it was replaced,
* the transaction directory is deleted.

A fresh install rolls back to "nothing installed"; an upgrade, downgrade or
reinstall rolls back to the previous version's exact bytes and manifest.

`--force` overwrites untracked regular files; their bytes are backed up too,
but the VFS stat ABI does not expose the original mode, so a rollback restores
those bytes with the default mode.  This is documented, not hidden.

## Database and manifest

The database is a directory, not a binary registry:

```text
<root>/var/lib/pkg/<name>.manifest
<root>/var/lib/pkg/.txn-<pid>/...           transient transaction
```

A manifest is deterministic ASCII, at most 64 KiB:

```text
FPMANIFEST 1
name demo
version 1.0.0
description FerrumOS package manager test package
files 3
dirs 2
deps 1
dep libdemo
file 755 24 0a1b2c3d bin/demo
file 600 22 1a2b3c4d etc/demo.conf
file 644 30 2a3b4c5d share/demo/readme.txt
dir bin
dir etc
```

`mode` is octal without a leading zero, `size` decimal, CRC-32C is exactly
eight lowercase hex digits, and paths are the validated relative package
paths (no spaces).  `dir` lines list only directories created by that
install/upgrade, in creation order; removal walks them in reverse and only
`rmdir`s empty directories.  An upgrade carries forward old recorded
directories that the new file set still uses, so a later remove still cleans
them.  There are no timestamps, install reasons, file ownership records,
scripts or signatures.

`pkg list`/`check` ignore transaction names and non-`.manifest` entries.  A
`.manifest` whose stem is not a valid package name is ignored; a readable
manifest with bad contents makes `list`/ownership/dependency scans fail with
status 5 rather than guessing.

Removal is also transactional:

1. read and name-check the manifest, refuse while a dependent exists;
2. validate every recorded path (no symlink parent, not a symlink, directory
   entries are reported and skipped);
3. copy every present file into `b<N>` before unlinking the first one;
4. unlink the files (a failure or injected fault restores all already
   removed files from the backups);
5. unlink the manifest last (a failure restores every file);
6. remove recorded directories deepest-first and delete the transaction.

An interrupted removal leaves a manifest that can be retried: files already
gone are counted as missing and the operation completes.  There is no
crash-recovery journal; `pkg check` reports any resulting mismatch instead of
pretending the database is consistent.

## Security checks and their limits

Implemented checks:

* every length and offset is bounded before use; the parser is streaming;
* magic, version, flags, trailer and exact end-of-file are checked;
* absolute paths, `..`, `.`, empty components, overlong components/paths,
  spaces/backslashes/NUL and duplicate entries are rejected;
* the package database path `var/lib/pkg/...` is reserved and cannot be
  installed by a package;
* every payload size and CRC-32C is verified twice (validation pass and
  staging pass) before the target tree is touched;
* an existing target is not overwritten unless it is untracked and `--force`
  was supplied; files owned by another manifest always conflict, while files
  owned by the same package are backed up and replaced;
* parent components are checked with `readlink` and symbolic links are
  refused; existing directories at a file target are refused;
* removal only touches paths recorded in the manifest, revalidates them, and
  refuses to follow a symbolic-link parent;
* removal is refused while an installed manifest declares the package as a
  dependency;
* `pkg check` verifies every manifest, every payload CRC, recorded
  directories, exact duplicate ownership and absent stale transactions.

The honest gaps:

* `readlink`-based symlink checks are userland TOCTOU-hardened checks.  The
  native ABI currently has no `openat`/`O_NOFOLLOW`-style directory-fd
  operations, so a hostile concurrent process that swaps a parent directory
  for a symlink between the check and the write is not fully excluded.  This
  is not a multi-user security boundary yet.
* FerrumFS1's `rename` path replaces an existing destination by removing it
  first (the kernel documents this non-atomic edge); the memfs fallback
  similarly unlinks then renames.  Payload files still use staged
  `rename`; the manifest is written directly for the FFS2 `readdir` reason
  above.  Neither path is a crash-durability guarantee: there is no `fsync`
  in the native package ABI and no journal.
* FFS2 `readdir` does not list payload names created by `rename` until the
  volume is remounted.  `pkg` itself uses `stat`/`open` and the directly
  written manifest, so install/list/verify/remove work in the same boot, but
  the kernel shell's `ls` may not show a freshly installed payload until the
  next mount.  That is a kernel FFS2 directory-cache limitation tracked
  outside this package-manager change, not hidden by `pkg`.
* There is no package signature, hash-of-hashes, transparency log or trust
  root.  A `.fpkg` file is trusted exactly as much as the user who supplied it.
* There is no database lock; two concurrent `pkg` runs can race.
  Single-user, single-shell test usage is the supported scope.
* The 32-entry `readdir` window caps the database at 31 installed manifests
  and `pkg install` refuses to add the 32nd package.  There is no paging API.
* Backup copies live in the same filesystem as the installed tree, so an
  upgrade temporarily needs free space for the new payload plus backups.
* Removing an untracked file with `--force` is not possible to undo with the
  original mode because the native `stat` ABI does not return mode bits.

## Tests and evidence

```sh
make test-pkg
```

`tests/pkg/pkg_test.py` runs the same guest matrix against **two data
partitions**:

* `ffs2/bios` and `ffs2/uefi`: the default FerrumFS2 format, created with
  `tools/mkffs2.py`, checked with the independent `ffs2-fsck`, `ffs2-read`
  and `ffs2-write` host tools;
* `ffs1/bios`: the retained FerrumFS1 fixture, checked with
  `hostfs --check`.  `PKG_MATRIX=ffs1:bios,ffs1:uefi` adds the UEFI/FerrumFS1
  combination when desired; the default matrix keeps the gate's TCG wall time
  bounded.

For each backend/mode the test:

* builds `.fpkg` fixtures with `tests/pkg/fpkg.py` (bad CRC, `../`
  traversal, absolute path, truncated payload/trailer, duplicate path,
  oversized 9 MiB claim, reserved `var/lib/pkg` path, cross-package file
  ownership, missing dependency, demo 1.0.0/1.1.0/1.2.0/0.9.0, a same-name
  same-version reinstall payload, libdemo 1.0.0/2.0.0);
* injects `/bin/pkg` and `/pkg/*.fpkg` into a disposable 384 MiB partition,
  then wraps it in a 512 MiB BIOS+UEFI hybrid disk;
* on boot 1 proves every bad package exits non-zero before creating the test
  root; installs `libdemo` and `demo`; proves an untracked file is protected
  without `--force` and cross-package ownership is refused even with
  `--force`; proves install-over-installed, equal-version `--upgrade`,
  mismatched `--reinstall`, upward `--downgrade` and absent-package
  `--reinstall` fail with the documented status; upgrades 1.0.0 -> 1.1.0,
  downgrades to 0.9.0, upgrades again, downgrades to 1.0.0 with the
  reinstall fixture and reinstalls the same version with changed bytes;
  upgrades libdemo 1.0.0 -> 2.0.0 under a live dependent; injects failures at
  the backup, install and manifest-commit points and proves `pkg verify` and
  exact `cat` bytes still report the previous version; upgrades to 1.2.0;
  injects remove failures at the unlink and manifest points and proves the
  package is still complete; runs `pkg check` at every stable point and
  checks exact file modes (`0o100755`, `0o100600`, `0o100640`) and the final
  manifest line by line;
* shuts down, extracts the partition, runs the independent checker, and
  compares every installed payload and both manifests byte-for-byte;
* reboots the same image, verifies persistence and `pkg check`, removes
  `demo` then `libdemo`, proves every file, recorded directory and manifest is
  gone and `pkg check` is clean at `packages=0`, and that the pre-existing
  untracked directory survived;
* extracts again, checks the filesystem and proves no installed path or
  escape path remains.

The test does not and cannot prove a remote repository, signature
verification, ACL behavior, multi-user isolation, crash-durability beyond the
documented transaction rollback, dependency version constraints or apt/rpm
compatibility, because none of those are implemented.

## Explicit non-claims

This milestone does **not** provide:

* a remote repository, package index, downloader, mirror, cache or network
  protocol;
* signatures, keys, a trust root, checksum distribution, reproducible-build
  attestation or sandboxing;
* compression or archive dictionaries;
* a dependency solver, version constraints in the format, virtual packages,
  conflicts beyond file ownership, multi-package atomic transactions,
  automatic dependency upgrades or apt/rpm/dpkg/pacman/Nix parity;
* ownership/ACL/xattr/quota/setuid policy; file modes are set only where the
  underlying filesystem persists them (FerrumFS1/FFS2 do; FAT32 does not);
* pre/post-install scripts, hooks, triggers or maintainer scripts;
* parallel installs, database locking or crash-recovery journals;
* more than 31 installed manifests (native `readdir` window).

Packages are local files and installs are userland-only: the kernel is not
modified, and nothing here makes untrusted packages safe to install.
