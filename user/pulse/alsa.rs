//! Intel HDA ALSA playback backend for the FerrumOS PulseAudio server.
//!
//! The server owns `/dev/snd/pcmC0D0p` (the same exclusive playback substream
//! `libasound` uses) and writes 2048-frame periods of its own 48 kHz S16LE
//! stereo mix.  Sink volume/mute is programmed through
//! `/dev/snd/controlC0` (`Master Playback Volume`), so the codec amp and the
//! kernel copy gain are the real sink control.
//!
//! Capture has its own `Capture` backend for `/dev/snd/pcmC0D0c`, the kernel
//! sink-monitor loopback.  It does not take playback ownership: one client can
//! record while another (or the software mixer) plays.

use crate::{close, ioctl, open, poll, Dec, O_NONBLOCK, O_RDWR, PollFd, POLLIN, POLLOUT};

const PCM_PVERSION: usize = 0x8004_4100;
const PCM_HW_REFINE: usize = 0xc260_4110;
const PCM_HW_PARAMS: usize = 0xc260_4111;
const PCM_SW_PARAMS: usize = 0xc088_4113;
const PCM_PREPARE: usize = 0x4140;
const PCM_DROP: usize = 0x4143;
const PCM_WRITEI: usize = 0x4018_4150;
const PCM_READI: usize = 0x8018_4151;
const PCM_DELAY: usize = 0x8008_4121;

const CTL_ELEM_READ: usize = 0xc4c8_5512;
const CTL_ELEM_WRITE: usize = 0xc4c8_5513;

const PERIOD_FRAMES: u64 = 2048;
const BUFFER_FRAMES: u64 = 32768;

#[repr(C)]
struct Xferi {
    result: i64,
    buf: *const i16,
    frames: u64,
}

fn put_le32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_le64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn get_le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn get_le64(b: &[u8], off: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(a)
}

pub struct Backend {
    pub fd: i32,
    pub open: bool,
    pub control_fd: i32,
    pub control_ok: bool,
    pub buffer_frames: u64,
    pub periods_written: u64,
    pub xruns: u64,
}

impl Backend {
    pub const fn new() -> Self {
        Backend {
            fd: -1,
            open: false,
            control_fd: -1,
            control_ok: false,
            buffer_frames: BUFFER_FRAMES,
            periods_written: 0,
            xruns: 0,
        }
    }

    pub fn open_control(&mut self) -> bool {
        if self.control_fd >= 0 {
            return self.control_ok;
        }
        let fd = open(b"/dev/snd/controlC0", O_RDWR);
        if fd < 0 {
            self.control_ok = false;
            return false;
        }
        self.control_fd = fd as i32;
        self.control_ok = true;
        true
    }

    fn ctl_id(b: &mut [u8]) {
        for x in b.iter_mut() {
            *x = 0;
        }
        put_le32(b, 0, 1); // numid 1 = Master Playback Volume
        put_le32(b, 4, 2); // SNDRV_CTL_ELEM_IFACE_MIXER
        let name = b"Master Playback Volume";
        b[16..16 + name.len()].copy_from_slice(name);
        put_le32(b, 60, 0); // index
    }

    /// Program the codec output amp and the kernel copy gain.  `l`/`r` are
    /// percentages 0..100.
    pub fn set_master(&mut self, l: u32, r: u32, mute: bool) -> bool {
        if !self.open_control() {
            return false;
        }
        let mut b = [0u8; 1224];
        Self::ctl_id(&mut b);
        let (lv, rv) = if mute {
            (0u32, 0u32)
        } else {
            (l.min(100), r.min(100))
        };
        put_le64(&mut b, 72, lv as u64);
        put_le64(&mut b, 80, rv as u64);
        let ret = unsafe { ioctl(self.control_fd as usize, CTL_ELEM_WRITE, b.as_mut_ptr() as usize) };
        if ret < 0 {
            println!("PULSE-CTL-FAIL ret={}", Dec(ret as i64));
            false
        } else {
            true
        }
    }

    pub fn read_master(&mut self) -> Option<(u32, u32, bool)> {
        if !self.open_control() {
            return None;
        }
        let mut b = [0u8; 1224];
        Self::ctl_id(&mut b);
        let ret = unsafe { ioctl(self.control_fd as usize, CTL_ELEM_READ, b.as_mut_ptr() as usize) };
        if ret < 0 {
            return None;
        }
        let l = get_le64(&b, 72) as u32;
        let r = get_le64(&b, 80) as u32;
        Some((l.min(100), r.min(100), l == 0 && r == 0))
    }

    fn configure(&mut self) -> bool {
        let fd = self.fd as usize;
        let mut ver = 0i32;
        let _ = unsafe { ioctl(fd, PCM_PVERSION, &mut ver as *mut i32 as usize) };

        // snd_pcm_hw_params: request the exact subset the kernel advertises.
        // rmask bits 0..2 select access/format/subformat, bits 8..19 select
        // all twelve intervals; the kernel intersects every one.
        let mut hw = [0u8; 608];
        put_le32(&mut hw, 4, 1 << 3); // RW_INTERLEAVED
        put_le32(&mut hw, 36, 1 << 2); // S16_LE
        put_le32(&mut hw, 68, 1 << 0); // STD subformat
        for k in 0..12 {
            let off = 260 + k * 12;
            put_le32(&mut hw, off, 0);
            put_le32(&mut hw, off + 4, 0xffff_ffff);
            put_le32(&mut hw, off + 8, 0);
        }
        put_le32(&mut hw, 512, 0x000f_ff07);
        let ret = unsafe { ioctl(fd, PCM_HW_REFINE, hw.as_mut_ptr() as usize) };
        if ret < 0 {
            println!("PULSE-ALSA-HW-REFINE-FAIL ret={}", Dec(ret as i64));
            return false;
        }
        let ret = unsafe { ioctl(fd, PCM_HW_PARAMS, hw.as_mut_ptr() as usize) };
        if ret < 0 {
            println!("PULSE-ALSA-HW-PARAMS-FAIL ret={}", Dec(ret as i64));
            return false;
        }
        self.buffer_frames = get_le32(&hw, 260 + 9 * 12) as u64;

        let mut sw = [0u8; 136];
        put_le64(&mut sw, 16, PERIOD_FRAMES); // avail_min
        put_le64(&mut sw, 32, 1); // start_threshold
        put_le64(&mut sw, 40, self.buffer_frames); // stop_threshold
        put_le64(&mut sw, 48, 0); // silence_threshold
        put_le64(&mut sw, 56, 0); // silence_size
        put_le64(&mut sw, 64, 1u64 << 30); // boundary
        let ret = unsafe { ioctl(fd, PCM_SW_PARAMS, sw.as_mut_ptr() as usize) };
        if ret < 0 {
            println!("PULSE-ALSA-SW-PARAMS-FAIL ret={}", Dec(ret as i64));
            return false;
        }
        let ret = unsafe { ioctl(fd, PCM_PREPARE, 0) };
        if ret < 0 {
            println!("PULSE-ALSA-PREPARE-FAIL ret={}", Dec(ret as i64));
            return false;
        }
        true
    }

    pub fn open_pcm(&mut self) -> bool {
        if self.open {
            return true;
        }
        let fd = open(b"/dev/snd/pcmC0D0p", O_RDWR);
        if fd < 0 {
            println!("PULSE-ALSA-OPEN-FAIL ret={}", Dec(fd as i64));
            return false;
        }
        self.fd = fd as i32;
        if !self.configure() {
            let _ = close(fd as usize);
            self.fd = -1;
            return false;
        }
        self.open = true;
        println!(
            "PULSE-ALSA-OPEN buffer={} period={}",
            Dec(self.buffer_frames as i64),
            Dec(PERIOD_FRAMES as i64)
        );
        true
    }

    pub fn prepare(&mut self) {
        if self.open {
            let _ = unsafe { ioctl(self.fd as usize, PCM_PREPARE, 0) };
        }
    }

    pub fn writable(&self) -> bool {
        if !self.open {
            return false;
        }
        let mut p = [PollFd::new(self.fd, POLLOUT)];
        let r = poll(&mut p, 0);
        r > 0 && p[0].revents & POLLOUT != 0
    }

    /// Write exactly one 2048-frame stereo period.  The caller fills silence
    /// when no client has data, so the DMA engine never runs dry while a
    /// stream exists.
    pub fn write_period(&mut self, samples: &[i16]) -> bool {
        if !self.open {
            return false;
        }
        let frames = (samples.len() / 2) as u64;
        let mut x = Xferi {
            result: 0,
            buf: samples.as_ptr(),
            frames,
        };
        let mut ret =
            unsafe { ioctl(self.fd as usize, PCM_WRITEI, &mut x as *mut Xferi as usize) };
        if ret < 0 {
            // EPIPE (DMA lapped the producer) or the native EBADFD mapping of
            // an XRUN: re-prepare once and retry the same period.  A real
            // underrun must not permanently poison the sink.
            self.xruns = self.xruns.saturating_add(1);
            self.prepare();
            x.result = 0;
            ret = unsafe { ioctl(self.fd as usize, PCM_WRITEI, &mut x as *mut Xferi as usize) };
        }
        if ret < 0 {
            if ret != -11 {
                println!("PULSE-ALSA-WRITE-FAIL ret={}", Dec(ret as i64));
            }
            return false;
        }
        if x.result as u64 != frames {
            println!(
                "PULSE-ALSA-WRITE-SHORT got={} want={}",
                Dec(x.result),
                Dec(frames as i64)
            );
            return false;
        }
        self.periods_written = self.periods_written.saturating_add(1);
        true
    }

    pub fn delay_frames(&self) -> u64 {
        if !self.open {
            return 0;
        }
        let mut d = 0i64;
        let r = unsafe { ioctl(self.fd as usize, PCM_DELAY, &mut d as *mut i64 as usize) };
        if r < 0 {
            0
        } else {
            d.max(0) as u64
        }
    }

    pub fn close_pcm(&mut self) {
        if self.open {
            let _ = unsafe { ioctl(self.fd as usize, PCM_DROP, 0) };
            let _ = close(self.fd as usize);
            self.fd = -1;
            self.open = false;
            println!("PULSE-ALSA-CLOSE periods={}", Dec(self.periods_written as i64));
        }
    }
}


/// Monitor-capture backend for `/dev/snd/pcmC0D0c`.  The kernel node captures
/// the real post-gain frames played into the HDA DMA engine, so this is a sink
/// monitor source, not an ADC.  It is opened O_NONBLOCK so the single-threaded
/// server never blocks in `readi`; poll readiness is driven by the kernel's
/// capture avail counter.
pub struct Capture {
    pub fd: i32,
    pub open: bool,
    pub buffer_frames: u64,
    pub frames_read: u64,
    pub xruns: u64,
}

impl Capture {
    pub const fn new() -> Self {
        Capture {
            fd: -1,
            open: false,
            buffer_frames: BUFFER_FRAMES,
            frames_read: 0,
            xruns: 0,
        }
    }

    fn configure(&mut self) -> bool {
        let fd = self.fd as usize;
        let mut ver = 0i32;
        let _ = unsafe { ioctl(fd, PCM_PVERSION, &mut ver as *mut i32 as usize) };

        let mut hw = [0u8; 608];
        put_le32(&mut hw, 4, 1 << 3); // RW_INTERLEAVED
        put_le32(&mut hw, 36, 1 << 2); // S16_LE
        put_le32(&mut hw, 68, 1 << 0); // STD subformat
        for k in 0..12 {
            let off = 260 + k * 12;
            put_le32(&mut hw, off, 0);
            put_le32(&mut hw, off + 4, 0xffff_ffff);
            put_le32(&mut hw, off + 8, 0);
        }
        put_le32(&mut hw, 512, 0x000f_ff07);
        let ret = unsafe { ioctl(fd, PCM_HW_REFINE, hw.as_mut_ptr() as usize) };
        if ret < 0 {
            println!("PULSE-CAP-HW-REFINE-FAIL ret={}", Dec(ret as i64));
            return false;
        }
        let ret = unsafe { ioctl(fd, PCM_HW_PARAMS, hw.as_mut_ptr() as usize) };
        if ret < 0 {
            println!("PULSE-CAP-HW-PARAMS-FAIL ret={}", Dec(ret as i64));
            return false;
        }
        self.buffer_frames = get_le32(&hw, 260 + 9 * 12) as u64;

        let mut sw = [0u8; 136];
        // 256 frames (5.3 ms) is small enough that the tail of a short tone is
        // delivered before the sink stops, and large enough to avoid a poll
        // storm.
        put_le64(&mut sw, 16, 256); // avail_min
        put_le64(&mut sw, 32, 1); // start_threshold
        put_le64(&mut sw, 40, self.buffer_frames); // stop_threshold
        put_le64(&mut sw, 48, 0); // silence_threshold
        put_le64(&mut sw, 56, 0); // silence_size
        put_le64(&mut sw, 64, 1u64 << 30); // boundary
        let ret = unsafe { ioctl(fd, PCM_SW_PARAMS, sw.as_mut_ptr() as usize) };
        if ret < 0 {
            println!("PULSE-CAP-SW-PARAMS-FAIL ret={}", Dec(ret as i64));
            return false;
        }
        let ret = unsafe { ioctl(fd, PCM_PREPARE, 0) };
        if ret < 0 {
            println!("PULSE-CAP-PREPARE-FAIL ret={}", Dec(ret as i64));
            return false;
        }
        true
    }

    pub fn open_capture(&mut self) -> bool {
        if self.open {
            return true;
        }
        let fd = open(b"/dev/snd/pcmC0D0c", O_RDWR | O_NONBLOCK);
        if fd < 0 {
            println!("PULSE-CAP-OPEN-FAIL ret={}", Dec(fd as i64));
            return false;
        }
        self.fd = fd as i32;
        if !self.configure() {
            let _ = close(fd as usize);
            self.fd = -1;
            return false;
        }
        self.open = true;
        println!(
            "PULSE-CAP-OPEN buffer={} period={}",
            Dec(self.buffer_frames as i64),
            Dec(PERIOD_FRAMES as i64)
        );
        true
    }

    pub fn prepare(&mut self) {
        if self.open {
            let _ = unsafe { ioctl(self.fd as usize, PCM_PREPARE, 0) };
        }
    }

    /// Non-blocking poll readiness.  The kernel reports POLLIN only when the
    /// capture avail counter reached the 256-frame `avail_min`.
    pub fn readable(&self) -> bool {
        if !self.open {
            return false;
        }
        let mut p = [PollFd::new(self.fd, POLLIN)];
        let r = poll(&mut p, 0);
        r > 0 && p[0].revents & POLLIN != 0
    }

    /// Read up to `samples.len()/2` frames.  Returns frames read (possibly a
    /// short count), 0 for EAGAIN, or a negative errno.
    pub fn read_frames(&mut self, samples: &mut [i16]) -> i64 {
        if !self.open {
            return -19; // ENODEV
        }
        let frames = (samples.len() / 2) as u64;
        let mut x = Xferi {
            result: 0,
            buf: samples.as_mut_ptr(),
            frames,
        };
        let mut ret =
            unsafe { ioctl(self.fd as usize, PCM_READI, &mut x as *mut Xferi as usize) };
        // Native syscalls report Linux EPIPE/EBADFD as native EINVAL (-1);
        // EAGAIN is native -6.  Either XRUN shape gets one prepare/retry.
        if ret < 0 && (ret == -32 || ret == -77 || ret == -1) {
            self.xruns = self.xruns.saturating_add(1);
            self.prepare();
            x.result = 0;
            ret = unsafe { ioctl(self.fd as usize, PCM_READI, &mut x as *mut Xferi as usize) };
        }
        if ret < 0 {
            if ret != -11 && ret != -6 {
                println!("PULSE-CAP-READ-FAIL ret={}", Dec(ret as i64));
            }
            return ret as i64;
        }
        let n = x.result;
        if n > 0 {
            self.frames_read = self.frames_read.saturating_add(n as u64);
        }
        n
    }

    pub fn close_capture(&mut self) {
        if self.open {
            let _ = unsafe { ioctl(self.fd as usize, PCM_DROP, 0) };
            let _ = close(self.fd as usize);
            self.fd = -1;
            self.open = false;
            println!(
                "PULSE-CAP-CLOSE frames={} xruns={}",
                Dec(self.frames_read as i64),
                Dec(self.xruns as i64)
            );
        }
    }
}
