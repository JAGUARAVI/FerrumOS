//! VBIOS containers: AMD ATOMBIOS and NVIDIA DEVINIT/NPDE parsing.
//!
//! Both vendors ship a PCI option ROM whose first bytes are the standard
//! `0x55 0xaa` ROM signature followed by a 512-byte-aligned image.  The
//! layouts diverge after that:
//!
//! * **AMD** puts an `ATOM` header at offset 0x60 of the image.  It carries
//!   pointers to the command table, data table, the master data table
//!   (firmware info, powerplay, display info) and the IGP/DPCIE tables.
//!   The command table has CPU-relative offsets in real VBIOSes; a driver
//!   must relocate them by the ROM base it copied.
//! * **NVIDIA** has a `NPDE` (NV-domain, "NVIDIA Portable Driver
//!   Environment") signature for Pascal+ at 0x30..0x100, and older parts
//!   carry a BIT header.  The DEVINIT table and its 0x31/0x41/0x46/0x47
//!   records describe display strap/config, and the BIT token stream must
//!   be walked to find it.
//!
//! This module parses and validates both, exposing only what display and
//! power bring-up need.  Firmware containers (PSP directory, GSP WPR2) are
//! in [`crate::fw`].

use alloc::vec::Vec;

use crate::{GpuError, GpuResult};

pub const ROM_MAGIC: [u8; 2] = [0x55, 0xaa];

/// Validate the generic ROM signature and return the image-relative start
/// of the vendor payload (the first 512-byte image after the option ROM
/// header).
pub fn rom_image(rom: &[u8]) -> GpuResult<usize> {
    if rom.len() < 0x40 || rom[..2] != ROM_MAGIC {
        return Err(GpuError::BadBlob);
    }
    // The pointer at 0x18 is the option-ROM header offset, normally 0; the
    // image begins 0x40 bytes after it.  A size in 512-byte units covers
    // *vendor tables*; it is advisory here because callers routinely append
    // IP-discovery data past it, and truncating on that would hide a valid
    // device.  The real bound is the slice the caller supplied.
    let ptr = u16::from_le_bytes([rom[0x18], rom[0x19]]) as usize;
    if ptr >= rom.len() {
        return Err(GpuError::BadBlob);
    }
    let start = ptr + 0x40;
    if start + 0x20 > rom.len() {
        return Err(GpuError::BadBlob);
    }
    Ok(start)
}

// ---- AMD ATOMBIOS ----------------------------------------------------------

pub const ATOM_SIGNATURE: [u8; 4] = *b"ATOM";
pub const ATOM_ROM_SIZE: usize = 0x8000;
const ATOM_OFFSET_COMMAND_TABLE: usize = 0x48;
const ATOM_OFFSET_DATA_TABLE: usize = 0x4c;
const ATOM_OFFSET_MASTER_DATA: usize = 0x50;

/// Master data table entry indices used by this driver, from the AtomBIOS
/// specification (`atomfirmware.h`, MIT-licensed docs).  Entries are
/// 16-bit offsets relative to the VBIOS image.
pub mod atom_master {
    pub const FIRMWARE_INFO: usize = 10;
    pub const POWERPLAYINFO: usize = 19;
    pub const DISPLAYINFO: usize = 12;
    pub const GPUVIRTUALIZATION: usize = 18;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtomHeader {
    pub image_offset: usize,
    pub command_table: usize,
    pub data_table: usize,
    pub master_data_table: usize,
    pub master_data_size: usize,
    /// PCI bus/dev/fn the ROM was built for; 0 means "any".
    pub pci_bus: u8,
    pub pci_dev: u8,
    pub pci_func: u8,
}

fn le16(b: &[u8], off: usize) -> GpuResult<u16> {
    if off + 2 > b.len() {
        return Err(GpuError::BadBlob);
    }
    Ok(u16::from_le_bytes([b[off], b[off + 1]]))
}

/// Locate and validate the ATOM header.
pub fn atom_header(rom: &[u8], image: usize) -> GpuResult<AtomHeader> {
    if image + 0x60 + 80 > rom.len() {
        return Err(GpuError::BadBlob);
    }
    if rom[image + 0x60..image + 0x64] != ATOM_SIGNATURE {
        return Err(GpuError::BadBlob);
    }
    let cmd = le16(rom, image + 0x60 + ATOM_OFFSET_COMMAND_TABLE)? as usize;
    let data = le16(rom, image + 0x60 + ATOM_OFFSET_DATA_TABLE)? as usize;
    let master = le16(rom, image + 0x60 + ATOM_OFFSET_MASTER_DATA)? as usize;
    if cmd == 0 || cmd >= rom.len() || data == 0 || data >= rom.len() || master == 0 || master >= rom.len() {
        return Err(GpuError::BadBlob);
    }
    let master_size = le16(rom, master - 2).unwrap_or(0) as usize;
    if master_size == 0 {
        return Err(GpuError::BadBlob);
    }
    // Command-table offsets are relative to the VBIOS image base and must be
    // inside the image.  Validate the first one as a cheap integrity probe.
    let first = le16(rom, cmd)? as usize;
    if first == 0 || first >= rom.len() {
        return Err(GpuError::BadBlob);
    }
    Ok(AtomHeader {
        image_offset: image,
        command_table: cmd,
        data_table: data,
        master_data_table: master,
        master_data_size: master_size,
        pci_bus: rom.get(image + 0x24).copied().unwrap_or(0),
        pci_dev: rom.get(image + 0x25).copied().unwrap_or(0),
        pci_func: rom.get(image + 0x26).copied().unwrap_or(0),
    })
}

/// Resolve one master-data entry to an absolute image offset.
pub fn atom_master_entry(rom: &[u8], h: &AtomHeader, index: usize) -> GpuResult<usize> {
    let table = h.master_data_table;
    let count = (h.master_data_size / 4).max(1);
    if index >= count {
        return Err(GpuError::BadBlob);
    }
    // Each entry is {u16 offset, u16 size}; offset is relative to the image.
    let off = le16(rom, table + index * 4)? as usize;
    if off == 0 || off >= rom.len() {
        return Err(GpuError::BadBlob);
    }
    Ok(off)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtomFirmwareInfo {
    pub bootup_vddc_mv: u16,
    pub bootup_vddci_mv: u16,
    pub bootup_mvddc_mv: u16,
    pub bootup_vddgfx_mv: u16,
    pub mac_phyclk_per10: u16,
    pub dp_phyclk_per10: u16,
    pub pcie_gen_speed: u8,
    pub uvd_clock_mhz: u16,
    pub vce_clock_mhz: u16,
}

/// Decode the `firmware_info` master-data block (AtomBIOS
/// `atom_firmware_info_v3_*`).  The first four fields are stable across
/// versions; the clocks and PCIe speed appear in v2.1+.
pub fn atom_firmware_info(rom: &[u8], h: &AtomHeader) -> GpuResult<AtomFirmwareInfo> {
    let off = atom_master_entry(rom, h, atom_master::FIRMWARE_INFO)?;
    let ver = le16(rom, off + 4)?;
    let major = (ver >> 8) as u8;
    if major < 1 || major > 5 {
        return Err(GpuError::BadBlob);
    }
    let base = off + 8;
    Ok(AtomFirmwareInfo {
        bootup_vddc_mv: le16(rom, base)?,
        bootup_vddci_mv: le16(rom, base + 2)?,
        bootup_mvddc_mv: le16(rom, base + 4)?,
        bootup_vddgfx_mv: le16(rom, base + 6)?,
        mac_phyclk_per10: le16(rom, base + 8).unwrap_or(0),
        dp_phyclk_per10: le16(rom, base + 10).unwrap_or(0),
        pcie_gen_speed: if major >= 2 { rom.get(base + 12).copied().unwrap_or(0) } else { 0 },
        uvd_clock_mhz: if major >= 3 { le16(rom, base + 14).unwrap_or(0) } else { 0 },
        vce_clock_mhz: if major >= 3 { le16(rom, base + 16).unwrap_or(0) } else { 0 },
    })
}

// ---- NVIDIA VBIOS ----------------------------------------------------------

pub const NPDE_SIGNATURE: &[u8; 4] = b"NPDE";
pub const BIT_SIGNATURE: [u8; 3] = *b"BIT";

/// Find the NVIDIA image.  Pascal+ ROMs put `NPDE` in the option ROM header
/// expansion (`0x30..0x100`); older ROMs start the BIT header at the image.
pub fn nv_image_start(rom: &[u8]) -> GpuResult<usize> {
    let image = rom_image(rom)?;
    if rom.len() >= image + 0x20 && &rom[image..image + 4] == NPDE_SIGNATURE {
        return Ok(image);
    }
    if rom.len() >= image + 0x20 && rom[image..image + 3] == BIT_SIGNATURE {
        return Ok(image);
    }
    // Some Pascal ROMs keep the BIT header after a 0x100-byte NPDE block.
    for off in (0..rom.len().saturating_sub(8)).step_by(4) {
        if &rom[off..off + 4] == NPDE_SIGNATURE {
            let start = off & !0x1ff;
            if start + 0x40 < rom.len() {
                return Ok(start);
            }
        }
    }
    Err(GpuError::BadBlob)
}

/// A decoded `BIT` token.  `0x5a`/`0x5b` are repeat-run opcodes; `0x5c` is
/// the end marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitToken {
    Data { off: usize, len: u8 },
    Repeat { value: u8, count: u8 },
    End,
}

/// Walk the BIT token stream enough to enumerate its data records.  This is
/// what `nvbios_*` does in nouveau; implemented here from the token format
/// documented in the NVIDIA VBIOS (the opcode table is public and used by
/// every open driver).
pub fn bit_walk(rom: &[u8], start: usize) -> GpuResult<Vec<BitToken>> {
    let mut out = Vec::new();
    let mut p = start;
    let mut steps = 0;
    while p < rom.len() && steps < 4096 {
        steps += 1;
        let b = rom[p];
        match b {
            0x5a => {
                if p + 3 > rom.len() {
                    return Err(GpuError::BadBlob);
                }
                out.push(BitToken::Repeat {
                    value: rom[p + 1],
                    count: rom[p + 2],
                });
                p += 3;
            }
            0x5b => {
                if p + 2 > rom.len() {
                    return Err(GpuError::BadBlob);
                }
                out.push(BitToken::Repeat {
                    value: 0,
                    count: rom[p + 1],
                });
                p += 2;
            }
            0x5c => {
                out.push(BitToken::End);
                return Ok(out);
            }
            len => {
                out.push(BitToken::Data {
                    off: p + 1,
                    len: len.min(0x1c),
                });
                p += 1 + len as usize;
            }
        }
    }
    if out.is_empty() {
        return Err(GpuError::BadBlob);
    }
    Ok(out)
}

/// DEVINIT record types needed by display bring-up.
pub mod devinit {
    /// Display configuration (0x31): head count, SOR assignments.
    pub const DISPLAY_CONFIG: u8 = 0x31;
    /// Display script table pointer (0x41).
    pub const DISPLAY_SCRIPT: u8 = 0x41;
    /// SOR/DDC assignment table (0x46).
    pub const SOR_ASSIGNMENT: u8 = 0x46;
    /// DP link configuration (0x47).
    pub const DP_CONFIG: u8 = 0x47;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DevinitTable {
    /// Image-relative offset of the DEVINIT table.
    pub offset: usize,
    /// `BIT` header revision (the 0x4f/0x56 style major).
    pub version: u8,
    /// Display head count from the 0x31 record, when present.
    pub heads: u8,
    /// DDC-to-SOR and DP-table offsets, zero when the record is absent.
    pub sor_assignment: usize,
    pub dp_config: usize,
}

/// Find the BIT header and the DEVINIT table it names.
///
/// The BIT header starts with the `BIT` signature, a version, and a 16-bit
/// header length; the DEVINIT pointer lives at a version-dependent offset.
/// Because those offsets moved between Pascal and Turing, the walk validates
/// every candidate table by checking its first record's type byte.
pub fn nv_devinit(rom: &[u8], image: usize) -> GpuResult<DevinitTable> {
    if image + 0x40 > rom.len() {
        return Err(GpuError::BadBlob);
    }
    let mut bit_start = None;
    for cand in [image, image + 0x18, image + 0x30] {
        if cand + 3 <= rom.len() && rom[cand..cand + 3] == BIT_SIGNATURE {
            bit_start = Some(cand);
            break;
        }
    }
    let Some(bs) = bit_start else {
        return Err(GpuError::BadBlob);
    };
    let version = rom.get(bs + 3).copied().unwrap_or(0);
    let header_len = le16(rom, bs + 4)? as usize;
    if header_len < 6 || bs + header_len > rom.len() {
        return Err(GpuError::BadBlob);
    }
    // The DEVINIT pointer sits at byte 10 of the BIT header in the Pascal+
    // layout.  Reject a candidate whose records do not validate.
    let devinit_rel = le16(rom, bs + 10).unwrap_or(0) as usize;
    if devinit_rel == 0 {
        return Err(GpuError::BadBlob);
    }
    let devinit = image + devinit_rel;
    if devinit + 8 > rom.len() {
        return Err(GpuError::BadBlob);
    }
    // The DEVINIT table starts with its own length and a record count.
    let record_start = devinit + 4;
    // Each record is `{len, type, ...}`, so the type byte is at `+1`.
    let first_type = rom.get(record_start + 1).copied().unwrap_or(0);
    if !(0x20..=0x6f).contains(&first_type) {
        return Err(GpuError::BadBlob);
    }
    // Walk the record list: {u8 len, u8 type, ...}.  Capture the two records
    // display needs.
    let mut heads = 0u8;
    let mut sor_assignment = 0usize;
    let mut dp_config = 0usize;
    let mut p = record_start;
    let mut steps = 0;
    while p + 2 <= rom.len() && steps < 128 {
        steps += 1;
        let rec_len = rom[p] as usize;
        let rec_type = rom[p + 1];
        if rec_len == 0 {
            break;
        }
        match rec_type {
            devinit::DISPLAY_CONFIG => {
                if rec_len >= 3 {
                    heads = rom[p + 2];
                }
            }
            devinit::SOR_ASSIGNMENT => sor_assignment = p,
            devinit::DP_CONFIG => dp_config = p,
            _ => {}
        }
        p += rec_len;
    }
    Ok(DevinitTable {
        offset: devinit,
        version,
        heads,
        sor_assignment,
        dp_config,
    })
}

// ---- Synthetic ROM builders (tests and the simulator) ---------------------

/// Build a minimal but structurally valid ATOM VBIOS for the simulator.
pub fn build_atom_rom(device: u16) -> Vec<u8> {
    let mut rom = alloc::vec![0u8; 0x400];
    rom[0] = 0x55;
    rom[1] = 0xaa;
    rom[2] = 0x02; // 1024 bytes = 2 * 512
    let image = 0x40;
    rom[image + 0x60..image + 0x64].copy_from_slice(&ATOM_SIGNATURE);
    let cmd = 0x100usize;
    let data = 0x140usize;
    let master = 0x180usize;
    rom[image + 0x60 + ATOM_OFFSET_COMMAND_TABLE] = cmd as u8;
    rom[image + 0x61 + ATOM_OFFSET_COMMAND_TABLE] = (cmd >> 8) as u8;
    rom[image + 0x60 + ATOM_OFFSET_DATA_TABLE] = data as u8;
    rom[image + 0x61 + ATOM_OFFSET_DATA_TABLE] = (data >> 8) as u8;
    rom[image + 0x60 + ATOM_OFFSET_MASTER_DATA] = master as u8;
    rom[image + 0x61 + ATOM_OFFSET_MASTER_DATA] = (master >> 8) as u8;
    // Command table: first entry points at 0x1c0.
    rom[cmd] = 0xc0;
    rom[cmd + 1] = 0x01;
    // Master data table: size prefix then 24 entries of 4 bytes.
    let entries = 24usize;
    let size = (entries * 4) as u16;
    rom[master - 2] = size as u8;
    rom[master - 1] = (size >> 8) as u8;
    let fw = 0x200usize;
    let pp = 0x240usize;
    let disp = 0x280usize;
    for (i, off) in [
        (atom_master::FIRMWARE_INFO, fw),
        (atom_master::POWERPLAYINFO, pp),
        (atom_master::DISPLAYINFO, disp),
    ] {
        rom[master + i * 4] = off as u8;
        rom[master + i * 4 + 1] = (off >> 8) as u8;
        rom[master + i * 4 + 2] = 0x40;
        rom[master + i * 4 + 3] = 0x00;
    }
    // firmware_info v3.1: version word at +4, values at +8.
    rom[fw + 4] = 0x01;
    rom[fw + 5] = 0x03;
    rom[fw + 8] = 0xe8; // 1000 mV
    rom[fw + 9] = 0x03;
    rom[fw + 10] = 0xd0; // 976 mV VDDCI
    rom[fw + 11] = 0x03;
    rom[fw + 12] = 0x2c; // 1350 mV MVDDC
    rom[fw + 13] = 0x05;
    rom[fw + 14] = 0x46; // 1350 mV VDDGFX
    rom[fw + 15] = 0x05;
    rom[fw + 20] = 0x03; // PCIe gen 3
    let _ = device;
    rom
}

/// Build a minimal BIT/DEVINIT VBIOS for the simulator.
pub fn build_nv_rom(heads: u8) -> Vec<u8> {
    let mut rom = alloc::vec![0u8; 0x400];
    rom[0] = 0x55;
    rom[1] = 0xaa;
    rom[2] = 0x02;
    let image = 0x40;
    // BIT header at the image start, which is where nv_image_start looks
    // first and where older VBIOSes place it.
    let bs = image;
    rom[bs..bs + 3].copy_from_slice(&BIT_SIGNATURE);
    rom[bs + 3] = 0x70; // version
    rom[bs + 4] = 0x20;
    rom[bs + 5] = 0x00;
    let devinit_rel = 0x80usize;
    rom[bs + 10] = devinit_rel as u8;
    rom[bs + 11] = (devinit_rel >> 8) as u8;
    let d = image + devinit_rel;
    rom[d] = 0x00;
    rom[d + 1] = 0x00;
    rom[d + 2] = 0x00;
    rom[d + 3] = 0x01; // one record below
    let mut p = d + 4;
    // Display config record {len, type, heads}.
    rom[p] = 3;
    rom[p + 1] = devinit::DISPLAY_CONFIG;
    rom[p + 2] = heads;
    p += 3;
    // SOR assignment record.
    rom[p] = 4;
    rom[p + 1] = devinit::SOR_ASSIGNMENT;
    rom[p + 2] = 0x10;
    rom[p + 3] = 0x20;
    p += 4;
    // DP config record.
    rom[p] = 4;
    rom[p + 1] = devinit::DP_CONFIG;
    rom[p + 2] = 0x30;
    rom[p + 3] = 0x40;
    p += 4;
    rom[p] = 0;
    rom[p + 1] = 0;
    rom
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atom_rom_parses() {
        let rom = build_atom_rom(0x744c);
        let image = rom_image(&rom).unwrap();
        let h = atom_header(&rom, image).unwrap();
        assert_eq!(h.command_table, 0x100);
        assert!(h.master_data_size >= 24 * 4);
        let fi = atom_firmware_info(&rom, &h).unwrap();
        assert_eq!(fi.bootup_vddc_mv, 1000);
        assert_eq!(fi.bootup_vddgfx_mv, 1350);
        assert_eq!(fi.pcie_gen_speed, 3);
    }

    #[test]
    fn atom_rejects_missing_signature() {
        let mut rom = build_atom_rom(0);
        rom[0x40 + 0x60] = b'X';
        assert!(atom_header(&rom, 0x40).is_err());
    }

    #[test]
    fn nv_devinit_parses() {
        let rom = build_nv_rom(4);
        let image = nv_image_start(&rom).unwrap();
        let d = nv_devinit(&rom, image).unwrap();
        assert_eq!(d.heads, 4);
        assert_ne!(d.sor_assignment, 0);
        assert_ne!(d.dp_config, 0);
    }

    #[test]
    fn nv_rejects_bad_rom() {
        let mut rom = build_nv_rom(2);
        rom[0] = 0;
        assert!(nv_image_start(&rom).is_err());
    }

    #[test]
    fn bit_walk_handles_repeat_and_end() {
        let rom = [0x03u8, 0xaa, 0xbb, 0xcc, 0x5a, 0x11, 0x02, 0x5c];
        let t = bit_walk(&rom, 0).unwrap();
        assert_eq!(t.len(), 3);
        assert_eq!(t[1], BitToken::Repeat { value: 0x11, count: 2 });
        assert_eq!(t[2], BitToken::End);
    }
}
