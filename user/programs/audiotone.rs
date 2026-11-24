// audiotone: configurable native PCM client for the FerrumOS software mixer.
//
// Usage:
//   audiotone <freq_hz> <ms> <channels> <rate> <amp> <vol_l> <vol_r> \
//             <pause_ms> <pause_at_ms>
//
// It negotiates its own client format through /dev/audio, applies per-channel
// gain, writes a sine wave with bounded blocking writes, optionally pauses to
// induce a client-buffer underrun, queries its statistics and closes the stream
// with AUDIO_IOC_CLOSE so the drain/clean-close path is exercised.
//
// The kernel ABI is documented in docs/DRIVERS.md.  This program is native
// FerrumOS ABI only: no ALSA, PulseAudio, OSS or Linux ABI.
#![no_std]
#![no_main]

include!("../userlib.rs");

const AUDIO_IOC_SET_FORMAT: usize = 0x4102;
const AUDIO_IOC_SET_GAIN: usize = 0x4104;
const AUDIO_IOC_GET_CLIENT: usize = 0x4105;
const AUDIO_IOC_GET_STATS: usize = 0x4106;
const AUDIO_IOC_CLOSE: usize = 0x4107;

const FMT_S16LE: u32 = 1;

// One period of a 64-point sine, amplitude 12000.  Linear interpolation keeps
// the fundamental precise for arbitrary integer frequencies.
const SINE: [i32; 64] = [
    0, 1176, 2341, 3483, 4592, 5657, 6667, 7613, 8485, 9276, 9978, 10583, 11087, 11483, 11769,
    11942, 12000, 11942, 11769, 11483, 11087, 10583, 9978, 9276, 8485, 7613, 6667, 5657, 4592,
    3483, 2341, 1176, 0, -1176, -2341, -3483, -4592, -5657, -6667, -7613, -8485, -9276, -9978,
    -10583, -11087, -11483, -11769, -11942, -12000, -11942, -11769, -11483, -11087, -10583, -9978,
    -9276, -8485, -7613, -6667, -5657, -4592, -3483, -2341, -1176,
];

#[repr(C)]
struct Fmt {
    rate: u32,
    channels: u32,
    format: u32,
    frame_bytes: u32,
}

#[repr(C)]
struct Gain {
    client: u32,
    left: u32,
    right: u32,
    mute: u32,
}

#[repr(C)]
struct Info {
    words: [u64; 26],
}

fn parse_u64(b: &[u8]) -> u64 {
    let mut v = 0u64;
    for &c in b {
        if c.is_ascii_digit() {
            v = v.saturating_mul(10).saturating_add((c - b'0') as u64);
        }
    }
    v
}

fn sine_at(phase: u64, amp: i64) -> i16 {
    let idx = ((phase >> 26) & 63) as usize;
    let sub = ((phase & 0x03ff_ffff) << 6) as i64;
    let a = SINE[idx] as i64;
    let b = SINE[(idx + 1) & 63] as i64;
    let raw = a + (((b - a) * sub) >> 32);
    let v = (raw * amp) / 12000;
    v.clamp(i16::MIN as i64, i16::MAX as i64) as i16
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 10 {
        println!(
            "usage: audiotone freq_hz ms channels rate amp vol_l vol_r pause_ms pause_at_ms"
        );
        return 2;
    }
    let get = |i: usize| unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
    let freq = parse_u64(get(1)).clamp(20, 20_000) as u32;
    let ms = parse_u64(get(2)).clamp(1, 60_000) as u32;
    let channels = parse_u64(get(3)).clamp(1, 2) as u32;
    let rate = parse_u64(get(4));
    let amp = parse_u64(get(5)).clamp(0, 20_000) as i64;
    let vol_l = parse_u64(get(6)).min(100) as u32;
    let vol_r = parse_u64(get(7)).min(100) as u32;
    let pause_ms = parse_u64(get(8)).min(10_000) as u32;
    let pause_at = parse_u64(get(9)).min(60_000) as u32;
    let rate = if rate == 44_100 { 44_100 } else { 48_000 };
    let frame_bytes = (channels * 2) as usize;
    let frames = ((ms as u64) * rate as u64 / 1000) as u32;

    println!(
        "AUDIOTONE-START freq={} ms={} ch={} rate={} amp={} vol={}/{} pause={}@{}ms",
        Dec(freq as i64),
        Dec(ms as i64),
        Dec(channels as i64),
        Dec(rate as i64),
        Dec(amp),
        Dec(vol_l as i64),
        Dec(vol_r as i64),
        Dec(pause_ms as i64),
        Dec(pause_at as i64)
    );

    let fd = open(b"/dev/audio", O_WRONLY);
    if fd < 0 {
        println!("AUDIOTONE-OPEN-FAIL {}", Dec(fd as i64));
        return 1;
    }
    let fd = fd as usize;

    let mut id = 0u32;
    let r = ioctl_ptr(fd, AUDIO_IOC_GET_CLIENT, &mut id);
    if r < 0 {
        println!("AUDIOTONE-CLIENT-FAIL {}", Dec(r as i64));
        let _ = close(fd);
        return 1;
    }
    println!("AUDIOTONE-CLIENT id={}", Dec(id as i64));

    let mut fmt = Fmt {
        rate,
        channels,
        format: FMT_S16LE,
        frame_bytes: frame_bytes as u32,
    };
    let r = ioctl_ptr(fd, AUDIO_IOC_SET_FORMAT, &mut fmt);
    if r < 0 {
        println!("AUDIOTONE-FORMAT-FAIL {}", Dec(r as i64));
        let _ = close(fd);
        return 1;
    }
    let mut gain = Gain {
        client: id,
        left: vol_l,
        right: vol_r,
        mute: 0,
    };
    let r = ioctl_ptr(fd, AUDIO_IOC_SET_GAIN, &mut gain);
    if r < 0 {
        println!("AUDIOTONE-GAIN-FAIL {}", Dec(r as i64));
        let _ = close(fd);
        return 1;
    }

    let phase_step = (((freq as u64) << 32) / rate as u64).max(1);
    let t0 = uptime();
    let mut chunks = 0u32;
    let mut phase = 0u64;
    let mut buf = [0u8; 1024];
    let mut frame = 0u32;
    let mut written = 0usize;
    let mut paused = false;
    while frame < frames {
        if pause_ms != 0 && !paused && frame >= pause_at {
            println!("AUDIOTONE-PAUSE frame={}", Dec(frame as i64));
            sleep(pause_ms as u64);
            paused = true;
        }
        let n = ((frames - frame) as usize).min(buf.len() / frame_bytes);
        for k in 0..n {
            let s = sine_at(phase, amp).to_le_bytes();
            phase = phase.wrapping_add(phase_step);
            let o = k * frame_bytes;
            buf[o] = s[0];
            buf[o + 1] = s[1];
            if frame_bytes == 4 {
                buf[o + 2] = s[0];
                buf[o + 3] = s[1];
            }
        }
        let bytes = n * frame_bytes;
        let w = write_all(fd, &buf[..bytes]);
        written += w;
        if w != bytes {
            println!(
                "AUDIOTONE-WRITE-FAIL frame={} want={} got={}",
                Dec(frame as i64),
                Dec(bytes as i64),
                Dec(w as i64)
            );
            let _ = close(fd);
            return 1;
        }
        frame += n as u32;
        chunks += 1;
        if chunks % 64 == 0 {
            let mut pi = Info { words: [0; 26] };
            let pr = ioctl_ptr(fd, AUDIO_IOC_GET_STATS, &mut pi);
            if pr == 0 {
                println!(
                    "AUDIOTONE-PROGRESS frames={} ms={} hw_write={} hw_played={} lpib={} hw_underruns={}",
                    Dec(frame as i64),
                    Dec(uptime().saturating_sub(t0) as i64),
                    Dec(pi.words[20] as i64),
                    Dec(pi.words[21] as i64),
                    Dec(pi.words[22] as i64),
                    Dec(pi.words[24] as i64)
                );
            }
        }
    }

    let elapsed_ms = uptime().saturating_sub(t0);
    let mut info = Info { words: [0; 26] };
    let r = ioctl_ptr(fd, AUDIO_IOC_GET_STATS, &mut info);
    let (cu, co, cp) = if r == 0 {
        (info.words[16], info.words[17], info.words[18])
    } else {
        (0, 0, 0)
    };
    println!(
        "AUDIOTONE-WRITE-OK frames={} bytes={} rate={} ch={} freq={} client_underruns={} client_overruns={} mixed={} elapsed_ms={}",
        Dec(frame as i64),
        Dec(written as i64),
        Dec(rate as i64),
        Dec(channels as i64),
        Dec(freq as i64),
        Dec(cu as i64),
        Dec(co as i64),
        Dec(cp as i64),
        Dec(elapsed_ms as i64)
    );
    if r == 0 {
        println!(
            "AUDIOTONE-HW write={} played={} lpib={} running={} hw_underruns={} broken={}",
            Dec(info.words[20] as i64),
            Dec(info.words[21] as i64),
            Dec(info.words[22] as i64),
            Dec(info.words[23] as i64),
            Dec(info.words[24] as i64),
            Dec(info.words[25] as i64)
        );
    }

    let r = ioctl(fd, AUDIO_IOC_CLOSE, 0);
    if r < 0 {
        println!("AUDIOTONE-CLOSE-FAIL {}", Dec(r as i64));
        let _ = close(fd);
        return 1;
    }
    println!("AUDIOTONE-CLOSE-OK id={}", Dec(id as i64));
    let _ = close(fd);
    println!("AUDIOTONE-OK id={}", Dec(id as i64));
    0
}
