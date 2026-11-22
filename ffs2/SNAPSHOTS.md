# FerrumFS2 snapshots, reflink and generation-pinned GC

**Status: kernel M2 persistent snapshot slice implemented.**  The kernel can
create, list and delete snapshot records in tree 8 and mount one named record
read-only (`mount ffs2 ata1s@name /mnt/snap ro`).  Blocks reachable from any
live snapshot record (including records embedded in an older captured
snapshot tree) stay allocated at refcount 1, so live COW never reuses old file
or directory data.  Deletion removes the record and mark-and-sweeps blocks no
remaining snapshot graph needs in one crash-consistent transaction.

The host `ffs2/core` still provides the record/catalog/view/refcount models and
the `ffs2-read --snapshot NAME cat` view; `fsck.ffs2 --check` validates snapshot
records, captured roots, pinned tree/data blocks, checksums and refcounts.  The
host **writer** refuses a snapshot volume explicitly rather than dropping tree
8, so host write-back is only available after the last snapshot is deleted.

Not implemented: rollback, writable snapshots/clones, reflink through the
kernel, parent chains (`parent` is always 0), the resumable `DELETING` state,
per-block born-generation reclamation, snapshot creation in host tools, and
host write-back of a snapshot volume.  Pinning is conservative: every block
reachable from a captured tree is retained, not only blocks born at or before
the snapshot generation.

`FORMAT.md` defines the 320-byte tree-8 record.  A snapshot record is persisted
only by the kernel COW commit (or by host tests that call the codec); the
section below is the format/model contract shared by both.

## 1. Snapshot record

Tree 8 key: `snapshot_id u64` (nonzero), key length 12. Value: exactly 320
bytes, seeded CRC32C in the last four bytes:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | `id` (nonzero) |
| 8 | 8 | `parent` (0 = none) |
| 16 | 8 | `generation` (nonzero, commit generation) |
| 24 | 8 | `root_ino` (the inode exposed as the snapshot root) |
| 32 | 4 | `flags` (bit 0 read-only) |
| 36 | 2 | `label_len` (0..=64) |
| 38 | 1 | `state` (0 live, 1 deleting, 2 deleted) |
| 39 | 1 | `delete_tree` (1..=11 while deleting, else 0) |
| 40 | 8 | `delete_cursor` (opaque scan position) |
| 48 | 8 | reserved, zero |
| 56 | 64 | `label` UTF-8, NUL-padded |
| 120 | 192 | 12 root slots, each `{root u64, generation u64}` |
| 312 | 4 | reserved, zero |
| 316 | 4 | seeded CRC32C with this field zeroed |

Root slots: slot 0 is reserved/zero; slots 1..10 are the normal trees; slot 11
is the snapshot's own root tree. Slots 1,2,3,5,6,7 and 11 are required; slots
4,8,9,10 may be zero when the snapshot has no xattr/snapshot/orphan/quota tree.
A present root must have a nonzero block and generation, and its generation
must not exceed the snapshot's generation. Labels are UTF-8 without NUL and at
most 64 bytes.

`SnapshotRecord::capture` is the O(1) creation primitive: it copies the root
descriptors and label. It does not walk inodes, extents or directory entries
and does not increment any per-block refcount.

## 2. Catalog and ordering

`SnapshotCatalog<N>` is the fixed-capacity reference catalog:

* ids are unique; `list_ids` returns ascending numeric order (matching the
  B-tree key order);
* a parent must already exist; the child generation must not be older than the
  parent; a self-parent is rejected; a parent chain is walked to detect a
  cycle;
* `get`, `get_mut`, `remove`, `iter`, `len` are the accessors;
* a full catalog returns `NoSpace` without evicting.

`snapshot::list_records(dev, sb, root, callback)` iterates a real
snapshot-tree node, decodes each 320-byte value, verifies the key id matches the
record id, and reports a corrupt record instead of guessing.

## 3. O(1) creation sequence

The intended COW transaction is:

1. Read the live root tree (or the in-memory `MetadataRoots`).
2. Allocate a fresh nonzero snapshot id and choose the new commit generation.
3. Build `SnapshotRoots` from the live entries, including slot 11 from
   `superblock.root_tree`.
4. `SnapshotRecord::capture(id, parent, generation, root_ino, label, roots)`.
5. Insert the encoded record into the COW snapshot tree in the same
   transaction that publishes the new superblock generation.
6. Do not modify existing data/metadata refcounts.

Creation cost is independent of file count. The write layer may choose to
increment metadata refcounts later as an optimization, but the model here uses
generation pinning for snapshots and reserves refcount increments for reflink.

## 4. Read-only view

`SnapshotView::open(dev, superblock, record)` accepts only a live (state 0)
record. It:

* rejects a record newer than the selected superblock generation;
* bounds-checks every captured root block;
* parses the root node with the volume checksum seed and the expected tree id;
* requires node generation equal to the captured generation and owner 0 or the
  snapshot id;
* requires the six data/directory/free/checksum/refcount/inode roots and the
  snapshot root tree;
* loads levels from the root node headers (no walk), so open is O(trees).

The view exposes `get_inode`, `lookup`, `readdir_from`, `xattr_get`,
`xattr_iter`, `quota_get`, `orphan_get` and `tree_root`; it has **no write
API**. A deleting record is not
mountable, because its blocks may be freed. A live record is read-only by
default (`SNAPSHOT_FLAG_READ_ONLY`); writable snapshot mounts/clones are not
implemented.

## 5. Reflink and refcount sharing

`RefcountMap<N>` models the persistent refcount tree operations the COW layer
must perform:

* a newly allocated extent gets refcount 1;
* `share_range` (reflink) increments every block in a range, splitting
  partially covered ranges at both boundaries;
* `unshare_range` decrements, drops blocks that reach zero, and reports
  `blocks_freed`/`blocks_retained`;
* adjacent ranges with equal counts coalesce; overlapping inserts are
  rejected; underflow is an error with no partial mutation;
* `cow_replace` inserts the replacement extent at refcount 1 and decrements the
  old extent atomically in the model.

Reflink cost is O(number of extents touched), not O(file size). Snapshot
creation does **not** use this map; snapshots pin by generation.

## 6. Generation-pinned GC

`SnapshotPin { snapshot_id, generation, state }` represents a live or deleting
snapshot. A block born at or before the snapshot generation may still be
referenced by it. `GcCandidate` is a block range found in the GC tree that is
no longer reachable from the live roots; it carries `born_generation`,
`refcount` and a `reachable_from_live` safety bit.

`gc::classify` returns:

| Verdict | Meaning |
|---|---|
| `Free` | unreachable, refcount <= 1, older than `oldest_live_gen`, no pin |
| `KeepLive` | still reachable from the live tree |
| `KeepShared` | refcount > 1 (reflink/shared) |
| `KeepPinned` | a live or deleting snapshot pins this generation |
| `KeepGeneration` | born at/after `oldest_live_gen` |
| `KeepUnknownAge` | `born_generation == 0`; conservative |

`GcPlan<N>::plan(candidates, policy, pins)` coalesces the `Free` ranges and
counts why the rest were kept. The write layer must free a range only after the
freeing transaction is durable and the refcount is zero, and must never free a
range reachable from any live or snapshot root. `oldest_live_gen` is the
conservative floor: blocks younger than it may still be referenced by retained
generations.

## 7. Resumable delete

`SnapshotRecord` has an explicit state machine:

```
LIVE --start_delete--> DELETING --advance_delete(tree, cursor)*--> --finish_delete--> DELETED
```

`start_delete` selects the first present tree and resets the cursor.
`advance_delete` allows the same tree with a nondecreasing cursor or a later
present tree; backwards movement is rejected. `finish_delete` clears the
cursor and marks the record deleted. The record remains until the caller
removes it from the snapshot tree in a COW transaction. A resumable sweep can
restart from `(delete_tree, delete_cursor)` after a crash. A deleting snapshot
still pins blocks until the sweep completes.

Rollback is not implemented. A future rollback would swap the live root set
with a snapshot root set and mark the old tree for this same resumable delete.

## 7.1 Kernel M2 implementation

`kernel/src/ffs2_rw/snapshot.rs` implements the persistent subset:

* `snapshot_create(dev, label)` captures the live root descriptors, assigns
  `max(id)+1`, uses the next commit generation and inserts the encoded record
  into the path-copied snapshot tree.  It then walks the captured graph with
  `snapshot::collect_pins` and unions the resulting node/data blocks into
  `Writer::pinned`.
* `snapshot_delete(dev, label)` removes the record, recomputes pins from the
  remaining records (transitively, so an older captured snapshot tree still
  pins a deleted record's blocks), and sweeps every allocated block outside
  `live roots + remaining pins` into `pending_free`.  Record removal and
  reclamation publish in the same superblock generation.
* `Writer::free_meta` / `free_data_block` leave pinned blocks allocated at
  refcount 1.  Writable-mount validation accepts
  `refcount == live tree blocks + live extents + pinned blocks` and
  `checksum == live written data + pinned written data`.
* When the last record is deleted, commit removes tree 8 from the root tree and
  frees its nodes; no empty snapshot tree is left behind.
* Snapshot read-only mounts are separate VFS mount entries with a label and no
  writer.  Mutations return EROFS; deletion while mounted returns EBUSY.
* Crash tests cover create/delete/live-write at commit stages 3 and 5 and a torn
  stage-4 primary/backup pair recovered with `fsck --recover`.

The pin walk is O(reachable metadata + extents), not O(1); creation is O(1)
only in the record-capture model.  That is the deliberate M2 trade-off.

## 8. Limitations and non-claims

* No rollback, writable snapshot mount, `snapshot=` syscall, clone or reflink
  ioctl.  The kernel `@name` mount syntax is a shell/VFS mount option.
* Snapshot creation/deletion is implemented in the kernel only; host `mkfs`/
  `ffs2-write` cannot create records and the host writer refuses snapshot
  volumes.  Host tools can list and read them.
* Deletion is one mark-and-sweep transaction, not the resumable `DELETING`
  cursor state.  A crash before publication keeps the old record and pins; a
  crash after publication has both the removal and the freed blocks.
* `SnapshotView` is a read-only view; the kernel snapshot mount uses captured
  roots directly and has no page cache.
* The pin walk checks node range, owner, generation and CRC, and walks captured
  extent trees; it does not re-run every fsck key-order/type invariant over
  each captured tree.
* Reflink is a host model, not a kernel ioctl.
* Crash consistency is covered by the M2 stage 3/4/5 matrix for create, delete
  and a live write; it is not a proof for arbitrary hardware failure.

## 9. Interfaces for the write/COW agent

* Key/value constructors: `key::make_snapshot_key`,
  `snapshot::SnapshotRecord::{capture,encode,decode,validate}`,
  `SnapshotRoots::{get,set,root_tree}`.
* Read-only loader: `metadata::MetadataRoots::{load,snapshot_roots}` and
  `metadata::MetadataView::{snapshot_list,snapshot_get,snapshot_view}`.
* Commit shape: capture roots, encode the record, insert into the COW snapshot
  tree, update the root tree/superblock generation, then publish; no data walk.
* Delete shape: `start_delete`, persist the record, advance the cursor per
  scanned tree, `finish_delete`, then remove the record and free only
  `GcPlan` ranges after the durable commit.
* Refcount hooks: `RefcountMap::{insert,share_range,unshare_range,cow_replace}`
  mirror the operations the real tree needs; the caller owns block allocation
  and the COW transaction.
* Quota hooks (for reflink/snapshot space accounting) are in `quota::charge`/
  `release`; quota is charged by the allocation, not by snapshot capture.

## 10. Tests

`ffs2/core/tests/metadata_tests.rs` covers:

* snapshot record 320-byte layout, CRC, reserved bytes, labels, required roots
  and generation checks;
* catalog parent/generation/duplicate/capacity rules, sorted listing and the
  resumable delete state machine;
* refcount insert/split/merge/coalesce, reflink share, COW replacement,
  underflow and overlap rejection;
* generation-pinned GC verdicts and free-plan coalescing, including deleting
  snapshots still pinning;
* a read-only in-memory image with live snapshot/xattr/quota/refcount trees,
  `MetadataView` listing and `SnapshotView` lookup/readdir/xattr/quota/orphan,
  asserting the read-only block wrapper observed **zero writes**.
