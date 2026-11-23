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
            if caps != 0 {
                let steps = ((caps >> 8) & 0x7F) as u16;
                // Set output amp, left+right, unmuted, maximum gain.
                let _ = self.verb(dac, VERB_SET_AMP_GAIN_MUTE, 0xB000 | steps);
            }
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

        w32(mmio, base + SD_CBL, PCM_BYTES as u32);
        w16(mmio, base + SD_LVI, (BDL_ENTRIES - 1) as u16);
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
    /// wrap is unambiguous.
    unsafe fn update_played(&mut self) {
        if !self.running {
            return;
        }
        let lpib = r32(self.mmio, Self::stream_base() + SD_LPIB) % PCM_BYTES as u32;
        let delta = (lpib as u64 + PCM_BYTES as u64 - self.last_lpib as u64) % PCM_BYTES as u64;
        if delta != 0 {
            let queued = self.write_total.saturating_sub(self.played_total);
            if delta > queued {
                self.hw_underruns = self.hw_underruns.saturating_add(1);
            }
            self.played_total = self.played_total.saturating_add(delta);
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
        (PCM_BYTES as u64).saturating_sub(occupied) as usize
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
        let pos = (self.write_total % PCM_BYTES as u64) as usize;
        let first = n.min(PCM_BYTES - pos);
        let dst = self.pcm_pa as *mut u8;
        core::ptr::copy_nonoverlapping(data.as_ptr(), dst.add(pos), first);
        if first < n {
            core::ptr::copy_nonoverlapping(data[first..].as_ptr(), dst, n - first);
        }
        fence(Ordering::SeqCst);
        self.write_total = self.write_total.saturating_add(n as u64);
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
