//! ALSA character-device surface for the Intel HDA playback and monitor
//! capture streams.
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
//!   * `/dev/snd/pcmC0D0c` — one monitor-capture substream with the same
//!     48 kHz S16LE stereo format and 2048-frame periods.  It captures the
//!     actual post-gain frames handed to the HDA DMA engine (playback through
//!     either `/dev/audio`, ALSA or PulseAudio), paced by the consumed-byte
//!     count.  `READI_FRAMES`/`read(2)`, `HW_*`, `SW_PARAMS`,
//!     `PREPARE`/`START`/`DROP`, `PAUSE`/`RESUME`, `STATUS`, `SYNC_PTR`,
//!     `DELAY` and `HWSYNC` are implemented.  The HDA codec has no ADC path
//!     in this driver, so this is a sink monitor loopback, not a microphone;
//!     it never fabricates zero buffers while idle (reads block until played
//!     samples exist);
//!   * `/dev/snd/timer` — a 1 ms system timer with `SELECT`, `INFO`,
//!     `PARAMS`, `STATUS`, `START`, `STOP`, `TREAD` and read(2).
//!
//! There is no capture from a codec ADC, no line-in/microphone route, and no
//! mmap PCM mode (`SNDRV_PCM_INFO_MMAP*` is clear on both substreams);
//! libasound therefore selects RW interleaved transfers, which is the path
//! this module implements.  The playback substream is exclusive, while the
//! capture substream may be open at the same time (an ALSA client can record
//! its own playback, and the PulseAudio server records the monitor while a
//! different client plays).  Every wait is bounded and every user copy
//! happens outside the HDA IRQ-safe lock.

use crate::heap;
use crate::hda;
use crate::sync::IrqSpinLock;
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicBool, Ordering};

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
const ACCESS_MMAP_INTERLEAVED: u32 = 0;
const ACCESS_RW_INTERLEAVED: u32 = 3;
const FORMAT_S16_LE: u32 = 2;
const SUBFORMAT_STD: u32 = 0;
const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
const PERIOD_FRAMES: u64 = 2048;
const MIN_BUFFER_FRAMES: u64 = 8192;
const MAX_BUFFER_FRAMES: u64 = 32768;
const DEFAULT_BOUNDARY: u64 = 1u64 << 62;

/// Kernel monitor FIFO.  It holds the played samples until the client's
/// application pointer drains them.  It is larger than the largest playback
/// ring (128 KiB) plus the largest capture UAPI buffer (512 KiB) so a normal
/// burst of playback queuing cannot overrun an actively reading client.
const CAP_RING_BYTES: usize = 1024 * 1024;
/// Capture UAPI period; the buffer itself is allowed up to
/// `CAP_MAX_BUFFER_FRAMES` because TCG scheduling jitter is much larger than
/// the playback 0.68 s bound.
const CAP_PERIOD_FRAMES: u64 = PERIOD_FRAMES;
/// The monitor FIFO and its client-visible buffer are larger than playback:
/// a TCG guest can briefly starve a capture reader while the DMA engine keeps
/// consuming, and a 0.68 s buffer would turn that scheduling jitter into a
/// spurious overrun.  131072 frames is 2.7 s at 48 kHz stereo.
const CAP_MAX_BUFFER_FRAMES: u64 = 131072;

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

/// `SNDRV_PCM_INFO_MMAP` and `..._MMAP_VALID`: the playback substream now
/// publishes a real mmap ring, so libasound selects the mmap access path when
/// a client asks for `SND_PCM_ACCESS_MMAP_INTERLEAVED`.
const PCM_INFO_MMAP: u32 = 1 << 0; // 0x1
const PCM_INFO_MMAP_VALID: u32 = 1 << 1; // 0x2

// `mmap(2)` offsets defined by the ALSA UAPI (sound/asound.h).  The data ring
// starts at 0; the status/control pages live at synthetic offsets above the
// 32-bit boundary.  There is no SNDRV_PCM_IOCTL_MMAP ioctl in Linux: the
// pages are reached with a plain mmap of the PCM node.
const PCM_MMAP_OFFSET_STATUS_OLD: u64 = 0x8000_0000;
const PCM_MMAP_OFFSET_CONTROL_OLD: u64 = 0x8100_0000;
const PCM_MMAP_OFFSET_STATUS_NEW: u64 = 0x8200_0000;
const PCM_MMAP_OFFSET_CONTROL_NEW: u64 = 0x8300_0000;
/// One page holds each fixed-format page.  The ring mapping is the only
/// variable-length one.
const PCM_MMAP_PAGE: u64 = 4096;

const PCM_INFO_FLAGS: u32 = 0x0000_0100 | 0x0001_0000 | PCM_INFO_MMAP | PCM_INFO_MMAP_VALID;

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
    /// mmap PCM: the client owns `appl_ptr` in the shared control page and the
    /// kernel consumes `0..appl_ptr` frames from the DMA ring.  `mmap_armed`
    /// is only set after the driver itself installed the ring mapping, so an
    /// ordinary RW client can never be driven by a stale shared pointer.
    mmap_armed: bool,
    /// Negotiated hw access: `ACCESS_RW_INTERLEAVED` or
    /// `ACCESS_MMAP_INTERLEAVED`.  A client may not mix them on one runtime,
    /// exactly like a Linux hw PCM.
    access: u32,
    /// Kernel's last known application pointer, in frames since the last
    /// prepare (never wrapped in practice; the boundary is 2^62 frames).
    appl_ptr: u64,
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
            mmap_armed: false,
            access: ACCESS_RW_INTERLEAVED,
            appl_ptr: 0,
        }
    }
}

static PCM_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut PCM: Pcm = Pcm::empty();

#[inline]
unsafe fn pcm() -> &'static mut Pcm {
    &mut *addr_of_mut!(PCM)
}

// ---------------------------------------------------------------------------
// mmap PCM shared pages
// ---------------------------------------------------------------------------
//
// The ALSA UAPI has no "map this PCM" ioctl: a client does a plain `mmap(2)`
// of the PCM device at a synthetic status/control offset, and the driver maps
// the DMA ring at offset 0.  The status page is read-only and the control page
// is read/write, both shared with the kernel.  We keep one page of each for the
// life of the module and map it into every mmap client; because the playback
// substream is exclusive only one client can own the pointers at a time.
//
// Layouts (sound/asound.h): with `__SND_STRUCT_TIME64` (64-bit userspace) the
// status page is
//     u32 state; u32 pad1;
//     u64 hw_ptr;
//     i64 tstamp.sec; i64 tstamp.nsec;
//     u32 suspended_state; u32 pad3;
//     i64 audio_tstamp.sec; i64 audio_tstamp.nsec;
// and the control page is two u64s (`appl_ptr`, `avail_min`).  The 32-bit
// `_OLD` variants differ only in the two timespecs (two i32s each), which is
// why we serve the `_OLD` and `_NEW` offsets from the same page and write the
// appropriate timespec width into it.

/// Status page, `_NEW`/64-bit layout (the one a 64-bit client maps at
/// 0x8200_0000).  `_OLD` maps the same page and reads the smaller timespecs
/// from the same offsets, so the first fields must be identical.
#[repr(C)]
struct MmapStatus {
    state: u32,
    pad1: u32,
    hw_ptr: u64,
    tstamp_sec: i64,
    tstamp_nsec: i64,
    suspended_state: u32,
    pad3: u32,
    audio_sec: i64,
    audio_nsec: i64,
}

#[repr(C)]
struct MmapControl {
    appl_ptr: u64,
    avail_min: u64,
}

const _: () = assert!(core::mem::size_of::<MmapStatus>() <= PCM_MMAP_PAGE as usize);
const _: () = assert!(core::mem::size_of::<MmapControl>() <= PCM_MMAP_PAGE as usize);

struct MmapPages {
    status_pa: u64,
    control_pa: u64,
    /// True once a client mapped the status page.  libasound maps status during
    /// `hw_params`, *before* it arms the data ring, and reads `state` straight
    /// from this page: every state transition must publish while it is mapped
    /// even though `mmap_armed` (the data ring) is still false.
    status_mapped: bool,
}

static MMAP_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut MMAP_PAGES: MmapPages = MmapPages {
    status_pa: 0,
    control_pa: 0,
    status_mapped: false,
};

unsafe fn mmap_status() -> &'static mut MmapStatus {
    &mut *((*addr_of_mut!(MMAP_PAGES)).status_pa as *mut MmapStatus)
}

unsafe fn mmap_control() -> &'static mut MmapControl {
    &mut *((*addr_of_mut!(MMAP_PAGES)).control_pa as *mut MmapControl)
}

/// Allocate the two shared pages once, at first mmap.  A failure leaves mmap
/// support off and the client falls back to RW transfers.
fn mmap_ensure() -> bool {
    if unsafe { (*addr_of_mut!(MMAP_PAGES)).status_pa != 0 } {
        return true;
    }
    let _g = MMAP_LOCK.lock();
    unsafe {
        if (*addr_of_mut!(MMAP_PAGES)).status_pa != 0 {
            return true;
        }
        let Some(status) = crate::pmm::alloc_zeroed_page() else {
            return false;
        };
        let Some(control) = crate::pmm::alloc_zeroed_page() else {
            crate::pmm::free_page(status);
            return false;
        };
        (*addr_of_mut!(MMAP_PAGES)).status_pa = status;
        (*addr_of_mut!(MMAP_PAGES)).control_pa = control;
        true
    }
}

/// True once a playback mmap client armed the shared pointers.
pub fn pcm_mmap_valid() -> bool {
    unsafe { pcm().mmap_armed }
}

/// Release the shared pages at shutdown.
pub fn mmap_shutdown() {
    let _g = MMAP_LOCK.lock();
    unsafe {
        let pages = &mut *addr_of_mut!(MMAP_PAGES);
        if pages.status_pa != 0 {
            crate::pmm::free_page(pages.status_pa);
        }
        if pages.control_pa != 0 {
            crate::pmm::free_page(pages.control_pa);
        }
        pages.status_pa = 0;
        pages.control_pa = 0;
    }
}

/// Monitor-capture substream state.  The byte FIFO is allocated lazily on the
/// first capture open; the pacing fields make captured frames visible only
/// after the DMA engine has actually consumed the matching playback bytes, so
/// `readi`/`poll` see real-time audio instead of a producer burst.
#[derive(Clone, Copy)]
struct Cap {
    ready: bool,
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
    /// FIFO byte ring and number of valid bytes.  `r`/`w` are byte indexes.
    ring: *mut u8,
    r: usize,
    w: usize,
    fill: usize,
    /// Monotonic application-read pointer, in bytes.
    read_total: u64,
    /// Bytes released by the playback position and still unread.
    allowed: u64,
    /// Playback consumed-byte snapshot used to compute the next release.
    last_played: u64,
    /// Producer overflow (why the stream went to XRUN) and the total count.
    overruns: u64,
}

impl Cap {
    const fn empty() -> Self {
        Cap {
            ready: false,
            open: false,
            pid: 0,
            state: ST_OPEN,
            buffer_frames: CAP_MAX_BUFFER_FRAMES,
            period_frames: CAP_PERIOD_FRAMES,
            rate: RATE,
            channels: CHANNELS,
            format: FORMAT_S16_LE,
            boundary: DEFAULT_BOUNDARY,
            avail_min: CAP_PERIOD_FRAMES,
            start_threshold: 1,
            stop_threshold: CAP_MAX_BUFFER_FRAMES,
            silence_threshold: 0,
            silence_size: 0,
            avail_max: 0,
            xruns: 0,
            ring: core::ptr::null_mut(),
            r: 0,
            w: 0,
            fill: 0,
            read_total: 0,
            allowed: 0,
            last_played: 0,
            overruns: 0,
        }
    }
}

static CAP_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut CAP: Cap = Cap::empty();
/// Fast path for the DMA push hooks: avoid taking `CAP_LOCK` while no capture
/// substream is open.
static CAP_ACTIVE: AtomicBool = AtomicBool::new(false);

#[inline]
unsafe fn cap() -> &'static mut Cap {
    &mut *addr_of_mut!(CAP)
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
                pcm().mmap_armed = false;
                // Drop the mapped-status flag: the next client re-maps and
                // re-arms, so a stale "mapped" would publish into a page no
                // one owns.
                (*addr_of_mut!(MMAP_PAGES)).status_mapped = false;
                hda::alsa_release();
                true
            }
        }
    };
    if released {
        crate::kprintln!("alsa: pcm release");
    }
}

/// `mmap(2)` of a PCM node.  The ALSA UAPI defines three mapping shapes on the
/// same fd, selected by the file offset:
///
///   * `0x0000_0000..buffer_bytes` — the DMA ring itself, mapped shared and
///     zero-copy.  A mmap-interleaved client writes samples here and advances
///     `appl_ptr` (in the control page) to publish them.
///   * `0x8000_0000` / `0x8200_0000` — the read-only status page (old 32-bit
///     timespec / new 64-bit timespec; we always fill the 64-bit layout and the
///     old mapping reads the same leading fields).
///   * `0x8100_0000` / `0x8300_0000` — the read/write control page
///     (`appl_ptr`, `avail_min`).
///
/// The first mmap of the ring arms the mmap path and records the negotiated
/// access; a client that negotiated RW access is rejected with `ENOTTY`
/// exactly as Linux would (the hw plugin only mmaps when it asked for mmap
/// access).  Returns the mapped address or a negative errno.
pub unsafe fn map_pcm(
    pml4: u64,
    len: u64,
    off: u64,
    writable: bool,
    va: u64,
    fixed: bool,
) -> i64 {
    if !hda::present() {
        return ENODEV;
    }
    if len == 0 || len & 0xfff != 0 || va & 0xfff != 0 {
        return EINVAL;
    }
    let (open, access, buffer_frames, armed) = {
        let _g = PCM_LOCK.lock();
        let p = pcm();
        (p.open, p.access, p.buffer_frames, p.mmap_armed)
    };
    // Status/control pages are shared by the card and valid on either node:
    // libasound maps them on the capture PCM too, and the data ring is the only
    // playback-only mapping.  A client that has neither substream open is a
    // driver bug, so reject that rather than publish a page nobody owns.
    let capture_open = {
        let _g = CAP_LOCK.lock();
        unsafe { cap().open }
    };
    if !open && !capture_open {
        return EBADFD;
    }
    // Data ring: the client must have negotiated mmap access on the *playback*
    // substream and the mapping must not exceed the programmed buffer.
    if off < PCM_MMAP_OFFSET_STATUS_OLD as u64 {
        if !open {
            // The capture substream has no DMA ring to map.
            return ENOTTY;
        }
        if access != ACCESS_MMAP_INTERLEAVED {
            return ENOTTY;
        }
        let buffer_bytes = buffer_frames.saturating_mul(4);
        if off % 4 != 0 || off + len > buffer_bytes {
            return EINVAL;
        }
        if !mmap_ensure() {
            return -12; // ENOMEM
        }
        let ring = hda::alsa_ring_pa();
        if ring == 0 {
            return EIO;
        }
        let flags = crate::vmm::PRESENT
            | crate::vmm::USER
            | crate::vmm::NX
            | crate::vmm::SHARED
            | if writable { crate::vmm::WRITE } else { 0 };
        let pages = (len / 4096) as usize;
        let mut mapped = 0usize;
        while mapped < pages {
            let dest = va + mapped as u64 * 4096;
            let pa = ring + off + mapped as u64 * 4096;
            if !crate::vmm::map_page(pml4, dest, pa, flags, || crate::pmm::alloc_zeroed_page()) {
                let mut undo = 0usize;
                while undo < mapped {
                    crate::vmm::unmap_page(pml4, va + undo as u64 * 4096);
                    undo += 1;
                }
                return -12;
            }
            mapped += 1;
        }
        crate::vmm::flush_tlb();
        let _g = PCM_LOCK.lock();
        let p = pcm();
        if p.open {
            p.mmap_armed = true;
            p.appl_ptr = 0;
        }
        if (*addr_of_mut!(MMAP_PAGES)).control_pa != 0 {
            let c = mmap_control();
            c.appl_ptr = 0;
            c.avail_min = p.avail_min.max(1);
        }
        return va as i64;
    }
    // Status/control page.  Both the old and new offsets are accepted on
    // either access type; libasound maps them before it has chosen a transfer
    // mode.  The mapping must cover exactly one page.
    if len != PCM_MMAP_PAGE {
        return EINVAL;
    }
    let is_status = off == PCM_MMAP_OFFSET_STATUS_OLD || off == PCM_MMAP_OFFSET_STATUS_NEW;
    let is_control = off == PCM_MMAP_OFFSET_CONTROL_OLD || off == PCM_MMAP_OFFSET_CONTROL_NEW;
    if !is_status && !is_control {
        return EINVAL;
    }
    if !mmap_ensure() {
        return -12;
    }
    let pa = if is_status {
        (*addr_of_mut!(MMAP_PAGES)).status_pa
    } else {
        (*addr_of_mut!(MMAP_PAGES)).control_pa
    };
    if pa == 0 {
        return -12;
    }
    let flags = crate::vmm::PRESENT
        | crate::vmm::USER
        | crate::vmm::NX
        | crate::vmm::SHARED
        | if writable { crate::vmm::WRITE } else { 0 };
    if !crate::vmm::map_page(pml4, va, pa, flags, || crate::pmm::alloc_zeroed_page()) {
        return -12;
    }
    crate::vmm::flush_tlb();
    if is_status {
        // Fill the page before the client reads it, and remember that the
        // client now reads `state` from here rather than from STATUS ioctls.
        let _g = PCM_LOCK.lock();
        let p = pcm();
        (*addr_of_mut!(MMAP_PAGES)).status_mapped = true;
        let (state, hw) = if p.open {
            let (_, played_b) = hda::alsa_position();
            (p.state, played_b / 4)
        } else {
            // Only the capture substream is open: report its state so a
            // capture client's snd_pcm_state() is truthful.
            let _gc = CAP_LOCK.lock();
            let c = cap();
            let hw = c.read_total / 4 + c.allowed / 4;
            (c.state, hw)
        };
        mmap_publish_status(state, hw, p.boundary, crate::pit::uptime_ms());
    } else {
        let _g = PCM_LOCK.lock();
        let p = pcm();
        if (*addr_of_mut!(MMAP_PAGES)).control_pa != 0 {
            let c = mmap_control();
            // The control page is client-owned; publish the kernel's mirror so
            // a client that maps it before starting sees the current values.
            c.appl_ptr = p.appl_ptr;
            c.avail_min = p.avail_min.max(1);
        }
    }
    let _ = fixed;
    let _ = armed;
    0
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
        if p.mmap_armed {
            // mmap clients poll on the *free* space they may publish, which is
            // the same avail value; they cannot use a kernel write.
            let (write_bytes, played_bytes) = hda::alsa_position();
            let queued = write_bytes.saturating_sub(played_bytes) / 4;
            let free = p.buffer_frames.saturating_sub(queued);
            return free >= p.avail_min.max(1);
        }
        avail >= p.avail_min.max(1)
    }
}

pub fn pcm_readable() -> bool {
    let _g = PCM_LOCK.lock();
    unsafe { pcm().open && pcm().state == ST_XRUN }
}

// ---------------------------------------------------------------------------
// mmap PCM pointer sync
// ---------------------------------------------------------------------------

/// Publish the kernel's `state`/`hw_ptr` and wall-clock timestamp into the
/// shared status page.  `hw_ptr` is the DMA read position in frames modulo the
/// boundary; `audio_tstamp` mirrors `tstamp` (the ALSA "default" audio
/// timestamp source means exactly that).  Called on every state transition and
/// on every pointer query; a no-op until a client maps the page.  Caller holds
/// `PCM_LOCK`.
unsafe fn mmap_publish_status(state: u32, hw: u64, boundary: u64, ms: u64) {
    if (*addr_of_mut!(MMAP_PAGES)).status_pa == 0
        || !(*addr_of_mut!(MMAP_PAGES)).status_mapped
    {
        return;
    }
    let s = mmap_status();
    s.state = state;
    s.pad1 = 0;
    s.hw_ptr = if boundary != 0 { hw % boundary } else { hw };
    s.tstamp_sec = (ms / 1000) as i64;
    s.tstamp_nsec = ((ms % 1000) * 1_000_000) as i64;
    s.suspended_state = 0;
    s.pad3 = 0;
    s.audio_sec = s.tstamp_sec;
    s.audio_nsec = s.tstamp_nsec;
    core::sync::atomic::fence(Ordering::Release);
}

/// Publish a state transition even when only the status page is mapped.  All
/// state-changing ioctls call this so a mmap client's cached `snd_pcm_state`
/// and the shared page agree.
unsafe fn mmap_sync_state(p: &Pcm) {
    let (_, hw) = hda::alsa_position();
    mmap_publish_status(
        p.state,
        hw / 4,
        p.boundary,
        crate::pit::uptime_ms(),
    );
}

/// Fold the application's shared `appl_ptr` into the DMA producer: apply the
/// bounded master copy gain in place to the newly published span
/// (`[pushed, pushed + n)`), tap it for the monitor-capture FIFO and advance
/// the DMA `write_total` so the BDL can play it.  `n` is bounded by the free
/// ring space, so a client that publishes a whole buffer still gets a truthful
/// commit count.  Returns the frames committed.  Caller holds `PCM_LOCK`.
///
/// The mapped ring is the real DMA ring, so this is zero-copy: the only kernel
/// touch of the samples is the gain (and the optional monitor tap), which the
/// RW path also applies.
unsafe fn mmap_commit(p: &mut Pcm) -> u64 {
    if !p.mmap_armed || (*addr_of_mut!(MMAP_PAGES)).control_pa == 0 {
        return 0;
    }
    if p.state != ST_PREPARED && p.state != ST_RUNNING {
        return 0;
    }
    let c = mmap_control();
    core::sync::atomic::fence(Ordering::Acquire);
    p.avail_min = c.avail_min.max(1);
    let ring = p.buffer_frames;
    if ring == 0 {
        return 0;
    }
    // `appl_ptr` is absolute frames here.  A client that wrapped at the
    // boundary would be reading a 2^62-frame stream (many years at 48 kHz), so
    // treat the value as absolute and clamp a wild pointer to one ring.
    let client = c.appl_ptr;
    let (write_bytes, _) = hda::alsa_position();
    let pushed = write_bytes / 4;
    if client <= pushed {
        return 0;
    }
    let mut want = client - pushed;
    if want > ring {
        // The client cannot legitimately be more than one buffer ahead; clamp
        // and log once so a broken client cannot wedge the ring.
        want = ring;
    }
    if want == 0 {
        return 0;
    }
    let free = hda::alsa_free_frames();
    let n = want.min(free);
    if n == 0 {
        return 0;
    }
    let (vol_l, vol_r) = hda::master_volume();
    let tap = capture_active();
    if vol_l != 100 || vol_r != 100 || tap {
        hda::alsa_gain_span(pushed, n as usize, vol_l, vol_r, tap);
    }
    let committed = hda::alsa_commit(n as usize);
    if committed == 0 {
        return 0;
    }
    // `p.appl_ptr` mirrors the client's pointer as last observed; the shared
    // control page remains the authority for what the client has published.
    p.appl_ptr = client.max(pushed + committed as u64);
    if p.state == ST_PREPARED {
        // The data is already in the ring and `alsa_commit` started the BDL.
        p.state = ST_RUNNING;
    }
    committed as u64
}

/// Periodic mmap service: commit any pending application pointer and refresh
/// the shared status page.  Called from the audio pump task so a client that
/// uses only `mmap` + a sleep (no `poll`/ioctl per period) still reaches the
/// DMA engine.  This is the period-IRQ substitute for a polled controller.
pub fn mmap_service() {
    let _g = PCM_LOCK.lock();
    unsafe {
        let p = pcm();
        if !p.open || !p.mmap_armed {
            return;
        }
        let _ = update_hw(p);
    }
}

/// Fold the HDA LPIB into the ALSA pointers.  Caller holds `PCM_LOCK`.
///
/// RW path: the producer is the kernel's DMA `write_total`, so `appl_ptr` is
/// just that position.  mmap path: the producer is the client's shared
/// `appl_ptr`; the kernel commits the published span here and reports the
/// client's pointer as `appl`.  On the mmap path the status page is refreshed
/// on every query, which is what makes a mmap client's `hw_ptr` live without a
/// separate HWSYNC.
unsafe fn update_hw(p: &mut Pcm) -> (u64, u64, u64, u64) {
    if p.mmap_armed {
        let _ = mmap_commit(p);
    }
    let (write_bytes, played_bytes) = hda::alsa_position();
    let appl = write_bytes / 4;
    let hw_raw = played_bytes / 4;
    if p.state == ST_RUNNING {
        if hw_raw >= appl {
            // The DMA reached (or passed) the producer.  Zero the free region
            // so a looping BDL cannot splice stale samples into the stream.
            hda::alsa_zero_free();
        }
        // A producer that has not queued anything yet cannot have underrun:
        // the LPIB of a freshly started BDL advances over the zeroed ring while
        // the client is still filling its first period.  Treat only a real
        // producer (`write_total > 0`) crossing behind the DMA as XRUN.
        if hw_raw > appl && appl > 0 {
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
    // Overrun direction: a producer that keeps the whole ring queued past
    // stop_threshold has overrun, exactly as on a Linux hw PCM.
    check_stop_threshold(p, delay);
    // Publish to the shared status page on every query/transition.  This is a
    // no-op until a client maps the page; it is what makes a mmap client's
    // cached `snd_pcm_state` and hw_ptr live without a separate HWSYNC.
    mmap_publish_status(p.state, hw, p.boundary, crate::pit::uptime_ms());
    (appl, hw, delay, avail)
}

/// Apply the software stop threshold: when the producer has queued
/// `stop_threshold` frames ahead of the DMA engine, the stream has overrun and
/// Linux declares XRUN.  The DMA catch-up test in `update_hw` covers the
/// underrun direction; this covers the overrun direction.  `stop_threshold`
/// equal to the buffer size (the default) means "only a completely full ring
/// overruns", which the `delay == buffer` case already implies.  Caller holds
/// `PCM_LOCK`.
unsafe fn check_stop_threshold(p: &mut Pcm, delay: u64) {
    if p.state != ST_RUNNING {
        return;
    }
    let limit = if p.stop_threshold == 0 || p.stop_threshold > p.buffer_frames {
        p.buffer_frames
    } else {
        p.stop_threshold
    };
    if delay >= limit {
        p.state = ST_XRUN;
        p.xruns = p.xruns.saturating_add(1);
        hda::alsa_stop();
        hda::alsa_zero_free();
    }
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

fn pcm_info_bytes(device: u32, stream: i32, capture: bool) -> [u8; 288] {
    let mut b = [0u8; 288];
    put_u32(&mut b, 0, device);
    put_u32(&mut b, 4, 0);
    put_i32(&mut b, 8, stream);
    put_i32(&mut b, 12, 0);
    put_str(&mut b, 16, 64, "FerrumHDA");
    put_str(&mut b, 80, 80, "Ferrum HDA PCM");
    put_str(
        &mut b,
        160,
        32,
        if capture { "capture 0" } else { "playback 0" },
    );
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

fn pcm_refine(b: &mut [u8], capture: bool) -> i64 {
    let rmask = u32_at(b, 512);
    // Access / format / subformat masks.  Playback advertises RW *and* mmap
    // interleaved; capture stays RW only (the monitor FIFO has no DMA ring to
    // map, and a fake mmap there would be a lie).
    let access_sup = if capture {
        1u32 << ACCESS_RW_INTERLEAVED
    } else {
        (1u32 << ACCESS_RW_INTERLEAVED) | (1u32 << ACCESS_MMAP_INTERLEAVED)
    };
    let supported = [access_sup, 1u32 << FORMAT_S16_LE, 1u32 << SUBFORMAT_STD];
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
        (
            170_666,
            if capture { 2_730_666 } else { 682_666 },
        ),
        (
            MIN_BUFFER_FRAMES as u32,
            if capture {
                CAP_MAX_BUFFER_FRAMES as u32
            } else {
                MAX_BUFFER_FRAMES as u32
            },
        ),
        (
            if capture { 32768 } else { 32768 },
            if capture { 524_288 } else { 131_072 },
        ),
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

/// Validate and echo one refined `snd_pcm_hw_params` request, returning the
/// chosen buffer size in frames and the negotiated access.  Shared by playback
/// and capture so their UAPI interval semantics cannot drift apart.
fn pcm_choose_buffer(b: &mut [u8], capture: bool) -> Result<(u32, u32), i64> {
    // The refined request must still contain a supported access, format and
    // subformat.  Playback additionally accepts mmap-interleaved.
    let access_mask = u32_at(b, 4);
    let access_sup = if capture {
        1u32 << ACCESS_RW_INTERLEAVED
    } else {
        (1u32 << ACCESS_RW_INTERLEAVED) | (1u32 << ACCESS_MMAP_INTERLEAVED)
    };
    if access_mask & access_sup == 0
        || u32_at(b, 4 + 32) & (1 << FORMAT_S16_LE) == 0
        || u32_at(b, 4 + 64) & (1 << SUBFORMAT_STD) == 0
    {
        return Err(EINVAL);
    }
    // Prefer the access the caller asked for; hw_params is a request, not a
    // negotiation, so a mask containing only one of the two picks that one.
    let access = if access_mask & (1 << ACCESS_MMAP_INTERLEAVED) != 0 {
        ACCESS_MMAP_INTERLEAVED
    } else {
        ACCESS_RW_INTERLEAVED
    };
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
        return Err(EINVAL);
    }
    let max_frames = if capture {
        CAP_MAX_BUFFER_FRAMES as u32
    } else {
        MAX_BUFFER_FRAMES as u32
    };
    let mut buffer = max_frames;
    if buffer < buf_min {
        buffer = buf_min;
    }
    if buffer > buf_max {
        buffer = buf_max;
    }
    // The BDL period is 2048 frames; round down to a whole number of periods.
    buffer -= buffer % PERIOD_FRAMES as u32;
    if buffer < MIN_BUFFER_FRAMES as u32
        || buffer > max_frames
        || buffer % PERIOD_FRAMES as u32 != 0
    {
        return Err(EINVAL);
    }
    // Echo the exact chosen configuration.
    for k in 0..3 {
        let off = 4 + k * 32;
        let sup = [1u32 << access, 1u32 << FORMAT_S16_LE, 1u32 << SUBFORMAT_STD][k];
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
    Ok((buffer, access))
}

fn pcm_hw_params(b: &mut [u8]) -> i64 {
    let (buffer, access) = match pcm_choose_buffer(b, false) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if !hda::alsa_program(buffer as usize * 4) {
        return EIO;
    }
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
        p.access = access;
        // HW_FREE/HW_PARAMS resets any previous middleware-visible mapping.
        p.mmap_armed = false;
        p.appl_ptr = 0;
        if (*addr_of_mut!(MMAP_PAGES)).control_pa != 0 {
            let c = mmap_control();
            c.appl_ptr = 0;
            c.avail_min = PERIOD_FRAMES;
        }
        mmap_sync_state(p);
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
        mmap_sync_state(p);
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
    let (state, appl, hw, avail_min, boundary, armed) = {
        let _g = PCM_LOCK.lock();
        unsafe {
            let p = pcm();
            if !p.open {
                return EBADFD;
            }
            let (appl, hw, _delay, _avail) = update_hw(p);
            (p.state, appl, hw, p.avail_min, p.boundary, p.mmap_armed)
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
    // Keep the shared pages coherent: the status page's live state/hw_ptr, and
    // on the mmap path the control page's avail_min.  `appl_ptr` stays
    // client-owned there; writing it back from a status query would race the
    // client's own updates.
    if armed {
        unsafe {
            let _g = PCM_LOCK.lock();
            mmap_publish_status(state, hw, boundary, ms);
            if (*addr_of_mut!(MMAP_PAGES)).control_pa != 0 && flags & 4 != 0 {
                let c = mmap_control();
                c.avail_min = avail_min.max(1);
            }
        }
    }
    unsafe { write_user(pml4, arg, &b) }
}

/// `SNDRV_PCM_IOCTL_REWIND`: move the application pointer back by up to `n`
/// frames so the client can overwrite samples the DMA engine has not consumed
/// yet.  Only valid on the mmap path (the RW path has no client-visible
/// pointer); the RW answer is `ENOTTY`, matching the "no rewind on RW" model.
/// Returns the number of frames actually rewound.
/// `SNDRV_PCM_IOCTL_REWIND`: move the application pointer back by up to `n`
/// frames so the client can overwrite samples the DMA engine has not consumed
/// yet.  Works on both access modes: RW clients own the producer through the
/// kernel, mmap clients through the shared control page, and in both cases the
/// only safe window is `write_total - played_total`.  Returns the frames
/// actually rewound.  The rewound ring tail is zeroed so the DMA cannot replay
/// stale samples if it reaches the new producer before the client refills.
fn pcm_rewind(n: u64) -> i64 {
    let _g = PCM_LOCK.lock();
    unsafe {
        let p = pcm();
        if !p.open {
            return EBADFD;
        }
        if p.state != ST_PREPARED && p.state != ST_RUNNING && p.state != ST_PAUSED {
            return EBADFD;
        }
        let _ = update_hw(p);
        let done = hda::alsa_rewind_frames(n.min(i32::MAX as u64) as usize);
        if done == 0 {
            return 0;
        }
        if p.mmap_armed {
            p.appl_ptr = p.appl_ptr.saturating_sub(done as u64);
            if (*addr_of_mut!(MMAP_PAGES)).control_pa != 0 {
                // The control page is the authority on the mmap path; publish
                // the rewound pointer so the client's next commit starts there.
                let c = mmap_control();
                c.appl_ptr = p.appl_ptr;
            }
        }
        done as i64
    }
}

/// `SNDRV_PCM_IOCTL_FORWARD`: advance the application pointer by up to `n`
/// frames without supplying samples, as if the client had written silence.
/// Linux documents this as an mmap-mode operation; the RW path has no
/// independent application pointer and answers `ENOTTY` rather than inventing
/// silence the client never submitted.  Returns the frames skipped.
fn pcm_forward(n: u64) -> i64 {
    let _g = PCM_LOCK.lock();
    unsafe {
        let p = pcm();
        if !p.open {
            return EBADFD;
        }
        if !p.mmap_armed {
            return ENOTTY;
        }
        if p.state != ST_PREPARED && p.state != ST_RUNNING && p.state != ST_PAUSED {
            return EBADFD;
        }
        let _ = update_hw(p);
        let ring = p.buffer_frames.max(1);
        let free = hda::alsa_free_frames();
        // Forward is bounded by both the free ring space and one whole buffer.
        let want = n.min(ring).min(free);
        if want == 0 {
            return 0;
        }
        // Zero the skipped span in the ring, then commit it as silence so the
        // DMA plays real zeros instead of whatever was there before.
        let (write_bytes, _) = hda::alsa_position();
        let pushed = write_bytes / 4;
        hda::alsa_zero_span(pushed, want as usize);
        let committed = hda::alsa_commit(want as usize) as u64;
        if committed == 0 {
            return 0;
        }
        p.appl_ptr = p.appl_ptr.saturating_add(committed);
        if (*addr_of_mut!(MMAP_PAGES)).control_pa != 0 {
            let c = mmap_control();
            c.appl_ptr = p.appl_ptr;
        }
        if p.state == ST_PREPARED {
            p.state = ST_RUNNING;
        }
        committed as i64
    }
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
            let b = pcm_info_bytes(0, 0, false);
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
            let e = pcm_refine(&mut b, false);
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
            let (state, appl, hw, delay, avail, avail_max, boundary, armed, avail_min) = {
                let _g = PCM_LOCK.lock();
                unsafe {
                    let p = pcm();
                    if !p.open {
                        return EBADFD;
                    }
                    let (appl, hw, delay, avail) = update_hw(p);
                    (
                        p.state,
                        appl,
                        hw,
                        delay,
                        avail,
                        p.avail_max,
                        p.boundary,
                        p.mmap_armed,
                        p.avail_min,
                    )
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
            if armed {
                unsafe {
                    let _g = PCM_LOCK.lock();
                    mmap_publish_status(state, hw, boundary, crate::pit::uptime_ms());
                    if (*addr_of_mut!(MMAP_PAGES)).control_pa != 0 {
                        let c = mmap_control();
                        c.appl_ptr = appl;
                        c.avail_min = avail_min.max(1);
                    }
                }
            }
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
        PCM_IOCTL_CHANNEL_INFO => {
            // `snd_pcm_channel_info`: libasound builds the mmap channel areas
            // from this and refuses mmap access without it.  The kernel ring is
            // interleaved S16LE stereo: channel 0 starts at bit 0 and channel 1
            // at bit 16, with a 32-bit frame step.
            let Ok(mut b) = (unsafe { read_user::<24>(pml4, arg) }) else {
                return EFAULT;
            };
            let ch = u32_at(&b, 0);
            let (channels, open) = {
                let _g = PCM_LOCK.lock();
                unsafe { (pcm().channels, pcm().open) }
            };
            if !open {
                return EBADFD;
            }
            if ch >= channels {
                return EINVAL;
            }
            put_u32(&mut b, 0, ch);
            put_u64(&mut b, 8, 0); // offset: data ring at SNDRV_PCM_MMAP_OFFSET_DATA
            put_u32(&mut b, 16, ch * 16); // first sample, in bits
            put_u32(&mut b, 20, channels * 16); // step, in bits
            unsafe { write_user(pml4, arg, &b) }
        }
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
                p.appl_ptr = 0;
                mmap_sync_state(p);
                if (*addr_of_mut!(MMAP_PAGES)).control_pa != 0 {
                    let c = mmap_control();
                    c.appl_ptr = 0;
                    c.avail_min = p.avail_min.max(1);
                }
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
                mmap_sync_state(p);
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
                p.appl_ptr = 0;
                mmap_sync_state(p);
                if (*addr_of_mut!(MMAP_PAGES)).control_pa != 0 {
                    let c = mmap_control();
                    c.appl_ptr = 0;
                    c.avail_min = p.avail_min.max(1);
                }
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
        PCM_IOCTL_REWIND => {
            let Ok(b) = (unsafe { read_user::<8>(pml4, arg) }) else {
                return EFAULT;
            };
            pcm_rewind(u64_at(&b, 0))
        }
        PCM_IOCTL_FORWARD => {
            let Ok(b) = (unsafe { read_user::<8>(pml4, arg) }) else {
                return EFAULT;
            };
            pcm_forward(u64_at(&b, 0))
        }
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
// Monitor-capture substream
// ---------------------------------------------------------------------------

/// Allocate the monitor FIFO once, at boot after the heap is available.  A
/// failed allocation leaves capture unavailable (`ENOMEM` on open) but keeps
/// playback working.
pub fn capture_init() {
    if !hda::present() {
        return;
    }
    let _g = CAP_LOCK.lock();
    unsafe {
        let c = cap();
        if c.ring.is_null() {
            let p = heap::kzalloc(CAP_RING_BYTES);
            if !p.is_null() {
                c.ring = p;
                c.ready = true;
            }
        }
    }
}

/// True while the monitor-capture substream is open (the DMA push hooks use it
/// to skip the capture tap entirely when nobody is recording).
pub fn capture_active() -> bool {
    CAP_ACTIVE.load(Ordering::Acquire)
}

/// Scan the ALSA nodes: no mmap support on this machine?  Kept for the
/// devtmpfs/sysfs visibility helpers.
pub fn present() -> bool {
    hda::present()
}

/// DMA-path hook: append the exact post-gain frames handed to the HDA engine
/// to the monitor FIFO.  Called with `AUDIO_LOCK` held, so it must never call
/// back into the HDA driver; it only takes `CAP_LOCK`.
pub fn capture_tap(data: &[u8]) {
    if data.is_empty() || !CAP_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let _g = CAP_LOCK.lock();
    unsafe {
        let c = cap();
        if !c.open || c.ring.is_null() || c.state == ST_XRUN {
            return;
        }
        // A single HDA push is at most the 128 KiB playback ring; if a future
        // caller hands us more, keep the newest bytes instead of splitting the
        // discontinuity at the wrong end.
        let src = if data.len() > CAP_RING_BYTES {
            &data[data.len() - CAP_RING_BYTES..]
        } else {
            data
        };
        if c.fill + src.len() > CAP_RING_BYTES {
            // The application did not drain the monitor FIFO.  Drop the oldest
            // bytes, count the overrun and report XRUN; a prepare/recover is
            // the only truthful recovery.  No zero samples are invented.
            let need = c.fill + src.len() - CAP_RING_BYTES;
            let drop = need.min(c.fill);
            c.r = (c.r + drop) % CAP_RING_BYTES;
            c.fill -= drop;
            c.allowed = c.allowed.saturating_sub(drop as u64);
            c.overruns = c.overruns.saturating_add(1);
            c.xruns = c.xruns.saturating_add(1);
            c.state = ST_XRUN;
            return;
        }
        let first = src.len().min(CAP_RING_BYTES - c.w);
        core::ptr::copy_nonoverlapping(src.as_ptr(), c.ring.add(c.w), first);
        if first < src.len() {
            core::ptr::copy_nonoverlapping(src[first..].as_ptr(), c.ring, src.len() - first);
        }
        c.w = (c.w + src.len()) % CAP_RING_BYTES;
        c.fill += src.len();
    }
}

#[derive(Clone, Copy)]
struct CapView {
    open: bool,
    state: u32,
    avail: u64,
    read_total: u64,
    avail_min: u64,
    avail_max: u64,
    boundary: u64,
    buffer_frames: u64,
    xruns: u64,
    overruns: u64,
}

/// Fold the playback DMA position into the capture pacing fields.  Captured
/// bytes become readable only after the playback engine consumed the matching
/// bytes, which is what makes this a real-time sink monitor instead of a
/// producer burst.  `played` is sampled before taking `CAP_LOCK` to preserve
/// the HDA -> capture lock order.
fn cap_snapshot() -> Option<CapView> {
    if !hda::present() || !CAP_ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    let (_, played) = hda::alsa_position();
    let _g = CAP_LOCK.lock();
    unsafe {
        let c = cap();
        if !c.open {
            return None;
        }
        if played >= c.last_played {
            let delta = played - c.last_played;
            c.last_played = played;
            if delta != 0 && c.state != ST_XRUN {
                c.allowed = c.allowed.saturating_add(delta).min(c.fill as u64);
            }
        } else {
            // The playback stream was prepared/reset (absolute counters went
            // backwards): rebase without inventing captures.
            c.last_played = played;
        }
        let max_bytes = c.buffer_frames.saturating_mul(4);
        if c.allowed > max_bytes {
            let excess = (c.allowed - max_bytes).min(c.fill as u64);
            let drop = excess as usize;
            c.r = (c.r + drop) % CAP_RING_BYTES;
            c.fill -= drop;
            c.allowed -= excess;
            c.overruns = c.overruns.saturating_add(1);
            c.xruns = c.xruns.saturating_add(1);
            c.state = ST_XRUN;
        }
        if c.allowed > c.fill as u64 {
            c.allowed = c.fill as u64;
        }
        let avail = c.allowed / 4;
        if avail > c.avail_max {
            c.avail_max = avail;
        }
        Some(CapView {
            open: true,
            state: c.state,
            avail,
            read_total: c.read_total / 4,
            avail_min: c.avail_min,
            avail_max: c.avail_max,
            boundary: c.boundary,
            buffer_frames: c.buffer_frames,
            xruns: c.xruns,
            overruns: c.overruns,
        })
    }
}

/// Allocate the capture substream for a new `open(2)`.  Unlike playback this
/// does not take HDA ownership: the monitor can be open while another client
/// or the software mixer plays.
pub fn capture_open() -> Result<(), i64> {
    if !hda::present() {
        return Err(ENODEV);
    }
    let (_, played) = hda::alsa_position();
    let r = {
        let _g = CAP_LOCK.lock();
        unsafe {
            let c = cap();
            if c.open {
                Err(EBUSY)
            } else if !c.ready || c.ring.is_null() {
                Err(-12) // ENOMEM: capture_init could not allocate the FIFO
            } else {
                let ring = c.ring;
                *c = Cap::empty();
                c.ring = ring;
                c.ready = true;
                c.open = true;
                c.pid = crate::sched::current_pid();
                c.state = ST_OPEN;
                c.last_played = played;
                Ok(())
            }
        }
    };
    if r.is_ok() {
        CAP_ACTIVE.store(true, Ordering::Release);
        crate::kprintln!(
            "alsa: pcmC0D0c open pid {} (monitor capture, 48 kHz S16LE stereo)",
            unsafe { cap().pid }
        );
    }
    r
}

pub fn capture_release() {
    let released = {
        let _g = CAP_LOCK.lock();
        unsafe {
            let c = cap();
            if !c.open {
                false
            } else {
                c.open = false;
                c.state = ST_OPEN;
                c.fill = 0;
                c.allowed = 0;
                true
            }
        }
    };
    if released {
        CAP_ACTIVE.store(false, Ordering::Release);
        crate::kprintln!("alsa: pcmC0D0c release");
    }
}

fn capture_prepare() -> i64 {
    if !hda::present() {
        return ENODEV;
    }
    let (_, played) = hda::alsa_position();
    let _g = CAP_LOCK.lock();
    unsafe {
        let c = cap();
        if !c.open {
            return EBADFD;
        }
        c.r = 0;
        c.w = 0;
        c.fill = 0;
        c.allowed = 0;
        c.read_total = 0;
        c.last_played = played;
        c.avail_max = 0;
        c.state = ST_PREPARED;
        0
    }
}

fn capture_hw_params(b: &mut [u8]) -> i64 {
    let (buffer, _access) = match pcm_choose_buffer(b, true) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (_, played) = hda::alsa_position();
    let _g = CAP_LOCK.lock();
    unsafe {
        let c = cap();
        if !c.open {
            return EBADFD;
        }
        c.buffer_frames = buffer as u64;
        c.period_frames = CAP_PERIOD_FRAMES;
        c.rate = RATE;
        c.channels = CHANNELS;
        c.format = FORMAT_S16_LE;
        c.boundary = DEFAULT_BOUNDARY;
        c.avail_min = CAP_PERIOD_FRAMES;
        c.start_threshold = 1;
        c.stop_threshold = c.buffer_frames;
        c.avail_max = 0;
        c.r = 0;
        c.w = 0;
        c.fill = 0;
        c.allowed = 0;
        c.read_total = 0;
        c.last_played = played;
        c.state = ST_SETUP;
    }
    0
}

pub fn capture_readable() -> bool {
    let Some(v) = cap_snapshot() else {
        return false;
    };
    if !v.open || v.state == ST_PAUSED {
        return false;
    }
    if v.state == ST_XRUN {
        // Let a waiter observe the error instead of sleeping forever.
        return true;
    }
    v.avail >= v.avail_min.max(1)
}

/// Copy captured frames to user memory.  Returns the number of frames copied
/// (possibly short on a non-blocking fd) or a negative Linux errno.  All user
/// copies happen outside `CAP_LOCK`.
unsafe fn capture_transfer(
    pml4: u64,
    user_buf: u64,
    frames: u64,
    nonblock: bool,
) -> i64 {
    let mut copied: u64 = 0;
    let mut tmp = [0u8; 4096]; // 1024 stereo frames per iteration
    let deadline = crate::pit::ticks().saturating_add(10_000);
    while copied < frames {
        let v = match cap_snapshot() {
            Some(v) => v,
            None => return if copied == 0 { EBADFD } else { copied as i64 },
        };
        if v.state == ST_XRUN {
            return if copied == 0 { EPIPE } else { copied as i64 };
        }
        if v.state == ST_PAUSED {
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
            continue;
        }
        if v.state != ST_PREPARED && v.state != ST_RUNNING {
            return if copied == 0 { EBADFD } else { copied as i64 };
        }
        if v.avail == 0 {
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
            continue;
        }
        let want = (frames - copied).min(v.avail).min(1024);
        let mut n: u64 = 0;
        {
            let _g = CAP_LOCK.lock();
            let c = cap();
            if !c.open || c.state == ST_XRUN {
                return if copied == 0 { EBADFD } else { copied as i64 };
            }
            n = want.min(c.allowed / 4).min(c.fill as u64 / 4);
            if n == 0 {
                continue;
            }
            let bytes = (n * 4) as usize;
            let first = bytes.min(CAP_RING_BYTES - c.r);
            core::ptr::copy_nonoverlapping(c.ring.add(c.r), tmp.as_mut_ptr(), first);
            if first < bytes {
                core::ptr::copy_nonoverlapping(
                    c.ring,
                    tmp.as_mut_ptr().add(first),
                    bytes - first,
                );
            }
            c.r = (c.r + bytes) % CAP_RING_BYTES;
            c.fill -= bytes;
            c.allowed -= bytes as u64;
            c.read_total = c.read_total.saturating_add(bytes as u64);
            if c.state == ST_PREPARED {
                c.state = ST_RUNNING;
            }
        }
        let bytes = (n * 4) as usize;
        if crate::linux::write_user(pml4, user_buf + copied * 4, &tmp[..bytes]).is_err() {
            return if copied == 0 { EFAULT } else { copied as i64 };
        }
        copied += n;
    }
    copied as i64
}

fn capture_readi(pml4: u64, arg: u64, nonblock: bool) -> i64 {
    let Ok(b) = (unsafe { read_user::<24>(pml4, arg) }) else {
        return EFAULT;
    };
    let user_buf = u64_at(&b, 8);
    let frames = u64_at(&b, 16);
    if frames == 0 {
        return unsafe { write_user(pml4, arg, &b) };
    }
    if frames > (1u64 << 24) {
        return EINVAL;
    }
    let n = unsafe { capture_transfer(pml4, user_buf, frames, nonblock) };
    if n < 0 {
        return n;
    }
    let rb = (n as u64).to_le_bytes();
    unsafe { write_user(pml4, arg, &rb) }
}

/// `read(2)` on `/dev/snd/pcmC0D0c`: copy whole S16LE stereo frames and return
/// bytes.  A zero-length read is a no-op; a sub-frame length is `EINVAL`.
pub fn capture_read(pml4: u64, ptr: u64, len: usize, nonblock: bool) -> i64 {
    if len == 0 {
        return 0;
    }
    if len < 4 {
        return EINVAL;
    }
    let frames = (len / 4) as u64;
    let n = unsafe { capture_transfer(pml4, ptr, frames, nonblock) };
    if n < 0 {
        n
    } else {
        n * 4
    }
}

/// `write(2)` on the capture node is not an ALSA transfer.
pub fn capture_write() -> i64 {
    EBADFD
}

fn capture_sync_ptr(pml4: u64, arg: u64) -> i64 {
    let Ok(mut b) = (unsafe { read_user::<136>(pml4, arg) }) else {
        return EFAULT;
    };
    let flags = u32_at(&b, 0);
    let v = match cap_snapshot() {
        Some(v) => v,
        None => return EBADFD,
    };
    let boundary = if v.boundary == 0 { DEFAULT_BOUNDARY } else { v.boundary };
    let hw = v.read_total.saturating_add(v.avail);
    let ms = crate::pit::uptime_ms();
    for i in 8..72 {
        b[i] = 0;
    }
    put_u32(&mut b, 8, v.state);
    put_u32(&mut b, 12, 0);
    put_u64(&mut b, 16, hw % boundary);
    put_timespec_ms(&mut b, 24, ms);
    put_u32(&mut b, 40, v.state);
    put_timespec_ms(&mut b, 48, ms);
    if flags & 2 != 0 {
        put_u64(&mut b, 72, v.read_total % boundary);
    }
    if flags & 4 != 0 {
        put_u64(&mut b, 80, v.avail_min);
    }
    unsafe { write_user(pml4, arg, &b) }
}

fn capture_status_bytes() -> Option<[u8; 152]> {
    let v = cap_snapshot()?;
    let boundary = if v.boundary == 0 { DEFAULT_BOUNDARY } else { v.boundary };
    let avail = v.avail;
    let appl = v.read_total % boundary;
    let hw = v.read_total.saturating_add(avail) % boundary;
    Some(pcm_status_bytes(v.state, appl, hw, 0, avail, v.avail_max))
}

fn capture_ioctl_inner(cmd: u32, arg: u64, pml4: u64, nonblock: bool) -> i64 {
    match cmd {
        PCM_IOCTL_PVERSION => {
            if arg == 0 {
                return EFAULT;
            }
            unsafe { write_user(pml4, arg, &PROTOCOL_VERSION.to_le_bytes()) }
        }
        PCM_IOCTL_INFO => {
            let b = pcm_info_bytes(0, 1, true);
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_TSTAMP | PCM_IOCTL_TTSTAMP | PCM_IOCTL_USER_PVERSION => {
            let _ = unsafe { read_user::<4>(pml4, arg) };
            0
        }
        PCM_IOCTL_HW_REFINE => {
            let Ok(mut b) = (unsafe { read_user::<608>(pml4, arg) }) else {
                return EFAULT;
            };
            let e = pcm_refine(&mut b, true);
            if e != 0 {
                return e;
            }
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_HW_PARAMS => {
            let Ok(mut b) = (unsafe { read_user::<608>(pml4, arg) }) else {
                return EFAULT;
            };
            let e = capture_hw_params(&mut b);
            if e != 0 {
                return e;
            }
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_HW_FREE => {
            let _g = CAP_LOCK.lock();
            unsafe {
                let c = cap();
                if !c.open {
                    return EBADFD;
                }
                c.state = ST_OPEN;
                c.fill = 0;
                c.allowed = 0;
                c.buffer_frames = CAP_MAX_BUFFER_FRAMES;
                c.avail_max = 0;
            }
            0
        }
        PCM_IOCTL_SW_PARAMS => {
            let Ok(mut b) = (unsafe { read_user::<136>(pml4, arg) }) else {
                return EFAULT;
            };
            let boundary = u64_at(&b, 64);
            let _g = CAP_LOCK.lock();
            unsafe {
                let c = cap();
                if !c.open {
                    return EBADFD;
                }
                if boundary != 0 {
                    if boundary < c.buffer_frames {
                        return EINVAL;
                    }
                    c.boundary = boundary;
                }
                c.avail_min = u64_at(&b, 16);
                c.start_threshold = u64_at(&b, 32);
                c.stop_threshold = u64_at(&b, 40);
                c.silence_threshold = u64_at(&b, 48);
                c.silence_size = u64_at(&b, 56);
            }
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_STATUS | PCM_IOCTL_STATUS_EXT => {
            let Some(b) = capture_status_bytes() else {
                return EBADFD;
            };
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_DELAY => {
            // A capture stream has no playback delay; the frames available for
            // reading are reported by STATUS/SYNC_PTR instead.
            let Some(_v) = cap_snapshot() else {
                return EBADFD;
            };
            let b = 0i64.to_le_bytes();
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_HWSYNC => {
            if cap_snapshot().is_none() {
                return EBADFD;
            }
            0
        }
        PCM_IOCTL_SYNC_PTR => capture_sync_ptr(pml4, arg),
        PCM_IOCTL_CHANNEL_INFO => {
            let Ok(mut b) = (unsafe { read_user::<24>(pml4, arg) }) else {
                return EFAULT;
            };
            let ch = u32_at(&b, 0);
            let (channels, open) = {
                let _g = CAP_LOCK.lock();
                unsafe { (cap().channels, cap().open) }
            };
            if !open {
                return EBADFD;
            }
            if ch >= channels {
                return EINVAL;
            }
            put_u32(&mut b, 0, ch);
            put_u64(&mut b, 8, 0);
            put_u32(&mut b, 16, ch * 16);
            put_u32(&mut b, 20, channels * 16);
            unsafe { write_user(pml4, arg, &b) }
        }
        PCM_IOCTL_PREPARE => capture_prepare(),
        PCM_IOCTL_RESET | PCM_IOCTL_DROP => {
            let e = capture_prepare();
            if e != 0 {
                return e;
            }
            let _g = CAP_LOCK.lock();
            unsafe {
                cap().state = ST_SETUP;
            }
            0
        }
        PCM_IOCTL_START => {
            let _g = CAP_LOCK.lock();
            unsafe {
                let c = cap();
                if !c.open {
                    return EBADFD;
                }
                c.state = ST_RUNNING;
            }
            0
        }
        PCM_IOCTL_DRAIN => {
            // Nothing to drain for a capture stream; stop producing.
            let _g = CAP_LOCK.lock();
            unsafe {
                let c = cap();
                if !c.open {
                    return EBADFD;
                }
                c.state = ST_SETUP;
            }
            0
        }
        PCM_IOCTL_PAUSE => {
            let Ok(b) = (unsafe { read_user::<4>(pml4, arg) }) else {
                return EFAULT;
            };
            let pause = i32_at(&b, 0) != 0;
            let _g = CAP_LOCK.lock();
            unsafe {
                let c = cap();
                if !c.open {
                    return EBADFD;
                }
                c.state = if pause { ST_PAUSED } else { ST_RUNNING };
            }
            0
        }
        PCM_IOCTL_RESUME => {
            let _g = CAP_LOCK.lock();
            unsafe {
                let c = cap();
                if !c.open {
                    return EBADFD;
                }
                c.state = ST_RUNNING;
            }
            0
        }
        PCM_IOCTL_XRUN => {
            let _g = CAP_LOCK.lock();
            unsafe {
                let c = cap();
                if !c.open {
                    return EBADFD;
                }
                c.state = ST_XRUN;
                c.xruns = c.xruns.saturating_add(1);
            }
            0
        }
        PCM_IOCTL_READI_FRAMES => capture_readi(pml4, arg, nonblock),
        PCM_IOCTL_WRITEI_FRAMES | PCM_IOCTL_READN_FRAMES | PCM_IOCTL_WRITEN_FRAMES => EBADFD,
        PCM_IOCTL_REWIND | PCM_IOCTL_FORWARD | PCM_IOCTL_LINK | PCM_IOCTL_UNLINK => ENOTTY,
        _ => ENOTTY,
    }
}

/// Entry from devfs for `/dev/snd/pcmC0D0c`.
pub unsafe fn capture_ioctl(cmd: u32, arg: u64, pml4: u64, nonblock: bool) -> i64 {
    let ret = capture_ioctl_inner(cmd, arg, pml4, nonblock);
    if ret < 0
        && cmd != PCM_IOCTL_DELAY
        && cmd != PCM_IOCTL_STATUS
        && cmd != PCM_IOCTL_SYNC_PTR
    {
        crate::kprintln!(
            "alsa: capture ioctl {:#x} -> {} (state {})",
            cmd,
            ret,
            {
                let _g = CAP_LOCK.lock();
                unsafe { state_name(cap().state) }
            }
        );
    }
    ret
}

// ---------------------------------------------------------------------------
// Control device
// ---------------------------------------------------------------------------
//
// The card exposes the small mixer a real desktop expects from a simple hw
// device: `Master Playback Volume` (2 x 0..100 percent) and
// `Master Playback Switch` (the codec amp mute plus the software mix master
// mute).  `snd_mixer` enumerates both, `alsamixer` shows a volume and a mute
// control, and `amixer -c0 sset Master mute` works.  There is no capture
// control: the sink monitor has no gain of its own.

const CTL_NUMID_VOLUME: u32 = 1;
const CTL_NUMID_SWITCH: u32 = 2;
const CTL_ELEM_TYPE_BOOLEAN: u32 = 1;

/// Element names in numid order; `CTL_ELEM_LIST` and `ELEM_INFO` share it.
const CTL_ELEMS: [(u32, &str, u32, u32); 2] = [
    // numid, name, type, count
    (CTL_NUMID_VOLUME, "Master Playback Volume", CTL_ELEM_TYPE_INTEGER, 2),
    (CTL_NUMID_SWITCH, "Master Playback Switch", CTL_ELEM_TYPE_BOOLEAN, 2),
];

fn ctl_elem_by_numid(numid: u32) -> Option<(u32, &'static str, u32, u32)> {
    CTL_ELEMS.iter().copied().find(|e| e.0 == numid)
}

/// Resolve an element id from the userspace struct: numid is authoritative
/// when nonzero, otherwise match the interface + name the way the kernel does.
fn ctl_elem_lookup(b: &[u8]) -> Option<(u32, &'static str, u32, u32)> {
    let numid = u32_at(b, 0);
    let iface = u32_at(b, 4);
    if numid != 0 {
        return ctl_elem_by_numid(numid).filter(|_| iface == 0 || iface == CTL_ELEM_IFACE_MIXER);
    }
    let name = &b[16..60];
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let name = &name[..end];
    let index = u32_at(b, 12);
    if index != 0 {
        return None;
    }
    CTL_ELEMS
        .iter()
        .copied()
        .find(|e| e.1.as_bytes() == name)
}

fn ctl_fill_elem_id(b: &mut [u8], off: usize, numid: u32, name: &str) {
    put_u32(b, off, numid);
    put_u32(b, off + 4, CTL_ELEM_IFACE_MIXER);
    put_u32(b, off + 8, 0);
    put_u32(b, off + 12, 0);
    for i in off + 16..off + 60 {
        b[i] = 0;
    }
    put_str(b, off + 16, 44, name);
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
            let total = CTL_ELEMS.len() as u32;
            let used = total.saturating_sub(offset);
            put_u32(&mut b, 8, used);
            put_u32(&mut b, 12, total);
            if used != 0 && space != 0 {
                let pids = u64_at(&b, 16);
                if pids == 0 {
                    return EFAULT;
                }
                let n = used.min(space) as usize;
                let mut ids = [0u8; 64 * CTL_ELEMS.len()];
                for k in 0..n {
                    let e = CTL_ELEMS[offset as usize + k];
                    ctl_fill_elem_id(&mut ids, k * 64, e.0, e.1);
                }
                if unsafe { crate::linux::write_user(pml4, pids, &ids[..n * 64]) }.is_err() {
                    return EFAULT;
                }
            }
            unsafe { write_user(pml4, arg, &b) }
        }
        CTL_IOCTL_ELEM_INFO => {
            let Ok(mut b) = (unsafe { read_user::<272>(pml4, arg) }) else {
                return EFAULT;
            };
            let Some(e) = ctl_elem_lookup(&b) else {
                return ENOENT;
            };
            ctl_fill_elem_id(&mut b, 0, e.0, e.1);
            put_u32(&mut b, 64, e.2);
            put_u32(
                &mut b,
                68,
                CTL_ELEM_ACCESS_READ | CTL_ELEM_ACCESS_WRITE,
            );
            put_u32(&mut b, 72, e.3);
            put_u32(&mut b, 76, 0);
            match e.2 {
                CTL_ELEM_TYPE_INTEGER => {
                    put_i64(&mut b, 80, 0);
                    put_i64(&mut b, 88, VOLUME_MAX);
                    put_i64(&mut b, 96, 1);
                }
                CTL_ELEM_TYPE_BOOLEAN => {
                    put_i64(&mut b, 80, 0);
                    put_i64(&mut b, 88, 1);
                    put_i64(&mut b, 96, 1);
                }
                _ => {}
            }
            unsafe { write_user(pml4, arg, &b) }
        }
        CTL_IOCTL_ELEM_READ => {
            let Ok(mut b) = (unsafe { read_user::<1224>(pml4, arg) }) else {
                return EFAULT;
            };
            let Some(e) = ctl_elem_lookup(&b) else {
                return ENOENT;
            };
            ctl_fill_elem_id(&mut b, 0, e.0, e.1);
            match e.0 {
                CTL_NUMID_VOLUME => {
                    let (l, r) = hda::master_volume();
                    put_i64(&mut b, 72, l as i64);
                    put_i64(&mut b, 80, r as i64);
                }
                CTL_NUMID_SWITCH => {
                    let (_, _, mute) = crate::hda::audio::master();
                    let v = if mute { 0 } else { 1 };
                    put_i64(&mut b, 72, v);
                    put_i64(&mut b, 80, v);
                }
                _ => return ENOENT,
            }
            unsafe { write_user(pml4, arg, &b) }
        }
        CTL_IOCTL_ELEM_WRITE => {
            let Ok(mut b) = (unsafe { read_user::<1224>(pml4, arg) }) else {
                return EFAULT;
            };
            let Some(e) = ctl_elem_lookup(&b) else {
                return ENOENT;
            };
            match e.0 {
                CTL_NUMID_VOLUME => {
                    let l = i64_at(&b, 72).clamp(0, VOLUME_MAX) as u32;
                    let r = i64_at(&b, 80).clamp(0, VOLUME_MAX) as u32;
                    if !hda::set_master_volume(l, r) {
                        return ENODEV;
                    }
                    let _ = crate::hda::audio::set_master(l, r, false);
                }
                CTL_NUMID_SWITCH => {
                    // Both channels must agree: this is one codec amp, so a
                    // split switch is reported as the single mute state.
                    let l = i64_at(&b, 72) != 0;
                    let r = i64_at(&b, 80) != 0;
                    let on = l || r;
                    let (vol_l, vol_r, _) = crate::hda::audio::master();
                    if !hda::set_master_volume(
                        if on { vol_l } else { 0 },
                        if on { vol_r } else { 0 },
                    ) {
                        return ENODEV;
                    }
                    let _ = crate::hda::audio::set_master(vol_l, vol_r, !on);
                }
                _ => return ENOENT,
            }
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
            if device != 0 {
                return ENOENT;
            }
            match stream {
                0 => b = pcm_info_bytes(0, 0, false),
                1 => b = pcm_info_bytes(0, 1, true),
                _ => return ENOENT,
            }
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
    capture_init();
    let (l, r) = hda::master_volume();
    let capture_ready = {
        let _g = CAP_LOCK.lock();
        unsafe { cap().ready }
    };
    crate::kprintln!(
        "  alsa: /dev/snd/controlC0 + pcmC0D0p{} + timer ready: 48 kHz S16LE stereo, 2048-frame periods, 8192..32768-frame ring, Master Playback Volume {}%/{}% (hw amp {})",
        if capture_ready { " + pcmC0D0c" } else { "" },
        l,
        r,
        if hda::amp_present() { "yes" } else { "no, software gain" }
    );
    if capture_ready {
        crate::kprintln!(
            "  alsa: pcmC0D0c is a sink-monitor loopback (post-gain played frames), {} KiB FIFO, no ADC/mmap; reads block while the sink is idle",
            CAP_RING_BYTES / 1024
        );
    }
}
