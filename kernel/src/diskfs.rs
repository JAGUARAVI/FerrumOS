//! Compatibility facade for the persistent FerrumFS mount at `/disk`.
//!
//! The real mount table lives in [`crate::mount`] and the namespace in
//! [`crate::vfs`].  This module keeps the historical `dls`/`dcat`/`dwrite`
//! shell commands working while routing every operation through the generic
//! VFS, so behaviour and error codes match `ls`/`cat`/`write`.

use crate::block;
use crate::mount::{self, Error};
use crate::vfs;
use core::sync::atomic::{AtomicBool, Ordering};

static READY: AtomicBool = AtomicBool::new(false);

/// Probe block devices and auto-mount the FerrumFS partition at `/disk` plus
/// the FAT32 ESP read-only at `/esp`.
pub fn init() -> bool {
    let ok = unsafe { vfs::mount_boot() };
    READY.store(mount::find("/disk").is_some(), Ordering::SeqCst);
    let _ = ok;
    mounted()
}

pub fn mounted() -> bool {
    mount::find("/disk").is_some()
}

fn abs_path<'a>(path: &'a str, buf: &'a mut [u8; 256]) -> Option<&'a str> {
    let p = path.trim_matches('/');
    let mut pos = 0usize;
    for &b in b"/disk" {
        buf[pos] = b;
        pos += 1;
    }
    if !p.is_empty() {
        if pos + 1 + p.len() >= buf.len() {
            return None;
        }
        buf[pos] = b'/';
        pos += 1;
        buf[pos..pos + p.len()].copy_from_slice(p.as_bytes());
        pos += p.len();
    }
    core::str::from_utf8(&buf[..pos]).ok()
}

pub fn read(path: &str, out: &mut [u8]) -> Result<usize, Error> {
    let mut buf = [0u8; 256];
    let abs = abs_path(path, &mut buf).ok_or(Error::NameTooLong)?;
    let idx = unsafe { vfs::lookup_result(abs) }?;
    let mut total = 0usize;
    while total < out.len() {
        match unsafe { vfs::read_at_result(idx, total as u64, &mut out[total..]) } {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

pub fn write(path: &str, data: &[u8]) -> Result<(), Error> {
    let mut buf = [0u8; 256];
    let abs = abs_path(path, &mut buf).ok_or(Error::NameTooLong)?;
    let idx = unsafe { vfs::create_file_result(abs) }?;
    unsafe { vfs::write_node_result(idx, data) }
}

pub fn create_dir(path: &str) -> Result<(), Error> {
    let mut buf = [0u8; 256];
    let abs = abs_path(path, &mut buf).ok_or(Error::NameTooLong)?;
    unsafe { vfs::mkdir_result(abs).map(|_| ()) }
}

pub fn unlink(path: &str) -> Result<(), Error> {
    let mut buf = [0u8; 256];
    let abs = abs_path(path, &mut buf).ok_or(Error::NameTooLong)?;
    unsafe { vfs::unlink_result(abs) }
}

pub fn list<F: FnMut(&str, u32, bool)>(path: &str, mut callback: F) -> Result<(), Error> {
    let mut buf = [0u8; 256];
    let abs = abs_path(path, &mut buf).ok_or(Error::NameTooLong)?;
    let dir = unsafe { vfs::lookup_result(abs) }?;
    if !vfs::is_dir(dir) {
        return Err(Error::NotDirectory);
    }
    let mut cur = vfs::first_child(dir);
    while cur != crate::vfs::NO_NODE {
        let name = vfs::node_name(cur);
        if let Ok(s) = core::str::from_utf8(name) {
            callback(s, cur as u32, vfs::is_dir(cur));
        }
        cur = vfs::next_sibling(cur);
    }
    Ok(())
}

pub fn info() -> Option<(u32, u32, u32, u32)> {
    let m = mount::find("/disk")?;
    let st = mount::statfs(m)?;
    Some((
        st.free_blocks.min(u32::MAX as u64) as u32,
        st.free_files.min(u32::MAX as u64) as u32,
        st.blocks.min(u32::MAX as u64) as u32,
        st.files.min(u32::MAX as u64) as u32,
    ))
}

/// Filesystem kind of the `/disk` mount, for the shell's `disk` command.
pub fn kind() -> Option<mount::FsKind> {
    let m = mount::find("/disk")?;
    mount::summary(m).map(|s| s.kind)
}

/// Human-readable block-layer inventory for the `blk` shell command.
pub fn print_blocks() {
    crate::kprintln!("block devices:");
    for i in 0..block::device_count() {
        if let Some(d) = block::device(i) {
            let geometry = match d.sector_size {
                4096 => " (4Kn)",
                512 => " (512-byte LBA)",
                _ => "",
            };
            crate::kprintln!(
                "  {:<6} {} sectors x {} B{}{}",
                d.name_str(),
                d.sectors,
                d.sector_size,
                geometry,
                if d.read_only { " (ro)" } else { "" }
            );
        }
    }
    let (ra_calls, ra_attempted, ra_inserted, ra_contig, ra_pagewise) =
        crate::vfs::pagecache_ra_stats();
    crate::kprintln!(
        "pagecache-ra: calls={} attempted={} inserted={} contig={} pagewise={}",
        ra_calls, ra_attempted, ra_inserted, ra_contig, ra_pagewise
    );
    crate::kprintln!("volumes:");
    for i in 0..block::volume_count() {
        if let Some(v) = block::volume(i) {
            if let Some(d) = block::device(v.dev as usize) {
                crate::kprintln!(
                    "  {}:{}  start={} sectors={} type={:#04x}{}",
                    d.name_str(),
                    v.part,
                    v.start_lba,
                    v.sectors,
                    v.ty,
                    if v.part == 0 { " (whole disk)" } else { "" }
                );
            }
        }
    }
}
