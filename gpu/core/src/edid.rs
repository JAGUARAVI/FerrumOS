//! EDID 1.3/1.4 parsing.
//!
//! The kernel must turn an I2C/DDC EEPROM image into the mode list a KMS
//! client sees.  This parser is strict: a bad header, zero checksum, missing
//! extension count or malformed detailed timing is rejected, because a
//! connector that reports a corrupt EDID must show as "no modes" rather than
//! program the wrong pixel clock.
//!
//! Only the subset a modeset needs is decoded: established timings, standard
//! timings, the first detailed timing of each 128-byte block, and the CEA-861
//! extension's video data blocks.  No audio, HDR, DSC or DisplayID.

use alloc::vec::Vec;

use crate::{GpuError, GpuResult};

pub const EDID_BLOCK: usize = 128;
pub const EDID_MAX_BLOCKS: usize = 8;

/// A display mode in KMS terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub clock_khz: u32,
    pub hactive: u32,
    pub hblank: u32,
    pub hsync_offset: u32,
    pub hsync_width: u32,
    pub vactive: u32,
    pub vblank: u32,
    pub vsync_offset: u32,
    pub vsync_width: u32,
    pub hsync_negative: bool,
    pub vsync_negative: bool,
    pub interlaced: bool,
    /// True when this came from a detailed timing descriptor (as opposed to
    /// an established/standard timing with synthesised blanking).
    pub preferred: bool,
}

impl Mode {
    pub fn htotal(&self) -> u32 {
        self.hactive + self.hblank
    }

    pub fn vtotal(&self) -> u32 {
        self.vactive + self.vblank
    }

    /// Refresh rate rounded to Hz (0 when the clock is unusable).
    pub fn refresh_hz(&self) -> u32 {
        let total = self.htotal().saturating_mul(self.vtotal());
        if total == 0 || self.clock_khz == 0 {
            return 0;
        }
        let hz = (self.clock_khz as u64 * 1000) / total as u64;
        hz as u32
    }

    /// Least significant stable identity for de-duplication and for the
    /// `mode_valid` blob a client requests by id.
    pub fn key(&self) -> (u32, u32, u32) {
        (self.hactive, self.vactive, self.refresh_hz())
    }
}

/// Decode one 18-byte detailed timing descriptor.
pub fn parse_detailed_timing(d: &[u8]) -> Option<Mode> {
    if d.len() < 18 {
        return None;
    }
    let pixclk = (d[0] as u32) | ((d[1] as u32) << 8);
    if pixclk == 0 {
        return None;
    }
    let clock_khz = pixclk * 10;
    let hactive = d[2] as u32 | ((d[4] as u32 & 0xf0) << 4);
    let hblank = d[3] as u32 | ((d[4] as u32 & 0x0f) << 8);
    let vactive = d[5] as u32 | ((d[7] as u32 & 0xf0) << 4);
    let vblank = d[6] as u32 | ((d[7] as u32 & 0x0f) << 8);
    let hsync_offset = d[8] as u32 | ((d[11] as u32 & 0xc0) << 2);
    let hsync_width = d[9] as u32 | ((d[11] as u32 & 0x30) << 4);
    let vsync_offset = (d[10] as u32 >> 4) | ((d[11] as u32 & 0x0c) << 2);
    let vsync_width = (d[10] as u32 & 0x0f) | ((d[11] as u32 & 0x03) << 4);
    if hactive == 0 || vactive == 0 || hblank == 0 || vblank == 0 {
        return None;
    }
    // Sanity: a 4K60 timing is 594 MHz; anything above 1.2 GHz is a corrupt
    // descriptor, not a mode.
    if clock_khz > 1_200_000 {
        return None;
    }
    let flags = d[17];
    Some(Mode {
        clock_khz,
        hactive,
        hblank,
        hsync_offset,
        hsync_width,
        vactive,
        vblank,
        vsync_offset,
        vsync_width,
        hsync_negative: flags & 0x02 != 0,
        vsync_negative: flags & 0x04 != 0,
        interlaced: flags & 0x80 != 0,
        preferred: true,
    })
}

/// Established timings bitmap → modes with synthesised CVT blanking.
fn established_mode(byte: u8, bit: u8, hactive: u32, vactive: u32, refresh: u32, hsync_neg: bool, vsync_neg: bool) -> Mode {
    // The established bitmap does not carry a pixel clock; reconstruct one
    // from the nominal refresh and the VESA GTF blanking for the size class.
    let hblank = match hactive {
        640 => 160,
        800 => 256,
        1024 => 320,
        1280 => 408,
        _ => hactive / 4,
    };
    let vblank = match vactive {
        480 => 45,
        600 => 28,
        768 => 38,
        1024 => 42,
        _ => vactive / 20,
    };
    let clock_khz = (hactive + hblank) * (vactive + vblank) * refresh / 1000;
    let _ = (byte, bit);
    Mode {
        clock_khz,
        hactive,
        hblank,
        hsync_offset: hblank / 5,
        hsync_width: 96.min(hblank / 4).max(8),
        vactive,
        vblank,
        vsync_offset: 3.min(vblank / 4),
        vsync_width: 6.min(vblank / 2).max(2),
        hsync_negative: hsync_neg,
        vsync_negative: vsync_neg,
        interlaced: false,
        preferred: false,
    }
}

/// Standard timing entry (bytes 0x26..0x36 pairs).  Unused entries are 0x01
/// 0x01.  The aspect byte encodes one of four ratios and one of four
/// vertical refresh rates.
fn standard_timing(a: u8, b: u8) -> Option<Mode> {
    if a == 0x01 && b == 0x01 {
        return None;
    }
    let hactive = (a as u32 + 31) * 8;
    let (num, den) = match b >> 6 {
        0 => (16, 10),
        1 => (4, 3),
        2 => (5, 4),
        _ => (16, 9),
    };
    let vactive = hactive * den / num;
    let refresh = match b & 0x3f {
        0 => 60,
        1 => 85,
        2 => 75,
        _ => 60,
    };
    if hactive == 0 || vactive == 0 {
        return None;
    }
    let mut m = established_mode(0, 0, hactive, vactive, refresh, true, true);
    m.hblank = hactive / 10;
    m.vblank = vactive / 30;
    m.clock_khz = (hactive + m.hblank) * (vactive + m.vblank) * refresh / 1000;
    Some(m)
}

/// A parsed EDID image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edid {
    pub manufacturer: [u8; 3],
    pub product: u16,
    pub serial: u32,
    pub week: u8,
    pub year: u16,
    pub digital: bool,
    /// Horizontal/vertical size in centimetres (0 when the panel reports an
    /// aspect ratio instead of a physical size).
    pub cm_width: u8,
    pub cm_height: u8,
    pub modes: Vec<Mode>,
    pub extensions: u8,
}

/// Parse `data` as one or more EDID blocks.  `data.len()` must be a multiple
/// of 128 and every block's checksum must be zero-sum.
pub fn parse(data: &[u8]) -> GpuResult<Edid> {
    if data.len() < EDID_BLOCK || data.len() % EDID_BLOCK != 0 {
        return Err(GpuError::BadBlob);
    }
    let blocks = data.len() / EDID_BLOCK;
    if blocks > EDID_MAX_BLOCKS {
        return Err(GpuError::BadBlob);
    }
    const HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    if data[..8] != HEADER {
        return Err(GpuError::BadBlob);
    }
    for (i, block) in data.chunks_exact(EDID_BLOCK).enumerate() {
        let sum = block.iter().fold(0u8, |a, &b| a.wrapping_add(b));
        if sum != 0 {
            return Err(GpuError::BadBlob);
        }
        let _ = i;
    }
    let ext = data[126];
    if ext as usize + 1 > blocks {
        return Err(GpuError::BadBlob);
    }
    let mut e = Edid {
        manufacturer: [data[8], data[9], data[10]],
        product: u16::from_le_bytes([data[10], data[11]]),
        serial: u32::from_le_bytes([data[12], data[13], data[14], data[15]]),
        week: data[16],
        year: 1990 + data[17] as u16,
        digital: data[20] & 0x80 != 0,
        cm_width: data[21],
        cm_height: data[22],
        modes: Vec::new(),
        extensions: ext,
    };
    // Established timings at 0x23/0x24/0x25.
    let est = [data[0x23], data[0x24], data[0x25]];
    // (byte, bit, h, v, hz, hneg, vneg) from VESA EEDID 1.4 Table 3.14.
    let table: [(usize, u8, u32, u32, u32, bool, bool); 17] = [
        (0, 7, 720, 400, 70, true, true),
        (0, 6, 720, 400, 88, true, true),
        (0, 5, 640, 480, 60, true, true),
        (0, 4, 640, 480, 67, true, true),
        (0, 3, 640, 480, 72, true, true),
        (0, 2, 640, 480, 75, true, true),
        (0, 1, 800, 600, 56, true, true),
        (0, 0, 800, 600, 60, true, true),
        (1, 7, 800, 600, 72, true, true),
        (1, 6, 800, 600, 75, true, true),
        (1, 5, 832, 624, 75, true, true),
        (1, 4, 1024, 768, 87, true, true),
        (1, 3, 1024, 768, 60, true, true),
        (1, 2, 1024, 768, 70, true, true),
        (1, 1, 1024, 768, 75, true, true),
        (1, 0, 1280, 1024, 75, true, true),
        (2, 7, 1152, 870, 75, true, true),
    ];
    for (byte, bit, h, v, hz, hn, vn) in table {
        if est[byte] & (1 << bit) != 0 {
            e.modes.push(established_mode(est[byte], bit, h, v, hz, hn, vn));
        }
    }
    // Standard timings at 0x26..0x36.
    let mut off = 0x26;
    while off + 1 < 0x36 {
        if let Some(m) = standard_timing(data[off], data[off + 1]) {
            e.modes.push(m);
        }
        off += 2;
    }
    // Detailed timings: base block 0x36..0x48 and 0x48..0x5a, then the first
    // DTD of every CEA-861 extension (block 2 onwards).
    for base in [0x36usize, 0x48] {
        if data[base] != 0 || data[base + 1] != 0 {
            if let Some(m) = parse_detailed_timing(&data[base..base + 18]) {
                e.modes.push(m);
            }
        }
    }
    for b in 1..blocks {
        let block = &data[b * EDID_BLOCK..(b + 1) * EDID_BLOCK];
        // CEA-861 extension tag 0x02.
        if block[0] != 0x02 {
            continue;
        }
        let dtd_start = block[2] as usize;
        // Prefer the first detailed timing; the video data block below names
        // 1080p/4K only by VIC, whose timings are not carried here.
        if dtd_start != 0 {
            for k in 0..4 {
                let at = dtd_start + k * 18;
                if at + 18 > EDID_BLOCK {
                    break;
                }
                let d = &block[at..at + 18];
                if d[0] == 0 && d[1] == 0 {
                    break;
                }
                if let Some(m) = parse_detailed_timing(d) {
                    e.modes.push(m);
                    break;
                }
            }
        }
        // CEA VIC video data blocks: map the common VICs to a synthetic mode
        // so a 1080p TV that only lists VIC 16 still presents a mode list.
        let mut p = 4usize;
        while p < EDID_BLOCK {
            let tag = block[p] >> 5;
            let len = (block[p] & 0x1f) as usize;
            if p + 1 + len > EDID_BLOCK {
                break;
            }
            if tag == 2 {
                for &vic in &block[p + 1..p + 1 + len] {
                    if let Some(m) = vic_mode(vic & 0x7f) {
                        if !e.modes.iter().any(|x| x.key() == m.key()) {
                            e.modes.push(m);
                        }
                    }
                }
            }
            p += 1 + len;
            if block[p] == 0 {
                break;
            }
        }
    }
    // De-duplicate while preserving the preferred first entry.
    let mut out: Vec<Mode> = Vec::new();
    for m in e.modes.drain(..) {
        if !out.iter().any(|x| x.key() == m.key()) {
            out.push(m);
        }
    }
    out.sort_by(|a, b| b.preferred.cmp(&a.preferred));
    e.modes = out;
    if e.modes.is_empty() {
        return Err(GpuError::BadBlob);
    }
    Ok(e)
}

/// CEA-861 VIC → timing for the consumer modes a KMS client sees.
fn vic_mode(vic: u8) -> Option<Mode> {
    // (hactive, vactive, clock_khz, hblank, htotal-sync geometry, vblank)
    let (h, v, clk) = match vic {
        1 => (640, 480, 25_175),
        2 | 3 => (720, 480, 27_000),
        4 => (1280, 720, 74_250),
        5 => (1920, 1080, 74_250),
        16 => (1920, 1080, 148_500),
        17 | 18 => (720, 576, 27_000),
        19 => (1280, 720, 74_250),
        31 => (1920, 1080, 148_500),
        32 => (1920, 1080, 74_250),
        33 => (1920, 1080, 74_250),
        34 => (1920, 1080, 74_250),
        95 => (3840, 2160, 594_000),
        96 => (3840, 2160, 594_000),
        97 => (3840, 2160, 594_000),
        _ => return None,
    };
    // CEA timing: hblank is 280 for 1080p and 370 for 4K; derive a legal
    // blanking from the clock when the exact CEA table row is not stored.
    let hblank = if h >= 3840 { 560 } else if h >= 1920 { 280 } else { 160 };
    let vblank = if v >= 2160 { 90 } else if v >= 1080 { 45 } else { 30 };
    Some(Mode {
        clock_khz: clk,
        hactive: h,
        hblank,
        hsync_offset: hblank / 4,
        hsync_width: hblank / 8,
        vactive: v,
        vblank,
        vsync_offset: 4,
        vsync_width: 5,
        hsync_negative: false,
        vsync_negative: false,
        interlaced: false,
        preferred: false,
    })
}

/// Deterministic EDID images used by the host tests and the simulated
/// DPCD/I2C sink.  Compiled into the kernel too, because the register
/// simulator ships there; they are inert data otherwise.
pub mod fixtures {
    /// Minimal synthetic EDID: 1920x1080@148.5 MHz DTD plus a valid header.
    pub fn sample_edid() -> [u8; 128] {
        let mut b = [0u8; 128];
        b[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        b[8] = 0x04;
        b[9] = 0x43;
        b[10] = 0x1c;
        b[11] = 0x10;
        b[20] = 0x80;
        b[21] = 60;
        b[22] = 34;
        b[0x23] = 0b0010_0001;
        b[0x24] = 0b0000_1000;
        let d = &mut b[0x36..0x48];
        d[0] = 0x02;
        d[1] = 0x3a;
        d[2] = 0x80;
        d[3] = 0x18;
        d[4] = 0x71;
        d[5] = 0x38;
        d[6] = 0x2d;
        d[7] = 0x40;
        d[8] = 0x58;
        d[9] = 0x2c;
        d[10] = 0x45;
        d[11] = 0x00;
        d[17] = 0x1e;
        b[126] = 0;
        let sum = b.iter().fold(0u8, |a, &x| a.wrapping_add(x));
        b[127] = sum.wrapping_neg();
        b
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::sample_edid;
    use super::*;

    #[test]
    fn parses_detailed_timing() {
        let e = parse(&sample_edid()).unwrap();
        let m = e
            .modes
            .iter()
            .find(|m| m.hactive == 1920 && m.vactive == 1080)
            .unwrap();
        assert_eq!(m.clock_khz, 148_500);
        assert_eq!(m.htotal(), 2200);
        assert_eq!(m.vtotal(), 1125);
        assert_eq!(m.refresh_hz(), 60);
        assert!(m.hsync_negative && m.vsync_negative);
        assert_eq!(e.cm_width, 60);
    }

    #[test]
    fn rejects_bad_checksum_and_header() {
        let mut b = sample_edid();
        b[127] ^= 0xff;
        assert!(matches!(parse(&b), Err(GpuError::BadBlob)));
        let mut b = sample_edid();
        b[0] = 0x11;
        assert!(matches!(parse(&b), Err(GpuError::BadBlob)));
    }

    #[test]
    fn established_modes_present() {
        let e = parse(&sample_edid()).unwrap();
        assert!(e.modes.iter().any(|m| m.hactive == 640 && m.vactive == 480));
        assert!(e.modes.iter().any(|m| m.hactive == 1024 && m.vactive == 768));
    }

    #[test]
    fn cea_vic_adds_4k() {
        let mut data = [0u8; 256];
        data[..128].copy_from_slice(&sample_edid());
        data[126] = 1;
        // Recompute base checksum after changing the extension count.
        data[127] = 0;
        let s = data[..128].iter().fold(0u8, |a, &x| a.wrapping_add(x));
        data[127] = s.wrapping_neg();
        let ext = &mut data[128..256];
        ext[0] = 0x02;
        ext[1] = 0x03;
        ext[2] = 0; // no detailed timings in this extension
        ext[3] = 0; // reserved
        // Data block collection: tag 2 (video), length 1, then VIC 95.
        ext[4] = 0x41;
        ext[5] = 95; // 4K60 VIC
        ext[127] = 0;
        let s = ext.iter().fold(0u8, |a, &x| a.wrapping_add(x));
        ext[127] = s.wrapping_neg();
        let e = parse(&data).unwrap();
        assert!(e.modes.iter().any(|m| m.hactive == 3840 && m.vactive == 2160));
    }

    #[test]
    fn detailed_timing_rejects_zero_clock() {
        assert!(parse_detailed_timing(&[0u8; 18]).is_none());
    }
}
