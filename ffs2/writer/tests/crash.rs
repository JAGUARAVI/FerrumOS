//! Deterministic crash consistency tests.
//!
//! Each scenario runs one transaction through `CrashBlockDevice`, records the
//! write/flush trace, and replays every durable flush prefix plus every write
//! prefix inside an epoch (512-byte-atomic and 4 KiB-torn) and seeded random
//! prefixes. Every replayed image must:
//!   * pass `fsck --recover` (selected generation fully clean),
//!   * match the old or the new reference model exactly (paths, inodes,
//!     extents, free set, refcounts, checksums),
//!   * become fully strict-clean after the explicit ring repair, and
//!   * still match the same old-or-new model after repair.

use std::vec::Vec;

use ffs2_core::mem::MemDevice;
use ffs2_crashdev::{enumerate_points, replay, CrashBlockDevice, CrashConfig, Trace};
use ffs2_fsck::{check_bytes, Options};
use ffs2_mkfs::{build_image, Options as MkfsOptions};
use ffs2_writer::api::OpenOptions;
use ffs2_writer::{Model, WResult, Writer};

const SIZE_MB: u64 = 8;
const UUID: &str = "00112233-4455-6677-8899-aabbccddeeff";

fn mkfs_image() -> Vec<u8> {
    let mut dev = MemDevice::new(SIZE_MB * 256);
    let opts = MkfsOptions {
        size_mb: SIZE_MB,
        label: "crash".into(),
        uuid: Some(UUID.into()),
    };
    build_image(&mut dev, &opts).unwrap();
    dev.into_bytes()
}

fn setup<S>(base: &[u8], f: S) -> Vec<u8>
where
    S: FnOnce(&mut Writer<MemDevice>) -> WResult<()>,
{
    let dev = MemDevice::from_bytes(base.to_vec());
    let mut w = Writer::open_on(dev, OpenOptions::default()).unwrap();
    f(&mut w).unwrap();
    w.commit().unwrap();
    w.into_device().into_bytes()
}

fn run_txn<T>(base: &[u8], cfg: CrashConfig, f: T) -> (Trace, Vec<u8>)
where
    T: FnOnce(&mut Writer<CrashBlockDevice>) -> WResult<()>,
{
    let dev = CrashBlockDevice::new(base.to_vec(), cfg);
    let mut w = Writer::open_on(dev, OpenOptions::default()).unwrap();
    f(&mut w).unwrap();
    w.commit().unwrap();
    let dev = w.into_device();
    let trace = dev.trace();
    assert_eq!(trace.base, base);
    (trace, dev.durable_image().to_vec())
}


#[test]
fn crash_replay_single_ops() {
    let base = mkfs_image();

    // create + write (inline -> data block)
    check_scenario(
        "create_write",
        |_w| Ok(()),
        |w| {
            w.create("/a", 0o644)?;
            w.write_pattern("/a", 0, 5000, 7)?;
            Ok(())
        },
        &base,
        11,
    );

    // overwrite an existing multi-block file (data COW)
    let pre = setup(&base, |w| {
        w.create("/f", 0o644)?;
        w.write_pattern("/f", 0, 8192, 7)
    });
    check_scenario(
        "overwrite",
        |_w| Ok(()),
        |w| w.write_pattern("/f", 0, 4096, 9),
        &pre,
        12,
    );

    // truncate to inline and grow back
    let pre = setup(&base, |w| {
        w.create("/t", 0o644)?;
        w.write_pattern("/t", 0, 20000, 7)
    });
    check_scenario(
        "truncate_shrink",
        |_w| Ok(()),
        |w| w.truncate("/t", 100),
        &pre,
        13,
    );
    check_scenario(
        "truncate_grow",
        |_w| Ok(()),
        |w| w.truncate("/t", 40000),
        &pre,
        14,
    );

    // unlink (frees data + inode)
    let pre = setup(&base, |w| {
        w.create("/u", 0o644)?;
        w.write_pattern("/u", 0, 12000, 7)?;
        w.create("/keep", 0o644)?;
        w.write_pattern("/keep", 0, 2000, 3)
    });
    check_scenario("unlink", |_w| Ok(()), |w| w.unlink("/u"), &pre, 15);

    // mkdir + rmdir in one transaction
    let pre = setup(&base, |w| {
        w.mkdir("/old")?;
        w.mkdir("/old/child")?;
        Ok(())
    });
    check_scenario(
        "rmdir_mkdir",
        |_w| Ok(()),
        |w| {
            w.rmdir("/old/child")?;
            w.rmdir("/old")?;
            w.mkdir("/new")?;
            Ok(())
        },
        &pre,
        16,
    );

    // rename-replace over a regular file
    let pre = setup(&base, |w| {
        w.create("/src", 0o644)?;
        w.write_pattern("/src", 0, 3000, 7)?;
        w.create("/dst", 0o644)?;
        w.write_pattern("/dst", 0, 4000, 9)
    });
    check_scenario(
        "rename_replace",
        |_w| Ok(()),
        |w| w.rename("/src", "/dst", true),
        &pre,
        17,
    );

    // reflink then COW one block
    let pre = setup(&base, |w| {
        w.create("/s", 0o644)?;
        w.write_pattern("/s", 0, 8192, 7)
    });
    check_scenario(
        "reflink_cow",
        |_w| Ok(()),
        |w| {
            w.reflink("/s", "/c")?;
            w.write_pattern("/c", 0, 4096, 9)?;
            Ok(())
        },
        &pre,
        18,
    );

    // Quota record creation + removal: the first quota builds tree 10, and
    // removing the last record frees it.  Both must be old-or-new across a
    // crash, and a torn quota tree must never leave a mountable half-state.
    check_scenario(
        "quota_create",
        |_w| Ok(()),
        |w| {
            let st = w.state_mut();
            st.quota_set(
                ffs2_core::quota::QuotaSubject::user(1000),
                1 << 20,
                4 << 20,
                128,
                512,
            )?;
            Ok(())
        },
        &base,
        20,
    );
    let pre = setup(&base, |w| {
        let st = w.state_mut();
        st.quota_set(
            ffs2_core::quota::QuotaSubject::user(1000),
            1 << 20,
            4 << 20,
            128,
            512,
        )?;
        Ok(())
    });
    check_scenario(
        "quota_remove",
        |_w| Ok(()),
        |w| {
            w.state_mut()
                .quota_remove(ffs2_core::quota::QuotaSubject::user(1000));
            Ok(())
        },
        &pre,
        21,
    );

    // fallocate: preallocate unwritten extents, then punch a hole.  The
    // commit's free/refcount/checksum accounting must stay exact across a
    // crash at every point.
    let pre = setup(&base, |w| {
        w.create("/pre", 0o644)?;
        w.write_pattern("/pre", 0, 4096, 7)?;
        w.fallocate("/pre", 4096, 16384)
    });
    check_scenario(
        "fallocate_grow",
        |_w| Ok(()),
        |w| w.fallocate("/pre", 0, 8192),
        &pre,
        22,
    );
    check_scenario(
        "punch_hole",
        |_w| Ok(()),
        |w| w.punch_hole("/pre", 4096, 4096),
        &pre,
        23,
    );

    // deterministic batch: 8 creates + writes in one transaction
    check_scenario(
        "batch",
        |_w| Ok(()),
        |w| {
            for i in 0..8 {
                let p = format!("/b{i}");
                w.create(&p, 0o644)?;
                w.write_pattern(&p, 0, 1000 + i * 17, (i * 13) as u8)?;
            }
            Ok(())
        },
        &base,
        19,
    );
}

fn check_scenario<S, T>(name: &str, setup_fn: S, txn: T, base_in: &[u8], seed: u64)
where
    S: FnOnce(&mut Writer<MemDevice>) -> WResult<()>,
    T: FnOnce(&mut Writer<CrashBlockDevice>) -> WResult<()>,
{
    check_scenario_cfg(name, setup_fn, txn, base_in, seed, CrashConfig::default());
}

fn check_scenario_cfg<S, T>(
    name: &str,
    setup_fn: S,
    txn: T,
    base_in: &[u8],
    seed: u64,
    cfg: CrashConfig,
) where
    S: FnOnce(&mut Writer<MemDevice>) -> WResult<()>,
    T: FnOnce(&mut Writer<CrashBlockDevice>) -> WResult<()>,
{
    let base = setup(base_in, setup_fn);
    // The setup's own commit must be strict-clean.
    let strict = check_bytes(&base, name, Options { recover: false })
        .unwrap_or_else(|e| panic!("{name}: setup fsck failed: {e}"));
    assert!(strict.selected_generation > 0);

    let old_model = Model::from_bytes(&base).unwrap();
    let (trace, new_image) = run_txn(&base, cfg, txn);
    let new_model = Model::from_bytes(&new_image).unwrap();
    assert_ne!(
        old_model, new_model,
        "{name}: transaction did not change the model"
    );
    check_bytes(&new_image, name, Options { recover: false })
        .unwrap_or_else(|e| panic!("{name}: post-commit fsck failed: {e}"));

    let points = enumerate_points(&trace, seed, 6);
    let mut checked = 0usize;
    for (i, p) in points.iter().enumerate() {
        let img = replay(&trace, *p);
        let fs = check_bytes(&img, name, Options { recover: true }).unwrap_or_else(|e| {
            panic!(
                "{name}: crash point {i} ({p:?}) failed fsck --recover: {e}"
            )
        });
        // The selected generation is never mixed.
        assert!(fs.selected_generation >= 1);
        let model = Model::from_bytes(&img).unwrap_or_else(|e| {
            panic!("{name}: crash point {i} ({p:?}) model load failed: {e}")
        });
        assert!(
            model == old_model || model == new_model,
            "{name}: crash point {i} ({p:?}) matched neither old nor new model"
        );

        // Explicit recovery repairs torn copies, then strict fsck must pass
        // and the logical model must be unchanged.
        let mut dev = MemDevice::from_bytes(img.clone());
        ffs2_writer::repair_ring(&mut dev)
            .unwrap_or_else(|e| panic!("{name}: crash point {i} repair failed: {e}"));
        let repaired = dev.as_bytes().to_vec();
        check_bytes(&repaired, name, Options { recover: false }).unwrap_or_else(|e| {
            panic!("{name}: crash point {i} strict fsck after repair failed: {e}")
        });
        let repaired_model = Model::from_bytes(&repaired).unwrap();
        assert!(
            repaired_model == old_model || repaired_model == new_model,
            "{name}: crash point {i} model changed during ring repair"
        );
        checked += 1;
    }
    assert!(checked > 10, "{name}: only {checked} crash points checked");
    println!(
        "{name}: {} epochs, {} writes, {checked} crash images old-or-new clean",
        trace.epochs.len(),
        trace.epochs.iter().map(|e| e.writes.len()).sum::<usize>()
    );
}

#[test]
fn injected_io_errors_leave_the_old_generation() {
    let base = mkfs_image();
    let base = setup(&base, |w| {
        w.create("/keep", 0o644)?;
        w.write_pattern("/keep", 0, 3000, 5)
    });
    let old_model = Model::from_bytes(&base).unwrap();

    // Run once without errors to learn the write count.
    let (trace, _) = run_txn(&base, CrashConfig::default(), |w| {
        w.create("/err", 0o644)?;
        w.write_pattern("/err", 0, 9000, 7)
    });
    let total_writes: usize = trace.epochs.iter().map(|e| e.writes.len()).sum();
    let epoch_sizes: Vec<usize> = trace.epochs.iter().map(|e| e.writes.len()).collect();
    assert!(total_writes > 10);
    println!("error test: {total_writes} writes across {epoch_sizes:?}");

    // Fail at a data write, a mid-metadata write, the primary superblock write
    // and the backup superblock write. All must leave the old generation.
    let mut ordinals = vec![
        0usize,
        epoch_sizes[0] / 2,
        epoch_sizes[0] + epoch_sizes[1] / 2,
        total_writes - 2,
        total_writes - 1,
    ];
    let mut rng = ffs2_crashdev::Rng::new(0xE770_1234);
    for _ in 0..6 {
        ordinals.push(rng.below(total_writes as u64) as usize);
    }
    ordinals.sort_unstable();
    ordinals.dedup();
    println!("error test: {} injected write ordinals", ordinals.len());
    for ordinal in ordinals {
        let cfg = CrashConfig {
            fail_writes: vec![ordinal],
            ..Default::default()
        };
        let dev = CrashBlockDevice::new(base.clone(), cfg);
        let mut w = Writer::open_on(dev, OpenOptions::default()).unwrap();
        let outcome = (|| -> WResult<()> {
            w.create("/err", 0o644)?;
            w.write_pattern("/err", 0, 9000, 7)?;
            w.commit()?;
            Ok(())
        })();
        assert!(
            outcome.is_err(),
            "write {ordinal}: injected I/O error was not reported"
        );
        let dev = w.into_device();
        let durable = dev.durable_image().to_vec();
        check_bytes(&durable, "io-error", Options { recover: true })
            .unwrap_or_else(|e| panic!("write {ordinal}: fsck failed after error: {e}"));
        let model = Model::from_bytes(&durable).unwrap();
        assert_eq!(
            model, old_model,
            "write {ordinal}: I/O error changed the committed generation"
        );
        assert!(
            dev.discards().is_empty(),
            "write {ordinal}: discards must not run before commit"
        );
    }

    // A failed commit-barrier flush leaves the superblock uncommitted.
    let cfg = CrashConfig {
        fail_flushes: vec![2],
        ..Default::default()
    };
    let dev = CrashBlockDevice::new(base.clone(), cfg);
    let mut w = Writer::open_on(dev, OpenOptions::default()).unwrap();
    w.create("/err", 0o644).unwrap();
    w.write_pattern("/err", 0, 9000, 7).unwrap();
    assert!(w.commit().is_err());
    let dev = w.into_device();
    let durable = dev.durable_image().to_vec();
    check_bytes(&durable, "flush-error", Options { recover: true }).unwrap();
    assert_eq!(Model::from_bytes(&durable).unwrap(), old_model);
    assert!(dev.discards().is_empty());
}

#[test]
fn discard_runs_only_after_durable_free() {
    let base = mkfs_image();
    let base = setup(&base, |w| {
        w.create("/gone", 0o644)?;
        w.write_pattern("/gone", 0, 20000, 7)
    });
    let (trace, new_image) = run_txn(&base, CrashConfig::default(), |w| w.unlink("/gone"));
    let new_model = Model::from_bytes(&new_image).unwrap();
    let mut dev = MemDevice::from_bytes(new_image);
    // The crash-device discard log is from the run; reconstruct it is not
    // possible here, so check that a fresh crash run logs every freed block.
    let _ = &mut dev;
    let cfg = CrashConfig::default();
    let dev = CrashBlockDevice::new(base.clone(), cfg);
    let mut w = Writer::open_on(dev, OpenOptions::default()).unwrap();
    w.unlink("/gone").unwrap();
    w.commit().unwrap();
    let dev = w.into_device();
    let discards = dev.discards().to_vec();
    assert!(!discards.is_empty(), "unlink must discard durable frees");
    let free_set: std::collections::HashSet<u64> = new_model
        .free
        .iter()
        .flat_map(|(s, l)| *s..*s + *l)
        .collect();
    for (start, len) in discards {
        for b in start..start + len {
            assert!(
                free_set.contains(&b),
                "discarded block {b} is not free in the committed model"
            );
        }
    }
    assert!(!trace.epochs.is_empty());
}


#[test]
fn reordered_writes_still_old_or_new() {
    let base = mkfs_image();
    let cfg = CrashConfig {
        reorder_seed: Some(0xABCD_1234),
        ..Default::default()
    };
    check_scenario_cfg(
        "reordered",
        |_w| Ok(()),
        |w| {
            w.create("/r", 0o644)?;
            w.write_pattern("/r", 0, 7000, 7)?;
            w.mkdir("/rd")?;
            w.create("/rd/x", 0o644)?;
            w.write_pattern("/rd/x", 0, 3000, 9)?;
            Ok(())
        },
        &base,
        21,
        cfg,
    );
}

#[test]
fn writable_mount_refuses_torn_ring_without_explicit_repair() {
    let base = mkfs_image();
    let base = setup(&base, |w| {
        w.create("/one", 0o644)?;
        w.write_pattern("/one", 0, 1000, 7)
    });
    let mut raw = base.clone();
    // Corrupt the newest primary and its backup copy.
    let mut first = [0u8; ffs2_core::BLOCK_SIZE];
    first.copy_from_slice(&raw[..ffs2_core::BLOCK_SIZE]);
    let sb = ffs2_core::superblock::Superblock::decode(&first).unwrap();
    let slot = (sb.sequence % 4) as usize;
    let backup = (sb.total_blocks - 4) as usize + slot;
    for lba in [slot, backup] {
        raw[lba * ffs2_core::BLOCK_SIZE + 200] ^= 0x5A;
    }
    let err = Writer::open_on(
        MemDevice::from_bytes(raw.clone()),
        OpenOptions::default(),
    )
    .err()
    .expect("strict mount must refuse a torn slot");
    println!("strict mount refused torn ring: {err}");
    let mut dev = MemDevice::from_bytes(raw);
    let (_sb, repaired) = ffs2_writer::repair_ring(&mut dev).unwrap();
    assert_eq!(repaired, 2);
    let repaired_bytes = dev.as_bytes().to_vec();
    check_bytes(&repaired_bytes, "ring", Options { recover: false }).unwrap();
    let w = Writer::open_on(
        MemDevice::from_bytes(repaired_bytes),
        OpenOptions::default(),
    )
    .unwrap();
    assert_eq!(w.superblock().sequence, sb.sequence - 1);
}
