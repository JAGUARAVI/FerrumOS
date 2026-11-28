//! ALSA character-device surface for the Intel HDA playback stream.
//!
//! This module implements the Linux ALSA UAPI that a real `libasound.so.2`
//! client uses in RW (non-mmap) mode:
//!
//!   * `/dev/snd/controlC0` — card info, PCM info, and one simple mixer
//!     element (`Master Playback Volume`, 2 x 0..100) that drives the codec
//!     output amp and the bounded PCM copy gain;
//!   * `/dev/snd/pcmC0D0p` — one playback substream, 48 kHz S16LE stereo,
//!     2048-frame periods and a 8192..32768-frame ring (the HDA BDL's 8 KiB
//!     entries); `INFO`, `HW_REFINE`, `HW_PARAMS`, `SW_PARAMS`, `PREPARE`,
//!     `WRITEI_FRAMES`, `SYNC_PTR`, `STATUS`, `DELAY`, `HWSYNC`, `START`,
//!     `DROP`, `DRAIN`, `RESET`, `PAUSE`/`RESUME`, `HW_FREE`;
//!   * `/dev/snd/timer` — a 1 ms system timer with `SELECT`, `INFO`,
//!     `PARAMS`, `STATUS`, `START`, `STOP`, `TREAD` and read(2).
//!
//! There is no capture substream: `/dev/snd/pcmC0D0c` does not exist, so a
//! capture open fails with `ENOENT` from the device lookup.  `read(2)` and
//! `SNDRV_PCM_IOCTL_READI_FRAMES` on the playback node fail with `EBADFD`
//! because the HDA ADC path is not implemented.  The mmap PCM mode is not
//! advertised (`SNDRV_PCM_INFO_MMAP*` is clear); libasound therefore selects
//! RW interleaved transfers, which is the path this module implements.
//!
//! The substream is exclusive: the software mixer in `audio.rs` is quiesced
//! while an ALSA client owns the HDA stream, and a second PCM open (or an
//! active `/dev/audio` client) gets `EBUSY`.  Every wait is bounded and every
//! user copy happens outside the HDA IRQ-safe lock.

use crate::hda;
use crate::sync::IrqSpinLock;
use core::ptr::addr_of_mut;

// Linux errno values used at this boundary.
const EPERM: i64 = -1;
const ENOENT: i64 = -2;
const EINTR: i64 = -4;
const EIO: i64 = -5;
const ENXIO: i64 = -6;
const EAGAIN: i64 = -11;
const EFAULT: i64 = -14;
const EBUSY: i64 = -16;
const ENODEV: i64 = -19;
const EINVAL: i64 = -22;
const ENOTTY: i64 = -25;
const EPIPE: i64 = -32;
const ETIMEDOUT: i64 = -110;
const EBADFD: i64 = -77;

// PCM states.
const ST_OPEN: u32 = 0;
const ST_SETUP: u32 = 1;
const ST_PREPARED: u32 = 2;
const ST_RUNNING: u32 = 3;
const ST_XRUN: u32 = 4;
const ST_DRAINING: u32 = 5;
const ST_PAUSED: u32 = 6;

// PCM format/access constants.
const ACCESS_RW_INTERLEAVED: u32 = 3;
const FORMAT_S16_LE: u32 = 2;
const SUBFORMAT_STD: u32 = 0;
const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
const PERIOD_FRAMES: u64 = 2048;
const MIN_BUFFER_FRAMES: u64 = 8192;
const MAX_BUFFER_FRAMES: u64 = 32768;
const DEFAULT_BOUNDARY: u64 = 1u64 << 62;

// PCM ioctls (full 32-bit Linux numbers).
const PCM_IOCTL_PVERSION: u32 = 0x8004_4100;
const PCM_IOCTL_INFO: u32 = 0x8120_4101;
const PCM_IOCTL_TSTAMP: u32 = 0x4004_4102;
const PCM_IOCTL_TTSTAMP: u32 = 0x4004_4103;
const PCM_IOCTL_USER_PVERSION: u32 = 0x4004_4104;
const PCM_IOCTL_HW_REFINE: u32 = 0xc260_4110;
const PCM_IOCTL_HW_PARAMS: u32 = 0xc260_4111;
const PCM_IOCTL_HW_FREE: u32 = 0x4112;
const PCM_IOCTL_SW_PARAMS: u32 = 0xc088_4113;
const PCM_IOCTL_STATUS: u32 = 0x8098_4120;
const PCM_IOCTL_DELAY: u32 = 0x8008_4121;
const PCM_IOCTL_HWSYNC: u32 = 0x4122;
const PCM_IOCTL_SYNC_PTR: u32 = 0xc088_4123;
const PCM_IOCTL_STATUS_EXT: u32 = 0xc098_4124;
const PCM_IOCTL_CHANNEL_INFO: u32 = 0x8018_4132;
const PCM_IOCTL_PREPARE: u32 = 0x4140;
const PCM_IOCTL_RESET: u32 = 0x4141;
const PCM_IOCTL_START: u32 = 0x4142;
const PCM_IOCTL_DROP: u32 = 0x4143;
const PCM_IOCTL_DRAIN: u32 = 0x4144;
const PCM_IOCTL_PAUSE: u32 = 0x4004_4145;
const PCM_IOCTL_REWIND: u32 = 0x4008_4146;
const PCM_IOCTL_RESUME: u32 = 0x4147;
const PCM_IOCTL_XRUN: u32 = 0x4148;
const PCM_IOCTL_FORWARD: u32 = 0x4008_4149;
const PCM_IOCTL_WRITEI_FRAMES: u32 = 0x4018_4150;
const PCM_IOCTL_READI_FRAMES: u32 = 0x8018_4151;
const PCM_IOCTL_WRITEN_FRAMES: u32 = 0x4018_4152;
const PCM_IOCTL_READN_FRAMES: u32 = 0x8018_4153;
const PCM_IOCTL_LINK: u32 = 0x4004_4160;
const PCM_IOCTL_UNLINK: u32 = 0x4161;

// Control ioctls.
const CTL_IOCTL_PVERSION: u32 = 0x8004_5500;
const CTL_IOCTL_CARD_INFO: u32 = 0x8178_5501;
const CTL_IOCTL_ELEM_LIST: u32 = 0xc050_5510;
const CTL_IOCTL_ELEM_INFO: u32 = 0xc110_5511;
const CTL_IOCTL_ELEM_READ: u32 = 0xc4c8_5512;
const CTL_IOCTL_ELEM_WRITE: u32 = 0xc4c8_5513;
const CTL_IOCTL_ELEM_LOCK: u32 = 0x4040_5514;
const CTL_IOCTL_ELEM_UNLOCK: u32 = 0x4040_5515;
const CTL_IOCTL_SUBSCRIBE_EVENTS: u32 = 0xc004_5516;
const CTL_IOCTL_ELEM_ADD: u32 = 0xc110_5517;
const CTL_IOCTL_ELEM_REPLACE: u32 = 0xc110_5518;
const CTL_IOCTL_ELEM_REMOVE: u32 = 0xc040_5519;
const CTL_IOCTL_TLV_READ: u32 = 0xc008_551a;
const CTL_IOCTL_TLV_WRITE: u32 = 0xc008_551b;
const CTL_IOCTL_TLV_COMMAND: u32 = 0xc008_551c;
const CTL_IOCTL_PCM_NEXT_DEVICE: u32 = 0x8004_5530;
const CTL_IOCTL_PCM_INFO: u32 = 0xc120_5531;
const CTL_IOCTL_PCM_PREFER_SUBDEVICE: u32 = 0x4004_5532;
const CTL_IOCTL_POWER: u32 = 0xc004_55d0;
const CTL_IOCTL_POWER_STATE: u32 = 0x8004_55d1;

// Timer ioctls.
const TIMER_IOCTL_PVERSION: u32 = 0x8004_5400;
const TIMER_IOCTL_NEXT_DEVICE: u32 = 0xc014_5401;
const TIMER_IOCTL_TREAD: u32 = 0x4004_5402;
const TIMER_IOCTL_SELECT: u32 = 0x4034_5410;
const TIMER_IOCTL_INFO: u32 = 0x80e8_5411;
const TIMER_IOCTL_PARAMS: u32 = 0x4050_5412;
const TIMER_IOCTL_STATUS: u32 = 0x8060_5414;
const TIMER_IOCTL_START: u32 = 0x54a0;
const TIMER_IOCTL_STOP: u32 = 0x54a1;
const TIMER_IOCTL_CONTINUE: u32 = 0x54a2;
const TIMER_IOCTL_PAUSE: u32 = 0x54a3;

const PROTOCOL_VERSION: i32 = (2 << 16) | (0 << 8) | 9;
const CTL_ELEM_IFACE_MIXER: u32 = 2;
const CTL_ELEM_TYPE_INTEGER: u32 = 2;
const CTL_ELEM_ACCESS_READ: u32 = 1;
const CTL_ELEM_ACCESS_WRITE: u32 = 2;
const VOLUME_MAX: i64 = 100;

const PCM_INFO_FLAGS: u32 = 0x0000_0100 | 0x0001_0000; // INTERLEAVED | BLOCK_TRANSFER

#[derive(Clone, Copy)]
struct Pcm {
    open: bool,
    pid: u32,
    state: u32,
    buffer_frames: u64,
    period_frames: u64,
    rate: u32,
    channels: u32,
    format: u32,
    boundary: u64,
    avail_min: u64,
    start_threshold: u64,
    stop_threshold: u64,
    silence_threshold: u64,
    silence_size: u64,
    avail_max: u64,
    xruns: u64,
}

impl Pcm {
    const fn empty() -> Self {
        Pcm {
            open: false,
            pid: 0,
            state: ST_OPEN,
            buffer_frames: MAX_BUFFER_FRAMES,
            period_frames: PERIOD_FRAMES,
            rate: RATE,
            channels: CHANNELS,
            format: FORMAT_S16_LE,
            boundary: DEFAULT_BOUNDARY,
            avail_min: PERIOD_FRAMES,
            start_threshold: 1,
            stop_threshold: MAX_BUFFER_FRAMES,
            silence_threshold: 0,
            silence_size: 0,
            avail_max: 0,
            xruns: 0,
        }
    }
}

static PCM_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut PCM: Pcm = Pcm::empty();

#[inline]
unsafe fn pcm() -> &'static mut Pcm {
    &mut *addr_of_mut!(PCM)
}

#[derive(Clone, Copy)]
struct Timer {
    selected: bool,
    running: bool,
    resolution: u32,
    ticks: u32,
    last_ms: u64,
    lost: u32,
    overrun: u32,
    queue: u32,
}

impl Timer {
    const fn empty() -> Self {
        Timer {
            selected: false,
            running: false,
            resolution: 1_000_000,
            ticks: 0,
            last_ms: 0,
            lost: 0,
            overrun: 0,
            queue: 0,
        }
    }
}

static TIMER_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut TIMER: Timer = Timer::empty();

#[inline]
unsafe fn timer() -> &'static mut Timer {
    &mut *addr_of_mut!(TIMER)
}

// ---------------------------------------------------------------------------
// User-buffer helpers
// ---------------------------------------------------------------------------

unsafe fn read_user<const N: usize>(pml4: u64, arg: u64) -> Result<[u8; N], i64> {
    if arg == 0 {
        return Err(EFAULT);
    }
    let mut b = [0u8; N];
    if crate::linux::copy_from_user(pml4, arg, &mut b).is_err() {
        return Err(EFAULT);
    }
    Ok(b)
}

unsafe fn write_user(pml4: u64, arg: u64, data: &[u8]) -> i64 {
    if arg == 0 {
        return EFAULT;
    }
    if crate::linux::write_user(pml4, arg, data).is_err() {
        EFAULT
    } else {
        0
    }
}

#[inline]
fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn i32_at(b: &[u8], off: usize) -> i32 {
    u32_at(b, off) as i32
}

#[inline]
fn u64_at(b: &[u8], off: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(a)
}

#[inline]
fn i64_at(b: &[u8], off: usize) -> i64 {
    u64_at(b, off) as i64
}

#[inline]
fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_i32(b: &mut [u8], off: usize, v: i32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_i64(b: &mut [u8], off: usize, v: i64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn put_str(b: &mut [u8], off: usize, len: usize, s: &str) {
    let n = s.len().min(len.saturating_sub(1));
    b[off..off + n].copy_from_slice(&s.as_bytes()[..n]);
    b[off + n] = 0;
}

fn put_timespec_ms(b: &mut [u8], off: usize, ms: u64) {
    put_i64(b, off, (ms / 1000) as i64);
    put_i64(b, off + 8, ((ms % 1000) * 1_000_000) as i64);
}

// ---------------------------------------------------------------------------
// PCM substream
// ---------------------------------------------------------------------------

/// Allocate the playback substream for a new `open(2)`.  Called from the
/// devtmpfs open hook so a second open (or an active software-mixer client)
/// fails with `EBUSY` instead of silently sharing the DMA engine.
pub fn pcm_open() -> Result<(), i64> {
    if !hda::present() {
        return Err(ENODEV);
    }
    let r = {
        let _g = PCM_LOCK.lock();
        unsafe {
            if pcm().open {
                Err(EBUSY)
            } else if crate::hda::audio::active_clients() != 0 {
                Err(EBUSY)
            } else if !hda::alsa_acquire() {
                Err(EBUSY)
            } else {
                *pcm() = Pcm::empty();
                pcm().open = true;
                pcm().pid = crate::sched::current_pid();
                pcm().state = ST_OPEN;
                Ok(())
            }
        }
    };
    if r.is_ok() {
        crate::kprintln!(
            "alsa: pcm open pid {} (playback, 48 kHz S16LE stereo)",
            unsafe { pcm().pid }
        );
    }
    r
}

/// Release the substream on the last close of the open description.
pub fn pcm_release() {
    let released = {
        let _g = PCM_LOCK.lock();
        unsafe {
            if !pcm().open {
                false
            } else {
                pcm().open = false;
                pcm().state = ST_OPEN;
                hda::alsa_release();
                true
            }
        }
    };
    if released {
        crate::kprintln!("alsa: pcm release");
    }
}

/// Poll readiness: playback wakes on space; XRUN is reported readable so
/// `snd_pcm_wait` can return the error instead of sleeping forever.
pub fn pcm_writable() -> bool {
    let _g = PCM_LOCK.lock();
    unsafe {
        let p = pcm();
        if !p.open || p.state == ST_PAUSED {
            return false;
        }
        if p.state == ST_XRUN {
            // Wake a waiter so its next transfer reports EPIPE and can
            // prepare/recover instead of sleeping until the poll timeout.
            return true;
        }
        let (_, _, _, avail) = update_hw(p);
        if p.state == ST_XRUN {
            return true;
        }
        avail >= p.avail_min.max(1)
    }
}

pub fn pcm_readable() -> bool {
    let _g = PCM_LOCK.lock();
    unsafe { pcm().open && pcm().state == ST_XRUN }
}

/// Fold the HDA LPIB into the ALSA pointers.  Caller holds `PCM_LOCK`.
unsafe fn update_hw(p: &mut Pcm) -> (u64, u64, u64, u64) {
    let (write_bytes, played_bytes) = hda::alsa_position();
    let appl = write_bytes / 4;
    let hw_raw = played_bytes / 4;
    if p.state == ST_RUNNING {
        if hw_raw >= appl {
            // The DMA reached (or passed) the producer.  Zero the free region
            // so a looping BDL cannot splice stale samples into the stream.
            hda::alsa_zero_free();
        }
        if hw_raw > appl {
            p.state = ST_XRUN;
            p.xruns = p.xruns.saturating_add(1);
            hda::alsa_stop();
            hda::alsa_zero_free();
        }
    }
    let hw = hw_raw.min(appl);
    let delay = appl.saturating_sub(hw);
    let avail = p.buffer_frames.saturating_sub(delay);
    if avail > p.avail_max {
        p.avail_max = avail;
    }
    (appl, hw, delay, avail)
}

fn state_name(state: u32) -> &'static str {
    match state {
        ST_OPEN => "OPEN",
        ST_SETUP => "SETUP",
        ST_PREPARED => "PREPARED",
        ST_RUNNING => "RUNNING",
        ST_XRUN => "XRUN",
        ST_DRAINING => "DRAINING",
        ST_PAUSED => "PAUSED",
        _ => "?",
    }
}

fn pcm_info_bytes(device: u32, stream: i32) -> [u8; 288] {
    let mut b = [0u8; 288];
    put_u32(&mut b, 0, device);
    put_u32(&mut b, 4, 0);
    put_i32(&mut b, 8, stream);
    put_i32(&mut b, 12, 0);
    put_str(&mut b, 16, 64, "FerrumHDA");
    put_str(&mut b, 80, 80, "Ferrum HDA PCM");
    put_str(&mut b, 160, 32, "playback 0");
    put_u32(&mut b, 200, 1);
    put_u32(&mut b, 204, 1);
    b
}

fn pcm_hw_interval(b: &mut [u8], idx: usize, min: u32, max: u32) {
    let off = 260 + idx * 12;
    put_u32(b, off, min);
    put_u32(b, off + 4, max);
    put_u32(b, off + 8, 1 << 2); // integer, closed
}

fn pcm_refine(b: &mut [u8]) -> i64 {
    let rmask = u32_at(b, 512);
    // Access / format / subformat masks.
    let supported = [
        1u32 << ACCESS_RW_INTERLEAVED,
        1u32 << FORMAT_S16_LE,
        1u32 << SUBFORMAT_STD,
    ];
    for (k, sup) in supported.iter().enumerate() {
        let off = 4 + k * 32;
        let mut bits0 = u32_at(b, off);
        if rmask & (1 << k) != 0 {
            bits0 &= *sup;
        }
        if bits0 == 0 {
            return EINVAL;
        }
        put_u32(b, off, bits0);
        for w in 1..8 {
            put_u32(b, off + w * 4, 0);
        }
    }
    // Supported intervals: sample/frame bits, channels, rate, period time,
    // period size/bytes, periods, buffer time/size/bytes, tick time.
    let vals: [(u32, u32); 12] = [
        (16, 16),
        (32, 32),
        (CHANNELS, CHANNELS),
        (RATE, RATE),
        (42_666, 42_666),
        (PERIOD_FRAMES as u32, PERIOD_FRAMES as u32),
        (8192, 8192),
        (4, 16),
        (170_666, 682_666),
        (MIN_BUFFER_FRAMES as u32, MAX_BUFFER_FRAMES as u32),
        (32768, 131_072),
        (0, 0),
    ];
    for (k, (smin, smax)) in vals.iter().enumerate() {
        let off = 260 + k * 12;
        if rmask & (1 << (8 + k)) != 0 {
            let imin = u32_at(b, off);
            let imax = u32_at(b, off + 4);
            let min = imin.max(*smin);
            let max = imax.min(*smax);
            if min > max {
                return EINVAL;
            }
            put_u32(b, off, min);
            put_u32(b, off + 4, max);
            put_u32(b, off + 8, 1 << 2);
        } else {
            // No new constraint: keep the caller's (already refined) interval,
            // but reject one that does not intersect the hardware set.
            let imin = u32_at(b, off);
            let imax = u32_at(b, off + 4);
            if imax < *smin || imin > *smax || imin > imax {
                return EINVAL;
            }
        }
    }
    put_u32(b, 512, 0); // rmask
    put_u32(b, 516, 0xffff_ffff); // cmask: every parameter was considered
    put_u32(b, 520, PCM_INFO_FLAGS);
    put_u32(b, 524, 16);
    put_u32(b, 528, RATE);
    put_u32(b, 532, 1);
    put_u64(b, 536, 0);
    0
}

fn pcm_hw_params(b: &mut [u8]) -> i64 {
    // The refined request must still contain the single supported access,
    // format, subformat, channel count, rate and period size.
    if u32_at(b, 4) & (1 << ACCESS_RW_INTERLEAVED) == 0
        || u32_at(b, 4 + 32) & (1 << FORMAT_S16_LE) == 0
        || u32_at(b, 4 + 64) & (1 << SUBFORMAT_STD) == 0
    {
        return EINVAL;
    }
    let ch_min = u32_at(b, 260 + 2 * 12);
    let ch_max = u32_at(b, 260 + 2 * 12 + 4);
    let rate_min = u32_at(b, 260 + 3 * 12);
    let rate_max = u32_at(b, 260 + 3 * 12 + 4);
    let per_min = u32_at(b, 260 + 5 * 12);
    let per_max = u32_at(b, 260 + 5 * 12 + 4);
    let buf_min = u32_at(b, 260 + 9 * 12);
    let buf_max = u32_at(b, 260 + 9 * 12 + 4);
    if !(ch_min..=ch_max).contains(&CHANNELS)
        || !(rate_min..=rate_max).contains(&RATE)
        || !(per_min..=per_max).contains(&(PERIOD_FRAMES as u32))
    {
        return EINVAL;
    }
    let mut buffer = MAX_BUFFER_FRAMES as u32;
    if buffer < buf_min {
        buffer = buf_min;
    }
    if buffer > buf_max {
        buffer = buf_max;
    }
    // The BDL period is 2048 frames; round down to a whole number of periods.
    buffer -= buffer % PERIOD_FRAMES as u32;
    if buffer < MIN_BUFFER_FRAMES as u32
        || buffer > MAX_BUFFER_FRAMES as u32
        || buffer % PERIOD_FRAMES as u32 != 0
    {
        return EINVAL;
    }
    if !hda::alsa_program(buffer as usize * 4) {
        return EIO;
    }
    // Echo the exact chosen configuration.
    for k in 0..3 {
        let off = 4 + k * 32;
        let sup = [1u32 << ACCESS_RW_INTERLEAVED, 1u32 << FORMAT_S16_LE, 1u32 << SUBFORMAT_STD][k];
        put_u32(b, off, sup);
        for w in 1..8 {
            put_u32(b, off + w * 4, 0);
        }
    }
    let vals: [(u32, u32); 12] = [
        (16, 16),
        (32, 32),
        (CHANNELS, CHANNELS),
        (RATE, RATE),
        (42_666, 42_666),
        (PERIOD_FRAMES as u32, PERIOD_FRAMES as u32),
        (8192, 8192),
        (buffer / PERIOD_FRAMES as u32, buffer / PERIOD_FRAMES as u32),
        (
            (buffer * 1_000_000 / RATE) as u32,
            (buffer * 1_000_000 / RATE) as u32,
        ),
        (buffer, buffer),
        (buffer * 4, buffer * 4),
        (0, 0),
    ];
    for (k, (min, max)) in vals.iter().enumerate() {
        pcm_hw_interval(b, k, *min, *max);
    }
    put_u32(b, 512, 0);
    put_u32(b, 516, 0xffff_ffff);
    put_u32(b, 520, PCM_INFO_FLAGS);
    put_u32(b, 524, 16);
    put_u32(b, 528, RATE);
    put_u32(b, 532, 1);
    put_u64(b, 536, 0);
    let _g = PCM_LOCK.lock();
    unsafe {
        let p = pcm();
        p.state = ST_SETUP;
        p.buffer_frames = buffer as u64;
        p.period_frames = PERIOD_FRAMES;
        p.rate = RATE;
        p.channels = CHANNELS;
        p.format = FORMAT_S16_LE;
        p.avail_max = 0;
        p.boundary = DEFAULT_BOUNDARY;
    }
    0
}

fn pcm_status_bytes(state: u32, appl: u64, hw: u64, delay: u64, avail: u64, avail_max: u64) -> [u8; 152] {
    let mut b = [0u8; 152];
    let ms = crate::pit::uptime_ms();
    put_u32(&mut b, 0, state);
    put_timespec_ms(&mut b, 8, ms);
    put_timespec_ms(&mut b, 24, ms);
    put_u64(&mut b, 40, appl);
    put_u64(&mut b, 48, hw);
    put_i64(&mut b, 56, delay as i64);
    put_u64(&mut b, 64, avail);
    put_u64(&mut b, 72, avail_max);
    put_u32(&mut b, 88, state);
    b
}

/// DRAIN: wait, bounded, for the DMA engine to consume every queued frame.
/// The free region is zeroed first so the looping BDL plays silence instead
/// of the previous contents if the producer is briefly ahead of the reader.
fn pcm_drain() -> i64 {
    let (mut state, mut queued) = {
        let _g = PCM_LOCK.lock();
        unsafe {
            let p = pcm();
            if !p.open {
                return EBADFD;
            }
            let (_, _, _, _) = update_hw(p);
            (p.state, hda::alsa_queued_frames())
        }
    };
    if state == ST_PREPARED {
        if queued > 0 {
            if !hda::alsa_start() {
                return EIO;
            }
            let _g = PCM_LOCK.lock();
            unsafe {
                pcm().state = ST_RUNNING;
            }
            state = ST_RUNNING;
        } else {
            let _g = PCM_LOCK.lock();
            unsafe {
                pcm().state = ST_SETUP;
            }
            return 0;
        }
    }
    if state != ST_RUNNING {
        let _g = PCM_LOCK.lock();
        unsafe {
            pcm().state = ST_SETUP;
        }
        return 0;
    }
    {
        let _g = PCM_LOCK.lock();
        unsafe {
            pcm().state = ST_DRAINING;
        }
    }
    hda::alsa_zero_free();
    let deadline = crate::pit::ticks().saturating_add(30_000);
    loop {
        let q = hda::alsa_queued_frames();
        if q == 0 {
            break;
        }
        if crate::linux::signal_pending() {
            hda::alsa_stop();
            let _g = PCM_LOCK.lock();
            unsafe {
                pcm().state = ST_SETUP;
            }
            return EINTR;
        }
        if crate::pit::ticks() >= deadline {
            hda::alsa_stop();
            let _g = PCM_LOCK.lock();
            unsafe {
                pcm().state = ST_SETUP;
            }
            return ETIMEDOUT;
        }
        crate::linux::block_ticks(1);
    }
    hda::alsa_stop();
    hda::alsa_zero_free();
    let _g = PCM_LOCK.lock();
    unsafe {
        let p = pcm();
        p.state = ST_SETUP;
        p.avail_max = p.buffer_frames;
    }
    0
}

fn pcm_writei(pml4: u64, arg: u64, nonblock: bool) -> i64 {
    let Ok(b) = (unsafe { read_user::<24>(pml4, arg) }) else {
        return EFAULT;
    };
    let user_buf = u64_at(&b, 8);
    let frames = u64_at(&b, 16);
    let (channels, state) = {
        let _g = PCM_LOCK.lock();
        unsafe {
            let p = pcm();
            if !p.open {
                return EBADFD;
            }
            (p.channels, p.state)
        }
    };
    if state != ST_PREPARED && state != ST_RUNNING {
        return EBADFD;
    }
    if frames == 0 {
        return unsafe { write_user(pml4, arg, &b) };
    }
    if frames > (1u64 << 24) {
        return EINVAL;
    }
    if channels != CHANNELS {
        return EINVAL;
    }
    let (vol_l, vol_r) = hda::master_volume();
    let mut copied: u64 = 0;
    let deadline = crate::pit::ticks().saturating_add(10_000);
    while copied < frames {
        {
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return if copied == 0 { EBADFD } else { copied as i64 };
                }
                if p.state == ST_XRUN {
                    return if copied == 0 { EPIPE } else { copied as i64 };
                }
            }
        }
        let n = unsafe {
            hda::alsa_write_user(
                pml4,
                user_buf + copied * 4,
                frames - copied,
                vol_l,
                vol_r,
            )
        };
        if n < 0 {
            return if copied == 0 { n } else { copied as i64 };
        }
        if n > 0 {
            copied += n as u64;
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if p.open && p.state == ST_PREPARED {
                    p.state = ST_RUNNING;
                }
            }
            continue;
        }
        if nonblock {
            return if copied == 0 { EAGAIN } else { copied as i64 };
        }
        if crate::linux::signal_pending() {
            return if copied == 0 { EINTR } else { copied as i64 };
        }
        if crate::pit::ticks() >= deadline {
            return if copied == 0 { ETIMEDOUT } else { copied as i64 };
        }
        crate::linux::block_ticks(1);
    }
    let rb = copied.to_le_bytes();
    unsafe { write_user(pml4, arg, &rb) }
}

fn pcm_sync_ptr(pml4: u64, arg: u64) -> i64 {
    let Ok(mut b) = (unsafe { read_user::<136>(pml4, arg) }) else {
        return EFAULT;
    };
    let flags = u32_at(&b, 0);
    let (state, appl, hw, avail_min, boundary) = {
        let _g = PCM_LOCK.lock();
        unsafe {
            let p = pcm();
            if !p.open {
                return EBADFD;
            }
            let (appl, hw, _delay, _avail) = update_hw(p);
            (p.state, appl, hw, p.avail_min, p.boundary)
        }
    };
    let boundary = if boundary == 0 { DEFAULT_BOUNDARY } else { boundary };
    let ms = crate::pit::uptime_ms();
    for i in 8..72 {
        b[i] = 0;
    }
    put_u32(&mut b, 8, state);
    put_u32(&mut b, 12, 0);
    put_u64(&mut b, 16, hw % boundary);
    put_timespec_ms(&mut b, 24, ms);
    put_u32(&mut b, 40, state);
    put_timespec_ms(&mut b, 48, ms);
    if flags & 2 != 0 {
        put_u64(&mut b, 72, appl % boundary);
    }
    if flags & 4 != 0 {
        put_u64(&mut b, 80, avail_min);
    }
    unsafe { write_user(pml4, arg, &b) }
}

fn pcm_ioctl_inner(cmd: u32, arg: u64, pml4: u64, nonblock: bool) -> i64 {
    match cmd {
        PCM_IOCTL_PVERSION => {
            if arg == 0 {
                return EFAULT;
            }
            unsafe { write_user(pml4, arg, &PROTOCOL_VERSION.to_le_bytes()) }
        }
        PCM_IOCTL_INFO => {
            let b = pcm_info_bytes(0, 0);
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_TSTAMP | PCM_IOCTL_TTSTAMP => {
            let _ = unsafe { read_user::<4>(pml4, arg) };
            0
        }
        PCM_IOCTL_USER_PVERSION => {
            let _ = unsafe { read_user::<4>(pml4, arg) };
            0
        }
        PCM_IOCTL_HW_REFINE => {
            let Ok(mut b) = (unsafe { read_user::<608>(pml4, arg) }) else {
                return EFAULT;
            };
            let e = pcm_refine(&mut b);
            if e != 0 {
                return e;
            }
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_HW_PARAMS => {
            let Ok(mut b) = (unsafe { read_user::<608>(pml4, arg) }) else {
                return EFAULT;
            };
            let e = pcm_hw_params(&mut b);
            if e != 0 {
                return e;
            }
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_HW_FREE => {
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return EBADFD;
                }
                hda::alsa_stop();
                p.state = ST_OPEN;
                p.buffer_frames = MAX_BUFFER_FRAMES;
                p.avail_max = 0;
            }
            0
        }
        PCM_IOCTL_SW_PARAMS => {
            let Ok(mut b) = (unsafe { read_user::<136>(pml4, arg) }) else {
                return EFAULT;
            };
            let boundary = u64_at(&b, 64);
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return EBADFD;
                }
                if boundary != 0 {
                    if boundary < p.buffer_frames {
                        return EINVAL;
                    }
                    p.boundary = boundary;
                }
                p.avail_min = u64_at(&b, 16);
                p.start_threshold = u64_at(&b, 32);
                p.stop_threshold = u64_at(&b, 40);
                p.silence_threshold = u64_at(&b, 48);
                p.silence_size = u64_at(&b, 56);
            }
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_STATUS | PCM_IOCTL_STATUS_EXT => {
            let (state, appl, hw, delay, avail, avail_max, boundary) = {
                let _g = PCM_LOCK.lock();
                unsafe {
                    let p = pcm();
                    if !p.open {
                        return EBADFD;
                    }
                    let (appl, hw, delay, avail) = update_hw(p);
                    (p.state, appl, hw, delay, avail, p.avail_max, p.boundary)
                }
            };
            let boundary = if boundary == 0 { DEFAULT_BOUNDARY } else { boundary };
            let b = pcm_status_bytes(
                state,
                appl % boundary,
                hw % boundary,
                delay,
                avail,
                avail_max,
            );
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_DELAY => {
            let delay = {
                let _g = PCM_LOCK.lock();
                unsafe {
                    let p = pcm();
                    if !p.open {
                        return EBADFD;
                    }
                    let (_, _, delay, _) = update_hw(p);
                    delay
                }
            };
            let b = (delay as i64).to_le_bytes();
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_HWSYNC => {
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return EBADFD;
                }
                let _ = update_hw(p);
            }
            0
        }
        PCM_IOCTL_SYNC_PTR => pcm_sync_ptr(pml4, arg),
        PCM_IOCTL_CHANNEL_INFO => ENOTTY,
        PCM_IOCTL_PREPARE => {
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return EBADFD;
                }
                if !hda::alsa_prepare() {
                    return EIO;
                }
                p.state = ST_PREPARED;
                p.avail_max = 0;
            }
            0
        }
        PCM_IOCTL_RESET => {
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return EBADFD;
                }
                let _ = hda::alsa_prepare();
                p.state = ST_SETUP;
                p.avail_max = 0;
            }
            0
        }
        PCM_IOCTL_START => {
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return EBADFD;
                }
                if !hda::alsa_start() {
                    return EIO;
                }
                p.state = ST_RUNNING;
            }
            0
        }
        PCM_IOCTL_DROP => {
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return EBADFD;
                }
                let _ = hda::alsa_prepare();
                p.state = ST_SETUP;
                p.avail_max = 0;
            }
            0
        }
        PCM_IOCTL_DRAIN => pcm_drain(),
        PCM_IOCTL_PAUSE => {
            let Ok(b) = (unsafe { read_user::<4>(pml4, arg) }) else {
                return EFAULT;
            };
            let pause = i32_at(&b, 0) != 0;
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return EBADFD;
                }
                if pause {
                    hda::alsa_stop();
                    p.state = ST_PAUSED;
                } else {
                    if !hda::alsa_start() {
                        return EIO;
                    }
                    p.state = ST_RUNNING;
                }
            }
            0
        }
        PCM_IOCTL_RESUME => {
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return EBADFD;
                }
                if !hda::alsa_start() {
                    return EIO;
                }
                p.state = ST_RUNNING;
            }
            0
        }
        PCM_IOCTL_XRUN => {
            let _g = PCM_LOCK.lock();
            unsafe {
                let p = pcm();
                if !p.open {
                    return EBADFD;
                }
                hda::alsa_stop();
                p.state = ST_XRUN;
                p.xruns = p.xruns.saturating_add(1);
            }
            0
        }
        PCM_IOCTL_REWIND | PCM_IOCTL_FORWARD => ENOTTY,
        PCM_IOCTL_WRITEI_FRAMES => pcm_writei(pml4, arg, nonblock),
        PCM_IOCTL_READI_FRAMES | PCM_IOCTL_READN_FRAMES => EBADFD,
        PCM_IOCTL_WRITEN_FRAMES => ENOTTY,
        PCM_IOCTL_LINK | PCM_IOCTL_UNLINK => ENOTTY,
        _ => ENOTTY,
    }
}

/// Entry from devfs for `/dev/snd/pcmC0D0p`.
pub unsafe fn pcm_ioctl(cmd: u32, arg: u64, pml4: u64, nonblock: bool) -> i64 {
    let ret = pcm_ioctl_inner(cmd, arg, pml4, nonblock);
    if ret < 0 && cmd != PCM_IOCTL_DELAY && cmd != PCM_IOCTL_STATUS && cmd != PCM_IOCTL_SYNC_PTR {
        crate::kprintln!(
            "alsa: pcm ioctl {:#x} -> {} (state {})",
            cmd,
            ret,
            {
                let _g = PCM_LOCK.lock();
                unsafe { state_name(pcm().state) }
            }
        );
    }
    ret
}

/// `read(2)` on the playback PCM: there is no capture path.
pub fn pcm_read() -> i64 {
    EBADFD
}

/// `write(2)` on the PCM node is not an ALSA transfer; the hw plugin uses
/// WRITEI_FRAMES.
pub fn pcm_write() -> i64 {
    EBADFD
}

// ---------------------------------------------------------------------------
// Control device
// ---------------------------------------------------------------------------

fn ctl_matches_id(b: &[u8]) -> bool {
    let numid = u32_at(b, 0);
    if numid == 1 {
        return true;
    }
    let name = &b[16..60];
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    name[..end].starts_with(b"Master Playback Volume")
}

fn ctl_fill_elem_id(b: &mut [u8], off: usize) {
    put_u32(b, off, 1);
    put_u32(b, off + 4, CTL_ELEM_IFACE_MIXER);
    put_u32(b, off + 8, 0);
    put_u32(b, off + 12, 0);
    for i in off + 16..off + 60 {
        b[i] = 0;
    }
    put_str(b, off + 16, 44, "Master Playback Volume");
    put_u32(b, off + 60, 0);
}

fn ctl_card_info_bytes() -> [u8; 376] {
    let mut b = [0u8; 376];
    put_u32(&mut b, 0, 0);
    put_str(&mut b, 8, 16, "FERRUM");
    put_str(&mut b, 24, 16, "FerrumHDA");
    put_str(&mut b, 40, 32, "Ferrum HDA");
    put_str(&mut b, 72, 80, "FerrumOS Intel HDA");
    put_str(&mut b, 168, 80, "Ferrum Mixer");
    put_str(&mut b, 248, 128, "HDA:8086:2668");
    b
}

fn ctl_ioctl_inner(cmd: u32, arg: u64, pml4: u64) -> i64 {
    match cmd {
        CTL_IOCTL_PVERSION => {
            if arg == 0 {
                return EFAULT;
            }
            unsafe { write_user(pml4, arg, &PROTOCOL_VERSION.to_le_bytes()) }
        }
        CTL_IOCTL_CARD_INFO => {
            let b = ctl_card_info_bytes();
            unsafe { write_user(pml4, arg, &b) }
        }
        CTL_IOCTL_ELEM_LIST => {
            let Ok(mut b) = (unsafe { read_user::<80>(pml4, arg) }) else {
                return EFAULT;
            };
            let offset = u32_at(&b, 0);
            let space = u32_at(&b, 4);
            let count = if offset < 1 { 1u32 } else { 0 };
            let used = count;
            put_u32(&mut b, 8, used);
            put_u32(&mut b, 12, 1);
            if used != 0 && space != 0 {
                let pids = u64_at(&b, 16);
                if pids == 0 {
                    return EFAULT;
                }
                let mut id = [0u8; 64];
                ctl_fill_elem_id(&mut id, 0);
                if unsafe { crate::linux::write_user(pml4, pids, &id) }.is_err() {
                    return EFAULT;
                }
            }
            unsafe { write_user(pml4, arg, &b) }
        }
        CTL_IOCTL_ELEM_INFO => {
            let Ok(mut b) = (unsafe { read_user::<272>(pml4, arg) }) else {
                return EFAULT;
            };
            if !ctl_matches_id(&b) {
                return ENOENT;
            }
            ctl_fill_elem_id(&mut b, 0);
            put_u32(&mut b, 64, CTL_ELEM_TYPE_INTEGER);
            put_u32(&mut b, 68, CTL_ELEM_ACCESS_READ | CTL_ELEM_ACCESS_WRITE);
            put_u32(&mut b, 72, 2);
            put_u32(&mut b, 80, 0);
            put_u32(&mut b, 88, VOLUME_MAX as u32);
            put_u32(&mut b, 96, 1);
            unsafe { write_user(pml4, arg, &b) }
        }
        CTL_IOCTL_ELEM_READ => {
            let Ok(mut b) = (unsafe { read_user::<1224>(pml4, arg) }) else {
                return EFAULT;
            };
            if !ctl_matches_id(&b) {
                return ENOENT;
            }
            ctl_fill_elem_id(&mut b, 0);
            let (l, r) = hda::master_volume();
            put_i64(&mut b, 72, l as i64);
            put_i64(&mut b, 80, r as i64);
            unsafe { write_user(pml4, arg, &b) }
        }
        CTL_IOCTL_ELEM_WRITE => {
            let Ok(mut b) = (unsafe { read_user::<1224>(pml4, arg) }) else {
                return EFAULT;
            };
            if !ctl_matches_id(&b) {
                return ENOENT;
            }
            let l = i64_at(&b, 72).clamp(0, VOLUME_MAX) as u32;
            let r = i64_at(&b, 80).clamp(0, VOLUME_MAX) as u32;
            if !hda::set_master_volume(l, r) {
                return ENODEV;
            }
            let _ = crate::hda::audio::set_master(l, r, false);
            unsafe { write_user(pml4, arg, &b) }
        }
        CTL_IOCTL_ELEM_LOCK | CTL_IOCTL_ELEM_UNLOCK => {
            let _ = unsafe { read_user::<64>(pml4, arg) };
            0
        }
        CTL_IOCTL_SUBSCRIBE_EVENTS => {
            let _ = unsafe { read_user::<4>(pml4, arg) };
            0
        }
        CTL_IOCTL_ELEM_ADD | CTL_IOCTL_ELEM_REPLACE | CTL_IOCTL_ELEM_REMOVE => EPERM,
        CTL_IOCTL_TLV_READ | CTL_IOCTL_TLV_WRITE | CTL_IOCTL_TLV_COMMAND => ENOTTY,
        CTL_IOCTL_PCM_NEXT_DEVICE => {
            let Ok(b) = (unsafe { read_user::<4>(pml4, arg) }) else {
                return EFAULT;
            };
            let device = i32_at(&b, 0);
            if device < 0 {
                let out = 0i32.to_le_bytes();
                unsafe { write_user(pml4, arg, &out) }
            } else {
                ENXIO
            }
        }
        CTL_IOCTL_PCM_INFO => {
            let Ok(mut b) = (unsafe { read_user::<288>(pml4, arg) }) else {
                return EFAULT;
            };
            let device = u32_at(&b, 0);
            let stream = i32_at(&b, 8);
            if device != 0 || stream != 0 {
                return ENOENT;
            }
            b = pcm_info_bytes(0, 0);
            unsafe { write_user(pml4, arg, &b) }
        }
        CTL_IOCTL_PCM_PREFER_SUBDEVICE => {
            // Advisory: libasound passes -1 (default) or a subdevice number.
            let _ = unsafe { read_user::<4>(pml4, arg) };
            0
        }
        CTL_IOCTL_POWER => {
            let _ = unsafe { read_user::<4>(pml4, arg) };
            0
        }
        CTL_IOCTL_POWER_STATE => {
            let b = 0i32.to_le_bytes();
            unsafe { write_user(pml4, arg, &b) }
        }
        _ => ENOTTY,
    }
}

/// Entry from devfs for `/dev/snd/controlC0`.
pub unsafe fn ctl_ioctl(cmd: u32, arg: u64, pml4: u64) -> i64 {
    ctl_ioctl_inner(cmd, arg, pml4)
}

pub fn ctl_pending() -> bool {
    false
}

pub fn ctl_read() -> i64 {
    EAGAIN
}

// ---------------------------------------------------------------------------
// Timer device
// ---------------------------------------------------------------------------

fn timer_info_bytes() -> [u8; 232] {
    let mut b = [0u8; 232];
    put_u32(&mut b, 0, 0);
    put_i32(&mut b, 4, 0);
    put_str(&mut b, 8, 64, "system");
    put_str(&mut b, 72, 80, "Ferrum system timer");
    put_u64(&mut b, 160, 1_000_000);
    b
}

fn timer_ioctl_inner(cmd: u32, arg: u64, pml4: u64) -> i64 {
    match cmd {
        TIMER_IOCTL_PVERSION => {
            if arg == 0 {
                return EFAULT;
            }
            unsafe { write_user(pml4, arg, &PROTOCOL_VERSION.to_le_bytes()) }
        }
        TIMER_IOCTL_SELECT => {
            let Ok(b) = (unsafe { read_user::<52>(pml4, arg) }) else {
                return EFAULT;
            };
            let class = i32_at(&b, 0);
            let device = i32_at(&b, 12);
            // GLOBAL/SYSTEM or CARD/PCM device 0 on card 0.
            let ok = (class == 1 && device == 0)
                || ((class == 2 || class == 3) && i32_at(&b, 8) == 0 && device == 0);
            if !ok {
                return ENODEV;
            }
            let _g = TIMER_LOCK.lock();
            unsafe {
                timer().selected = true;
            }
            0
        }
        TIMER_IOCTL_INFO => {
            let b = timer_info_bytes();
            unsafe { write_user(pml4, arg, &b) }
        }
        TIMER_IOCTL_PARAMS => {
            let Ok(b) = (unsafe { read_user::<80>(pml4, arg) }) else {
                return EFAULT;
            };
            let queue = u32_at(&b, 8);
            if queue != 0 && !(32..=1024).contains(&queue) {
                return EINVAL;
            }
            let _g = TIMER_LOCK.lock();
            unsafe {
                let t = timer();
                t.ticks = u32_at(&b, 4);
                t.queue = queue;
            }
            0
        }
        TIMER_IOCTL_STATUS => {
            let ms = crate::pit::uptime_ms();
            let mut b = [0u8; 96];
            put_timespec_ms(&mut b, 0, ms);
            put_u32(&mut b, 16, 1_000_000);
            let (lost, overrun, queue) = {
                let _g = TIMER_LOCK.lock();
                unsafe {
                    let t = timer();
                    (t.lost, t.overrun, t.queue)
                }
            };
            put_u32(&mut b, 20, lost);
            put_u32(&mut b, 24, overrun);
            put_u32(&mut b, 28, queue);
            unsafe { write_user(pml4, arg, &b) }
        }
        TIMER_IOCTL_START | TIMER_IOCTL_CONTINUE => {
            let _g = TIMER_LOCK.lock();
            unsafe {
                let t = timer();
                t.running = true;
                t.last_ms = crate::pit::uptime_ms();
            }
            0
        }
        TIMER_IOCTL_STOP | TIMER_IOCTL_PAUSE => {
            let _g = TIMER_LOCK.lock();
            unsafe {
                timer().running = false;
            }
            0
        }
        TIMER_IOCTL_TREAD => {
            let _ = unsafe { read_user::<4>(pml4, arg) };
            0
        }
        TIMER_IOCTL_NEXT_DEVICE => ENXIO,
        _ => ENOTTY,
    }
}

/// Entry from devfs for `/dev/snd/timer`.
pub unsafe fn timer_ioctl(cmd: u32, arg: u64, pml4: u64) -> i64 {
    timer_ioctl_inner(cmd, arg, pml4)
}

pub fn timer_pending() -> bool {
    let _g = TIMER_LOCK.lock();
    unsafe { timer().running }
}

/// read(2) on the timer returns one `snd_timer_read` record with the ticks
/// elapsed since the previous record.
pub fn timer_read(pml4: u64, ptr: u64, len: usize) -> i64 {
    if len < 8 {
        return EINVAL;
    }
    let (running, ticks, last) = {
        let _g = TIMER_LOCK.lock();
        unsafe {
            let t = timer();
            (t.running, t.resolution, t.last_ms)
        }
    };
    if !running {
        return EAGAIN;
    }
    let now = crate::pit::uptime_ms();
    let elapsed = now.saturating_sub(last).max(1) as u32;
    let mut b = [0u8; 8];
    put_u32(&mut b, 0, ticks);
    put_u32(&mut b, 4, elapsed);
    if unsafe { crate::linux::write_user(pml4, ptr, &b) }.is_err() {
        return EFAULT;
    }
    let _g = TIMER_LOCK.lock();
    unsafe {
        timer().last_ms = now;
    }
    8
}

/// Boot-time summary for the serial transcript.
pub fn announce() {
    if !hda::present() {
        return;
    }
    let (l, r) = hda::master_volume();
    crate::kprintln!(
        "  alsa: /dev/snd/controlC0 + pcmC0D0p + timer ready: 48 kHz S16LE stereo, 2048-frame periods, 8192..32768-frame ring, Master Playback Volume {}%/{}% (hw amp {})",
        l,
        r,
        if hda::amp_present() { "yes" } else { "no, software gain" }
    );
}
