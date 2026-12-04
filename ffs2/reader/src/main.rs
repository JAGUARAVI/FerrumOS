//! Read-only FerrumFS2 host reader.

use std::io::Write;
use std::process::ExitCode;

use ffs2_core::block::{read_block, Block, BlockDevice, BLOCK_SIZE};
use ffs2_core::btree;
use ffs2_core::checksum::ChecksumItem;
use ffs2_core::crc::crc32c_seeded;
use ffs2_core::directory::{dir_hash, DirEntry};
use ffs2_core::error::Error;
use ffs2_core::extent::Extent;
use ffs2_core::host::FileDevice;
use ffs2_core::inode::Inode;
use ffs2_core::key::{
    decode_checksum_key, decode_extent_key, decode_root_key, decode_xattr_key,
    TREE_CHECKSUM, TREE_EXTENT, TREE_ROOT, TREE_XATTR,
};
use ffs2_core::xattr;
use ffs2_core::root::RootEntry;
use ffs2_core::snapshot::{list_records, SnapshotRecord, SnapshotView};
use ffs2_core::superblock::{FLAG_CLEAN, FLAG_ERROR, FLAG_READ_ONLY};
use ffs2_core::volume::Volume;

#[derive(Debug)]
struct AppError(String);

impl core::fmt::Display for AppError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for AppError {
    fn from(s: String) -> Self {
        AppError(s)
    }
}

impl From<&str> for AppError {
    fn from(s: &str) -> Self {
        AppError(s.to_string())
    }
}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError(e.to_string())
    }
}

impl From<Error> for AppError {
    fn from(e: Error) -> Self {
        AppError(e.to_string())
    }
}

type AppResult<T> = core::result::Result<T, AppError>;

fn usage() -> &'static str {
    "usage: ffs2-read --image IMAGE [--snapshot NAME] COMMAND [ARG]\n\
     \n\
     commands:\n\
       super                 print the superblock ring and selected slot\n\
       snapshots             list snapshot records\n\
       ls [PATH]             list a directory (default /)\n\
       cat PATH              write file bytes to stdout\n\
       stat PATH             print inode fields\n\
       xattr PATH            list extended attributes and values\n\
       quota                 list quota records (tree 10)\n\
       statfs                total/free blocks and live inode count\n\
       extents PATH          list extents for a file\n\
       tree                  list root-tree entries\n\
       hash NAME             print the volume's directory hash for NAME\n\
     \n\
     With --snapshot NAME, ls/cat/stat read the named snapshot read-only.\n"
}

fn parse() -> AppResult<(String, Option<String>, String, Option<String>)> {
    let mut image: Option<String> = None;
    let mut snapshot: Option<String> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--image" | "-i" => image = Some(it.next().ok_or("--image needs a value")?),
            "--snapshot" | "-s" => snapshot = Some(it.next().ok_or("--snapshot needs a value")?),
            "--help" | "-h" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown argument {other}").into())
            }
            other => positional.push(other.to_string()),
        }
    }
    let image = image.ok_or("--image is required")?;
    let command = positional
        .first()
        .cloned()
        .ok_or("a command is required (see --help)")?;
    let arg = positional.get(1).cloned();
    Ok((image, snapshot, command, arg))
}

fn get_inode<D: BlockDevice>(vol: &mut Volume<'_, D>, ino: u64) -> AppResult<Inode> {
    let mut inode = Inode::empty();
    if !vol.get_inode(ino, &mut inode)? {
        return Err(format!("inode {ino} does not exist").into());
    }
    Ok(inode)
}

fn resolve<D: BlockDevice>(vol: &mut Volume<'_, D>, path: &str) -> AppResult<u64> {
    let mut ino = 1u64;
    for comp in path.split('/') {
        match comp {
            "" | "." => continue,
            ".." => {
                let inode = get_inode(vol, ino)?;
                ino = inode.parent_ino;
            }
            name => {
                let ent = vol
                    .lookup(ino, name.as_bytes())?
                    .ok_or_else(|| format!("no such entry: {path}"))?;
                ino = ent.ino;
            }
        }
    }
    Ok(ino)
}

fn type_name(inode: &Inode) -> &'static str {
    if inode.is_dir() {
        "dir"
    } else if inode.is_symlink() {
        "symlink"
    } else if inode.is_file() {
        "file"
    } else {
        "other"
    }
}

fn mode_string(mode: u32) -> String {
    format!("0o{:06o}", mode & 0o177777)
}

fn print_super(image: &str, vol: &Volume<'_, FileDevice>) -> AppResult<()> {
    let sb = &vol.sb;
    let scan = &vol.scan;
    println!("ffs2-read: image {image}");
    println!(
        "ffs2-read: {} bytes, {} blocks of {} bytes",
        vol.dev.len_bytes(),
        vol.dev.block_count(),
        BLOCK_SIZE
    );
    for r in scan.reports.iter() {
        let kind = if r.backup { "backup" } else { "primary" };
        println!(
            "slot {}: {} lba {} seq {} gen {} crc 0x{:08x} {}",
            r.index,
            kind,
            r.lba,
            r.sequence,
            r.generation,
            r.crc,
            r.label()
        );
    }
    let sel = &scan.reports[scan.selected_index];
    println!(
        "superblock: selected slot {} ({}) sequence {} generation {}",
        sel.index,
        if sel.backup { "backup" } else { "primary" },
        sb.sequence,
        sb.generation
    );
    println!("magic: FFS2");
    println!("version: {}", sb.version);
    println!("block_size: {}", sb.block_size);
    println!("total_blocks: {}", sb.total_blocks);
    println!("uuid: {}", sb.uuid);
    println!("label: {}", sb.label_str()?);
    println!(
        "features: compat=0x{:x} ro=0x{:x} incompat=0x{:x}",
        sb.features_compat, sb.features_ro, sb.features_incompat
    );
    println!("checksum_seed: 0x{:08x}", sb.checksum_seed);
    println!("root_tree: {}", sb.root_tree);
    println!("backup_lba: {}", sb.backup_lba);
    let mut flags = Vec::new();
    if sb.flags & FLAG_CLEAN != 0 {
        flags.push("clean");
    }
    if sb.flags & FLAG_ERROR != 0 {
        flags.push("error");
    }
    if sb.flags & FLAG_READ_ONLY != 0 {
        flags.push("read-only");
    }
    println!("flags: 0x{:x} {}", sb.flags, flags.join(","));
    println!(
        "trees: root={} inode={} extent={} dir={} free={} checksum={} refcount={} xattr={} snapshot={} quota={}",
        sb.root_tree,
        vol.roots.inode.block,
        vol.roots.extent.block,
        vol.roots.directory.block,
        vol.roots.free.block,
        vol.roots.checksum.block,
        vol.roots.refcount.block,
        vol.roots
            .xattr
            .map(|r| r.block.to_string())
            .unwrap_or_else(|| "-".to_string()),
        vol.roots
            .snapshot
            .map(|r| r.block.to_string())
            .unwrap_or_else(|| "-".to_string()),
        vol.roots
            .quota
            .map(|r| r.block.to_string())
            .unwrap_or_else(|| "-".to_string())
    );
    if vol.read_only_hint() {
        println!("warning: unknown read-only feature bits are set");
    }
    Ok(())
}

fn print_ls<D: BlockDevice>(vol: &mut Volume<'_, D>, path: &str) -> AppResult<()> {
    let ino = resolve(vol, path)?;
    let inode = get_inode(vol, ino)?;
    if !inode.is_dir() {
        return Err(format!("{path}: not a directory").into());
    }
    let parent = get_inode(vol, inode.parent_ino)?;
    println!(
        "ffs2-read: {} (ino {}) type=dir nlink={}",
        if path.is_empty() { "/" } else { path },
        ino,
        inode.nlink
    );
    println!(".\t{}\tdir\t{}", ino, inode.size);
    println!("..\t{}\tdir\t{}", inode.parent_ino, parent.size);

    let mut rows: Vec<(Vec<u8>, DirEntry)> = Vec::new();
    vol.readdir_from(ino, None, &mut |_hash, name, ent| {
        rows.push((name.to_vec(), ent));
        Ok(())
    })?;
    for (name, ent) in rows {
        let target = get_inode(vol, ent.ino)?;
        let text = core::str::from_utf8(&name).map_err(|_| "directory name is not UTF-8")?;
        println!("{text}\t{}\t{}\t{}", ent.ino, ent.type_name(), target.size);
    }
    Ok(())
}

fn collect_extents<D: BlockDevice>(
    vol: &mut Volume<'_, D>,
    ino: u64,
) -> AppResult<Vec<(u64, Extent)>> {
    let root = vol.roots.extent;
    let seed = vol.sb.checksum_seed;
    let mut out = Vec::new();
    btree::iterate(vol.dev, TREE_EXTENT, &root, seed, &mut |key, value| {
        let (key_ino, logical) = decode_extent_key(key)?;
        if key_ino == ino {
            let mut arr = [0u8; ffs2_core::extent::EXTENT_SIZE];
            arr.copy_from_slice(value);
            out.push((logical, Extent::decode(&arr)?));
        }
        Ok(())
    })?;
    out.sort_by_key(|(l, _)| *l);
    Ok(out)
}

fn collect_checksums<D: BlockDevice>(
    vol: &mut Volume<'_, D>,
) -> AppResult<Vec<ChecksumItem>> {
    let root = vol.roots.checksum;
    let seed = vol.sb.checksum_seed;
    let mut out = Vec::new();
    btree::iterate(vol.dev, TREE_CHECKSUM, &root, seed, &mut |key, value| {
        let (_physical, _count, _bitmap) = decode_checksum_key(key)?;
        out.push(ChecksumItem::decode(key, value)?);
        Ok(())
    })?;
    Ok(out)
}

fn checksum_for(items: &[ChecksumItem], physical: u64) -> Option<u32> {
    for item in items {
        if let Some(crc) = item.crc_for(physical) {
            return Some(crc);
        }
    }
    None
}

fn print_stat<D: BlockDevice>(vol: &mut Volume<'_, D>, path: &str) -> AppResult<()> {
    let ino = resolve(vol, path)?;
    let inode = get_inode(vol, ino)?;
    println!(
        "inode {ino}: type={} mode={} uid={} gid={} nlink={} size={} blocks={} flags=0x{:x} parent={} generation={}",
        type_name(&inode),
        mode_string(inode.mode),
        inode.uid,
        inode.gid,
        inode.nlink,
        inode.size,
        inode.blocks,
        inode.flags,
        inode.parent_ino,
        inode.generation
    );
    println!("inline_len: {}", inode.inline_len);
    println!(
        "timestamps_ns: atime={} mtime={} ctime={} btime={}",
        inode.atime_ns, inode.mtime_ns, inode.ctime_ns, inode.btime_ns
    );
    let extents = collect_extents(vol, ino)?;
    println!("extents: {}", extents.len());
    Ok(())
}

fn print_extents<D: BlockDevice>(vol: &mut Volume<'_, D>, path: &str) -> AppResult<()> {
    let ino = resolve(vol, path)?;
    let inode = get_inode(vol, ino)?;
    println!(
        "inode {ino}: type={} size={} blocks={}",
        type_name(&inode),
        inode.size,
        inode.blocks
    );
    let extents = collect_extents(vol, ino)?;
    for (logical, ext) in extents {
        println!(
            "ino {ino} extent logical={logical} physical={} length={} flags=0x{:x} checksum=0x{:08x}",
            ext.physical, ext.length, ext.flags, ext.checksum
        );
    }
    Ok(())
}

fn print_tree<D: BlockDevice>(vol: &mut Volume<'_, D>) -> AppResult<()> {
    let root = vol.root;
    let seed = vol.sb.checksum_seed;
    println!("root tree block={} level={}", root.block, root.level);
    let mut rows = Vec::new();
    btree::iterate(vol.dev, TREE_ROOT, &root, seed, &mut |key, value| {
        let id = decode_root_key(key)?;
        rows.push((id, RootEntry::decode(value)?));
        Ok(())
    })?;
    for (id, e) in rows {
        let level = vol.roots.get(id).map(|r| r.level).unwrap_or(0);
        println!(
            "tree {} ({}) root={} level={} generation={}",
            id,
            ffs2_core::key::tree_name(id),
            e.root,
            level,
            e.generation
        );
    }
    Ok(())
}

fn print_hash(vol: &Volume<'_, FileDevice>, name: &str) -> AppResult<()> {
    let h = dir_hash(vol.sb.checksum_seed, &vol.sb.uuid.0, name.as_bytes());
    println!("hash 0x{h:016x}");
    Ok(())
}

fn cat<D: BlockDevice>(vol: &mut Volume<'_, D>, path: &str) -> AppResult<()> {
    let ino = resolve(vol, path)?;
    let inode = get_inode(vol, ino)?;
    if inode.is_dir() {
        return Err(format!("{path}: is a directory").into());
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if inode.inline_len > 0 {
        if inode.size != inode.inline_len as u64 {
            return Err("inline inode size mismatch".into());
        }
        out.write_all(inode.inline())?;
        out.flush()?;
        return Ok(());
    }
    if inode.size == 0 {
        return Ok(());
    }
    if inode.is_symlink() {
        return Err(format!("{path}: external symlink data is not implemented").into());
    }

    let extents = collect_extents(vol, ino)?;
    let checksums = collect_checksums(vol)?;
    let seed = vol.sb.checksum_seed;
    let nblocks = (inode.size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
    let mut cursor = 0usize;
    let mut block: Block = [0u8; BLOCK_SIZE];
    for logical in 0..nblocks {
        while cursor < extents.len() {
            let (start, ext) = &extents[cursor];
            let end = *start + ext.length as u64;
            if logical < *start {
                break;
            }
            if logical < end {
                break;
            }
            cursor += 1;
        }
        let zeros = [0u8; BLOCK_SIZE];
        let data: &[u8] = if cursor < extents.len() {
            let (start, ext) = &extents[cursor];
            if logical >= *start && logical < *start + ext.length as u64 {
                let physical = ext.physical + (logical - *start);
                read_block(vol.dev, physical, &mut block)?;
                if ext.flags & ffs2_core::extent::EXTENT_UNWRITTEN != 0 {
                    &zeros
                } else {
                    let computed = crc32c_seeded(seed, &block);
                    match checksum_for(&checksums, physical) {
                        Some(stored) if stored == computed => {}
                        Some(stored) => {
                            return Err(format!(
                                "{path}: data checksum mismatch at block {physical}: stored 0x{stored:08x} computed 0x{computed:08x}"
                            )
                            .into())
                        }
                        None => {
                            return Err(format!(
                                "{path}: no checksum entry for data block {physical}"
                            )
                            .into())
                        }
                    }
                    if ext.length == 1 && ext.checksum != 0 && ext.checksum != computed {
                        return Err(format!(
                            "{path}: extent checksum mismatch at block {physical}"
                        )
                        .into());
                    }
                    &block
                }
            } else {
                &zeros
            }
        } else {
            &zeros
        };
        let offset = logical * BLOCK_SIZE as u64;
        let remain = inode.size - offset;
        let n = core::cmp::min(remain as usize, BLOCK_SIZE);
        out.write_all(&data[..n])?;
    }
    out.flush()?;
    Ok(())
}

fn print_snapshots<D: BlockDevice>(vol: &mut Volume<'_, D>) -> AppResult<()> {
    let root = match vol.roots.snapshot {
        Some(root) => root,
        None => {
            println!("ffs2-read: 0 snapshots");
            return Ok(());
        }
    };
    let mut rows: Vec<SnapshotRecord> = Vec::new();
    let sb = vol.sb;
    list_records(vol.dev, &sb, &root, &mut |rec| {
        rows.push(*rec);
        Ok(())
    })?;
    println!("ffs2-read: {} snapshot(s)", rows.len());
    for rec in rows {
        println!(
            "snapshot id={} parent={} generation={} root_ino={} state={} label={}",
            rec.id,
            rec.parent,
            rec.generation,
            rec.root_ino,
            rec.state,
            rec.label_str()?
        );
    }
    Ok(())
}

fn find_snapshot<D: BlockDevice>(
    vol: &mut Volume<'_, D>,
    label: &str,
) -> AppResult<SnapshotRecord> {
    let root = vol.roots.snapshot.ok_or("volume has no snapshots")?;
    let sb = vol.sb;
    let mut found: Option<SnapshotRecord> = None;
    list_records(vol.dev, &sb, &root, &mut |rec| {
        if rec.label_str()? == label {
            if found.is_some() {
                return Err(Error::DuplicateKey);
            }
            found = Some(*rec);
        }
        Ok(())
    })?;
    found.ok_or_else(|| format!("no such snapshot: {label}").into())
}

fn view_inode<D: BlockDevice>(view: &mut SnapshotView<'_, D>, ino: u64) -> AppResult<Inode> {
    let mut inode = Inode::empty();
    if !view.get_inode(ino, &mut inode)? {
        return Err(format!("inode {ino} does not exist").into());
    }
    Ok(inode)
}

fn view_resolve<D: BlockDevice>(
    view: &mut SnapshotView<'_, D>,
    path: &str,
) -> AppResult<u64> {
    let mut ino = 1u64;
    for comp in path.split('/') {
        match comp {
            "" | "." => continue,
            ".." => {
                let inode = view_inode(view, ino)?;
                ino = inode.parent_ino;
            }
            name => {
                let ent = view
                    .lookup(ino, name.as_bytes())?
                    .ok_or_else(|| format!("no such entry: {path}"))?;
                ino = ent.ino;
            }
        }
    }
    Ok(ino)
}

fn view_cat<D: BlockDevice>(
    view: &mut SnapshotView<'_, D>,
    seed: u32,
    path: &str,
) -> AppResult<()> {
    let ino = view_resolve(view, path)?;
    let inode = view_inode(view, ino)?;
    if inode.is_dir() {
        return Err(format!("{path}: is a directory").into());
    }
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if inode.inline_len > 0 {
        out.write_all(inode.inline())?;
        out.flush()?;
        return Ok(());
    }
    if inode.size == 0 {
        return Ok(());
    }
    let extent_root = view
        .tree_root(TREE_EXTENT)
        .ok_or("snapshot has no extent tree")?;
    let mut extents: Vec<(u64, Extent)> = Vec::new();
    {
        let dev = view.dev();
        btree::iterate(dev, TREE_EXTENT, &extent_root, seed, &mut |key, value| {
            let (key_ino, logical) = decode_extent_key(key)?;
            if key_ino == ino {
                let mut arr = [0u8; ffs2_core::extent::EXTENT_SIZE];
                arr.copy_from_slice(value);
                extents.push((logical, Extent::decode(&arr)?));
            }
            Ok(())
        })?;
    }
    extents.sort_by_key(|(l, _)| *l);
    let checksum_root = view
        .tree_root(TREE_CHECKSUM)
        .ok_or("snapshot has no checksum tree")?;
    let mut checksums: Vec<ChecksumItem> = Vec::new();
    btree::iterate(
        view.dev(),
        TREE_CHECKSUM,
        &checksum_root,
        seed,
        &mut |key, value| {
            let (_p, _c, _b) = decode_checksum_key(key)?;
            checksums.push(ChecksumItem::decode(key, value)?);
            Ok(())
        },
    )?;
    let nblocks = (inode.size + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
    let mut cursor = 0usize;
    let mut block: Block = [0u8; BLOCK_SIZE];
    for logical in 0..nblocks {
        while cursor < extents.len() {
            let (start, ext) = &extents[cursor];
            if logical < *start || logical >= *start + ext.length as u64 {
                if logical >= *start + ext.length as u64 {
                    cursor += 1;
                    continue;
                }
            }
            break;
        }
        let zeros = [0u8; BLOCK_SIZE];
        let data: &[u8] = if cursor < extents.len() {
            let (start, ext) = &extents[cursor];
            if logical >= *start && logical < *start + ext.length as u64 {
                let physical = ext.physical + (logical - *start);
                read_block(view.dev(), physical, &mut block)?;
                if ext.flags & ffs2_core::extent::EXTENT_UNWRITTEN != 0 {
                    &zeros
                } else {
                    let computed = crc32c_seeded(seed, &block);
                    match checksum_for(&checksums, physical) {
                        Some(stored) if stored == computed => {}
                        Some(stored) => {
                            return Err(format!(
                                "{path}: snapshot checksum mismatch at block {physical}: stored 0x{stored:08x} computed 0x{computed:08x}"
                            )
                            .into())
                        }
                        None => {
                            return Err(format!(
                                "{path}: snapshot has no checksum for data block {physical}"
                            )
                            .into())
                        }
                    }
                    &block
                }
            } else {
                &zeros
            }
        } else {
            &zeros
        };
        let offset = logical * BLOCK_SIZE as u64;
        let remain = inode.size - offset;
        let n = core::cmp::min(remain as usize, BLOCK_SIZE);
        out.write_all(&data[..n])?;
    }
    out.flush()?;
    Ok(())
}

fn view_ls<D: BlockDevice>(
    view: &mut SnapshotView<'_, D>,
    path: &str,
) -> AppResult<()> {
    let ino = view_resolve(view, path)?;
    let inode = view_inode(view, ino)?;
    if !inode.is_dir() {
        return Err(format!("{path}: not a directory").into());
    }
    println!(
        "ffs2-read: snapshot {} (ino {}) type=dir nlink={}",
        path, ino, inode.nlink
    );
    let mut rows: Vec<(Vec<u8>, DirEntry)> = Vec::new();
    view.readdir_from(ino, None, &mut |_hash, name, ent| {
        rows.push((name.to_vec(), ent));
        Ok(())
    })?;
    for (name, ent) in rows {
        let target = view_inode(view, ent.ino)?;
        let text = core::str::from_utf8(&name).map_err(|_| "directory name is not UTF-8")?;
        println!("{text}\t{}\t{}\t{}", ent.ino, ent.type_name(), target.size);
    }
    Ok(())
}

fn view_stat<D: BlockDevice>(
    view: &mut SnapshotView<'_, D>,
    path: &str,
) -> AppResult<()> {
    let ino = view_resolve(view, path)?;
    let inode = view_inode(view, ino)?;
    println!(
        "snapshot inode {ino}: type={} mode={} size={} blocks={} parent={}",
        type_name(&inode),
        mode_string(inode.mode),
        inode.size,
        inode.blocks,
        inode.parent_ino
    );
    Ok(())
}

fn print_xattrs<D: BlockDevice>(
    vol: &mut Volume<'_, D>,
    path: &str,
) -> AppResult<()> {
    let ino = resolve(vol, path)?;
    let root = match vol.roots.xattr {
        Some(root) => root,
        None => {
            println!("xattrs ino {ino}: none");
            return Ok(());
        }
    };
    let seed = vol.sb.checksum_seed;
    let mut count = 0usize;
    let mut rows: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    btree::iterate(vol.dev, TREE_XATTR, &root, seed, &mut |key, value| {
        let (key_ino, namespace, name) = decode_xattr_key(key)?;
        if key_ino != ino {
            return Ok(());
        }
        let value = xattr::decode_record(seed, value)?;
        let mut full = [0u8; xattr::XATTR_FULL_NAME_MAX];
        let n = xattr::full_name(namespace, name, &mut full)?;
        rows.push((full[..n].to_vec(), value.to_vec()));
        count += 1;
        Ok(())
    })?;
    println!("xattrs ino {ino}: {count}");
    for (name, value) in rows {
        let name = core::str::from_utf8(&name)
            .map_err(|_| "xattr name is not UTF-8")?;
        let mut hex = String::with_capacity(value.len() * 2);
        for b in &value {
            hex.push_str(&format!("{b:02x}"));
        }
        println!("{name}\t{}\t{hex}", value.len());
    }
    Ok(())
}

/// Filesystem-wide counters: total blocks, blocks listed in the free tree,
/// and the live inode count.  This is the host-side reference for the kernel
/// `statfs`/`df` numbers and for sparse-accounting checks.
fn print_statfs<D: BlockDevice>(vol: &mut Volume<'_, D>) -> AppResult<()> {
    let seed = vol.sb.checksum_seed;
    let total = vol.sb.total_blocks;
    let mut free_blocks = 0u64;
    let mut free_ranges = 0u64;
    ffs2_core::btree::iterate(vol.dev, ffs2_core::key::TREE_FREE, &vol.roots.free, seed,
                              &mut |key, _value| {
        let (_g, len, _start) = ffs2_core::key::decode_free_key(key)?;
        free_blocks += len as u64;
        free_ranges += 1;
        Ok(())
    })?;
    let mut inodes = 0u64;
    ffs2_core::btree::iterate(vol.dev, ffs2_core::key::TREE_INODE, &vol.roots.inode, seed,
                              &mut |_k, _v| {
        inodes += 1;
        Ok(())
    })?;
    println!(
        "statfs: block_size={} total={} free={} free_ranges={} inodes={}",
        ffs2_core::BLOCK_SIZE, total, free_blocks, free_ranges, inodes
    );
    Ok(())
}

fn print_quotas<D: BlockDevice>(vol: &mut Volume<'_, D>) -> AppResult<()> {
    let root = match vol.roots.quota {
        Some(root) => root,
        None => {
            println!("ffs2-read: 0 quota records (no tree 10)");
            return Ok(());
        }
    };
    let seed = vol.sb.checksum_seed;
    let mut count = 0usize;
    ffs2_core::btree::iterate(vol.dev, ffs2_core::key::TREE_QUOTA, &root, seed, &mut |key, value| {
        let (quota_type, id) = ffs2_core::key::decode_quota_key(key)?;
        if value.len() != ffs2_core::quota::QUOTA_RECORD_SIZE {
            return Err(ffs2_core::Error::Corrupt("quota value size"));
        }
        let mut buf = [0u8; ffs2_core::quota::QUOTA_RECORD_SIZE];
        buf.copy_from_slice(value);
        let rec = ffs2_core::quota::QuotaRecord::decode(&buf)?;
        let kind = match quota_type {
            0 => "user",
            1 => "group",
            2 => "project",
            _ => return Err(ffs2_core::Error::Corrupt("quota type")),
        };
        println!(
            "{kind}\t{id}\t{}\t{}\t{}\t{}\t{}\t{}",
            rec.used_bytes,
            rec.used_inodes,
            rec.soft_bytes,
            rec.hard_bytes,
            rec.soft_inodes,
            rec.hard_inodes
        );
        count += 1;
        Ok(())
    })?;
    println!("ffs2-read: {count} quota record(s)");
    Ok(())
}

fn run() -> AppResult<()> {
    let (image, snapshot, command, arg) = parse()?;
    let mut dev = FileDevice::open_read(&image).map_err(|e| format!("cannot open {image}: {e}"))?;
    let mut vol = Volume::open(&mut dev)?;
    if command == "snapshots" {
        return print_snapshots(&mut vol);
    }
    if command == "super" {
        return print_super(&image, &vol);
    }
    if command == "tree" {
        return print_tree(&mut vol);
    }
    if command == "hash" {
        let name = arg.ok_or("hash needs a name")?;
        return print_hash(&vol, &name);
    }
    if command == "quota" {
        return print_quotas(&mut vol);
    }
    if command == "statfs" {
        return print_statfs(&mut vol);
    }
    if let Some(label) = snapshot {
        let rec = find_snapshot(&mut vol, &label)?;
        if rec.state != ffs2_core::snapshot::SNAPSHOT_STATE_LIVE {
            return Err(format!("snapshot {label} is not live").into());
        }
        let sb = vol.sb;
        drop(vol);
        let mut view = SnapshotView::open(&mut dev, &sb, rec)?;
        return match command.as_str() {
            "cat" => {
                let path = arg.ok_or("cat needs a path")?;
                view_cat(&mut view, sb.checksum_seed, &path)
            }
            "ls" => view_ls(&mut view, arg.as_deref().unwrap_or("/")),
            "stat" => {
                let path = arg.ok_or("stat needs a path")?;
                view_stat(&mut view, &path)
            }
            other => Err(format!(
                "command {other} is not supported with --snapshot (use ls/cat/stat)"
            )
            .into()),
        };
    }
    match command.as_str() {
        "ls" => print_ls(&mut vol, arg.as_deref().unwrap_or("/")),
        "cat" => {
            let path = arg.ok_or("cat needs a path")?;
            cat(&mut vol, &path)
        }
        "stat" => {
            let path = arg.ok_or("stat needs a path")?;
            print_stat(&mut vol, &path)
        }
        "xattr" => {
            let path = arg.ok_or("xattr needs a path")?;
            print_xattrs(&mut vol, &path)
        }
        "extents" => {
            let path = arg.ok_or("extents needs a path")?;
            print_extents(&mut vol, &path)
        }
        other => Err(format!("unknown command {other} (see --help)").into()),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ffs2-read: ERROR: {e}");
            ExitCode::FAILURE
        }
    }
}
