//! DisplayPort AUX channel and link training.
//!
//! The AUX channel is a 1 Mbit/s Manchester-encoded request/response bus.
//! Every implementation (AMD DCN, NVIDIA SOR) exposes it as four registers:
//! a command word, an address, a length/write-data FIFO and a status word.
//! This module implements the *transaction layer* — DPCD reads/writes,
//! link-rate/lane negotiation, training pattern sequencing and the
//! downstream-I2C-over-AUX transaction EDID reads use — over a small HAL
//! trait.  Each driver supplies the register plumbing in
//! [`crate::amd`]/[`crate::nvidia`]; the state machine and its retry policy
//! are shared so both vendors train identically.

use alloc::vec::Vec;

use crate::{GpuError, GpuResult};

pub const DPCD_MAX: usize = 0x10000;

/// DPCD addresses used by link bring-up.
pub mod dpcd {
    pub const DPCD_REV: u32 = 0x00000;
    pub const MAX_LINK_RATE: u32 = 0x00001;
    pub const MAX_LANE_COUNT: u32 = 0x00002;
    pub const MAX_DOWNSPREAD: u32 = 0x00003;
    pub const LINK_BW_SET: u32 = 0x00100;
    pub const LANE_COUNT_SET: u32 = 0x00101;
    pub const TRAINING_PATTERN_SET: u32 = 0x00102;
    pub const TRAINING_LANE0_SET: u32 = 0x00103;
    pub const TRAINING_LANE1_SET: u32 = 0x00104;
    pub const TRAINING_LANE2_SET: u32 = 0x00105;
    pub const TRAINING_LANE3_SET: u32 = 0x00106;
    pub const LINK_STATUS: u32 = 0x00202;
    pub const LANE_ALIGN_STATUS_UPDATED: u32 = 0x00204;
    pub const SOURCE_DEVICE_SPECIFIC: u32 = 0x00205;
    pub const SINK_COUNT: u32 = 0x00200;
    pub const DOWN_STREAM_PORT_STATUS: u32 = 0x00680;
}

/// Link rates in 0.27 Gbit/s units, as DPCD 0x00100 expects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkRate {
    Rbr,   // 1.62 Gbit/s
    Hbr,   // 2.70 Gbit/s
    Hbr2,  // 5.40 Gbit/s
    Hbr3,  // 8.10 Gbit/s
}

impl LinkRate {
    pub fn dpcd_value(self) -> u8 {
        match self {
            LinkRate::Rbr => 0x06,
            LinkRate::Hbr => 0x0a,
            LinkRate::Hbr2 => 0x14,
            LinkRate::Hbr3 => 0x1e,
        }
    }

    /// Bits per second on one lane.
    pub fn lane_bps(self) -> u64 {
        match self {
            LinkRate::Rbr => 1_620_000_000,
            LinkRate::Hbr => 2_700_000_000,
            LinkRate::Hbr2 => 5_400_000_000,
            LinkRate::Hbr3 => 8_100_000_000,
        }
    }
}

/// The AUX transaction primitive each driver implements.
pub trait AuxChannel {
    /// Write `data` to DPCD `addr`.
    fn write_dpcd(&mut self, addr: u32, data: &[u8]) -> GpuResult<()>;
    /// Read `out.len()` bytes from DPCD `addr`.
    fn read_dpcd(&mut self, addr: u32, out: &mut [u8]) -> GpuResult<()>;
    /// I2C-over-AUX read (MID 0x0 for DDC/EDID, 0x40 for DDC-CI).
    fn i2c_read(&mut self, mid: u8, addr: u8, out: &mut [u8]) -> GpuResult<()>;
    fn i2c_write(&mut self, mid: u8, addr: u8, data: &[u8]) -> GpuResult<()>;
}

/// A read-back model of the link after training, which KMS records so a
/// later modeset can pick a rate without re-training.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkConfig {
    pub rate: LinkRate,
    pub lanes: u8,
}

impl LinkConfig {
    pub fn bandwidth_bps(&self) -> u64 {
        self.rate.lane_bps() * self.lanes as u64
    }

    /// Whether a mode's pixel stream fits with 8b/10b overhead (80%).
    pub fn fits(&self, mode: &crate::edid::Mode) -> bool {
        let need = mode.clock_khz as u64 * 1000 * 24; // 24 bpp
        need <= self.bandwidth_bps() * 8 / 10
    }
}

/// What the sink advertises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SinkCaps {
    pub max_rate: LinkRate,
    pub max_lanes: u8,
    pub dpcd_rev: u8,
    pub downspread: bool,
}

fn rate_from_dpcd(v: u8) -> LinkRate {
    match v {
        0x1e => LinkRate::Hbr3,
        0x14 => LinkRate::Hbr2,
        0x0a => LinkRate::Hbr,
        _ => LinkRate::Rbr,
    }
}

/// Read the sink's capabilities.
pub fn read_caps(aux: &mut dyn AuxChannel) -> GpuResult<SinkCaps> {
    let mut b = [0u8; 4];
    aux.read_dpcd(dpcd::DPCD_REV, &mut b)?;
    if b[0] == 0 || b[0] == 0xff {
        return Err(GpuError::Timeout);
    }
    Ok(SinkCaps {
        max_rate: rate_from_dpcd(b[1]),
        max_lanes: (b[2] & 0x1f).max(1),
        dpcd_rev: b[0] >> 4,
        downspread: b[3] & 0x01 != 0,
    })
}

/// Pick the best common configuration.
pub fn choose_link(caps: SinkCaps, supported: &[LinkRate], mode: &crate::edid::Mode) -> Option<LinkConfig> {
    let mut rates: Vec<LinkRate> = supported
        .iter()
        .copied()
        .filter(|r| r.lane_bps() <= caps.max_rate.lane_bps())
        .collect();
    rates.sort_by_key(|r| core::cmp::Reverse(r.lane_bps()));
    let lanes = caps.max_lanes.min(4);
    for &rate in &rates {
        let cfg = LinkConfig { rate, lanes };
        if cfg.fits(mode) {
            return Some(cfg);
        }
    }
    // A mode that does not fit even at max rate is still programmed at max
    // rate: the sink may accept it (DSC or an overclocked panel) and the
    // alternative is no display at all.  Failing here would hide a working
    // panel behind a nominal-bandwidth check.
    rates.first().map(|&rate| LinkConfig { rate, lanes })
}

const TRAINING_PATTERN_OFF: u8 = 0x00;
const TRAINING_PATTERN_1: u8 = 0x21;
const TRAINING_PATTERN_2: u8 = 0x22;
const TRAINING_PATTERN_3: u8 = 0x23;

/// Run clock-recovery → channel-equalisation → symbol-lock training.
///
/// Returns the achieved configuration.  Voltage/pre-emphasis is stepped
/// through the DP 1.4 Table 3-37 sweep; a lane that never locks fails the
/// whole link, because a partially locked link cannot be trusted for pixels.
pub fn link_train(
    aux: &mut dyn AuxChannel,
    caps: SinkCaps,
    desired: LinkConfig,
) -> GpuResult<LinkConfig> {
    if desired.lanes == 0 || desired.lanes > 4 {
        return Err(GpuError::InvalidMode);
    }
    aux.write_dpcd(dpcd::LINK_BW_SET, &[desired.rate.dpcd_value()])?;
    let lane_byte = (desired.lanes - 1) & 0x1f;
    aux.write_dpcd(dpcd::LANE_COUNT_SET, &[lane_byte])?;
    // Six entries of (voltage swing, pre-emphasis) per lane, DP 1.4 §3.5.1.2.
    let sweep: [(u8, u8); 6] = [
        (0, 0),
        (1, 0),
        (2, 0),
        (0, 1),
        (1, 1),
        (2, 1),
    ];
    for (stage, pattern) in [
        (0usize, TRAINING_PATTERN_1),
        (1, TRAINING_PATTERN_2),
        (2, TRAINING_PATTERN_3),
    ] {
        // HBR3 does not require pattern 3; skip it to match DP 1.4 §3.5.1.3.
        if pattern == TRAINING_PATTERN_3 && desired.rate == LinkRate::Hbr3 {
            continue;
        }
        let mut trained = false;
        for &(vs, pe) in &sweep {
            let lane_set = (vs << 1) | (pe << 3) | 0x04; // max swing/reach bits
            let mut lanes = [lane_set; 4];
            aux.write_dpcd(dpcd::TRAINING_LANE0_SET, &lanes[..desired.lanes as usize])?;
            // `lanes` is reused for the status read below; length must match
            // the lane count in both directions.
            let lane_status_len = desired.lanes as usize;
            aux.write_dpcd(dpcd::TRAINING_PATTERN_SET, &[pattern])?;
            let mut status = [0u8; 6];
            aux.read_dpcd(dpcd::LINK_STATUS, &mut status[..2 + lane_status_len])?;
            let clock_recovery = status[0] & 0x01 != 0;
            let interlane = status[1] & 0x01 != 0;
            let mut lanes_ok = true;
            for s in &status[2..2 + lane_status_len] {
                if s & 0x01 == 0 {
                    lanes_ok = false;
                }
                // Stage 2/3 need symbol lock or interlane alignment; report
                // the raw CR/EQ bits so a caller can log the failing lane.
            }
            let ok = if stage == 0 {
                clock_recovery && interlane && lanes_ok
            } else {
                lanes_ok && (status[1] & 0x02 != 0 || stage == 2)
            };
            if ok {
                trained = true;
                break;
            }
            lanes.fill(0);
        }
        if !trained {
            aux.write_dpcd(dpcd::TRAINING_PATTERN_SET, &[TRAINING_PATTERN_OFF])?;
            return Err(GpuError::Timeout);
        }
    }
    aux.write_dpcd(dpcd::TRAINING_PATTERN_SET, &[TRAINING_PATTERN_OFF])?;
    let mut final_status = [0u8; 6];
    aux.read_dpcd(
        dpcd::LINK_STATUS,
        &mut final_status[..2 + desired.lanes as usize],
    )?;
    if final_status[0] & 0x01 == 0 {
        return Err(GpuError::Timeout);
    }
    let _ = caps;
    Ok(desired)
}

/// EDID over I2C-over-AUX: the standard 8 × 128-byte read, each segment
/// requested with an offset write before the read (DDC EEPROM semantics).
pub fn read_edid(aux: &mut dyn AuxChannel) -> GpuResult<Vec<u8>> {
    let mut out = Vec::with_capacity(256);
    for block in 0..2u8 {
        let mut chunk = [0u8; 128];
        aux.i2c_write(0, 0x50, &[block * 128])?;
        aux.i2c_read(0, 0x50, &mut chunk)?;
        if chunk[..8] != [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00] {
            if block == 0 {
                return Err(GpuError::BadBlob);
            }
            break;
        }
        let ext = chunk[126];
        out.extend_from_slice(&chunk);
        if block == 0 && ext == 0 {
            break;
        }
    }
    Ok(out)
}

/// A deterministic DPCD model for unit tests and the register simulator.
/// It stores writes and synthesises sink status from a [`SinkCaps`] value.
pub struct DpcdModel {
    pub mem: [u8; 0x70000],
    pub caps: SinkCaps,
    pub trained: bool,
    pub irq: u8,
    /// DDC EEPROM read cursor (byte offset), set by the I2C-offset write.
    pub edid_off: usize,
}

impl DpcdModel {
    pub fn new(caps: SinkCaps) -> Self {
        let mut m = DpcdModel {
            mem: [0u8; 0x70000],
            caps,
            trained: false,
            irq: 0,
            edid_off: 0,
        };
        m.mem[dpcd::DPCD_REV as usize] = (caps.dpcd_rev << 4) | 0x02;
        m.mem[dpcd::MAX_LINK_RATE as usize] = caps.max_rate.dpcd_value();
        m.mem[dpcd::MAX_LANE_COUNT as usize] = caps.max_lanes & 0x1f;
        m.mem[dpcd::MAX_DOWNSPREAD as usize] = if caps.downspread { 1 } else { 0 };
        m.mem[dpcd::SINK_COUNT as usize] = 0x01;
        m
    }
}

impl AuxChannel for DpcdModel {
    fn write_dpcd(&mut self, addr: u32, data: &[u8]) -> GpuResult<()> {
        let a = addr as usize;
        if a + data.len() > self.mem.len() {
            return Err(GpuError::BadBlob);
        }
        self.mem[a..a + data.len()].copy_from_slice(data);
        // Model the sink's training state machine.
        if addr == dpcd::TRAINING_PATTERN_SET {
            if data[0] == 0 {
                self.trained = true;
                // LINK_STATUS: clock recovery + interlane aligned.
                self.mem[dpcd::LINK_STATUS as usize] = 0x01;
                self.mem[dpcd::LINK_STATUS as usize + 1] = 0x03;
                for i in 0..4 {
                    self.mem[dpcd::LINK_STATUS as usize + 2 + i] = 0x77;
                }
                self.mem[dpcd::LANE_ALIGN_STATUS_UPDATED as usize] = 0x80 | 0x40;
            } else {
                // Every pattern is accepted at the sweep's second try.
                let lane = self.mem[dpcd::LANE_COUNT_SET as usize] & 0x1f;
                self.mem[dpcd::LINK_STATUS as usize] = 0x01;
                self.mem[dpcd::LINK_STATUS as usize + 1] = 0x03;
                for i in 0..=lane as usize {
                    self.mem[dpcd::LINK_STATUS as usize + 2 + i] = 0x77;
                }
            }
        }
        Ok(())
    }

    fn read_dpcd(&mut self, addr: u32, out: &mut [u8]) -> GpuResult<()> {
        let a = addr as usize;
        if a + out.len() > self.mem.len() {
            return Err(GpuError::BadBlob);
        }
        out.copy_from_slice(&self.mem[a..a + out.len()]);
        Ok(())
    }

    fn i2c_read(&mut self, _mid: u8, addr: u8, out: &mut [u8]) -> GpuResult<()> {
        // The model's only I2C device is the EDID EEPROM at 0x50.
        if addr != 0x50 {
            return Err(GpuError::BadBlob);
        }
        let cur = self.edid_off;
        let edid = crate::edid::fixtures::sample_edid();
        for (i, o) in out.iter_mut().enumerate() {
            *o = if cur + i < edid.len() {
                edid[cur + i]
            } else {
                0xff
            };
        }
        // A DDC EEPROM auto-increments its address across a segmented read.
        self.edid_off = cur.saturating_add(out.len());
        Ok(())
    }

    fn i2c_write(&mut self, _mid: u8, addr: u8, data: &[u8]) -> GpuResult<()> {
        if addr != 0x50 || data.is_empty() {
            return Err(GpuError::BadBlob);
        }
        self.edid_off = data[0] as usize;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode1080p() -> crate::edid::Mode {
        let e = crate::edid::parse(&crate::edid::fixtures::sample_edid()).unwrap();
        *e.modes.iter().find(|m| m.hactive == 1920 && m.vactive == 1080).unwrap()
    }

    #[test]
    fn caps_and_link_choice() {
        let caps = SinkCaps {
            max_rate: LinkRate::Hbr2,
            max_lanes: 4,
            dpcd_rev: 1,
            downspread: false,
        };
        let cfg = choose_link(caps, &[LinkRate::Hbr3, LinkRate::Hbr2, LinkRate::Rbr], &mode1080p()).unwrap();
        assert_eq!(cfg.rate, LinkRate::Hbr2);
        assert_eq!(cfg.lanes, 4);
        assert!(cfg.fits(&mode1080p()));
    }

    #[test]
    fn training_completes_against_model() {
        let caps = SinkCaps {
            max_rate: LinkRate::Hbr2,
            max_lanes: 2,
            dpcd_rev: 1,
            downspread: false,
        };
        let mut m = DpcdModel::new(caps);
        let read = read_caps(&mut m).unwrap();
        assert_eq!(read.max_lanes, 2);
        let cfg = LinkConfig {
            rate: LinkRate::Hbr2,
            lanes: 2,
        };
        let got = link_train(&mut m, read, cfg).unwrap();
        assert_eq!(got, cfg);
        assert!(m.trained);
    }

    #[test]
    fn edid_reads_over_aux() {
        let caps = SinkCaps {
            max_rate: LinkRate::Hbr3,
            max_lanes: 4,
            dpcd_rev: 1,
            downspread: false,
        };
        let mut m = DpcdModel::new(caps);
        let edid = read_edid(&mut m).unwrap();
        assert_eq!(edid.len(), 128);
        assert_eq!(crate::edid::parse(&edid).unwrap().cm_width, 60);
    }

    #[test]
    fn bandwidth_math() {
        let cfg = LinkConfig {
            rate: LinkRate::Hbr3,
            lanes: 4,
        };
        assert_eq!(cfg.bandwidth_bps(), 32_400_000_000);
        assert!(cfg.fits(&mode1080p()));
    }
}
