//! Intel High Definition Audio (HDA) output driver: PCI/MMIO bring-up,
//! CORB/RIRB codec enumeration, one 48 kHz S16LE stereo stream, the bounded
//! software mixer in `audio.rs`, and the `/dev/audio` + `/dev/audioctl`
//! userspace path.
//!
//! Scope and deliberate limits:
//!   * one Intel HDA controller, one codec, one output converter and one pin
//!     complex; the first AFG found is used;
//!   * one stream descriptor (SDO0 == index 4), one stream tag, a fixed
//!     128 KiB contiguous PCM ring split into sixteen 8 KiB BDL entries;
//!   * software-mixed multiple clients (see `audio.rs`); there is no ALSA,
//!     PulseAudio or OSS ABI, no capture/microphone path, no hardware volume
//!     mixer control, no hotplug, no HDMI/DP audio, no USB audio and no
//!     real-hardware validation;
//!   * the MMIO BAR is kernel-only.  A BAR above the identity-map limit is
//!     mapped through a private PCD/NX window, never user-accessible.
//!
//! All command/BDL/PCM buffers come from the PMM, are physically contiguous,
//! and are addressed through the kernel identity map.  Every hardware wait is
//! bounded by the calibrated TSC; no wait can spin forever.

#[path = "audio.rs"]
pub mod audio;

use crate::pci::{self, PciDevice};
use crate::pmm;
use crate::sync::IrqSpinLock;
use crate::vmm;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, AtomicBool, Ordering};

/// Kernel virtual window used when BAR0 lies above the identity map.  It is
/// a different PML4 slot from e1000/xHCI/NVMe/AHCI/virtio-gpu.
const DEVICE_WINDOW: u64 = 0xFFFF_C500_0000_0000;
const PAGE: u64 = 4096;
const MAX_BAR_BYTES: u64 = 64 * 1024;

const INTEL_VENDOR: u16 = 0x8086;

// Global controller registers (BAR0 offsets).
const REG_GCAP: u32 = 0x00;
const REG_GCTL: u32 = 0x08;
const REG_STATESTS: u32 = 0x0E;
const REG_INTCTL: u32 = 0x20;
const REG_CORBLBASE: u32 = 0x40;
const REG_CORBUBASE: u32 = 0x44;
const REG_CORBWP: u32 = 0x48;
const REG_CORBRP: u32 = 0x4A;
const REG_CORBCTL: u32 = 0x4C;
const REG_CORBSIZE: u32 = 0x4E;
const REG_RIRBLBASE: u32 = 0x50;
const REG_RIRBUBASE: u32 = 0x54;
const REG_RIRBWP: u32 = 0x58;
const REG_RINTCNT: u32 = 0x5A;
const REG_RIRBCTL: u32 = 0x5C;
const REG_RIRBSTS: u32 = 0x5D;
const REG_RIRBSIZE: u32 = 0x5E;

const GCTL_RESET: u32 = 1 << 0;
const CORBCTL_RUN: u8 = 1 << 1;
const RIRBCTL_IRQ: u8 = 1 << 0;
const RIRBCTL_DMA: u8 = 1 << 1;

// Stream descriptor registers relative to the descriptor base.
const SD_CTL: u32 = 0x00;
const SD_STS: u32 = 0x03;
const SD_LPIB: u32 = 0x04;
const SD_CBL: u32 = 0x08;
const SD_LVI: u32 = 0x0C;
const SD_FORMAT: u32 = 0x12;
const SD_BDLPL: u32 = 0x18;
const SD_BDLPU: u32 = 0x1C;

const SD_CTL_RESET: u32 = 1 << 0;
const SD_CTL_RUN: u32 = 1 << 1;
const SD_CTL_TAG_SHIFT: u32 = 20;
const SD_STS_FIFO_READY: u8 = 0x20;
const SD_STS_DESE: u8 = 1 << 4;
const SD_STS_FIFOE: u8 = 1 << 3;

// Codec verbs / parameters.
const VERB_GET_PARAM: u16 = 0xF00;
const VERB_GET_CONN_LIST: u16 = 0xF02;
const VERB_GET_CONFIG_DEFAULT: u16 = 0xF1C;
const VERB_SET_STREAM_FORMAT: u16 = 0x200;
const VERB_SET_AMP_GAIN_MUTE: u16 = 0x300;
const VERB_SET_CHANNEL_STREAMID: u16 = 0x706;
const VERB_SET_PIN_WIDGET_CONTROL: u16 = 0x707;
const VERB_SET_POWER_STATE: u16 = 0x705;

const PARAM_NODE_COUNT: u16 = 0x04;
const PARAM_FUNCTION_TYPE: u16 = 0x05;
const PARAM_AUDIO_WIDGET_CAP: u16 = 0x09;
const PARAM_PIN_CAP: u16 = 0x0C;
const PARAM_CONNLIST_LEN: u16 = 0x0E;
const PARAM_AMP_OUT_CAP: u16 = 0x12;

const WIDGET_AUDIO_OUT: u32 = 0x0;
const WIDGET_PIN_COMPLEX: u32 = 0x4;

const PINCAP_OUT: u32 = 1 << 4;
const PINCTL_OUT_EN: u16 = 1 << 6;

/// 48 kHz, 16-bit, two channels: base/mult/div = 0, bits = 1, channels = 2.
const STREAM_FORMAT_48K_S16_2CH: u16 = (1 << 4) | 1;

const CODEC_RING_ENTRIES: usize = 256;
const PCM_BYTES: usize = 128 * 1024;
const PERIOD_BYTES: usize = 8 * 1024;
const BDL_ENTRIES: usize = PCM_BYTES / PERIOD_BYTES;
const OUTPUT_STREAM_INDEX: u8 = 4; // SDO0
const STREAM_TAG: u8 = 1;

const VERB_TIMEOUT_MS: u64 = 100;
const RESET_TIMEOUT_MS: u64 = 200;
const CODEC_TIMEOUT_MS: u64 = 500;

static PRESENT: AtomicBool = AtomicBool::new(false);
static AUDIO_LOCK: IrqSpinLock = IrqSpinLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HdaError {
    NoBar,
    NoMemory,
    MapFailed,
    ResetTimeout,
    NoCodec,
    CorbTimeout,
    NoFunctionGroup,
    NoConverter,
    NoPin,
    NoOutputStream,
    DmaAbove4G,
    StreamTimeout,
}

impl HdaError {
    fn code(self) -> i32 {
        match self {
            HdaError::NoMemory => 12,
            HdaError::MapFailed => 12,
            HdaError::ResetTimeout
            | HdaError::NoCodec
            | HdaError::CorbTimeout
            | HdaError::StreamTimeout => 110, // ETIMEDOUT
            HdaError::NoFunctionGroup | HdaError::NoConverter | HdaError::NoPin => 19, // ENODEV
            HdaError::DmaAbove4G => 6,       // ENXIO
            _ => 5,                          // EIO
        }
    }

    fn name(self) -> &'static str {
        match self {
            HdaError::NoBar => "no usable BAR0",
            HdaError::NoMemory => "out of DMA memory",
            HdaError::MapFailed => "BAR0 mapping failed",
            HdaError::ResetTimeout => "controller reset timeout",
            HdaError::NoCodec => "no codec became ready",
            HdaError::CorbTimeout => "CORB/RIRB response timeout",
            HdaError::NoFunctionGroup => "no audio function group",
            HdaError::NoConverter => "no audio output converter",
            HdaError::NoPin => "no output pin complex",
            HdaError::NoOutputStream => "no output stream descriptor",
            HdaError::DmaAbove4G => "DMA buffer above the 4 GiB BAR limit",
            HdaError::StreamTimeout => "stream did not consume the ring",
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BdlEntry {
    addr: u64,
    len: u32,
    flags: u32,
}

struct Hda {
    mmio: *mut u8,
    mapped: bool,
    codec: u8,
    afg: u8,
    dac: u8,
    pin: u8,
    pin_config: u32,
    corb_pa: u64,
    rirb_pa: u64,
    bdl_pa: u64,
    pcm_pa: u64,
    corb_wp: u16,
    rirb_wp: u16,
    write_total: u64,
    played_total: u64,
    last_lpib: u32,
    running: bool,
    broken: bool,
    hw_underruns: u64,
    /// Active CBL in bytes.  The mixer uses the full 128 KiB ring; the ALSA
    /// PCM path may program a smaller multiple of one BDL period.
    stream_bytes: usize,
    /// Exclusive owner for the ALSA PCM path.  While true the software mixer
    /// is quiesced and `/dev/audio` writes fail with EBUSY.
    alsa_owner: bool,
    /// Master playback volume, left/right, in percent.
    master_left: u32,
    master_right: u32,
    /// Codec output-amplifier capabilities.  `amp_steps == 0` means the DAC
    /// exposes mute only (or no amp at all), so the ALSA control also uses the
    /// bounded PCM copy gain.
    amp_present: bool,
    amp_steps: u16,
    amp_step_size: u16,
}

impl Hda {
    const fn empty() -> Self {
        Hda {
            mmio: core::ptr::null_mut(),
            mapped: false,
            codec: 0,
            afg: 0,
            dac: 0,
            pin: 0,
            pin_config: 0,
            corb_pa: 0,
            rirb_pa: 0,
            bdl_pa: 0,
            pcm_pa: 0,
            corb_wp: 0,
            rirb_wp: 0,
            write_total: 0,
            played_total: 0,
            last_lpib: 0,
            running: false,
            broken: false,
            hw_underruns: 0,
            stream_bytes: PCM_BYTES,
            alsa_owner: false,
            master_left: 100,
            master_right: 100,
            amp_present: false,
            amp_steps: 0,
            amp_step_size: 0,
        }
    }
}

static mut HDA: Hda = Hda::empty();

#[inline]
unsafe fn r8(base: *mut u8, off: u32) -> u8 {
    read_volatile(base.add(off as usize))
}

#[inline]
unsafe fn w8(base: *mut u8, off: u32, v: u8) {
    write_volatile(base.add(off as usize), v)
}

#[inline]
unsafe fn r16(base: *mut u8, off: u32) -> u16 {
    read_volatile(base.add(off as usize) as *const u16)
}

#[inline]
unsafe fn w16(base: *mut u8, off: u32, v: u16) {
    write_volatile(base.add(off as usize) as *mut u16, v)
}

#[inline]
unsafe fn r32(base: *mut u8, off: u32) -> u32 {
    read_volatile(base.add(off as usize) as *const u32)
}

#[inline]
unsafe fn w32(base: *mut u8, off: u32, v: u32) {
    write_volatile(base.add(off as usize) as *mut u32, v)
}

fn deadline_ms(ms: u64) -> u64 {
    let hz = crate::pit::tsc_hz().max(1);
    crate::pit::tsc().saturating_add(hz.saturating_mul(ms) / 1000)
}

fn timed_out(deadline: u64) -> bool {
    crate::pit::tsc() >= deadline
}

fn delay_us(us: u64) {
    let hz = crate::pit::tsc_hz().max(1);
    let end = crate::pit::tsc().saturating_add(hz.saturating_mul(us) / 1_000_000);
    while crate::pit::tsc() < end {
        unsafe { crate::cpu::pause() };
    }
}

fn widget_name(wtype: u32) -> &'static str {
    match wtype {
        0x0 => "audio-out",
        0x1 => "audio-in",
        0x2 => "mixer",
        0x3 => "selector",
        0x4 => "pin",
        0x5 => "power",
        0x6 => "volume-knob",
        0x7 => "beep",
        0xF => "vendor",
        _ => "reserved",
    }
}

fn is_intel_hda(dev: &PciDevice) -> bool {
    if dev.vendor != INTEL_VENDOR {
        return false;
    }
    // HDA is class 04 (multimedia) subclass 03 (audio), prog-if 00.
    if dev.class == 0x04 && dev.subclass == 0x03 {
        return true;
    }
    // A small allow-list covers firmware that mislabels the class.  QEMU's
    // intel-hda is 0x2668; the rest are common Intel HDA PCI ids.
    matches!(
        dev.device,
        0x2668 | 0x293E | 0x15C8 | 0x1C98 | 0x0F04 | 0x811C | 0x9C20 | 0xA170 | 0x43C8 | 0x51C8
    )
}

impl Hda {
    unsafe fn map_bar(&mut self, dev: &PciDevice) -> Result<(), HdaError> {
        let bar = dev.bar[0];
        let size = dev.bar_size[0] as u64;
        if bar == 0 || size < PAGE || size > MAX_BAR_BYTES {
            return Err(HdaError::NoBar);
        }
        let end = bar.checked_add(size).ok_or(HdaError::NoBar)?;
        if end > (1u64 << 52) {
            return Err(HdaError::NoBar);
        }
        if end > vmm::PHYS_MAX {
            let pages = size.div_ceil(PAGE);
            let mut page = 0u64;
            while page < pages {
                let pa = (bar & !0xFFF)
                    .checked_add(page * PAGE)
                    .ok_or(HdaError::MapFailed)?;
                if pa >= (1u64 << 52) {
                    return Err(HdaError::MapFailed);
                }
                if !vmm::map_page(
                    vmm::kernel_pml4_phys(),
                    DEVICE_WINDOW + page * PAGE,
                    pa,
                    vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
                    || pmm::alloc_zeroed_page(),
                ) {
                    return Err(HdaError::MapFailed);
                }
                page += 1;
            }
            vmm::flush_tlb();
            self.mapped = true;
            self.mmio = (DEVICE_WINDOW + (bar & 0xFFF)) as *mut u8;
        } else {
            self.mmio = bar as *mut u8;
        }
        Ok(())
    }

    unsafe fn reset(&mut self) -> Result<(), HdaError> {
        let mmio = self.mmio;
        // Clear stale codec-presence bits before the reset edge: after reset
        // the controller re-populates STATESTS and that is the signal we poll.
        w16(mmio, REG_STATESTS, 0x7FFF); // write-1-to-clear
        // Enter reset, then leave it.  Both edges are separated by bounded
        // delays; STATESTS below is the authoritative "codec present" signal.
        let gctl = r32(mmio, REG_GCTL);
        w32(mmio, REG_GCTL, gctl & !GCTL_RESET);
        delay_us(1000);
        w32(mmio, REG_GCTL, gctl | GCTL_RESET);
        delay_us(1000);
        w32(mmio, REG_GCTL, gctl & !GCTL_RESET);
        delay_us(1000);

        // Disable all interrupt sources; M1 is polled.
        w32(mmio, REG_INTCTL, 0);

        let deadline = deadline_ms(CODEC_TIMEOUT_MS);
        loop {
            let states = r16(mmio, REG_STATESTS);
            if states != 0 {
                let codec = (0..15u8)
                    .find(|i| states & (1u16 << i) != 0)
                    .ok_or(HdaError::NoCodec)?;
                self.codec = codec;
                w16(mmio, REG_STATESTS, 0x7FFF);
                return Ok(());
            }
            if timed_out(deadline) {
                return Err(HdaError::NoCodec);
            }
            unsafe { crate::cpu::pause() };
        }
    }

    unsafe fn setup_corb(&mut self) -> Result<(), HdaError> {
        let mmio = self.mmio;
        let corb = pmm::alloc_zeroed_page().ok_or(HdaError::NoMemory)?;
        let rirb = pmm::alloc_zeroed_page().ok_or(HdaError::NoMemory)?;
        self.corb_pa = corb;
        self.rirb_pa = rirb;

        w8(mmio, REG_CORBCTL, 0);
        w8(mmio, REG_RIRBCTL, 0);
        w32(mmio, REG_CORBLBASE, (corb as u32) & !0x7F);
        w32(mmio, REG_CORBUBASE, (corb >> 32) as u32);
        w32(mmio, REG_RIRBLBASE, (rirb as u32) & !0x7F);
        w32(mmio, REG_RIRBUBASE, (rirb >> 32) as u32);
        // 256 entries: CORB 1 KiB, RIRB 2 KiB.  Each buffer is one zeroed page.
        w8(mmio, REG_CORBSIZE, 0x02);
        w8(mmio, REG_RIRBSIZE, 0x02);

        // Reset the CORB read pointer: set bit 15, wait for it, clear it.
        w16(mmio, REG_CORBRP, 0x8000);
        let deadline = deadline_ms(RESET_TIMEOUT_MS);
        loop {
            if r16(mmio, REG_CORBRP) & 0x8000 != 0 {
                break;
            }
            if timed_out(deadline) {
                return Err(HdaError::CorbTimeout);
            }
            crate::cpu::pause();
        }
        w16(mmio, REG_CORBRP, 0);
        w16(mmio, REG_CORBWP, 0);
        w16(mmio, REG_RIRBWP, 0x8000);
        w16(mmio, REG_RINTCNT, 1);
        w8(mmio, REG_RIRBCTL, RIRBCTL_DMA | RIRBCTL_IRQ);
        w8(mmio, REG_CORBCTL, CORBCTL_RUN);
        fence(Ordering::SeqCst);
        self.corb_wp = 0;
        self.rirb_wp = 0;
        Ok(())
    }

    /// Send one codec verb through CORB and wait (bounded) for its RIRB
    /// response.  The command encoding follows the HDA short/long rules:
    /// verbs whose 12-bit id has bits 10:8 set use the 12-bit-id/8-bit-payload
    /// form, everything else the 4-bit-id/16-bit-payload form.
    unsafe fn verb(&mut self, nid: u8, verb: u16, payload: u16) -> Result<u32, HdaError> {
        let mmio = self.mmio;
        let cmd = if verb & 0x700 == 0x700 {
            ((self.codec as u32) << 28)
                | ((nid as u32) << 20)
                | ((verb as u32) << 8)
                | (payload as u32 & 0xFF)
        } else {
            ((self.codec as u32) << 28)
                | ((nid as u32) << 20)
                | (((verb as u32) & 0xF00) << 8)
                | (payload as u32)
        };
        let slot = (self.corb_wp as usize + 1) & (CODEC_RING_ENTRIES - 1);
        let ring = self.corb_pa as *mut u32;
        write_volatile(ring.add(slot), cmd);
        fence(Ordering::SeqCst);
        self.corb_wp = slot as u16;
        w16(mmio, REG_CORBWP, slot as u16);

        let deadline = deadline_ms(VERB_TIMEOUT_MS);
        loop {
            let wp = (r16(mmio, REG_RIRBWP) & 0xFF) as usize;
            if wp != self.rirb_wp as usize {
                self.rirb_wp = wp as u16;
                let resp = read_volatile((self.rirb_pa as *const u32).add(wp * 2));
                // Acknowledge the response.  RINTCNT is 1, so the controller
                // (and QEMU) stops feeding CORB until RIRBSTS.IRQ is cleared;
                // INTCTL stays 0, so this does not raise a CPU interrupt.
                w8(mmio, REG_RIRBSTS, 0x01);
                fence(Ordering::SeqCst);
                return Ok(resp);
            }
            if timed_out(deadline) {
                return Err(HdaError::CorbTimeout);
            }
            crate::cpu::pause();
        }
    }

    unsafe fn param(&mut self, nid: u8, param: u16) -> Result<u32, HdaError> {
        self.verb(nid, VERB_GET_PARAM, param)
    }

    unsafe fn find_function_group(&mut self) -> Result<(u8, u8), HdaError> {
        let count = self.param(0, PARAM_NODE_COUNT)?;
        let start = ((count >> 16) & 0xFF) as u8;
        let n = (count & 0xFF) as u8;
        for nid in start..start.saturating_add(n.min(16)) {
            let ftype = self.param(nid, PARAM_FUNCTION_TYPE)? & 0xFF;
            if ftype == 1 {
                return Ok((nid, n));
            }
        }
        Err(HdaError::NoFunctionGroup)
    }

    unsafe fn enumerate_widgets(&mut self, afg: u8) -> Result<(u8, u8, u32), HdaError> {
        let count = self.param(afg, PARAM_NODE_COUNT)?;
        let start = ((count >> 16) & 0xFF) as u8;
        let n = (count & 0xFF) as u8;
        let end = start.saturating_add(n.min(64));
        crate::kprintln!(
            "  hda:   afg {} widgets {}..{}",
            afg,
            start,
            end.saturating_sub(1)
        );

        // Pass 1: log every widget and pick the first audio output converter.
        let mut dac = None;
        for nid in start..end {
            let caps = self.param(nid, PARAM_AUDIO_WIDGET_CAP)?;
            let wtype = (caps >> 20) & 0xF;
            let pin_caps = if wtype == WIDGET_PIN_COMPLEX {
                self.param(nid, PARAM_PIN_CAP).unwrap_or(0)
            } else {
                0
            };
            crate::kprintln!(
                "  hda:   widget {} {} caps {:#010x} pin {:#010x}",
                nid,
                widget_name(wtype),
                caps,
                pin_caps
            );
            if wtype == WIDGET_AUDIO_OUT && dac.is_none() {
                dac = Some(nid);
            }
        }
        let dac = dac.ok_or(HdaError::NoConverter)?;

        // Pass 2: choose an output-capable pin.  Prefer one whose connection
        // list names the converter, then by default-device class.
        let mut pin = None;
        let mut pin_score = -1i32;
        let mut pin_config = 0u32;
        for nid in start..end {
            let caps = self.param(nid, PARAM_AUDIO_WIDGET_CAP)?;
            if (caps >> 20) & 0xF != WIDGET_PIN_COMPLEX {
                continue;
            }
            let pin_caps = self.param(nid, PARAM_PIN_CAP).unwrap_or(0);
            if pin_caps & PINCAP_OUT == 0 {
                continue;
            }
            let config = self.verb(nid, VERB_GET_CONFIG_DEFAULT, 0).unwrap_or(0);
            let device = (config >> 20) & 0xF;
            let nconn = self.param(nid, PARAM_CONNLIST_LEN).unwrap_or(0) & 0xFF;
            let mut connected = false;
            if nconn > 0 {
                let list = self.verb(nid, VERB_GET_CONN_LIST, 0).unwrap_or(0);
                for i in 0..4u32 {
                    if i < nconn && ((list >> (8 * i)) & 0xFF) as u8 == dac {
                        connected = true;
                    }
                }
            }
            let mut score = 0i32;
            if connected {
                score += 100;
            }
            score += match device {
                0 => 20, // line out
                1 => 15, // speaker
                2 => 10, // headphone
                _ => 0,
            };
            crate::kprintln!(
                "  hda:   pin {} candidate config {:#010x} device {} connected={} score {}",
                nid,
                config,
                device,
                connected,
                score
            );
            if score > pin_score {
                pin_score = score;
                pin = Some(nid);
                pin_config = config;
            }
        }
        let pin = pin.ok_or(HdaError::NoPin)?;
        Ok((dac, pin, pin_config))
    }

    unsafe fn setup_codec(&mut self) -> Result<(), HdaError> {
        let vendor = self.param(0, 0x00)?;
        let (afg, _) = self.find_function_group()?;
        self.afg = afg;
        let (dac, pin, pin_config) = self.enumerate_widgets(afg)?;
        self.dac = dac;
        self.pin = pin;
        self.pin_config = pin_config;
        crate::kprintln!(
            "  hda:   selected dac {} pin {} (config {:#010x})",
            dac,
            pin,
            pin_config
        );

        // Best-effort power/mixer setup.  Failures are ignored because the
        // QEMU codec implements a subset and some real codecs need no amp.
        let _ = self.verb(afg, VERB_SET_POWER_STATE, 0);
        let _ = self.verb(dac, VERB_SET_POWER_STATE, 0);
        let _ = self.verb(pin, VERB_SET_POWER_STATE, 0);
        if let Ok(caps) = self.param(dac, PARAM_AMP_OUT_CAP) {
            // Get Amplifier Gain Capabilities: bits 6:0 are the number of
            // gain steps, bits 14:8 the step size in 0.25 dB.  The old code
            // read the step-size field as the step count; keep the real
            // number so the ALSA Master control maps percent -> amp step.
            let steps = (caps & 0x7F) as u16;
            let step_size = ((caps >> 8) & 0x7F) as u16;
            if caps != 0 {
                self.amp_present = steps != 0;
                self.amp_steps = steps;
                self.amp_step_size = step_size;
                // Output amp, left+right, unmuted, maximum gain.  Even a
                // mute-only amp (zero gain steps) is explicitly unmuted here.
                let _ = self.verb(dac, VERB_SET_AMP_GAIN_MUTE, 0xB000 | steps);
            }
            crate::kprintln!(
                "  hda:   dac amp caps {:#06x}: {} step(s) x {} x 0.25 dB{}",
                caps,
                steps,
                step_size,
                if steps == 0 { " (mute only / software gain)" } else { "" }
            );
        }

        // Converter stream/channel first, then format; then enable the pin.
        let _ = self.verb(
            dac,
            VERB_SET_CHANNEL_STREAMID,
            ((STREAM_TAG as u16) << 4) | 0,
        )?;
        self.verb(dac, VERB_SET_STREAM_FORMAT, STREAM_FORMAT_48K_S16_2CH)?;
        let pin_ctl = self.verb(pin, VERB_SET_PIN_WIDGET_CONTROL, PINCTL_OUT_EN)?;
        let _ = pin_ctl;

        crate::kprintln!(
            "  hda: codec {} vendor {:#010x} afg {} dac {} pin {} format 48kHz/16-bit/2ch",
            self.codec,
            vendor,
            afg,
            dac,
            pin
        );
        Ok(())
    }

    unsafe fn stream_base() -> u32 {
        0x80 + (OUTPUT_STREAM_INDEX as u32) * 0x20
    }

    unsafe fn alloc_dma(&mut self) -> Result<(), HdaError> {
        let gcap = r16(self.mmio, REG_GCAP);
        let oss = (gcap >> 12) & 0xF;
        if oss == 0 {
            return Err(HdaError::NoOutputStream);
        }
        let bdl = pmm::alloc_zeroed_page().ok_or(HdaError::NoMemory)?;
        let pcm = pmm::alloc_contig(PCM_BYTES / PAGE as usize).ok_or(HdaError::NoMemory)?;
        core::ptr::write_bytes(pcm as *mut u8, 0, PCM_BYTES);
        let dma64 = gcap & 0x1 != 0;
        if !dma64 && (pcm.saturating_add(PCM_BYTES as u64) > (1u64 << 32) || bdl >= (1u64 << 32))
        {
            return Err(HdaError::DmaAbove4G);
        }
        self.bdl_pa = bdl;
        self.pcm_pa = pcm;

        let entries = bdl as *mut BdlEntry;
        for i in 0..BDL_ENTRIES {
            let entry = BdlEntry {
                addr: pcm + (i * PERIOD_BYTES) as u64,
                len: PERIOD_BYTES as u32,
                flags: if i + 1 == BDL_ENTRIES { 0x1 } else { 0 },
            };
            write_volatile(entries.add(i), entry);
        }
        fence(Ordering::SeqCst);
        Ok(())
    }

    unsafe fn program_stream(&mut self) -> Result<(), HdaError> {
        let mmio = self.mmio;
        let base = Self::stream_base();

        // Stop and reset the stream descriptor, then wait briefly for the
        // FIFO-ready status bit (bounded; QEMU sets it synchronously).
        let ctl = r32(mmio, base + SD_CTL);
        w32(mmio, base + SD_CTL, ctl & !SD_CTL_RUN);
        w32(mmio, base + SD_CTL, (ctl & !(SD_CTL_RUN | SD_CTL_RESET)) | SD_CTL_RESET);
        delay_us(100);
        let reset_ctl = r32(mmio, base + SD_CTL);
        w32(mmio, base + SD_CTL, reset_ctl & !SD_CTL_RESET);
        let deadline = deadline_ms(RESET_TIMEOUT_MS);
        loop {
            let sts = r8(mmio, base + SD_STS);
            if sts & SD_STS_FIFO_READY != 0 || timed_out(deadline) {
                break;
            }
            crate::cpu::pause();
        }

        w32(mmio, base + SD_CBL, self.stream_bytes as u32);
        let lvi = (self.stream_bytes / PERIOD_BYTES).saturating_sub(1);
        w16(mmio, base + SD_LVI, lvi.min(BDL_ENTRIES - 1) as u16);
        w16(mmio, base + SD_FORMAT, STREAM_FORMAT_48K_S16_2CH);
        w32(mmio, base + SD_BDLPL, (self.bdl_pa as u32) & !0x7F);
        w32(mmio, base + SD_BDLPU, (self.bdl_pa >> 32) as u32);
        fence(Ordering::SeqCst);
        Ok(())
    }

    unsafe fn start_stream(&mut self) -> Result<(), HdaError> {
        let mmio = self.mmio;
        let base = Self::stream_base();
        let ctl = r32(mmio, base + SD_CTL);
        let new = (ctl & !(0xF << SD_CTL_TAG_SHIFT) & !SD_CTL_RUN)
            | ((STREAM_TAG as u32) << SD_CTL_TAG_SHIFT)
            | SD_CTL_RUN;
        self.last_lpib = 0;
        self.played_total = 0;
        self.running = true;
        fence(Ordering::SeqCst);
        w32(mmio, base + SD_CTL, new);
        fence(Ordering::SeqCst);
        Ok(())
    }

    unsafe fn stop_stream(&mut self) {
        if self.mmio.is_null() {
            return;
        }
        let base = Self::stream_base();
        let ctl = r32(self.mmio, base + SD_CTL);
        w32(self.mmio, base + SD_CTL, ctl & !SD_CTL_RUN);
        self.running = false;
    }

    /// Fold the stream's LPIB into a monotonic consumed-byte counter.  LPIB
    /// wraps at CBL because the BDL repeats; the modulo delta is bounded by
    /// one poll interval and the ring is never completely full, so a single
    /// wrap is unambiguous.  `played_total` never runs ahead of `write_total`:
    /// after a REWIND removes queued frames, the LPIB may still be at an older
    /// absolute position, and letting the read pointer pass the producer would
    /// read as an underrun that never happened.
    unsafe fn update_played(&mut self) {
        if !self.running {
            return;
        }
        let ring = self.stream_bytes.max(1) as u32;
        let lpib = r32(self.mmio, Self::stream_base() + SD_LPIB) % ring;
        let delta = (lpib as u64 + ring as u64 - self.last_lpib as u64) % ring as u64;
        if delta != 0 {
            let queued = self.write_total.saturating_sub(self.played_total);
            if delta > queued {
                self.hw_underruns = self.hw_underruns.saturating_add(1);
            }
            self.played_total = self.played_total.saturating_add(delta);
            if self.played_total > self.write_total {
                // The DMA ran past a rewound producer.  The producer is the
                // authority; hold the read pointer at it until more data is
                // queued, and count the hardware underrun above.
                self.played_total = self.write_total;
            }
            self.last_lpib = lpib;
        }
    }

    /// Resynchronize the producer position after the DMA engine has caught up
    /// with (or passed) the queued data.  `played_total` may exceed
    /// `write_total` during an idle underrun; the LPIB-derived position stays
    /// valid modulo the ring, so the next write starts at the read pointer
    /// instead of placing samples in a stale slot.
    unsafe fn sync_producer(&mut self) {
        self.update_played();
        if self.played_total >= self.write_total {
            self.write_total = self.played_total;
        }
    }

    unsafe fn free_bytes(&mut self) -> usize {
        self.update_played();
        let occupied = self.write_total.saturating_sub(self.played_total);
        (self.stream_bytes as u64).saturating_sub(occupied) as usize
    }

    /// Non-blocking ring push.  Copies as much as fits and returns the byte
    /// count; the mixer owns the retry policy.  The stream is started by the
    /// first successful push.
    unsafe fn push_bytes(&mut self, data: &[u8]) -> usize {
        if self.broken || data.is_empty() {
            return 0;
        }
        let sts = r8(self.mmio, Self::stream_base() + SD_STS);
        if sts & SD_STS_DESE != 0 || sts & SD_STS_FIFOE != 0 {
            self.broken = true;
            self.stop_stream();
            return 0;
        }
        self.sync_producer();
        let n = data.len().min(self.free_bytes());
        if n == 0 {
            return 0;
        }
        let ring = self.stream_bytes;
        let pos = (self.write_total % ring as u64) as usize;
        let first = n.min(ring - pos);
        let dst = self.pcm_pa as *mut u8;
        core::ptr::copy_nonoverlapping(data.as_ptr(), dst.add(pos), first);
        if first < n {
            core::ptr::copy_nonoverlapping(data[first..].as_ptr(), dst, n - first);
        }
        fence(Ordering::SeqCst);
        self.write_total = self.write_total.saturating_add(n as u64);
        // Sink-monitor loopback: every frame handed to the DMA engine is also
        // offered to the ALSA capture substream.  The capture FIFO is paced by
        // the played-byte count, so this is the real output stream, not a
        // synthetic silence generator.  `capture_tap` only takes the capture
        // lock (never `AUDIO_LOCK`), preserving the HDA -> capture order.
        crate::alsa::capture_tap(&data[..n]);
        if !self.running {
            if self.start_stream().is_err() {
                return 0;
            }
        }
        n
    }
}

/// Probe the first Intel HDA controller.  A missing controller is not fatal:
/// `/dev/audio` simply does not appear and boot continues.
pub fn init() {
    let mut devices = [PciDevice::empty(); pci::MAX_DEVICES];
    let n = pci::list(&mut devices);
    for dev in devices[..n].iter() {
        if !is_intel_hda(dev) {
            continue;
        }
        let _guard = AUDIO_LOCK.lock();
        let h = unsafe { &mut *core::ptr::addr_of_mut!(HDA) };
        *h = Hda::empty();
        match unsafe { bring_up(h, dev) } {
            Ok(()) => {
                PRESENT.store(true, Ordering::Release);
                let gcap = unsafe { r16(h.mmio, REG_GCAP) };
                crate::kprintln!(
                    "  hda: Intel HDA {:04x}:{:04x} at {}:{}:{} BAR0 {:#x} mapped={} codec {} dac {} pin {}",
                    dev.vendor,
                    dev.device,
                    dev.bus,
                    dev.dev,
                    dev.func,
                    dev.bar[0],
                    if h.mapped { "high-PCD" } else { "identity" },
                    h.codec,
                    h.dac,
                    h.pin
                );
                crate::kprintln!(
                    "  hda: /dev/audio ready: S16LE 48kHz stereo, {} KiB ring, {} BDL entries, stream tag {} sdi {}; GCAP {:#06x} OSS={} (one converter, software mix)",
                    PCM_BYTES / 1024,
                    BDL_ENTRIES,
                    STREAM_TAG,
                    OUTPUT_STREAM_INDEX,
                    gcap,
                    (gcap >> 12) & 0xF
                );
                drop(_guard);
                // Client ring allocations are plain heap memory; the mixer
                // task itself is created on first use, after `sched::init`.
                audio::init();
                return;
            }
            Err(e) => {
                crate::kprintln!(
                    "  hda: Intel HDA {:04x}:{:04x} at {}:{}:{} unusable: {} (errno {})",
                    dev.vendor,
                    dev.device,
                    dev.bus,
                    dev.dev,
                    dev.func,
                    e.name(),
                    e.code()
                );
            }
        }
    }
}

unsafe fn bring_up(h: &mut Hda, dev: &PciDevice) -> Result<(), HdaError> {
    pci::enable_device(dev);
    h.map_bar(dev)?;
    h.reset()?;
    h.setup_corb()?;
    h.setup_codec()?;
    h.alloc_dma()?;
    h.program_stream()?;
    Ok(())
}

pub fn present() -> bool {
    PRESENT.load(Ordering::Acquire)
}

/// Size of the single hardware PCM ring in bytes.
pub fn ring_bytes() -> usize {
    PCM_BYTES
}

/// True once the DMA stream has been started by a mixer push.
pub fn output_started() -> bool {
    if !PRESENT.load(Ordering::Acquire) {
        return false;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe { (*core::ptr::addr_of_mut!(HDA)).running }
}

/// Bytes queued in the HDA ring and not yet consumed by the DMA engine.
pub fn output_occupancy() -> usize {
    if !PRESENT.load(Ordering::Acquire) {
        return 0;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.update_played();
        h.write_total.saturating_sub(h.played_total) as usize
    }
}

/// Free bytes in the HDA ring.
pub fn output_free() -> usize {
    if !PRESENT.load(Ordering::Acquire) {
        return 0;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.free_bytes()
    }
}

/// Diagnostic counters: `(write_total, played_total, lpib, running, broken,
/// hardware_underruns)`.  Exposed through the mixer statistics ABI.
pub fn output_debug() -> (u64, u64, u32, bool, bool, u64) {
    if !PRESENT.load(Ordering::Acquire) {
        return (0, 0, 0, false, true, 0);
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.update_played();
        (
            h.write_total,
            h.played_total,
            h.last_lpib,
            h.running,
            h.broken,
            h.hw_underruns,
        )
    }
}

/// Non-blocking push of mixed S16LE 48 kHz stereo bytes.  Returns the number
/// accepted, which may be short when the ring is full.
pub fn output_push(data: &[u8]) -> usize {
    if data.is_empty() || !PRESENT.load(Ordering::Acquire) {
        return 0;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.push_bytes(data)
    }
}

/// `/dev/audio` poll write-readiness.  The mixer accepts bounded writes while
/// the controller is present; a broken stream is reported by the write path.
pub fn writable() -> bool {
    PRESENT.load(Ordering::Acquire)
}

/// Copy user PCM through the software mixer.  This is the shared devfs entry
/// point for the native and Linux ABIs; the caller's page table is used only
/// for `copy_from_user`, never for DMA.
///
/// Returns Linux errno numbering (negative) as devfs expects.
pub unsafe fn write_user(pml4: u64, ptr: u64, len: usize) -> i64 {
    audio::write_user(pml4, ptr, len)
}

/// True while an ALSA PCM client owns the hardware stream.
pub fn alsa_owned() -> bool {
    if !PRESENT.load(Ordering::Acquire) {
        return false;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe { (*core::ptr::addr_of_mut!(HDA)).alsa_owner }
}

/// Take exclusive ownership for an ALSA PCM playback substream.  The software
/// mixer is quiesced, the stream descriptor is reset and the ring is zeroed so
/// the ALSA client starts from a known silent buffer.  Returns false if the
/// controller is absent, broken, or already owned.
pub fn alsa_acquire() -> bool {
    if !PRESENT.load(Ordering::Acquire) {
        return false;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        if h.alsa_owner || h.broken || h.mmio.is_null() {
            return false;
        }
        h.alsa_owner = true;
        h.stop_stream();
        h.stream_bytes = PCM_BYTES;
        h.write_total = 0;
        h.played_total = 0;
        h.last_lpib = 0;
        h.hw_underruns = 0;
        h.running = false;
        if h.program_stream().is_err() {
            h.alsa_owner = false;
            return false;
        }
        core::ptr::write_bytes(h.pcm_pa as *mut u8, 0, PCM_BYTES);
        true
    }
}

/// Release ALSA ownership and restore the full 128 KiB mixer ring.  The ring is
/// zeroed so the next mixer client cannot splice the previous ALSA stream.
pub fn alsa_release() {
    if !PRESENT.load(Ordering::Acquire) {
        return;
    }
    {
        let _guard = AUDIO_LOCK.lock();
        unsafe {
            let h = &mut *core::ptr::addr_of_mut!(HDA);
            if !h.alsa_owner {
                return;
            }
            h.stop_stream();
            h.alsa_owner = false;
            h.stream_bytes = PCM_BYTES;
            h.write_total = 0;
            h.played_total = 0;
            h.last_lpib = 0;
            h.running = false;
            let _ = h.program_stream();
            core::ptr::write_bytes(h.pcm_pa as *mut u8, 0, PCM_BYTES);
        }
    }
    // The mixer may have marked the ring silent while ALSA owned it.  Force a
    // fresh pump decision; this must happen after AUDIO_LOCK is dropped.
    audio::reset_silence();
}

/// Program the ALSA buffer size (a multiple of one 8 KiB BDL period, at most
/// the full 128 KiB ring).  Called from HW_PARAMS, so the client owns the
/// stream already.
pub fn alsa_program(buffer_bytes: usize) -> bool {
    if !PRESENT.load(Ordering::Acquire)
        || buffer_bytes == 0
        || buffer_bytes > PCM_BYTES
        || buffer_bytes % PERIOD_BYTES != 0
    {
        return false;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        if !h.alsa_owner {
            return false;
        }
        h.stop_stream();
        h.stream_bytes = buffer_bytes;
        h.write_total = 0;
        h.played_total = 0;
        h.last_lpib = 0;
        h.hw_underruns = 0;
        h.running = false;
        if h.program_stream().is_err() {
            return false;
        }
        core::ptr::write_bytes(h.pcm_pa as *mut u8, 0, PCM_BYTES);
        true
    }
}

/// Physical address of the active ALSA PCM ring, for `mmap(2)`.  `0` when the
/// controller is absent or not ALSA-owned.
pub fn alsa_ring_pa() -> u64 {
    if !PRESENT.load(Ordering::Acquire) {
        return 0;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &*core::ptr::addr_of_mut!(HDA);
        if !h.alsa_owner {
            return 0;
        }
        h.pcm_pa
    }
}

/// Apply the bounded master copy gain in place to `frames` frames of the
/// active ring starting at `start_frame` (wrapping at the programmed buffer),
/// optionally appending the post-gain bytes to the monitor-capture FIFO.  This
/// is the mmap path's equivalent of the RW path's per-chunk gain: the samples
/// are already in the DMA ring, so only the gain is a kernel touch.
pub fn alsa_gain_span(
    start_frame: u64,
    frames: usize,
    vol_l: u32,
    vol_r: u32,
    tap: bool,
) {
    if !PRESENT.load(Ordering::Acquire) || frames == 0 {
        return;
    }
    let vol_l = vol_l.min(100) as i64;
    let vol_r = vol_r.min(100) as i64;
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        if !h.alsa_owner {
            return;
        }
        let ring_frames = h.stream_bytes / 4;
        if ring_frames == 0 {
            return;
        }
        let base = h.pcm_pa as *mut u8;
        let mut done = 0usize;
        let mut tapbuf = [0u8; 4096];
        while done < frames {
            let pos = ((start_frame as usize + done) % ring_frames) * 4;
            let first_frames = (ring_frames - pos / 4).min(frames - done);
            let bytes = first_frames * 4;
            let seg = core::slice::from_raw_parts_mut(base.add(pos), bytes);
            if vol_l != 100 || vol_r != 100 {
                let mut i = 0usize;
                while i + 4 <= bytes {
                    let l = i16::from_le_bytes([seg[i], seg[i + 1]]) as i64;
                    let r = i16::from_le_bytes([seg[i + 2], seg[i + 3]]) as i64;
                    let lv = ((l * vol_l) / 100).clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                    let rv = ((r * vol_r) / 100).clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                    let lb = lv.to_le_bytes();
                    let rb = rv.to_le_bytes();
                    seg[i] = lb[0];
                    seg[i + 1] = lb[1];
                    seg[i + 2] = rb[0];
                    seg[i + 3] = rb[1];
                    i += 4;
                }
            }
            if tap {
                // Feed the monitor FIFO in bounded chunks.  The gain is
                // already applied in place, so tap the same bytes.
                let mut off = 0usize;
                while off < bytes {
                    let n = (bytes - off).min(tapbuf.len());
                    tapbuf[..n].copy_from_slice(&seg[off..off + n]);
                    crate::alsa::capture_tap(&tapbuf[..n]);
                    off += n;
                }
            }
            done += first_frames;
        }
    }
}

/// Commit `frames` newly produced frames to the DMA consumer: advance
/// `write_total` so the BDL can play them, and start the stream on the first
/// commit.  Returns the frames actually committed (0 if the engine could not
/// start or no free space was left).
pub fn alsa_commit(frames: usize) -> usize {
    if !PRESENT.load(Ordering::Acquire) || frames == 0 {
        return 0;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        if !h.alsa_owner {
            return 0;
        }
        h.update_played();
        // Re-check against the live free space: the DMA may have advanced, but
        // `frames` was already bounded by a free count no larger than this one.
        let free_frames = (h.free_bytes() / 4) as usize;
        let n = frames.min(free_frames);
        if n == 0 {
            return 0;
        }
        h.write_total = h.write_total.saturating_add((n * 4) as u64);
        fence(Ordering::SeqCst);
        if !h.running && h.start_stream().is_err() {
            return 0;
        }
        n
    }
}

/// Zero `frames` stereo frames of the active PCM ring starting at
/// `start_frame` (wrapping at the programmed buffer).  FORWARD and the
/// rewind-tail repair use this so the DMA can never splice stale samples.
pub fn alsa_zero_span(start_frame: u64, frames: usize) {
    if !PRESENT.load(Ordering::Acquire) || frames == 0 {
        return;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        if !h.alsa_owner {
            return;
        }
        let ring_frames = (h.stream_bytes / 4).max(1);
        let base = h.pcm_pa as *mut u8;
        let mut done = 0usize;
        while done < frames {
            let pos = ((start_frame as usize + done) % ring_frames) * 4;
            let first = (ring_frames - pos / 4).min(frames - done);
            core::ptr::write_bytes(base.add(pos), 0, first * 4);
            done += first;
        }
    }
}

/// Pull the producer pointer back by up to `frames` queued-but-unplayed
/// frames.  REWIND uses this to let the client overwrite samples the DMA
/// engine has not played.  The DMA read pointer in the ring keeps advancing
/// while the ring content repeats, so this only shrinks the *queue*; both
/// `write_total` and `played_total` move back by the same span to keep the
/// absolute producer/consumer distance correct, and `update_played` clamps the
/// read pointer to the producer afterwards.  Returns the frames rewound (0 when
/// the queue is empty).
pub fn alsa_rewind_frames(frames: usize) -> usize {
    if !PRESENT.load(Ordering::Acquire) || frames == 0 {
        return 0;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        if !h.alsa_owner || !h.running {
            return 0;
        }
        h.update_played();
        let queued = h.write_total.saturating_sub(h.played_total) / 4;
        let n = (frames as u64).min(queued) as usize;
        if n == 0 {
            return 0;
        }
        // Only the DMA-unplayed tail is rewound.  Both counters move back by
        // the same span: a client reads hw_ptr straight from the shared status
        // page, so leaving it ahead of the new appl_ptr makes libasound compute
        // a negative avail and fail the next write with EPIPE.  `update_played`
        // clamps the LPIB-derived read pointer to the producer afterwards, so
        // the hardware catching up to the rewound tail never reads as XRUN.
        let back = (n * 4) as u64;
        h.write_total = h.write_total.saturating_sub(back);
        h.played_total = h.played_total.saturating_sub(back);
        let ring = h.stream_bytes;
        if ring != 0 {
            // Zero the rewound tail so the DMA cannot replay stale samples if
            // it reaches the new producer before the client refills.  The span
            // can wrap at the ring end.
            let base = h.pcm_pa as *mut u8;
            let ring_frames = ring / 4;
            let start_frame = h.write_total / 4;
            let mut done = 0usize;
            while done < n {
                let pos = ((start_frame as usize + done) % ring_frames) * 4;
                let first = (ring_frames - pos / 4).min(n - done);
                core::ptr::write_bytes(base.add(pos), 0, first * 4);
                done += first;
            }
        }
        n
    }
}

/// PREPARE: stop, reset the pointers and zero the ring.
pub fn alsa_prepare() -> bool {
    if !PRESENT.load(Ordering::Acquire) {
        return false;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        if !h.alsa_owner {
            return false;
        }
        h.stop_stream();
        h.write_total = 0;
        h.played_total = 0;
        h.last_lpib = 0;
        h.hw_underruns = 0;
        h.broken = false;
        h.running = false;
        if h.program_stream().is_err() {
            return false;
        }
        core::ptr::write_bytes(h.pcm_pa as *mut u8, 0, PCM_BYTES);
        true
    }
}

/// Copy PCM frames from a user buffer into the hardware ring, applying the
/// bounded copy gain.  Returns the number of frames accepted (0 when the ring
/// is full) or a negative Linux errno.  The caller owns the ALSA substream and
/// serializes writes; this function only takes the HDA lock.
pub unsafe fn alsa_write_user(pml4: u64, ptr: u64, frames: u64, vol_l: u32, vol_r: u32) -> i64 {
    if frames == 0 {
        return 0;
    }
    if !PRESENT.load(Ordering::Acquire) {
        return -19; // ENODEV
    }
    let vol_l = vol_l.min(100) as i32;
    let vol_r = vol_r.min(100) as i32;
    let mut done: u64 = 0;
    let mut buf = [0u8; 4096]; // 1024 stereo frames
    while done < frames {
        // Check free space first, then copy without holding the IRQ-safe lock
        // (copy_from_user may fault a user page in).
        let free_frames = {
            let _guard = AUDIO_LOCK.lock();
            unsafe {
                let h = &mut *core::ptr::addr_of_mut!(HDA);
                if !h.alsa_owner {
                    return if done == 0 { -19 } else { done as i64 };
                }
                if h.broken {
                    return if done == 0 { -5 } else { done as i64 };
                }
                h.update_played();
                (h.free_bytes() / 4) as u64
            }
        };
        if free_frames == 0 {
            break;
        }
        let want = (frames - done).min(free_frames).min(1024) as usize;
        let bytes = want * 4;
        if crate::linux::copy_from_user(pml4, ptr + done * 4, &mut buf[..bytes]).is_err() {
            return if done == 0 { -14 } else { done as i64 }; // EFAULT
        }
        if vol_l != 100 || vol_r != 100 {
            let mut i = 0usize;
            while i + 4 <= bytes {
                let l = i16::from_le_bytes([buf[i], buf[i + 1]]) as i64;
                let r = i16::from_le_bytes([buf[i + 2], buf[i + 3]]) as i64;
                let lv = ((l * vol_l as i64) / 100).clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                let rv = ((r * vol_r as i64) / 100).clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                let lb = lv.to_le_bytes();
                let rb = rv.to_le_bytes();
                buf[i] = lb[0];
                buf[i + 1] = lb[1];
                buf[i + 2] = rb[0];
                buf[i + 3] = rb[1];
                i += 4;
            }
        }
        let _guard = AUDIO_LOCK.lock();
        unsafe {
            let h = &mut *core::ptr::addr_of_mut!(HDA);
            if !h.alsa_owner {
                return if done == 0 { -19 } else { done as i64 };
            }
            // Only this ALSA substream writes, so the free count can only have
            // grown since the check above.
            let free = h.free_bytes();
            let n = want.min(free / 4);
            if n == 0 {
                break;
            }
            let ring = h.stream_bytes;
            let pos = (h.write_total % ring as u64) as usize;
            let first = (n * 4).min(ring - pos);
            let dst = h.pcm_pa as *mut u8;
            core::ptr::copy_nonoverlapping(buf.as_ptr(), dst.add(pos), first);
            if first < n * 4 {
                core::ptr::copy_nonoverlapping(buf[first..].as_ptr(), dst, n * 4 - first);
            }
            fence(Ordering::SeqCst);
            h.write_total = h.write_total.saturating_add((n * 4) as u64);
            // The PulseAudio server and libasound clients reach capture through
            // this exclusive playback substream; tap the post-gain bytes before
            // the DMA engine consumes them.
            crate::alsa::capture_tap(&buf[..n * 4]);
            if !h.running {
                if h.start_stream().is_err() {
                    return if done == 0 { -5 } else { done as i64 };
                }
            }
            done += n as u64;
            if n < want {
                break;
            }
        }
    }
    done as i64
}

/// `(write_total, played_total)` in bytes, after folding LPIB.
pub fn alsa_position() -> (u64, u64) {
    if !PRESENT.load(Ordering::Acquire) {
        return (0, 0);
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.update_played();
        (h.write_total, h.played_total)
    }
}

/// Free frames in the active ALSA ring.
pub fn alsa_free_frames() -> u64 {
    if !PRESENT.load(Ordering::Acquire) {
        return 0;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.update_played();
        (h.free_bytes() / 4) as u64
    }
}

/// Frames written but not yet consumed by the DMA engine.
pub fn alsa_queued_frames() -> u64 {
    if !PRESENT.load(Ordering::Acquire) {
        return 0;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.update_played();
        h.write_total.saturating_sub(h.played_total) / 4
    }
}

pub fn alsa_start() -> bool {
    if !PRESENT.load(Ordering::Acquire) {
        return false;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        if !h.alsa_owner {
            return false;
        }
        if h.running {
            return true;
        }
        h.start_stream().is_ok()
    }
}

pub fn alsa_stop() {
    if !PRESENT.load(Ordering::Acquire) {
        return;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.stop_stream();
    }
}

/// Zero the free region of the active ring.  DRAIN and XRUN use this so the
/// DMA engine cannot loop stale samples after the application stops writing.
pub fn alsa_zero_free() {
    if !PRESENT.load(Ordering::Acquire) {
        return;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.update_played();
        let ring = h.stream_bytes;
        if ring == 0 {
            return;
        }
        let w = (h.write_total % ring as u64) as usize;
        let p = (h.played_total % ring as u64) as usize;
        let queued = h.write_total.saturating_sub(h.played_total);
        let dst = h.pcm_pa as *mut u8;
        if queued == 0 {
            core::ptr::write_bytes(dst, 0, ring);
        } else if w < p {
            core::ptr::write_bytes(dst.add(w), 0, p - w);
        } else if w > p {
            core::ptr::write_bytes(dst.add(w), 0, ring - w);
            core::ptr::write_bytes(dst, 0, p);
        }
    }
}

/// Current ALSA buffer size in frames.
pub fn alsa_buffer_frames() -> u64 {
    if !PRESENT.load(Ordering::Acquire) {
        return 0;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe { ((*core::ptr::addr_of_mut!(HDA)).stream_bytes / 4) as u64 }
}

/// Set the master playback volume in percent, left and right.  The codec
/// output amplifier is programmed when the DAC reports gain steps; the ALSA
/// PCM path also applies the same percentage as a bounded copy gain, so the
/// control is audible even on a codec with a mute-only/no amp.
pub fn set_master_volume(left: u32, right: u32) -> bool {
    let left = left.min(100);
    let right = right.min(100);
    if !PRESENT.load(Ordering::Acquire) {
        return false;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.master_left = left;
        h.master_right = right;
        if h.amp_present && h.amp_steps != 0 {
            let sl = ((left * h.amp_steps as u32) / 100) as u16;
            let sr = ((right * h.amp_steps as u32) / 100) as u16;
            let mute_l = if left == 0 { 0x80 } else { 0 };
            let mute_r = if right == 0 { 0x80 } else { 0 };
            if left == right {
                let _ = h.verb(
                    h.dac,
                    VERB_SET_AMP_GAIN_MUTE,
                    0xB000 | mute_l | sl,
                );
            } else {
                let _ = h.verb(h.dac, VERB_SET_AMP_GAIN_MUTE, 0x9000 | mute_l | sl);
                let _ = h.verb(h.dac, VERB_SET_AMP_GAIN_MUTE, 0xA000 | mute_r | sr);
            }
        }
        true
    }
}

pub fn master_volume() -> (u32, u32) {
    if !PRESENT.load(Ordering::Acquire) {
        return (0, 0);
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &*core::ptr::addr_of_mut!(HDA);
        (h.master_left, h.master_right)
    }
}

pub fn amp_present() -> bool {
    if !PRESENT.load(Ordering::Acquire) {
        return false;
    }
    let _guard = AUDIO_LOCK.lock();
    unsafe { (*core::ptr::addr_of_mut!(HDA)).amp_present }
}

/// Stop playback (used by the power-off path and future suspend support).
pub fn shutdown() {
    if !PRESENT.load(Ordering::Acquire) {
        return;
    }
    audio::shutdown();
    let _guard = AUDIO_LOCK.lock();
    unsafe {
        let h = &mut *core::ptr::addr_of_mut!(HDA);
        h.stop_stream();
    }
}

const _: () = assert!(core::mem::size_of::<BdlEntry>() == 16);
