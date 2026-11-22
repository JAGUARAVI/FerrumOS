# Credentials and VFS permissions (K-18 M1)

Status: **implemented and tested** for classic DAC credentials, Linux
`set*id` transitions and VFS path/file permission enforcement.  This is not a
complete POSIX security model: capabilities, ACLs, xattrs, quotas, an
authenticated login and a user database do not exist yet.

## Credential state

Each `Task` carries one `cred::Cred` block:

* `uid`, `euid`, `suid`, `fsuid`
* `gid`, `egid`, `sgid`, `fsgid`
* up to 16 supplementary groups
* a 9-bit creation `umask`

The kernel root task, boot shell and native programs start as
`uid=gid=0`, no supplementary groups, `umask=022`.  `fork`/`vfork` and a
`CLONE_THREAD` sibling copy the caller's block; `execve` preserves it.  A
setter applies the new block to every live task with the same `tgid`, matching
glibc's process-wide setxid behaviour on top of our per-task storage.

`getuid`/`getgid` return real ids; `geteuid`/`getegid` effective ids;
`getresuid`/`getresgid` all three.  `setuid`/`setgid` follow Linux:

* `euid == 0` may set any id and updates real/effective/saved/fs ids;
* an unprivileged process may set the effective id only to its real or saved
  id; anything else is `EPERM`;
* `setresuid`/`setresgid` allow root any triple and an unprivileged process
  only values drawn from its current real/effective/saved ids;
* `setreuid`/`setregid` implement the BSD saved-id update rule;
* `setgroups` is root-only and bounded by `NGROUPS_MAX = 16`.

`umask` is per process and filters the requested mode of `open(O_CREAT)`,
`mkdir` and VFS helper creation.  Linux `open`/`mkdirat` mode arguments are
honoured (they were previously ignored).

## VFS metadata

Every VFS node has permission bits (`07777`, including setuid/setgid/sticky)
plus numeric `uid`/`gid`.  Type comes from the node's directory flag.

| Source | Mode | Owner |
|--------|------|-------|
| root, `/dev` | `0755` | root |
| `/tmp` | `1777` (sticky) | root |
| initrd directory | `0755` | root |
| initrd ELF | `0755` | root |
| other initrd file | `0644` | root |
| created file | `0666 & ~umask` | `fsuid`, parent gid on setgid dirs |
| created directory | `0777 & ~umask` | `fsuid`, parent gid on setgid dirs |

### Persistence decision

**FerrumFS1**: `mode` already existed in the 128-byte inode.  `uid` and `gid`
are stored in the previously reserved tail at offsets `0x4c` and `0x50`.
Old images have zero there, which is exactly root ownership, and older kernels
ignore the fields, so the format version is unchanged.  `chmod`/`chown`
rewrite the inode and call `sync`; the value survives reboot.  `hostfs --put`
now preserves the host file's permission bits so injected ELF images are
executable.

**FFS2**: the A28 inode codec already stores 32-bit `mode`, `uid` and `gid`.
The kernel writer exposes `set_meta`, commits it in the next COW transaction,
and snapshots therefore retain the previous metadata.  Read-only FFS2 mounts
return `EROFS` for `chmod`/`chown`.

**FAT32**: there is no on-disk owner or mode field.  Nodes report the VFS
defaults (`0755` directories, `0644` files); `chmod`/`chown` return
`EOPNOTSUPP`.  Metadata is **not** persisted across remount.

**memfs/initrd**: metadata lives in the VFS node only; it is lost at reboot.

## Enforcement

Path resolution checks `X` on every directory component.  Access checks use
`fsuid`, `fsgid` and the supplementary groups (owner, then group, then other).
Root bypasses read/write checks and may search directories, but executing a
regular file still requires at least one execute bit, matching Linux DAC.

| Operation | Requirement |
|-----------|-------------|
| lookup / `stat` of a child | `X` on each parent |
| `open` read / write / read-write | `R`, `W`, `R|W` on the target |
| `open(O_TRUNC)` | `W` |
| execute (`execve`, native spawn) | `X` on the file |
| `getdents` / native readdir | `R` on the directory |
| create, `mkdir`, `unlink`, `rmdir`, `rename` | `W|X` on the parent(s) |
| `chmod` | owner or root |
| `chown` | root; an owner may only change gid to one of its groups and cannot change uid |
| sticky directory delete/rename | root, directory owner, or victim owner |
| read-only mount mutation | `EROFS` |

Denials use `EACCES` for DAC path/file access and `EPERM` for privileged
transitions (`setuid` rules, non-owner `chmod`/`chown`, sticky deletion).
A chown clears setuid/setgid; an unprivileged chmod clears setgid when the
caller is not in the file's group.  `open` also enforces the descriptor access
mode, so a read-only fd cannot be written or truncated.  `stat`, `fstat`,
`statx` and the native shell `stat` report the real mode/uid/gid;
`getdents64` carries only `d_type` as the Linux ABI defines.

The native ABI has no new syscall; its existing `stat`/`readdir`/`open` path
uses the same checks and deliberately keeps the historical native errno
values.  The shell gained `chmod <octal> <path>` and
`chown <uid>[:<gid>] <path>` for VFS/FFS2 regression tests.

## Tests

* `tests/linux/perm_probe.c` (static glibc) runs root and unprivileged phases:
  uid/gid getters and setters, saved-id rules, groups, umask, chmod/fchmod/
  fchmodat, chown/fchown/fchownat/lchown, owner/other read/write/execute
  denial, directory search denial, root read bypass but execute denial,
  sticky `/tmp`, and FerrumFS1 `/disk` metadata.  It prints `PERM-OK` and is
  wired into `tests/linux/abi_test.py`.
* `tests/fs/ffs2_rw_test.py` adds a `chmod`/`chown` scenario and checks the
  guest `stat` output and host write-back/fsck.
* `make test`, `test-linux`, `test-threads`, `test-fs`, `test-ffs2`,
  `test-usb-storage`, `test-net-sockets`, `test-browser`, `test-nativejs`,
  `test-dom`, SMP 1/2/4 and `make verify` remain green in the milestone run.

## Limits (explicit)

* No capabilities, POSIX ACLs, xattrs, quotas, audit or authenticated login.
* No user/group database or name service; ids are numeric only.
* FAT32 metadata is not persisted; memfs/initrd metadata is volatile.
* `setgroups` list is capped at 16.
* No `setfsuid`/`setfsgid` syscalls (the fields exist and follow set*id).
* No PTY/TTY `VINTR`/`VSTOP`/`SIGWINCH` signal integration.
* No `SO_PEERCRED` uid/gid at socket creation (it still reports root).
* `access(2)` uses the effective/fs credentials for both forms; Linux's
  real-uid subtlety and `AT_EACCESS` distinction are not modelled.
