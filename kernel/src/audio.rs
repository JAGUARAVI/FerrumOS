//! Kernel software mixer and control ABI for the Intel HDA output path.
//!
//! The HDA driver owns exactly one 48 kHz S16LE stereo output stream (one
//! converter, one pin complex).  This module adds bounded client streams on
//! `/dev/audio`, a canonical 48 kHz stereo frame ring per client, linear
//! resampling from 44.1 kHz, mono/stereo conversion, per-client and master
//! left/right gain plus mute, and the `/dev/audioctl` control node.
//!
//! Design rules:
//!   * every buffer is bounded and preallocated at boot; a writer can never
//!     grow kernel memory;
//!   * the mixer never waits for hardware while holding its IRQ-safe lock;
//!     the HDA ring push is non-blocking and returns a short count;
//!   * a client stream is owned by the *task* that first writes (or asks for
//!     its id through `AUDIO_IOC_GET_CLIENT`).  Separate processes therefore
//!     get independent positions and gains; opening `/dev/audio` twice in one
//!     task shares that task's stream (the native ABI has no per-open driver
//!     hook without changing the shared fd core, which is outside this
//!     milestone);
//!   * a stream whose owner became a zombie is drained and reclaimed by the
//!     mixer, and a client with no remaining samples is removed before any
//!     optional closing silence is queued.
//!
//! The ABI is deliberately private to FerrumOS: it is *not* OSS/Linux
//! `/dev/dsp`, it has no ALSA/Pulse vocabulary, and the control node is a
//! FerrumOS device, not a Linux mixer.

use crate::heap;
use crate::sched;
use crate::sync::IrqSpinLock;
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::hda;

/// Maximum simultaneously open playback clients.
pub const MAX_CLIENTS: usize = 32;
/// Canonical (48 kHz S16LE stereo) frames buffered per client.
pub const CLIENT_FRAMES: usize = 16384;
const CLIENT_BYTES: usize = CLIENT_FRAMES * 4;
/// Frames produced per mixer chunk.  512 frames = 10.7 ms of output.
const CHUNK_FRAMES: usize = 512;
/// Fill the whole hardware ring.  Keeping a full ring is what makes a TCG
/// guest that is briefly starved (or a writer stalled on the host) continue
/// without splicing stale ring contents into the stream.  Control latency is
/// bounded by the 128 KiB ring (about 0.68 s at 48 kHz stereo).
const TARGET_BYTES: usize = 128 * 1024;
/// Minimum silence cushion used when clients are momentarily dry.
const MIN_SILENCE_BYTES: usize = 4 * 1024;
const OUT_RATE: u32 = 48_000;
const OUT_CHANNELS: u32 = 2;

pub const FMT_S16LE: u32 = 1;
pub const RATE_44100: u32 = 44_100;
pub const RATE_48000: u32 = 48_000;

// Control ABI.  Values are stable for this kernel/userland pair and are
// documented in docs/DRIVERS.md.  They intentionally do not overlap Linux
// termios/evdev ioctls.
pub const AUDIO_IOC_GET_FORMAT: u32 = 0x4101;
pub const AUDIO_IOC_SET_FORMAT: u32 = 0x4102;
pub const AUDIO_IOC_GET_GAIN: u32 = 0x4103;
pub const AUDIO_IOC_SET_GAIN: u32 = 0x4104;
pub const AUDIO_IOC_GET_CLIENT: u32 = 0x4105;
pub const AUDIO_IOC_GET_STATS: u32 = 0x4106;
pub const AUDIO_IOC_CLOSE: u32 = 0x4107;
pub const AUDIOCTL_IOC_GET_INFO: u32 = 0x4110;
pub const AUDIOCTL_IOC_SET_MASTER: u32 = 0x4111;
pub const AUDIOCTL_IOC_SET_CLIENT: u32 = 0x4112;
pub const AUDIOCTL_IOC_QUERY_CLIENT: u32 = 0x4113;
pub const AUDIOCTL_IOC_FLUSH_SILENCE: u32 = 0x4114;
pub const AUDIOCTL_IOC_SET_CLIENT_FORMAT: u32 = 0x4115;

const EAGAIN: i64 = -11;
const EFAULT: i64 = -14;
const EBUSY: i64 = -16;
const ENODEV: i64 = -19;
const EINVAL: i64 = -22;
const ENOTTY: i64 = -25;
const ENOSPC: i64 = -28;

/// One playback client.  `buf` points at a boot-time allocation of
/// `CLIENT_BYTES`; access is serialized by `AUDIO_STATE`.
#[derive(Clone, Copy)]
struct Client {
    used: bool,
    eof: bool,
    pid: u32,
    id: u32,
    rate: u32,
    channels: u32,
    format: u32,
    vol_l: u32,
    vol_r: u32,
    mute: bool,
    buf: *mut u8,
    head: usize,
    tail: usize,
    count: usize,
    conv_started: bool,
    conv_flushed: bool,
    conv_prev_l: i16,
    conv_prev_r: i16,
    conv_k: u64,
    conv_pos: u64,
    conv_step: u64,
    played: u64,
    underruns: u64,
    overruns: u64,
    writes: u64,
}

impl Client {
    const fn empty() -> Self {
        Client {
            used: false,
            eof: false,
            pid: 0,
            id: 0,
            rate: OUT_RATE,
            channels: OUT_CHANNELS,
            format: FMT_S16LE,
            vol_l: 100,
            vol_r: 100,
            mute: false,
            buf: core::ptr::null_mut(),
            head: 0,
            tail: 0,
            count: 0,
            conv_started: false,
            conv_flushed: false,
            conv_prev_l: 0,
            conv_prev_r: 0,
            conv_k: 0,
            conv_pos: 0,
            conv_step: 1u64 << 32,
            played: 0,
            underruns: 0,
            overruns: 0,
            writes: 0,
        }
    }

    fn reset(&mut self, pid: u32, id: u32) {
        let buf = self.buf;
        *self = Client::empty();
        self.buf = buf;
        self.used = true;
        self.pid = pid;
        self.id = id;
    }

    fn clear_ring(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.count = 0;
    }

    fn reset_converter(&mut self) {
        self.conv_started = false;
        self.conv_flushed = false;
        self.conv_prev_l = 0;
        self.conv_prev_r = 0;
        self.conv_k = 0;
        self.conv_pos = 0;
        self.conv_step = ((self.rate as u64) << 32) / OUT_RATE as u64;
    }

    fn frames(&self) -> usize {
        self.count / 4
    }
}

struct Mixer {
    ready: bool,
    allocated: usize,
    next_id: u32,
    master_left: u32,
    master_right: u32,
    master_mute: bool,
    silenced: bool,
    clients: [Client; MAX_CLIENTS],
    mixed_frames: u64,
    underruns: u64,
    overruns: u64,
}

impl Mixer {
    const fn empty() -> Self {
        Mixer {
            ready: false,
            allocated: 0,
            next_id: 0,
            master_left: 100,
            master_right: 100,
            master_mute: false,
            silenced: false,
            clients: [Client::empty(); MAX_CLIENTS],
            mixed_frames: 0,
            underruns: 0,
            overruns: 0,
        }
    }

    fn active(&self) -> usize {
        let n = self.allocated;
        self.clients[..n].iter().filter(|c| c.used).count()
    }
}

static AUDIO_STATE: IrqSpinLock = IrqSpinLock::new();
static mut MIXER: Mixer = Mixer::empty();
static PUMP_STARTED: AtomicBool = AtomicBool::new(false);

#[inline]
unsafe fn mixer() -> &'static mut Mixer {
    &mut *addr_of_mut!(MIXER)
}

/// Periodic mixer pump.  It is a low-priority BSP kernel task because the HDA
/// command/stream path and all ring-3 audio syscalls are BSP-bound in this
/// milestone.  `block_ticks` (rather than `sched::sleep_ms`) keeps the task's
/// priority stable across a long uptime.
extern "C" fn pump_task() -> ! {
    loop {
        crate::linux::block_ticks(5);
        // Service the ALSA mmap PCM path first: it commits the client's
        // published appl_ptr into the same DMA ring the mixer would use, so
        // the two must never run in one pump iteration.
        crate::alsa::mmap_service();
        let _g = AUDIO_STATE.lock();
        let m = unsafe { mixer() };
        reap_locked(m);
        pump_locked(m);
    }
}

/// Start the mixer pump on first use.  `hda::init` runs before `sched::init`,
/// so the task cannot be created during boot device bring-up.
fn ensure_pump() {
    if PUMP_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let started = unsafe { sched::create_kernel_on("audiomix", pump_task, 12, 8, 0).is_some() };
    if !started {
        PUMP_STARTED.store(false, Ordering::Release);
    }
}

/// Allocate the bounded client rings.  Called once from `hda::init` after the
/// controller is usable, before user tasks exist.  A partial allocation simply
/// lowers the number of available client slots; boot continues.
pub fn init() {
    unsafe {
        let m = mixer();
        *m = Mixer::empty();
        let mut i = 0;
        while i < MAX_CLIENTS {
            let p = heap::kzalloc(CLIENT_BYTES);
            if p.is_null() {
                break;
            }
            m.clients[i].buf = p;
            i += 1;
        }
        m.allocated = i;
        m.ready = i != 0;
        crate::kprintln!(
            "  audio: mixer ready: {} client slots x {} KiB, canonical {} Hz S16LE stereo -> one HDA stream",
            i,
            CLIENT_BYTES / 1024,
            OUT_RATE
        );
        if i < MAX_CLIENTS {
            crate::kprintln!(
                "  audio: only {} of {} client slots allocated",
                i,
                MAX_CLIENTS
            );
        }
    }
}

pub fn ready() -> bool {
    unsafe { (*addr_of_mut!(MIXER)).ready }
}

pub fn writable() -> bool {
    hda::present()
}

pub fn ring_bytes() -> usize {
    hda::ring_bytes()
}

// ---------------------------------------------------------------------------
// Client ring and conversion helpers (caller holds AUDIO_STATE)
// ---------------------------------------------------------------------------

fn read_byte(c: &Client, idx: usize) -> u8 {
    unsafe { *c.buf.add(idx % CLIENT_BYTES) }
}

fn write_byte(c: &mut Client, idx: usize, b: u8) {
    unsafe { *c.buf.add(idx % CLIENT_BYTES) = b }
}

fn peek_frame(c: &Client, off_frames: usize) -> (i16, i16) {
    let idx = (c.tail + off_frames * 4) % CLIENT_BYTES;
    let l = u16::from_le_bytes([read_byte(c, idx), read_byte(c, idx + 1)]) as i16;
    let r = u16::from_le_bytes([read_byte(c, idx + 2), read_byte(c, idx + 3)]) as i16;
    (l, r)
}

fn pop_frame(c: &mut Client) -> (i16, i16) {
    let f = peek_frame(c, 0);
    c.tail = (c.tail + 4) % CLIENT_BYTES;
    c.count -= 4;
    f
}

fn push_frame(c: &mut Client, l: i16, r: i16) -> bool {
    if c.count + 4 > CLIENT_BYTES {
        return false;
    }
    let lb = l.to_le_bytes();
    let rb = r.to_le_bytes();
    let idx = c.head;
    write_byte(c, idx, lb[0]);
    write_byte(c, idx + 1, lb[1]);
    write_byte(c, idx + 2, rb[0]);
    write_byte(c, idx + 3, rb[1]);
    c.head = (idx + 4) % CLIENT_BYTES;
    c.count += 4;
    true
}

/// Emit one canonical frame for the current input position.  `prev` and `cur`
/// bracket the input interval the output sample falls in.
fn conv_emit(c: &mut Client, prev: (i16, i16), cur: (i16, i16), pos: u64, base: u64) -> bool {
    let frac = pos.saturating_sub(base).min(1u64 << 32);
    let interp = |a: i16, b: i16| -> i16 {
        let d = b as i64 - a as i64;
        let v = a as i64 + ((d * frac as i64) >> 32);
        v.clamp(i16::MIN as i64, i16::MAX as i64) as i16
    };
    push_frame(c, interp(prev.0, cur.0), interp(prev.1, cur.1))
}

/// Feed one input frame through the linear resampler and append every output
/// frame it completes.  The caller guarantees at least two output slots are
/// free (one input frame can produce at most two frames at 44.1 -> 48 kHz).
fn conv_input_frame(c: &mut Client, l: i16, r: i16) {
    let cur = (l, r);
    if !c.conv_started {
        c.conv_started = true;
        c.conv_prev_l = l;
        c.conv_prev_r = r;
        // First sample is output at t = 0.
        let _ = push_frame(c, l, r);
        c.conv_pos = c.conv_step;
        c.conv_k = 0;
        return;
    }
    c.conv_k = c.conv_k.saturating_add(1);
    let k = c.conv_k;
    let base = (k - 1) << 32;
    let end = k << 32;
    let prev = (c.conv_prev_l, c.conv_prev_r);
    while c.conv_pos <= end {
        if !conv_emit(c, prev, cur, c.conv_pos, base) {
            break;
        }
        c.conv_pos = c.conv_pos.saturating_add(c.conv_step);
    }
    c.conv_prev_l = l;
    c.conv_prev_r = r;
}

/// Flush the final fractional position with the last input sample held.  For
/// 48 kHz this emits nothing; for 44.1 kHz it emits at most two frames.
fn conv_flush(c: &mut Client) {
    if !c.conv_started || c.conv_flushed {
        return;
    }
    if c.conv_step == (1u64 << 32) {
        c.conv_flushed = true;
        return;
    }
    let end = (c.conv_k + 1) << 32;
    let prev = (c.conv_prev_l, c.conv_prev_r);
    while c.conv_pos < end {
        if c.count + 4 > CLIENT_BYTES {
            return;
        }
        let _ = push_frame(c, prev.0, prev.1);
        c.conv_pos = c.conv_pos.saturating_add(c.conv_step);
    }
    c.conv_flushed = true;
}

/// Convert as many whole input frames as fit, returning consumed bytes.
fn convert_input(c: &mut Client, data: &[u8]) -> usize {
    let frame_bytes = (c.channels as usize) * 2;
    if frame_bytes == 0 {
        return 0;
    }
    let mut off = 0usize;
    while off + frame_bytes <= data.len() {
        // At most two canonical frames per input frame at the supported rates.
        if c.count + 8 > CLIENT_BYTES {
            break;
        }
        let l = i16::from_le_bytes([data[off], data[off + 1]]);
        let r = if frame_bytes == 4 {
            i16::from_le_bytes([data[off + 2], data[off + 3]])
        } else {
            l
        };
        conv_input_frame(c, l, r);
        off += frame_bytes;
    }
    off
}

// ---------------------------------------------------------------------------
// Mixing
// ---------------------------------------------------------------------------

#[inline]
fn apply_gain(sample: i16, client_vol: u32, master_vol: u32) -> i64 {
    let num = (client_vol.min(100) as i64) * (master_vol.min(100) as i64);
    (sample as i64 * num) / 10_000
}

/// Produce one canonical output frame by summing every client that has data.
fn mix_one(m: &mut Mixer) -> (i16, i16) {
    let mut lsum = 0i64;
    let mut rsum = 0i64;
    for i in 0..m.allocated {
        let c = &mut m.clients[i];
        if !c.used || c.count < 4 {
            continue;
        }
        let (l, r) = pop_frame(c);
        c.played = c.played.saturating_add(1);
        if c.mute || m.master_mute {
            continue;
        }
        lsum += apply_gain(l, c.vol_l, m.master_left);
        rsum += apply_gain(r, c.vol_r, m.master_right);
    }
    (
        lsum.clamp(i16::MIN as i64, i16::MAX as i64) as i16,
        rsum.clamp(i16::MIN as i64, i16::MAX as i64) as i16,
    )
}

unsafe fn output_push_bytes(data: &[u8]) -> usize {
    hda::output_push(data)
}

/// Queue silence until the HDA ring is full.  Used when the last client
/// leaves so the ring cannot loop an old tone forever.
fn fill_ring_silence() {
    let zeros = [0u8; 2048];
    let mut guard = 0;
    while guard < (hda::ring_bytes() / zeros.len()) + 8 {
        let free = hda::output_free();
        if free < 4 {
            break;
        }
        let n = free.min(zeros.len()) & !3;
        if n == 0 {
            break;
        }
        if unsafe { output_push_bytes(&zeros[..n]) } == 0 {
            break;
        }
        guard += 1;
    }
}

/// Fill the HDA ring from client data, bounded by `TARGET_BYTES`.  When every
/// client is dry, a small silence cushion is maintained instead of padding a
/// full ring (which would add hundreds of milliseconds of control latency).
fn pump_locked(m: &mut Mixer) -> usize {
    if !m.ready || !hda::present() || hda::alsa_owned() {
        return 0;
    }
    if m.active() == 0 {
        if hda::output_started() && !m.silenced {
            fill_ring_silence();
            m.silenced = true;
        }
        return 0;
    }
    m.silenced = false;

    let mut dry = [false; MAX_CLIENTS];
    for i in 0..m.allocated {
        dry[i] = m.clients[i].used && m.clients[i].count < 4;
    }

    let mut produced = 0usize;
    let mut chunk = [0u8; CHUNK_FRAMES * 4];
    loop {
        let occ = hda::output_occupancy();
        if occ >= TARGET_BYTES {
            break;
        }
        let free = hda::output_free();
        if free < 4 {
            break;
        }
        let mut any = false;
        let mut avail = 0usize;
        let n = m.allocated;
        for c in m.clients[..n].iter() {
            if c.used && c.count >= 4 {
                any = true;
                avail = avail.max(c.count / 4);
            }
        }
        if !any && occ >= MIN_SILENCE_BYTES {
            break;
        }
        let mut frames = ((TARGET_BYTES - occ) / 4).min(free / 4).min(CHUNK_FRAMES);
        if any {
            frames = frames.min(avail);
        }
        if frames == 0 {
            break;
        }
        if any {
            for f in 0..frames {
                let (l, r) = mix_one(m);
                let lb = l.to_le_bytes();
                let rb = r.to_le_bytes();
                let o = f * 4;
                chunk[o] = lb[0];
                chunk[o + 1] = lb[1];
                chunk[o + 2] = rb[0];
                chunk[o + 3] = rb[1];
            }
            m.mixed_frames = m.mixed_frames.saturating_add(frames as u64);
        } else {
            for b in &mut chunk[..frames * 4] {
                *b = 0;
            }
        }
        let n = unsafe { output_push_bytes(&chunk[..frames * 4]) };
        produced += n;
        if n < frames * 4 {
            break;
        }
        if !any {
            break;
        }
    }

    if produced != 0 {
        for i in 0..m.allocated {
            if dry[i] && m.clients[i].used && m.clients[i].count < 4 {
                m.clients[i].underruns = m.clients[i].underruns.saturating_add(1);
                m.underruns = m.underruns.saturating_add(1);
            }
        }
    }
    produced
}

fn free_client(m: &mut Mixer, i: usize) {
    let buf = m.clients[i].buf;
    m.clients[i] = Client::empty();
    m.clients[i].buf = buf;
}

/// Drop streams whose owning task is a zombie/has exited.  Pending canonical
/// frames are marked end-of-stream and drained by the next pump.
fn reap_locked(m: &mut Mixer) {
    for i in 0..m.allocated {
        if !m.clients[i].used {
            continue;
        }
        let state = sched::state_of(m.clients[i].pid);
        let dead = match state {
            None => true,
            Some(s) => s == sched::TASK_ZOMBIE || s == sched::TASK_UNUSED,
        };
        if !dead {
            continue;
        }
        if m.clients[i].count == 0 {
            free_client(m, i);
        } else {
            m.clients[i].eof = true;
            conv_flush(&mut m.clients[i]);
        }
    }
}

fn find_by_pid(m: &Mixer, pid: u32) -> Option<usize> {
    (0..m.allocated).find(|&i| m.clients[i].used && m.clients[i].pid == pid)
}

fn find_by_id(m: &Mixer, id: u32) -> Option<usize> {
    (0..m.allocated).find(|&i| m.clients[i].used && m.clients[i].id == id)
}

fn ensure_client(m: &mut Mixer, pid: u32) -> Option<usize> {
    if let Some(i) = find_by_pid(m, pid) {
        return Some(i);
    }
    reap_locked(m);
    let slot = (0..m.allocated).find(|&i| !m.clients[i].used)?;
    let id = m.next_id;
    m.next_id = m.next_id.wrapping_add(1);
    m.clients[slot].reset(pid, id);
    Some(slot)
}

fn validate_rate(rate: u32) -> bool {
    rate == RATE_44100 || rate == RATE_48000
}

fn validate_channels(ch: u32) -> bool {
    ch == 1 || ch == 2
}

fn validate_format(fmt: u32) -> bool {
    fmt == FMT_S16LE
}

// ---------------------------------------------------------------------------
// User write path
// ---------------------------------------------------------------------------

/// Copy user PCM into a task's canonical client stream and let the mixer feed
/// the HDA ring.  Writes are frame-aligned; a client ring that stays full for
/// more than a bounded interval returns a short count (or EAGAIN when no byte
/// was accepted), so a stalled client can never hold a kernel lock or wedge
/// the other streams.
pub unsafe fn write_user(pml4: u64, ptr: u64, len: usize) -> i64 {
    if len == 0 {
        return 0;
    }
    if !hda::present() {
        return ENODEV;
    }
    if hda::alsa_owned() {
        // The ALSA PCM substream owns the hardware stream; the software mixer
        // is quiesced until that client closes.  Do not accept samples that
        // could never reach the DMA engine.
        return EBUSY;
    }
    if !ready() {
        return ENOSPC;
    }
    ensure_pump();
    let pid = sched::current_pid();
    if pid == 0 {
        return ENODEV;
    }
    let want = len.min(1024 * 1024);
    let frame_bytes = {
        let _g = AUDIO_STATE.lock();
        let m = mixer();
        match find_by_pid(m, pid) {
            Some(i) => (m.clients[i].channels as usize) * 2,
            None => 4,
        }
    };
    if frame_bytes == 0 || want % frame_bytes != 0 {
        return EINVAL;
    }

    let mut buf = [0u8; 1024];
    let mut done = 0usize;
    let mut waited_ms = 0u32;
    let mut stalled = false;
    while done < want {
        let n = (want - done).min(buf.len());
        if crate::linux::copy_from_user(pml4, ptr + done as u64, &mut buf[..n]).is_err() {
            return if done == 0 { EFAULT } else { done as i64 };
        }
        let mut used = 0usize;
        {
            let _g = AUDIO_STATE.lock();
            let m = mixer();
            let Some(ci) = ensure_client(m, pid) else {
                return if done == 0 { ENOSPC } else { done as i64 };
            };
            let c = &mut m.clients[ci];
            used = convert_input(c, &buf[..n]);
            c.writes = c.writes.saturating_add(used as u64);
            pump_locked(m);
        }
        done += used;
        if used == n {
            waited_ms = 0;
            continue;
        }
        if used == 0 {
            if !stalled {
                stalled = true;
                let _g = AUDIO_STATE.lock();
                let m = mixer();
                if let Some(i) = find_by_pid(m, pid) {
                    m.clients[i].overruns = m.clients[i].overruns.saturating_add(1);
                    m.overruns = m.overruns.saturating_add(1);
                }
            }
            if waited_ms >= 250 {
                return if done == 0 { EAGAIN } else { done as i64 };
            }
            crate::linux::block_ticks(1);
            waited_ms += 1;
        } else {
            waited_ms = 0;
        }
    }
    done as i64
}

// ---------------------------------------------------------------------------
// ioctl ABI
// ---------------------------------------------------------------------------

unsafe fn read_words<const N: usize>(pml4: u64, arg: u64) -> Result<[u8; N], i64> {
    if arg == 0 {
        return Err(EFAULT);
    }
    let mut b = [0u8; N];
    if crate::linux::copy_from_user(pml4, arg, &mut b).is_err() {
        return Err(EFAULT);
    }
    Ok(b)
}

unsafe fn write_words(pml4: u64, arg: u64, data: &[u8]) -> i64 {
    if arg == 0 {
        return EFAULT;
    }
    if crate::linux::write_user(pml4, arg, data).is_err() {
        return EFAULT;
    }
    0
}

#[inline]
fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn u64_at(b: &[u8], off: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(a)
}

fn format_bytes(rate: u32, channels: u32, format: u32) -> [u8; 16] {
    let frame = channels.saturating_mul(2);
    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&rate.to_le_bytes());
    b[4..8].copy_from_slice(&channels.to_le_bytes());
    b[8..12].copy_from_slice(&format.to_le_bytes());
    b[12..16].copy_from_slice(&frame.to_le_bytes());
    b
}

fn gain_bytes(client: u32, left: u32, right: u32, mute: u32) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&client.to_le_bytes());
    b[4..8].copy_from_slice(&left.to_le_bytes());
    b[8..12].copy_from_slice(&right.to_le_bytes());
    b[12..16].copy_from_slice(&mute.to_le_bytes());
    b
}

/// 20 u64 words; see docs/DRIVERS.md.  Layout is identical for `/dev/audio`
/// statistics and `/dev/audioctl` info.
fn info_words(m: &Mixer, client: usize) -> [u8; 208] {
    let c = m.clients.get(client);
    let mut w = [0u64; 26];
    w[0] = 1; // ABI version
    w[1] = OUT_RATE as u64;
    w[2] = OUT_CHANNELS as u64;
    w[3] = FMT_S16LE as u64;
    w[4] = m.allocated as u64;
    w[5] = m.master_left as u64;
    w[6] = m.master_right as u64;
    w[7] = m.master_mute as u64;
    w[8] = m.active() as u64;
    w[9] = m.mixed_frames;
    w[10] = m.underruns;
    w[11] = m.overruns;
    w[12] = hda::ring_bytes() as u64;
    w[13] = hda::output_started() as u64;
    w[14] = c.map(|c| c.id as u64).unwrap_or(u32::MAX as u64);
    w[15] = c.map(|c| c.frames() as u64).unwrap_or(0);
    w[16] = c.map(|c| c.underruns).unwrap_or(0);
    w[17] = c.map(|c| c.overruns).unwrap_or(0);
    w[18] = c.map(|c| c.played).unwrap_or(0);
    w[19] = c.map(|c| c.writes).unwrap_or(0);
    let (hw_write, hw_played, hw_lpib, hw_running, hw_broken, hw_underruns) = hda::output_debug();
    w[20] = hw_write;
    w[21] = hw_played;
    w[22] = hw_lpib as u64;
    w[23] = hw_running as u64;
    w[24] = hw_underruns;
    w[25] = hw_broken as u64;
    let mut b = [0u8; 208];
    for (i, v) in w.iter().enumerate() {
        b[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
    }
    b
}

fn client_state_words(m: &Mixer, id: u32) -> Option<[u8; 128]> {
    let i = find_by_id(m, id)?;
    let c = &m.clients[i];
    let mut w = [0u64; 16];
    w[0] = c.id as u64;
    w[1] = c.used as u64;
    w[2] = c.pid as u64;
    w[3] = c.rate as u64;
    w[4] = c.channels as u64;
    w[5] = c.format as u64;
    w[6] = c.vol_l as u64;
    w[7] = c.vol_r as u64;
    w[8] = c.mute as u64;
    w[9] = c.frames() as u64;
    w[10] = c.played;
    w[11] = c.underruns;
    w[12] = c.overruns;
    w[13] = c.eof as u64;
    w[14] = c.writes;
    w[15] = 0;
    let mut b = [0u8; 128];
    for (i, v) in w.iter().enumerate() {
        b[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
    }
    Some(b)
}

fn apply_gain_words(c: &mut Client, b: &[u8]) -> i64 {
    let left = u32_at(b, 4);
    let right = u32_at(b, 8);
    let mute = u32_at(b, 12);
    if left > 100 || right > 100 || mute > 1 {
        return EINVAL;
    }
    c.vol_l = left;
    c.vol_r = right;
    c.mute = mute == 1;
    0
}

unsafe fn audio_client_ioctl(cmd: u32, arg: u64, pml4: u64) -> i64 {
    if !hda::present() || !ready() {
        return ENODEV;
    }
    ensure_pump();
    let pid = sched::current_pid();
    if pid == 0 {
        return ENODEV;
    }
    match cmd {
        AUDIO_IOC_GET_CLIENT => {
            let id = {
                let _g = AUDIO_STATE.lock();
                let m = mixer();
                let Some(i) = ensure_client(m, pid) else {
                    return ENOSPC;
                };
                m.clients[i].id.to_le_bytes()
            };
            write_words(pml4, arg, &id)
        }
        AUDIO_IOC_GET_FORMAT => {
            let b = {
                let _g = AUDIO_STATE.lock();
                let m = mixer();
                let Some(i) = ensure_client(m, pid) else {
                    return ENOSPC;
                };
                let c = &m.clients[i];
                format_bytes(c.rate, c.channels, c.format)
            };
            write_words(pml4, arg, &b)
        }
        AUDIO_IOC_SET_FORMAT => {
            let Ok(b) = read_words::<16>(pml4, arg) else {
                return EFAULT;
            };
            let rate = u32_at(&b, 0);
            let channels = u32_at(&b, 4);
            let format = u32_at(&b, 8);
            if !validate_rate(rate) || !validate_channels(channels) || !validate_format(format) {
                return EINVAL;
            }
            let _g = AUDIO_STATE.lock();
            let m = mixer();
            let Some(i) = ensure_client(m, pid) else {
                return ENOSPC;
            };
            let c = &mut m.clients[i];
            if c.count != 0 || c.eof {
                return EBUSY;
            }
            c.rate = rate;
            c.channels = channels;
            c.format = format;
            c.clear_ring();
            c.reset_converter();
            0
        }
        AUDIO_IOC_GET_GAIN => {
            let b = {
                let _g = AUDIO_STATE.lock();
                let m = mixer();
                let Some(i) = ensure_client(m, pid) else {
                    return ENOSPC;
                };
                let c = &m.clients[i];
                gain_bytes(c.id, c.vol_l, c.vol_r, c.mute as u32)
            };
            write_words(pml4, arg, &b)
        }
        AUDIO_IOC_SET_GAIN => {
            let Ok(b) = read_words::<16>(pml4, arg) else {
                return EFAULT;
            };
            let _g = AUDIO_STATE.lock();
            let m = mixer();
            let Some(i) = ensure_client(m, pid) else {
                return ENOSPC;
            };
            apply_gain_words(&mut m.clients[i], &b)
        }
        AUDIO_IOC_GET_STATS => {
            let b = {
                let _g = AUDIO_STATE.lock();
                let m = mixer();
                let Some(i) = ensure_client(m, pid) else {
                    return ENOSPC;
                };
                info_words(m, i)
            };
            write_words(pml4, arg, &b)
        }
        AUDIO_IOC_CLOSE => close_client(pid),
        _ => ENOTTY,
    }
}

/// Mark a client end-of-stream, drain its canonical ring through the mixer and
/// release the slot.  The wait is bounded and never holds the mixer lock while
/// sleeping.
unsafe fn close_client(pid: u32) -> i64 {
    let start = crate::pit::ticks();
    loop {
        {
            let _g = AUDIO_STATE.lock();
            let m = mixer();
            let Some(i) = find_by_pid(m, pid) else {
                pump_locked(m);
                return 0;
            };
            {
                let c = &mut m.clients[i];
                c.eof = true;
                conv_flush(c);
            }
            pump_locked(m);
            if m.clients[i].count == 0 {
                free_client(m, i);
                pump_locked(m);
                return 0;
            }
        }
        if crate::pit::ticks().saturating_sub(start) > 5000 {
            let _g = AUDIO_STATE.lock();
            let m = mixer();
            if let Some(i) = find_by_pid(m, pid) {
                free_client(m, i);
                pump_locked(m);
            }
            return 0;
        }
        crate::linux::block_ticks(1);
    }
}

unsafe fn audio_control_ioctl(cmd: u32, arg: u64, pml4: u64) -> i64 {
    if !hda::present() || !ready() {
        return ENODEV;
    }
    match cmd {
        AUDIOCTL_IOC_GET_INFO => {
            let b = {
                let _g = AUDIO_STATE.lock();
                let m = mixer();
                info_words(m, usize::MAX)
            };
            write_words(pml4, arg, &b)
        }
        AUDIOCTL_IOC_SET_MASTER => {
            let Ok(b) = read_words::<16>(pml4, arg) else {
                return EFAULT;
            };
            let left = u32_at(&b, 4);
            let right = u32_at(&b, 8);
            let mute = u32_at(&b, 12);
            if left > 100 || right > 100 || mute > 1 {
                return EINVAL;
            }
            let _g = AUDIO_STATE.lock();
            let m = mixer();
            m.master_left = left;
            m.master_right = right;
            m.master_mute = mute == 1;
            // Keep the card-level ALSA Master element and the codec output
            // amp in sync with the private mixer control.
            drop(_g);
            let _ = hda::set_master_volume(left, right);
            0
        }
        AUDIOCTL_IOC_SET_CLIENT => {
            let Ok(b) = read_words::<16>(pml4, arg) else {
                return EFAULT;
            };
            let id = u32_at(&b, 0);
            let _g = AUDIO_STATE.lock();
            let m = mixer();
            let Some(i) = find_by_id(m, id) else {
                return ENODEV;
            };
            apply_gain_words(&mut m.clients[i], &b)
        }
        AUDIOCTL_IOC_QUERY_CLIENT => {
            let Ok(b) = read_words::<8>(pml4, arg) else {
                return EFAULT;
            };
            let id = u32_at(&b, 0);
            let _g = AUDIO_STATE.lock();
            let m = mixer();
            let Some(state) = client_state_words(m, id) else {
                return ENODEV;
            };
            drop(_g);
            write_words(pml4, arg, &state)
        }
        AUDIOCTL_IOC_SET_CLIENT_FORMAT => {
            // 8 x u32: client id, rate, channels, format, pad[4].
            let Ok(b) = read_words::<32>(pml4, arg) else {
                return EFAULT;
            };
            let id = u32_at(&b, 0);
            let rate = u32_at(&b, 4);
            let channels = u32_at(&b, 8);
            let format = u32_at(&b, 12);
            if !validate_rate(rate) || !validate_channels(channels) || !validate_format(format) {
                return EINVAL;
            }
            let _g = AUDIO_STATE.lock();
            let m = mixer();
            let Some(i) = find_by_id(m, id) else {
                return ENODEV;
            };
            let c = &mut m.clients[i];
            if c.count != 0 || c.eof {
                return EBUSY;
            }
            c.rate = rate;
            c.channels = channels;
            c.format = format;
            c.clear_ring();
            c.reset_converter();
            0
        }
        AUDIOCTL_IOC_FLUSH_SILENCE => {
            if hda::alsa_owned() {
                return EBUSY;
            }
            // Wait, bounded, until the queued mixed audio has mostly played so
            // the replacement silence is not hundreds of milliseconds late.
            let start = crate::pit::ticks();
            loop {
                {
                    let _g = AUDIO_STATE.lock();
                    let m = mixer();
                    if m.active() != 0 {
                        return EBUSY;
                    }
                    if !hda::output_started() || hda::output_occupancy() <= 4096 {
                        break;
                    }
                }
                if crate::pit::ticks().saturating_sub(start) > 3000 {
                    break;
                }
                crate::linux::block_ticks(2);
            }
            let _g = AUDIO_STATE.lock();
            let m = mixer();
            if m.active() != 0 {
                return EBUSY;
            }
            fill_ring_silence();
            0
        }
        _ => ENOTTY,
    }
}

/// Main entry from `devfs` for `ROLE_AUDIO` ioctls.
pub unsafe fn ioctl_audio(cmd: u32, arg: u64, pml4: u64) -> i64 {
    audio_client_ioctl(cmd, arg, pml4)
}

/// Main entry from `devfs` for `ROLE_AUDIOCTL` ioctls.
pub unsafe fn ioctl_control(cmd: u32, arg: u64, pml4: u64) -> i64 {
    audio_control_ioctl(cmd, arg, pml4)
}

/// Called by the HDA shutdown path: drop every stream (the controller is
/// about to stop).
pub fn shutdown() {
    let _g = AUDIO_STATE.lock();
    unsafe {
        let m = mixer();
        for i in 0..m.allocated {
            free_client(m, i);
        }
        m.silenced = true;
    }
}

/// Number of live `/dev/audio` clients.  The ALSA PCM open path refuses to
/// steal the hardware stream while a software-mixer client is active.
pub fn active_clients() -> usize {
    let _g = AUDIO_STATE.lock();
    unsafe { mixer().active() }
}

/// Master gain in percent, left/right, and mute.  Shared by the private
/// `/dev/audioctl` ABI and the ALSA Master Playback Volume element.
pub fn master() -> (u32, u32, bool) {
    let _g = AUDIO_STATE.lock();
    unsafe {
        let m = mixer();
        (m.master_left, m.master_right, m.master_mute)
    }
}

pub fn set_master(left: u32, right: u32, mute: bool) -> bool {
    if left > 100 || right > 100 {
        return false;
    }
    let _g = AUDIO_STATE.lock();
    unsafe {
        let m = mixer();
        m.master_left = left;
        m.master_right = right;
        m.master_mute = mute;
    }
    true
}

/// After the ALSA substream releases the hardware, let the mixer re-evaluate
/// its silence cushion on the next pump instead of believing the ring is
/// already silent.
pub fn reset_silence() {
    let _g = AUDIO_STATE.lock();
    unsafe {
        mixer().silenced = false;
    }
}
