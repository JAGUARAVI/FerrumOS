# Symlinks and hard links (bounded M1)

This milestone adds symbolic links and hard links to the VFS and to FFS2;
memfs supports both in memory.  FAT32 remains a filesystem without either
feature and returns `EOPNOTSUPP` rather than writing an entry it cannot
represent.

## VFS model

`Node` carries `is_symlink`, a memfs `nlink`/link-group ring, and a stable
`file_id` used for `st_ino` (memfs hard links share that word).  A symlink's
payload is the target bytes:

* memfs/initrd: `Node.data[..size]` (heap-backed, target bounded by
  `vfs::PATH_MAX` = 512);
* mounted filesystems: the inode payload exposed through `mount::read_link`.

Path resolution no longer normalizes `.`/`..` textually before touching the
filesystem.  `vfs::resolve_walk` processes one component at a time:

* intermediate symlinks are always followed;
* the final symlink is followed for open/stat/execve/chdir and *not* followed
  for `lstat`/`newfstatat(AT_SYMLINK_NOFOLLOW)`, `readlink`, `unlink` and
  `rename`;
* a relative target expands from the link's parent directory, an absolute
  target from `/`;
* `..` is applied to the node reached so far, including through a symlink
  target and across a mount root;
* mounted filesystems remain reachable because a mount point is a normal VFS
  node whose `mount_id` switches when the walker enters it;
* after 40 expansions resolution fails with `ELOOP` (Linux value 40);
* `O_NOFOLLOW` on an existing symlink fails with `ELOOP`; `O_CREAT` never
  replaces a dangling symlink with a regular file.

`readlink` only requires search permission on the directories traversed; it
does not check the target's permissions.  Symlink mode is `S_IFLNK|0777`,
ownership is the caller's fsuid/fsgid (with the parent setgid rule), and
`lchown`/`fchownat(AT_SYMLINK_NOFOLLOW)` changes the link inode's owner.
`fchmodat(..., AT_SYMLINK_NOFOLLOW)` returns `EOPNOTSUPP`, as on Linux.
Deleting or renaming a link checks write+search on the parent and the sticky
rule against the link's owner.

## On-disk format decisions

### FerrumFS2 (FFS2)

The format already defines `S_IFLNK` and `DT_LNK`.  The kernel COW writer now
implements `symlink_meta` and `link_meta`:

* short targets (<= 80 bytes, `MAX_INLINE`) live in the inode inline area;
* longer targets (up to `PATH_MAX-1`) are written as normal extents in the
  same COW transaction;
* `nlink` is the A28 inode link count and `fsck.ffs2 --check` verifies it
  against the directory entries;
* snapshots retain the symlink inode, target and hard-link counts because all
  metadata goes through the existing generation/COW path.

`ffs2-read` prints an inline target with `cat`; external-target symlinks are
reported but not copied by the host reader.  `ffs2-read stat`/`ls` identify
symlinks.  Kernel `fsck` repair is still out of scope.

### FAT32

FAT32 directory entries have no symlink type and no link count.  Both
`symlink`/`symlinkat` and `link`/`linkat` return `EOPNOTSUPP` (`-95`) without
creating an entry.

## Linux ABI

Implemented in the live syscall match:

| nr | syscall | notes |
|----|---------|-------|
| 86 | `link` | does not follow a source symlink |
| 88 | `symlink` | target stored verbatim |
| 89 | `readlink` | returns bytes, no NUL, truncates to buffer |
| 262 | `newfstatat` | supports `AT_SYMLINK_NOFOLLOW` |
| 265 | `linkat` | supports `AT_SYMLINK_FOLLOW` |
| 266 | `symlinkat` | `newdirfd` relative path |
| 267 | `readlinkat` | `dirfd` relative path |
| 332 | `statx` | supports `AT_SYMLINK_NOFOLLOW`, reports `stx_nlink` |

Existing `open` follows symlinks unless `O_NOFOLLOW`; `execve` follows;
`unlink`/`unlinkat`/`rename` operate on the link; `stat`/`fstatat` follow by
default.  Errors use the Linux values: `ELOOP` 40, `ENOENT` 2, `ENOTDIR` 20,
`EEXIST` 17, `EOPNOTSUPP` 95.

## Native shell

```
ln -s TARGET PATH     create a symlink
ln SRC PATH           create a hard link
readlink PATH         print a link target
ls -l [PATH]          show `l` entries as `name -> target`
stat PATH             reports type=symlink and links=N
```

`cat`, `write` and `run` follow symlinks.

## Tests

* `tests/linux/link_probe.c` (static glibc, run from `abi_test.py`):
  symlink/symlinkat, readlink/readlinkat, relative/absolute targets,
  follow/no-follow stat, `O_NOFOLLOW`, ELOOP, dangling links, directory
  traversal, unlink/rename, exec through a link, and hard-link inode/nlink/
  shared-byte/last-unlink checks on `/disk` and `/tmp`.
* `tests/fs/links_test.py` (part of `make test-fs`): native shell checks on
  memfs and FFS2, reboot persistence, FFS2 symlink/hard link with
  `fsck.ffs2 --check`, `ffs2-read`, and a snapshot view that still contains a
  removed link.
* `tests/fs/mount_fat_test.py`: FAT32 negative checks for both link kinds.

## Known gaps

* Memfs/initrd symlinks are in-memory only; the initrd format has no symlink
  entry type.
* Memfs rename remains same-directory only.
* Hard-link unlink while a link is open keeps the group count until the last
  close (the data is retained correctly, but `st_nlink` on the surviving name
  can lag by one during that window).
* No `AT_EMPTY_PATH`, `O_PATH`, `renameat2(RENAME_EXCHANGE)`, symlink
  protection (`fs.protected_symlinks`) or `openat2(RESOLVE_*)`; `O_CREAT`
  through a dangling symlink currently reports `ENOENT` instead of creating
  the target.
* Host `hostfs` has no `readlink`; link semantics are exposed by the kernel
  and by `ffs2-read` (`stat`/`ls` identify symlinks).
* FFS2 target length is bounded by VFS `PATH_MAX` (512), not Linux's 4096.
