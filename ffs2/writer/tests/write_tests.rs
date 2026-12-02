//! Host write-path tests: operations, model round-trip, ENOSPC, refcounts,
//! determinism and refcount repair.

use std::collections::BTreeMap;
use std::vec::Vec;

use ffs2_core::checksum::{ChecksumItem, CHECKSUM_BLOCKS};
use ffs2_core::directory::DT_DIR;
use ffs2_core::mem::MemDevice;
use ffs2_fsck::{check_bytes, Options};
use ffs2_mkfs::{build_image, Options as MkfsOptions};
use ffs2_writer::api::OpenOptions;
use ffs2_writer::{checksum_items, AllocPolicy, Model, WriteError, Writer};

const UUID: &str = "00112233-4455-6677-8899-aabbccddeeff";

fn image(size_mb: u64) -> Vec<u8> {
    let mut dev = MemDevice::new(size_mb * 256);
    let opts = MkfsOptions {
        size_mb,
        label: "write".into(),
        uuid: Some(UUID.into()),
    };
    build_image(&mut dev, &opts).unwrap();
    dev.into_bytes()
}

fn check(img: &[u8]) {
    check_bytes(img, "write-test", Options { recover: false })
        .unwrap_or_else(|e| panic!("fsck failed: {e}"));
}

fn open(img: Vec<u8>) -> Writer<MemDevice> {
    Writer::open_on(MemDevice::from_bytes(img), OpenOptions::default()).unwrap()
}

fn finish(w: Writer<MemDevice>) -> Vec<u8> {
    w.into_device().into_bytes()
}

#[test]
fn create_write_truncate_unlink_and_model_roundtrip() {
    let base = image(32);
    let mut w = open(base.clone());
    let ino = w.create("/a", 0o644).unwrap();
    w.write_pattern("/a", 0, 5000, 7).unwrap();
    w.mkdir("/dir").unwrap();
    w.create("/dir/b", 0o600).unwrap();
    w.write_pattern("/dir/b", 10, 200, 3).unwrap();
    w.link("/dir/b", "/dir/c").unwrap();
    w.commit().unwrap();
    let in_memory = w.model().unwrap();
    let disk = Model::from_device(w.device_mut()).unwrap();
    assert_eq!(in_memory, disk);
    let img = finish(w);
    check(&img);
    let disk_model = Model::from_bytes(&img).unwrap();
    assert_eq!(disk_model, in_memory);
    assert!(disk_model.paths.contains_key("/a"));
    assert!(disk_model.paths.contains_key("/dir/b"));
    assert!(disk_model.paths.contains_key("/dir/c"));
    assert_eq!(disk_model.inodes[&ino].size, 5000);

    // Read back exactly and verify the data pattern.
    let mut w = open(img);
    let data = w.read_file("/a").unwrap();
    assert_eq!(data.len(), 5000);
    for (i, b) in data.iter().enumerate() {
        assert_eq!(*b, ((i as u64 * 31 + 7) & 0xff) as u8);
    }
    let b = w.read_file("/dir/b").unwrap();
    assert_eq!(b.len(), 210);
    for i in 0..10 {
        assert_eq!(b[i], 0);
    }
    assert_eq!(&b[10..], &w.read_file("/dir/c").unwrap()[10..]);

    // Truncate to inline, grow sparse, then unlink.
    w.truncate("/a", 50).unwrap();
    w.commit().unwrap();
    let (_, inode) = w.inode("/a").unwrap();
    assert_eq!(inode.inline_len, 50);
    assert_eq!(inode.blocks, 0);
    w.truncate("/a", 100_000).unwrap();
    w.commit().unwrap();
    let (_, inode) = w.inode("/a").unwrap();
    assert_eq!(inode.size, 100_000);
    assert_eq!(inode.blocks, 1, "growing an inline file keeps one data block");
    let data = w.read_file("/a").unwrap();
    assert_eq!(data.len(), 100_000);
    assert!(data[60..].iter().all(|b| *b == 0));
    w.unlink("/a").unwrap();
    w.unlink("/dir/b").unwrap();
    w.unlink("/dir/c").unwrap();
    w.rmdir("/dir").unwrap();
    w.commit().unwrap();
    let img = finish(w);
    check(&img);
    let model = Model::from_bytes(&img).unwrap();
    assert!(!model.paths.contains_key("/a"));
    assert!(!model.paths.contains_key("/dir"));
    assert_eq!(model.paths.len(), 3, "only the mkfs fixture entries remain");
}

#[test]
fn rename_replace_semantics() {
    let base = image(32);
    let mut w = open(base);
    w.create("/src", 0o644).unwrap();
    w.write_pattern("/src", 0, 3000, 7).unwrap();
    w.create("/dst", 0o644).unwrap();
    w.write_pattern("/dst", 0, 4000, 9).unwrap();
    w.mkdir("/empty").unwrap();
    w.mkdir("/nonempty").unwrap();
    w.create("/nonempty/x", 0o644).unwrap();
    w.mkdir("/src_dir").unwrap();
    w.create("/src_dir/y", 0o644).unwrap();
    w.commit().unwrap();

    // Replace a file atomically; the destination inode disappears.
    let (dst_ino, _) = w.inode("/dst").unwrap();
    w.rename("/src", "/dst", true).unwrap();
    w.commit().unwrap();
    let (_, inode) = w.inode("/dst").unwrap();
    assert_eq!(inode.size, 3000);
    assert!(w.inode("/src").is_err());
    assert!(w.state().inodes.get(&dst_ino).is_none());

    // Type mismatches and non-empty directory replacement are rejected.
    assert_eq!(
        w.rename("/dst", "/empty", true).unwrap_err(),
        WriteError::IsDirectory
    );
    assert_eq!(
        w.rename("/src_dir", "/nonempty", true).unwrap_err(),
        WriteError::NotEmpty
    );
    assert_eq!(
        w.rename("/dst", "/empty", false).unwrap_err(),
        WriteError::Exists
    );
    // Moving a directory across parents updates both link counts and parent.
    let root_nlink = w.state().inodes[&1].nlink;
    w.mkdir("/p2").unwrap();
    w.rename("/src_dir", "/p2/moved", true).unwrap();
    w.commit().unwrap();
    let (_moved, inode) = w.inode("/p2/moved").unwrap();
    assert_eq!(inode.parent_ino, {
        let (p2, _) = w.inode("/p2").unwrap();
        p2
    });
    assert_eq!(w.state().inodes[&1].nlink, root_nlink);
    let img = finish(w);
    check(&img);
    let model = Model::from_bytes(&img).unwrap();
    assert!(model.paths.contains_key("/p2/moved/y"));
    assert!(!model.paths.contains_key("/src_dir"));
}

#[test]
fn reflink_shares_and_cow_breaks_sharing() {
    let base = image(32);
    let mut w = open(base);
    w.create("/s", 0o644).unwrap();
    w.write_pattern("/s", 0, 16 * 4096, 7).unwrap();
    w.commit().unwrap();
    let (s_ino, _) = w.inode("/s").unwrap();
    let s_blocks: Vec<u64> = w
        .state()
        .extents_for(s_ino)
        .iter()
        .flat_map(|(_, e)| e.physical..e.physical + e.length as u64)
        .collect();
    w.reflink("/s", "/c").unwrap();
    w.commit().unwrap();
    for b in &s_blocks {
        assert_eq!(w.state().refs.get(b), Some(&2), "block {b} must be shared");
    }
    let img = finish(w);
    check(&img);

    // A partial overwrite must COW only the first block and leave the rest
    // shared with the source.
    let mut w = open(img);
    let before = Model::from_bytes(&w.device_image_for_test()).unwrap();
    w.write_pattern("/c", 0, 4096, 9).unwrap();
    w.commit().unwrap();
    let (c_ino, _) = w.inode("/c").unwrap();
    let c_extents = w.state().extents_for(c_ino);
    let first = c_extents
        .iter()
        .find(|(l, _)| *l == 0)
        .map(|(_, e)| e.physical)
        .unwrap();
    assert!(!s_blocks[..1].contains(&first), "first block must be new");
    let mut shared = 0;
    for b in s_blocks.iter().skip(1) {
        if w.state().refs.get(b) == Some(&2) {
            shared += 1;
        }
    }
    assert_eq!(shared, 15, "untouched blocks stay shared");
    let img = finish(w);
    check(&img);
    let after = Model::from_bytes(&img).unwrap();
    assert_ne!(before, after);
    assert!(after.paths.contains_key("/s") && after.paths.contains_key("/c"));
}

#[test]
fn enospc_is_clean_and_preflighted() {
    let base = image(8);
    let mut w = open(base);
    w.create("/fill", 0o644).unwrap();
    w.commit().unwrap();
    let old_model = Model::from_bytes(&w.device_image_for_test()).unwrap();
    // 7 MiB is more than free minus the metadata reserve on an 8 MiB volume.
    let err = w.write_pattern("/fill", 0, 7 * 1024 * 1024, 7).unwrap_err();
    assert_eq!(err, WriteError::NoSpace);
    // The failed transaction is not committed; the durable image is unchanged
    // (data blocks written into free space are ignored by fsck).
    let img = finish(w);
    check(&img);
    assert_eq!(Model::from_bytes(&img).unwrap(), old_model);

    // Fill to the reserve, then metadata-only operations still work.
    let mut w = open(img);
    w.write_pattern("/fill", 0, 6 * 1024 * 1024, 7).unwrap();
    w.commit().unwrap();
    let free = w.statfs().free_blocks;
    assert!(free > w.statfs().metadata_reserve, "free {free}");
    w.create("/new", 0o644).unwrap();
    w.mkdir("/dir").unwrap();
    w.create("/dir/x", 0o644).unwrap();
    w.rename("/new", "/renamed", true).unwrap();
    // A large data write must fail before accepting data.
    assert_eq!(
        w.write_pattern("/renamed", 0, 4 * 1024 * 1024, 7).unwrap_err(),
        WriteError::NoSpace
    );
    assert_eq!(
        w.fallocate("/renamed", 0, 4 * 1024 * 1024).unwrap_err(),
        WriteError::NoSpace
    );
    // Snapshots are format-reserved, not half-implemented.
    assert!(matches!(
        w.snapshot("s1").unwrap_err(),
        WriteError::Unsupported(_)
    ));
    w.commit().unwrap();
    let img = finish(w);
    check(&img);

    // Freeing space makes the same write succeed.
    let mut w = open(img);
    w.unlink("/fill").unwrap();
    w.commit().unwrap();
    let free_after = w.statfs().free_blocks;
    assert!(free_after > 5 * 1024 * 1024 / 4096);
    w.write_pattern("/renamed", 0, 1024 * 1024, 7).unwrap();
    w.commit().unwrap();
    let img = finish(w);
    check(&img);
    assert_eq!(
        w_after(&img, "/renamed").size,
        1024 * 1024,
        "write after free"
    );
}

fn w_after(img: &[u8], path: &str) -> ffs2_core::inode::Inode {
    let w = open(img.to_vec());
    w.inode(path).unwrap().1
}

#[test]
fn deterministic_writes_are_byte_identical() {
    let base = image(16);
    let script = |w: &mut Writer<MemDevice>| {
        w.mkdir("/d").unwrap();
        for i in 0..20 {
            let p = format!("/d/f{i}");
            w.create(&p, 0o644).unwrap();
            w.write_pattern(&p, i * 37, 500 + i * 11, i as u8).unwrap();
        }
        w.reflink("/d/f3", "/d/copy").unwrap();
        w.rename("/d/f7", "/d/f7r", true).unwrap();
        w.unlink("/d/f11").unwrap();
        w.truncate("/d/f13", 10).unwrap();
        w.commit().unwrap();
    };
    let mut a = open(base.clone());
    script(&mut a);
    let a = finish(a);
    let mut b = open(base);
    script(&mut b);
    let b = finish(b);
    assert_eq!(a, b, "identical command sequences must produce identical bytes");
    check(&a);
}

#[test]
fn allocation_policies_and_free_coalescing() {
    // The free-tree map is unit-tested in the library; this checks the writer
    // accepts both policies and stays clean.
    for policy in [AllocPolicy::BestFit, AllocPolicy::FirstFit] {
        let base = image(16);
        let mut w = Writer::open_on(
            MemDevice::from_bytes(base),
            OpenOptions {
                repair_ring: false,
                policy,
            },
        )
        .unwrap();
        for i in 0..30 {
            let p = format!("/f{i}");
            w.create(&p, 0o644).unwrap();
            w.write_pattern(&p, 0, 4096, i as u8).unwrap();
        }
        w.commit().unwrap();
        for i in (0..30).step_by(2) {
            w.unlink(&format!("/f{i}")).unwrap();
        }
        w.commit().unwrap();
        for i in 0..15 {
            let p = format!("/g{i}");
            w.create(&p, 0o644).unwrap();
            w.write_pattern(&p, 0, 4096, i as u8).unwrap();
        }
        w.commit().unwrap();
        let img = finish(w);
        check(&img);
        let model = Model::from_bytes(&img).unwrap();
        for i in 0..15 {
            assert!(model.paths.contains_key(&format!("/g{i}")));
        }
        // Free ranges must be coalesced and not cross groups.
        for ((s, l), next) in model.free.iter().zip(model.free.iter().skip(1)) {
            assert!(s + l <= next.0);
        }
    }
}

#[test]
fn directory_listing_and_types() {
    let base = image(16);
    let mut w = open(base);
    w.mkdir("/a").unwrap();
    w.mkdir("/a/b").unwrap();
    w.create("/a/b/file", 0o644).unwrap();
    w.commit().unwrap();
    let rows = w.list_dir("/a").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "b");
    assert_eq!(rows[0].2, DT_DIR);
    let rows = w.list_dir("/a/b").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "file");
    let img = finish(w);
    check(&img);
}

// A small helper only available in tests; the production State is immutable
// from the API, which is deliberate.
trait TestDeviceImage {
    fn device_image_for_test(&mut self) -> Vec<u8>;
}

impl TestDeviceImage for Writer<MemDevice> {
    fn device_image_for_test(&mut self) -> Vec<u8> {
        self.device_mut().as_bytes().to_vec()
    }
}

#[test]
fn truncate_preserves_prefix_and_extent_bounds() {
    let base = image(32);
    let mut w = open(base);
    w.create("/t", 0o644).unwrap();
    w.write_pattern("/t", 0, 20000, 7).unwrap();
    w.commit().unwrap();

    // Shrink to a non-inline, non-block-aligned size. The extent covering the
    // first two blocks must be split/freed at block 2, and the prefix kept.
    w.truncate("/t", 5000).unwrap();
    w.commit().unwrap();
    let (_, inode) = w.inode("/t").unwrap();
    assert_eq!(inode.size, 5000);
    assert_eq!(inode.blocks, 2, "tail blocks must be freed");
    let data = w.read_file("/t").unwrap();
    assert_eq!(data.len(), 5000);
    for (i, b) in data.iter().enumerate() {
        assert_eq!(*b, ((i as u64 * 31 + 7) & 0xff) as u8, "prefix byte {i}");
    }
    let img = finish(w);
    check(&img);

    // Shrink into the inline range, then to zero.
    let mut w = open(img);
    w.truncate("/t", 50).unwrap();
    w.commit().unwrap();
    let (_, inode) = w.inode("/t").unwrap();
    assert_eq!(inode.inline_len, 50);
    assert_eq!(inode.blocks, 0);
    let data = w.read_file("/t").unwrap();
    assert_eq!(data.len(), 50);
    for (i, b) in data.iter().enumerate() {
        assert_eq!(*b, ((i as u64 * 31 + 7) & 0xff) as u8);
    }
    w.truncate("/t", 0).unwrap();
    w.commit().unwrap();
    assert!(w.read_file("/t").unwrap().is_empty());
    let img = finish(w);
    check(&img);
}

#[test]
fn fallocate_on_inline_file_converts_before_adding_extents() {
    let base = image(32);
    let mut w = open(base);
    w.create("/i", 0o644).unwrap();
    w.write_pattern("/i", 0, 50, 7).unwrap();
    w.commit().unwrap();
    assert_eq!(w.inode("/i").unwrap().1.inline_len, 50);

    w.fallocate("/i", 0, 8192).unwrap();
    w.commit().unwrap();
    let (ino, inode) = w.inode("/i").unwrap();
    assert_eq!(inode.inline_len, 0);
    assert_eq!(inode.size, 8192);
    assert_eq!(inode.blocks, 2);
    let extents = w.state().extents_for(ino);
    assert_eq!(extents.len(), 2, "written inline block + unwritten hole");
    assert_eq!(extents[0].1.flags & ffs2_core::extent::EXTENT_UNWRITTEN, 0);
    assert_ne!(extents[1].1.flags & ffs2_core::extent::EXTENT_UNWRITTEN, 0);
    let data = w.read_file("/i").unwrap();
    assert_eq!(data.len(), 8192);
    for (i, b) in data.iter().take(50).enumerate() {
        assert_eq!(*b, ((i as u64 * 31 + 7) & 0xff) as u8);
    }
    assert!(data[50..].iter().all(|b| *b == 0));
    let img = finish(w);
    check(&img);

    // Writing the unwritten block turns it into written data.
    let mut w = open(img);
    w.write_pattern("/i", 4096, 100, 9).unwrap();
    w.commit().unwrap();
    let data = w.read_file("/i").unwrap();
    for (i, b) in data[4096..4196].iter().enumerate() {
        assert_eq!(*b, (((4096 + i) as u64 * 31 + 9) & 0xff) as u8);
    }
    let img = finish(w);
    check(&img);
}

#[test]
fn removing_every_entry_leaves_empty_trees_clean() {
    let base = image(32);
    let mut w = open(base);
    w.unlink("/hello.txt").unwrap();
    w.unlink("/data.bin").unwrap();
    w.rmdir("/sub").unwrap();
    w.commit().unwrap();
    let img = finish(w);
    check(&img);
    let model = Model::from_bytes(&img).unwrap();
    assert!(model.paths.is_empty(), "root is the only remaining inode");
    assert_eq!(model.inodes.len(), 1);
    assert_eq!(model.inodes[&1].nlink, 2);
    assert!(model.extents.is_empty());
    let mut w = open(img);
    let rows = w.list_dir("/").unwrap();
    assert!(rows.is_empty());
    // The root directory can still create a new entry after the tree was
    // reduced to an empty leaf.
    w.create("/after", 0o644).unwrap();
    w.write_pattern("/after", 0, 5000, 7).unwrap();
    w.commit().unwrap();
    let img = finish(w);
    check(&img);
}

#[test]
fn rename_directory_into_itself_is_rejected() {
    let base = image(16);
    let mut w = open(base);
    w.mkdir("/d").unwrap();
    w.mkdir("/d/e").unwrap();
    w.commit().unwrap();
    assert_eq!(
        w.rename("/d", "/d/e/inside", true).unwrap_err(),
        WriteError::Invalid("cannot move a directory into itself")
    );
    let img = finish(w);
    check(&img);
}

#[test]
fn hardlink_parent_ino_stays_valid_after_unlink() {
    let base = image(16);
    let mut w = open(base);
    w.mkdir("/a").unwrap();
    w.mkdir("/b").unwrap();
    w.create("/a/f", 0o644).unwrap();
    w.write_pattern("/a/f", 0, 2000, 7).unwrap();
    w.link("/a/f", "/b/g").unwrap();
    w.commit().unwrap();
    let (ino, _) = w.inode("/a/f").unwrap();
    w.unlink("/a/f").unwrap();
    w.commit().unwrap();
    let (ino2, inode) = w.inode("/b/g").unwrap();
    assert_eq!(ino, ino2);
    assert_eq!(inode.nlink, 1);
    let b = w.inode("/b").unwrap().0;
    assert_eq!(inode.parent_ino, b);
    let img = finish(w);
    check(&img);
}

#[test]
fn xattr_storage_flags_acl_mode_and_unlink_cleanup() {
    let base = image(32);
    let mut w = open(base);
    w.create("/f", 0o644).unwrap();
    w.mkdir("/d").unwrap();
    w.commit().unwrap();

    w.setxattr("/f", "user.note", b"hello", 0).unwrap();
    assert_eq!(w.getxattr("/f", "user.note").unwrap().unwrap(), b"hello");
    let rows = w.listxattr("/f").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "user.note");

    // XATTR_CREATE/REPLACE semantics.
    assert_eq!(
        w.setxattr("/f", "user.note", b"x", ffs2_writer::ops::XATTR_CREATE)
            .unwrap_err(),
        WriteError::Exists
    );
    assert_eq!(
        w.setxattr("/f", "user.missing", b"x", ffs2_writer::ops::XATTR_REPLACE)
            .unwrap_err(),
        WriteError::NotFound
    );
    w.setxattr(
        "/f",
        "user.note",
        b"HELLO",
        ffs2_writer::ops::XATTR_REPLACE,
    )
    .unwrap();
    w.commit().unwrap();
    let img = finish(w);
    check(&img);

    // Reload from disk: the record CRC and tree root survived.
    let mut w = open(img);
    assert_eq!(w.getxattr("/f", "user.note").unwrap().unwrap(), b"HELLO");

    // An access ACL updates the mode permission class in the same commit.
    let acl = ffs2_core::acl::PosixAcl::from_entries(&[
        ffs2_core::acl::AclEntry::user_obj(6),
        ffs2_core::acl::AclEntry::group_obj(4),
        ffs2_core::acl::AclEntry::other(0),
    ])
    .unwrap();
    let mut encoded = [0u8; ffs2_core::acl::ACL_XATTR_MAX_SIZE];
    let n = acl.encode(&mut encoded).unwrap();
    w.setxattr("/f", "system.posix_acl_access", &encoded[..n], 0)
        .unwrap();
    w.commit().unwrap();
    let (_, inode) = w.inode("/f").unwrap();
    assert_eq!(inode.mode & 0o777, 0o640);
    let img = finish(w);
    check(&img);

    // A default ACL is legal only on a directory.
    let mut w = open(img);
    assert_eq!(
        w.setxattr("/f", "system.posix_acl_default", &encoded[..n], 0)
            .unwrap_err(),
        WriteError::Invalid("default ACL requires a directory")
    );
    w.setxattr("/d", "system.posix_acl_default", &encoded[..n], 0)
        .unwrap();
    // Unlinking the file drops its xattrs and mode/ACL records together.
    w.unlink("/f").unwrap();
    w.commit().unwrap();
    let img = finish(w);
    check(&img);
    let w = open(img);
    assert!(w.getxattr("/f", "user.note").is_err());
    assert_eq!(w.listxattr("/d").unwrap().len(), 1);
}

#[test]
fn xattr_value_corruption_and_missing_namespace_feature_are_rejected() {
    let base = image(32);
    let mut w = open(base);
    w.create("/f", 0o644).unwrap();
    w.setxattr("/f", "user.note", b"payload", 0).unwrap();
    w.commit().unwrap();
    let mut img = finish(w);
    check(&img);

    // Flip one value byte in the xattr leaf. Its inner value CRC must fail
    // fsck even if the surrounding B-tree node CRC is repaired by a fuzzer;
    // here the node CRC also fails, which is the strict first line of defense.
    let mut found = None;
    for lba in 8..(img.len() / 4096) as u64 {
        let off = lba as usize * 4096;
        if img[off..off + 4] == *b"FFT2" && img[off + 4] == ffs2_core::key::TREE_XATTR {
            found = Some(off);
            break;
        }
    }
    let off = found.expect("xattr tree node not found");
    let value_off = off
        + img[off..off + 4096]
            .windows(b"payload".len())
            .position(|w| w == b"payload")
            .expect("xattr payload not found in leaf");
    img[value_off] ^= 0x01;
    assert!(check_bytes(&img, "xattr-corrupt", Options { recover: false }).is_err());

    // A truncated image must be refused (the backup ring is gone).
    let mut img2 = img;
    let len = img2.len();
    img2.truncate(len - 4096);
    assert!(check_bytes(&img2, "xattr-truncated", Options { recover: false }).is_err());
}

#[test]
fn sparse_write_far_above_an_inline_prefix() {
    // Preflight must count the write range, not every block between zero and
    // the offset. A 50-byte inline file plus a 10-byte write at 8 MiB needs
    // two blocks, not 2049.
    let base = image(32);
    let mut w = open(base);
    w.create("/s", 0o644).unwrap();
    w.write_pattern("/s", 0, 50, 7).unwrap();
    w.commit().unwrap();
    w.write_pattern("/s", 8 * 1024 * 1024, 10, 3).unwrap();
    w.commit().unwrap();
    let (ino, inode) = w.inode("/s").unwrap();
    assert_eq!(inode.size, 8 * 1024 * 1024 + 10);
    assert_eq!(inode.blocks, 2, "inline block + one sparse write block");
    let extents = w.state().extents_for(ino);
    assert_eq!(extents.len(), 2);
    let data = w.read_file("/s").unwrap();
    assert_eq!(data.len(), inode.size as usize);
    for (i, b) in data[..50].iter().enumerate() {
        assert_eq!(*b, ((i as u64 * 31 + 7) & 0xff) as u8);
    }
    assert!(data[50..8 * 1024 * 1024].iter().all(|b| *b == 0));
    for (i, b) in data[8 * 1024 * 1024..].iter().enumerate() {
        assert_eq!(*b, (((8 * 1024 * 1024 + i) as u64 * 31 + 3) & 0xff) as u8);
    }
    let img = finish(w);
    check(&img);
}

#[test]
fn checksum_windows_at_the_backup_reserve_never_overlap() {
    // Regression for the 245 MiB package read.  A dense run ending at the
    // last data block, with a length that leaves a partial final window, used
    // to pin the final window to `backup_start - 16`.  That overlapped the
    // preceding window by one block; when a later commit shifted the dense
    // chain left, the preceding window's end moved left and the shared
    // boundary block lost its only checksum entry.  The guest then reported
    // `read: -1` at the package offset mapped to that block.
    let backup_start = 2048u64 - 256;
    for (keys, last_start, last_bitmap) in [
        (63u64, backup_start - 15, 0x7fffu16),
        (64u64, backup_start - 16, 0xffffu16),
    ] {
        let mut map = BTreeMap::new();
        for b in backup_start - keys..backup_start {
            map.insert(b, (b as u32).wrapping_mul(0x9e37_79b9));
        }
        let items = checksum_items(&map, backup_start).unwrap();
        let mut seen = BTreeMap::new();
        let mut previous_end = 0u64;
        for (key, value) in &items {
            let item = ChecksumItem::decode(key, value).unwrap();
            assert!(item.physical >= 8 && item.physical < backup_start);
            assert_eq!(
                item.bitmap & 1,
                1,
                "window {} does not start at its lowest set bit",
                item.physical
            );
            assert!(
                item.physical >= previous_end,
                "window {} overlaps previous end {previous_end}",
                item.physical
            );
            previous_end = item.physical + CHECKSUM_BLOCKS as u64;
            for i in 0..CHECKSUM_BLOCKS {
                if item.bitmap & (1 << i) != 0 {
                    let block = item.physical + i as u64;
                    assert!(
                        block < backup_start,
                        "tail bit names reserve block {block}"
                    );
                    assert!(
                        seen.insert(block, ()).is_none(),
                        "block {block} has more than one checksum entry"
                    );
                }
            }
        }
        for b in map.keys() {
            assert!(seen.contains_key(b), "block {b} has no checksum entry");
        }
        let (last_key, last_value) = items.last().unwrap();
        let last = ChecksumItem::decode(last_key, last_value).unwrap();
        assert_eq!(last.physical, last_start);
        assert_eq!(last.bitmap, last_bitmap);
        assert!(last.physical < backup_start);
        assert!(last.physical + CHECKSUM_BLOCKS as u64 >= backup_start);
        if keys == 63 {
            assert!(last.physical + CHECKSUM_BLOCKS as u64 > backup_start);
        }
    }
}
