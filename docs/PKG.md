# Native package manager (`pkg`) and the `.fpkg` format

`pkg` is a native FerrumOS user program (`/bin/pkg`) that installs, lists,
inspects, verifies and removes **local package files**.  It uses only the
native syscall ABI (`open`/`read`/`write`/`mkdir`/`unlink`/`rename`/`stat`/
`readlink`/`chmod`) and the VFS, so it works on a writable FerrumFS mount and
on any other writable VFS root.

This is a small, honest package tool, not apt/rpm/dpkg parity.  There is **no
network access, repository, fetch, signature, trust model, compression,
dependency solver, upgrade, rollback, ownership/ACL enforcement, install
script or hook** in this milestone.  Packages are local files; installation
mutates the filesystem from userland only.

## CLI

```text
pkg install FILE [--root DIR] [--force]
pkg list [--root DIR]
pkg info NAME [--root DIR]
pkg verify NAME [--root DIR]
pkg remove NAME [--root DIR]
pkg help
```

* The default root is `/disk`.  `--root DIR` selects a test or alternate root.
  It must be an absolute, normalized path (no `.`/`..` components).
* `pkg install` validates the entire package before creating the root, the
  database or any target file.  It then stages payloads under the package
  database, writes files through per-file temporary names plus `rename`, and
  commits the manifest last.  A failure during commit triggers a best-effort
  rollback of files and directories created by this install.  `--force`
  overwrites an **untracked regular file**; it never replaces a directory or a
  symbolic link, and it never allows taking a file owned by another installed
  package.
* `pkg remove NAME` refuses while another installed manifest lists `NAME` as a
  dependency.  Missing files are skipped (reported in the summary) and paths
  that are now directories are left alone; the manifest is removed last, so an
  interrupted removal leaves a manifest that can be retried.
* `pkg verify NAME` re-reads every installed file, checks its size and
  CRC-32C, and exits non-zero on any mismatch.  It is an extra diagnostic, not
  a signature check.
* `pkg list` shows `name version files=N deps=N` for each package in the
  database.  The native `readdir` syscall returns at most 32 entries per
  directory and has no offset, so this database is deliberately capped at 31
  installed manifests and `pkg install` refuses to add the 32nd package.
  Production package sets need a paged directory API or a richer database;
  that is a known limitation, not a hidden one.

Exit statuses:

| code | meaning |
| ---: | --- |
| 0 | success |
| 1 | command-line usage / invalid name or root |
| 2 | package rejected (format, CRC, size, truncation, path) or I/O failure |
| 3 | a declared dependency is not installed |
| 4 | conflict: already installed, cross-package file, directory, symlink or untracked file without `--force` |
| 5 | installed database is inconsistent, or removal would break a dependency, or verification failed |
| 6 | the named package is not installed |

Errors are printed to stderr as `pkg: ...`; normal summaries go to stdout.
The kernel shell's `run:` line is the authoritative exit status.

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
| version | 1..32 bytes, `[A-Za-z0-9][A-Za-z0-9._+-]*`; opaque string, no ordering |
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

## Installing

1. Parse the package once with no writes: magic, version, flags, bounded
   name/version/description/deps/entries, path safety, duplicate paths,
   per-entry and total sizes, then every payload's length and CRC-32C.
2. Refuse if `<root>/var/lib/pkg/<name>.manifest` already exists, if the
   database is at its cap, or if any dependency has no readable manifest.
   This is a direct presence check, not a recursive solver or a verification
   of the dependency's files.
3. Preflight every target: reject a final symlink, a symbolic-link parent, an
   existing directory, a path owned by another manifest, or an untracked file
   unless `--force` is explicit.
4. Create the root and `<root>/var/lib/pkg/.stage-<pid>/`, then stream the
   package a second time into flat staging files, rechecking size and CRC.
5. For each entry, create missing parent directories (recording only
   directories this install created), rename the staged file to its final
   path, and apply the mode with `chmod`.
6. Write the manifest to a temporary name and `rename` it into place.  Remove
   the staging directory.

`--force` overwrites untracked regular files without a backup; a later failure
cannot restore their old bytes.  Cross-package ownership conflicts are never forced.
Installing the same name/version again is refused; there is no upgrade logic,
so the user must `pkg remove` first.

## Database and manifest

The database is a directory, not a binary registry:

```text
<root>/var/lib/pkg/<name>.manifest
<root>/var/lib/pkg/.stage-<pid>/f<N>      transient install staging
<root>/var/lib/pkg/.tmp-<pid>.manifest    transient manifest temp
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
paths (no spaces).  `dir` lines list only directories created by that install,
in creation order; removal walks them in reverse and only `rmdir`s empty
directories.  There are no timestamps, install reasons, file ownership records,
scripts or signatures.

`pkg list` ignores staging/temp names and non-`.manifest` entries.  A
`.manifest` whose stem is not a valid package name is ignored; a readable
manifest with bad contents makes `list`/ownership/dependency scans fail with
status 5 rather than guessing.

## Security checks and their limits

Implemented checks:

* every length and offset is bounded before use; the parser is streaming;
* magic, version, flags, trailer and exact end-of-file are checked;
* absolute paths, `..`, `.`, empty components, overlong components/paths,
  spaces/backslashes/NUL and duplicate entries are rejected;
* the package database path `var/lib/pkg/...` is reserved and cannot be
  installed by a package;
* every payload size and CRC-32C is verified twice (validation pass and staging
  pass) before the target tree is touched;
* an existing target is not overwritten unless it is untracked and `--force`
  was supplied; files owned by another manifest always conflict;
* parent components are checked with `readlink` and symbolic links are
  refused; existing directories at a file target are refused;
* removal only touches paths recorded in the manifest, revalidates them, and
  refuses to follow a symbolic-link parent;
* removal is refused while an installed manifest declares the package as a
  dependency.

The honest gaps:

* `readlink`-based symlink checks are userland TOCTOU-hardened checks.  The
  native ABI currently has no `openat`/`O_NOFOLLOW`-style directory-fd
  operations, so a hostile concurrent process that swaps a parent directory
  for a symlink between the check and the write is not fully excluded.  This
  is not a multi-user security boundary yet.
* FerrumFS1's `rename` path replaces an existing destination by removing it
  first (the kernel documents this non-atomic edge); the memfs-only fallback
  under `--force` similarly unlinks then renames.  The temp+rename sequence is
  the atomic intent, not a crash-durability guarantee.  There is no `fsync`
  in the native package ABI and no journal.
* There is no package signature, hash-of-hashes, transparency log or trust
  root.  A `.fpkg` file is trusted exactly as much as the user who supplied it.
* There is no database lock; two concurrent `pkg install` runs can race.
  Single-user, single-shell test usage is the supported scope.
* The 32-entry `readdir` window caps the database at 31 installed packages.
  There is no paging API.

## Tests and evidence

Host build:

```sh
make test-pkg
```

`tests/pkg/pkg_test.py`:

* builds `libdemo` and `demo` plus negative fixtures with `tests/pkg/fpkg.py`
  (bad CRC, `../` traversal, absolute path, truncated payload/trailer,
  duplicate path, oversized 9 MiB claim, reserved `var/lib/pkg` path,
  cross-package file ownership, missing dependency);
* injects the freshly built `pkg.elf` as FerrumFS `/bin/pkg` (guest
  `/disk/bin/pkg`) and `/pkg/*.fpkg` into a disposable 384 MiB FerrumFS image,
  then wraps it in a 512 MiB BIOS+UEFI hybrid disk;
* boots BIOS and UEFI sequentially (QEMU `q35`, TCG on this host);
* on boot 1 proves every bad package exits non-zero before creating the test
  root; installs `libdemo`, proves an untracked file is protected without
  `--force`, installs `demo` with `--force`, checks `list`, `info`, `verify`,
  exact `cat` bytes, guest `stat` modes (`0o100755`, `0o100600`, `0o100644`),
  and the generated manifest line by line;
* shuts down, extracts the FerrumFS partition, runs `hostfs --check`, and
  independently compares the four installed payloads and both manifests;
* reboots the same image, verifies persistence, refuses to remove `libdemo`
  while `demo` depends on it, removes both, and proves every file/manifest is
  gone and `pkg list` is empty;
* extracts again, runs `hostfs --check`, and proves no installed path or
  escape path exists on disk.

The test is a **local-file** test.  It installs into a FerrumFS1 root and
checks it with the host FerrumFS checker.  `pkg` itself is VFS-only and uses no
FerrumFS1-specific operation, so an FFS2 root is expected to work through the
same mount table, but FFS2 installation is not exercised by this gate.  The
test does not and cannot prove a remote repository, signature verification,
upgrade/rollback, ACL behavior, multi-user isolation, crash consistency or
apt/rpm compatibility, because none of those are implemented.

## Explicit non-claims

This milestone does **not** provide:

* a remote repository, package index, downloader, mirror, cache or network
  protocol;
* signatures, keys, a trust root, checksum distribution, reproducible-build
  attestation or sandboxing;
* compression or archive dictionaries;
* a dependency solver, version constraints, virtual packages, conflicts
  beyond exact file ownership, upgrades, downgrades, downgrade protection,
  rollback or transactional multi-package installs;
* ownership/ACL/xattr/quota/setuid policy; file modes are set only where the
  underlying filesystem persists them (FerrumFS1/FFS2 do; FAT32 does not);
* pre/post-install scripts, hooks, triggers or maintainer scripts;
* parallel installs, database locking or crash recovery;
* apt, dpkg, rpm, pacman or Nix parity.

Packages are local files and installs are userland-only: the kernel is not
modified, and nothing here makes untrusted packages safe to install.
