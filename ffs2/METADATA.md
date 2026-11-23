# FerrumFS2 metadata layer (host-only)

**Status: codecs are shared by host and kernel; the live FFS2 write path now
persists xattrs and Linux POSIX ACLs.** `FORMAT.md` defines tree 4's `FFX1`
value record; trees 9/10 remain format-reserved.  `ffs2_core::metadata` remains
an opt-in read-only view, while `Volume`, `ffs2-read`, `ffs2-write` and
`fsck.ffs2` validate tree 4 when present.  The kernel VFS exposes xattr
get/list/set/remove and Linux syscalls 188..199; see `docs/FFS2_KERNEL.md` for
the exact ACL enforcement gap.

The new code lives in:

| Module | Purpose |
|---|---|
| `ffs2_core::posix` | inode metadata accessors, nanosecond timestamps, relatime |
| `ffs2_core::perm` | credentials and DAC/sticky/immutable/append-only checks |
| `ffs2_core::xattr` | xattr keys, namespaces, names and value limits |
| `ffs2_core::acl` | Linux POSIX ACL binary codec, evaluation, default inheritance |
| `ffs2_core::quota` | quota record codec and pure byte/inode accounting |
| `ffs2_core::orphan` | minimal orphan-tree value |
| `ffs2_core::metadata` | optional-tree root loader and read-only metadata view |
| `ffs2_core::snapshot` | snapshot record/catalog/read-only view (see `SNAPSHOTS.md`) |
| `ffs2_core::refshare` | reflink/COW refcount range model |
| `ffs2_core::gc` | generation-pinned GC policy (see `SNAPSHOTS.md`) |

## 1. Inode metadata

The 256-byte inode already has every required field and has **no
`extent_root`/`xattr_root` dead fields**. Layout (little-endian):

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `mode` (POSIX type + permission/special bits) |
| 4 | 4 | `uid` |
| 8 | 4 | `gid` |
| 12 | 4 | `nlink` |
| 16 | 4 | `project_id` |
| 20 | 4 | `flags` |
| 24 | 8 | `size` |
| 32 | 8 | `blocks` |
| 40 | 8 | `generation` |
| 48 | 8 | `parent_ino` |
| 56 | 8 | `rdev` |
| 64 | 8 | `atime_ns` i64 |
| 72 | 8 | `mtime_ns` i64 |
| 80 | 8 | `ctime_ns` i64 |
| 88 | 8 | `btime_ns` i64 |
| 96 | 2 | `inline_len` |
| 98 | 80 | `inline_data` |
| 178 | 74 | reserved, zero |
| 252 | 4 | seeded CRC32C of the 256-byte record |

All timestamps are signed nanoseconds since the Unix epoch. `btime` is set at
creation and never changed by the helpers. `posix::touch_create`,
`touch_write`, `touch_ctime` and `update_atime` define the update rules:
data writes update mtime+ctime; metadata-only changes update ctime; creation
sets all four. `ns_to_timespec`/`timespec_to_ns` are the VFS conversion helpers
and reject `nsec >= 1e9`.

Flags use the existing constants: immutable (bit 0), append-only (bit 1),
casefold/compressed/encrypted (bits 2..4, refused). Immutable/append-only are
enforced by `perm`, not by the codec.

### Relatime

`posix::AtimePolicy` has three values:

* `NoAtime` — never update atime.
* `Relatime` (the default policy the design targets) — update when
  `atime <= mtime`, `atime <= ctime`, or `now - atime >= 24 h`.
* `StrictAtime` — update on every read.

`should_update_atime` is pure and `update_atime` applies it in place. The mount
option parser is not wired; the VFS/block layer must select the policy.

## 2. Permissions

`perm::Cred` is `(uid, gid, supplementary groups)`. `perm::Access` has
`READ`, `WRITE`, `EXECUTE` bits. The rules tested here:

* **Owner first.** If `uid == inode.uid`, only owner bits apply. An owner with
  mode `0600` is denied write even when group/other bits would allow it; there
  is no fall-through.
* **Group class** applies when the effective gid or any supplementary group
  matches `inode.gid`; otherwise **other**.
* **Root override.** uid 0 bypasses read/write checks. Root may search any
  directory. Root may execute a regular file only if at least one execute bit
  is set (the Linux `CAP_DAC_OVERRIDE` shape).
* **Directory search** requires execute; `check_readdir` requires read;
  `check_create` requires write+execute.
* **Sticky bit** (`S_ISVTX`, mode `01000`) on a directory allows unlink/rename
  only for root, the directory owner, or the victim's owner.
* **Immutable** denies unlink, rename, chmod, chown, xattr changes, truncate
  and write opens. **Append-only** denies unlink/rename/truncate and allows
  writes only with `append == true` at `offset == size`.
* **Read-only mount** makes write/truncate opens return `Error::ReadOnly`.
* **ACL override.** When an access ACL is attached, `check_access_with_acl`
  and `check_open_with_acl` evaluate the ACL instead of mode class bits. Root
  override and the execute-requires-an-x-bit rule still apply.
* **chmod/chown.** chmod requires owner or root; chown requires root, except an
  owner may change only the gid to a group they belong to. Non-root chown
  clears setuid/setgid via `clear_setid_on_chown`.
* **setgid directories.** `inherit_ownership` gives a new file or directory
  the parent's gid and makes a new directory inherit the setgid bit.

The VFS-facing calls are `check_access`, `check_access_with_acl`,
`check_open`, `check_open_with_acl`, `check_search`, `check_readdir`,
`check_create`, `check_unlink`, `check_rename`, `check_chmod`, `check_chown`,
`check_truncate`, `check_write_at` and `check_setxattr`. All return
`Error::PermissionDenied`/`Error::ReadOnly`; a boolean `may_access` is also
available for probes.

**Not modeled:** Linux capabilities beyond the root shortcut, LSM/security
policy, idmapped mounts, POSIX setuid execution semantics, and per-fd
`f_cred` changes. Those belong to the VFS/security workstream.

## 3. xattrs

Tree 4 key: `(ino u64, namespace u8, name_len u16, name)`, key length
`15 + name_len`, maximum name 255 bytes, names are byte strings without NUL.
The stored name excludes the Linux prefix. Namespace ids:

| Id | Prefix | Notes |
|---|---|---|
| 1 | `user` | ordinary user xattrs; write needs DAC write |
| 2 | `trusted` | root-only policy; no `CAP_SYS_ADMIN` model yet |
| 3 | `system` | ACLs and system metadata; root-only except ACL owner rule |
| 4 | `security` | root-only policy; no LSM/SELinux model yet |

`xattr::split_full_name`, `full_name`, `validate_name`, `make_key`,
`decode_key`, `acl_kind` and `make_acl_key` are the API. The key format permits
a 255-byte bare name; `full_name` separately enforces Linux's 255-byte
`namespace.name` limit, so a maximal bare name may be valid on disk but
unrepresentable through the Linux syscall boundary. `XATTR_VALUE_MAX` is
**2048 bytes**. This is deliberately smaller than Linux's 64 KiB limit because
one value must fit a 4 KiB B-tree node with its key; the write layer must return
`ERANGE` above it. Zero-length values are legal.

`node::value_size_rule` accepts xattr values `0..=2048`; snapshot, quota and
orphan values have fixed sizes. `node::expected_value_size` keeps its old
six-tree behavior and returns `None` for xattrs.

`check_setxattr` policy: ACL xattrs require owner or root; `trusted`,
`security` and non-ACL `system` xattrs require root; `user` xattrs require
owner or root (the Linux `user.*` ownership rule, not a DAC-write check).
Immutable inodes reject every change.

**Implemented:** Linux xattr syscalls 188..199 through the VFS, kernel/host
read-write persistence, `fsck.ffs2` tree-4 validation, and `ffs2-read`/`ffs2-write`
CLI access. **Not implemented:** per-namespace quotas, LSM hooks, and values
larger than 2048 bytes (the one-node format limit).

## 4. ACLs

The xattr names are exactly `system.posix_acl_access` and
`system.posix_acl_default`. The value is the Linux version-2 encoding:

```
u32 version = 2
repeat:
  u16 tag
  u16 perm (0..7)
  u32 id
```

Tags: `USER_OBJ=0x01`, `USER=0x02`, `GROUP_OBJ=0x04`, `GROUP=0x08`,
`MASK=0x10`, `OTHER=0x20`. Undefined id is `0xFFFFFFFF` for the non-named
entries. Order is mandatory: user_obj, named users ascending by id, group_obj,
named groups ascending by id, optional mask, other. Named entries require a
mask. The codec accepts 3..=32 entries and at most 260 bytes. A minimal
`0640` ACL is exactly 28 bytes:

```
02 00 00 00  01 00 06 00 FF FF FF FF
04 00 04 00 FF FF FF FF  20 00 00 00 FF FF FF FF
```

Evaluation order: owner (`uid == owner_uid`) uses `user_obj`; a named user
entry matching the uid uses that entry; otherwise the group class is the union
of `group_obj` (if the owner gid matches) and every matching named group, then
masked by `ACL_MASK`; otherwise `other`. The mask also limits named-user
entries. It does not limit `user_obj` or `other`. `mode_perm_bits` reports
owner=`user_obj`, group=`mask` (or `group_obj` for a minimal ACL), other=`other`.

Default ACL inheritance (`acl::inherit`) is applied on create/mkdir:

* no parent default ACL: child has no ACL and uses the requested mode;
* otherwise the access ACL is the parent default clamped by the requested
  owner/group/other class bits (mask clamped by the group class; minimal ACL
  clamps `group_obj`);
* a new directory inherits a copy of the default ACL; a new non-directory has
  no default ACL;
* special bits from the requested mode are preserved; type bits are the
  caller's responsibility.

Scope: access and default ACLs only. No NFSv4/Windows ACLs, audit entries, or
filesystem-specific extended entries. The VFS must load the ACL on open and
store both ACL xattrs atomically with mode changes. The kernel does this for
access ACLs; default ACLs are stored/inherited but default-xattr chmod semantics
are a no-op because default ACLs do not contribute mode bits.

## 5. Quotas and project IDs

Tree 10 key: `(type u8, id u64)`, key length 13. Types: 0 user, 1 group,
2 project. Value: 64 bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | version = 1 |
| 4 | 4 | flags (zero; reserved) |
| 8 | 8 | `used_bytes` |
| 16 | 8 | `soft_bytes` (0 = unlimited) |
| 24 | 8 | `hard_bytes` (0 = unlimited) |
| 32 | 8 | `used_inodes` |
| 40 | 8 | `soft_inodes` |
| 48 | 8 | `hard_inodes` |
| 56 | 8 | `grace_expiry_ns` i64 (0 = no grace) |

`QuotaType`/`QuotaSubject` map an inode to `(uid)`, `(gid)` or
`(project_id)`. `QuotaStore` is the storage trait; `QuotaTable<N>` is the
fixed-capacity in-memory reference implementation. `charge`, `release` (and
its `free` alias) implement:

* hard limits are checked before any mutation; exactly-at-hard is allowed;
* crossing a byte or inode soft limit starts one absolute grace deadline
  (`now + grace_ns`); `grace_ns == 0` means no grace and denies immediately;
* charges during the grace are allowed; a charge at/after the deadline is
  denied with `QuotaExceeded("soft limit grace expired")`;
* falling back to/below every soft limit clears the deadline;
* usage underflow is an accounting error, not silently clamped.

`charge_inode_all` charges user/group/project classes for one new inode. It can
partially charge if a later class fails; the write layer should preflight or
perform all charges in one transaction with rollback.

**Not wired:** the allocator, `write()`/`fallocate()` reservation, mount
options (`usrquota`/`grpquota`/`prjquota`), project-ID inheritance, and fsck
quota reconciliation. The write/COW agent should call `charge` before
committing a data/metadata reservation and `release` after a durable free.

## 6. Orphan tree

Key `ino u64`, value 8 bytes: `open_count u32, flags u32`. Flag bit 0
`UNLINKED`, bit 1 `PENDING`; `complete()` means open count is zero and cleanup
is pending. This is only a codec; the write layer owns orphan insertion and
cleanup.

## 7. Feature matrix

| Feature | On-disk encoding | Tested behavior | VFS/kernel |
|---|---|---|---|
| mode/uid/gid/nlink/project_id | yes | inode round-trip, layout | **no** |
| atime/mtime/ctime/btime ns | yes | round-trip, relatime helper | **no mount option** |
| immutable/append-only | flags | write/unlink/truncate policy | **no** |
| DAC owner/group/other | mode | 0755/0644, root, groups | **no** |
| directory search/sticky | mode | search/create/unlink/rename | **no** |
| xattr tree + namespaces | `FFX1` record + CRC32C | host + kernel get/list/set/remove, syscalls 188..199 | **yes** |
| access ACL | Linux v2 | encode/decode/evaluate, mode sync | **storage + mode** |
| default ACL | Linux v2 | inheritance on create/mkdir | **storage + create** |
| quotas (bytes/inodes/grace) | 64-byte record | accounting tests | **no allocator hook** |
| project IDs | inode field | quota subject test | **no** |
| orphan tree | 8-byte record | codec only | **no** |
| snapshots/reflink/GC | record/model | see `SNAPSHOTS.md` | **no** |
| compression/encryption/casefold | flags | refused | refused |

## 8. What the kernel/VFS still needs

1. A `Stat`/`Node` ABI that carries mode/uid/gid/nlink/project_id and all four
   nanosecond timestamps; task credentials injected into every operation.
2. Open/read/write/truncate/link/unlink/rename/chmod/chown paths that call the
   `perm` helpers, including the sticky and immutable/append-only rules.
3. ACL loading on open and on mode changes, default ACL application on
   create/mkdir, and atomic ACL+mode commits.
4. xattr syscalls and a namespace policy (at minimum root-only
   `trusted`/`security`, DAC-write `user`).
5. Quota mount options, reservation-before-write, and project-ID inheritance.
6. Optional-tree read support in the kernel mount (or a deliberate read-only
   fallback), plus fsck passes for xattr/ACL/quota/orphan/snapshot trees.
7. Mount options `ro`, `relatime`/`noatime`/`strictatime`, `usrquota`/`grpquota`/
   `prjquota`, and `snapshot=`.
8. The COW/write transaction layer. Until it lands, every feature above is a
   host codec/policy model, not a mounted filesystem claim.
