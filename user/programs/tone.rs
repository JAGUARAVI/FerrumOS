// tone: native FerrumOS PCM smoke test for /dev/audio.
//
// Writes one second of a 440 Hz S16LE stereo 48 kHz tone (amplitude 12000)
// to the HDA driver's output ring.  This is deliberately a tiny freestanding
// program: no std, no libc, no ALSA/PulseAudio ABI, no allocation.
#![no_std]
#![no_main]

include!("../userlib.rs");

const AUDIO_IOC_SET_FORMAT: usize = 0x4102;
const AUDIO_IOC_SET_GAIN: usize = 0x4104;
const AUDIO_IOC_GET_CLIENT: usize = 0x4105;
const AUDIO_IOC_GET_STATS: usize = 0x4106;
const AUDIO_IOC_CLOSE: usize = 0x4107;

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

// One period of a 64-point sine, scaled to 12000.
const SINE: [i16; 64] = [
    0, 1176, 2341, 3483, 4592, 5657, 6667, 7613, 8485, 9276, 9978, 10583, 11087, 11483, 11769,
    11942, 12000, 11942, 11769, 11483, 11087, 10583, 9978, 9276, 8485, 7613, 6667, 5657, 4592,
    3483, 2341, 1176, 0, -1176, -2341, -3483, -4592, -5657, -6667, -7613, -8485, -9276, -9978,
    -10583, -11087, -11483, -11769, -11942, -12000, -11942, -11769, -11483, -11087, -10583, -9978,
    -9276, -8485, -7613, -6667, -5657, -4592, -3483, -2341, -1176,
];

const RATE: u32 = 48_000;
const FRAMES: u32 = RATE; // one second
// The HDA BDL ring repeats the last 128 KiB.  Follow the tone with more
// silence than one ring so a one-shot player never loops its own tone.
const SILENCE_FRAMES: u32 = 36_000; // 0.75 s
const CHANNELS: usize = 2;
const BYTES_PER_FRAME: usize = 4;
// round(2^32 * 440 / 48000)
const PHASE_STEP: u32 = 39_370_534;

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("TONE-FORMAT 48000 16 2");
    let fd = open(b"/dev/audio", O_WRONLY);
    if fd < 0 {
        println!("TONE-OPEN-FAIL {}", Dec(fd as i64));
        return 1;
    }
    println!("TONE-OPEN-OK fd={}", Dec(fd as i64));
    let mut id = 0u32;
    let r = ioctl_ptr(fd as usize, AUDIO_IOC_GET_CLIENT, &mut id);
    if r < 0 {
        println!("TONE-CLIENT-FAIL {}", Dec(r as i64));
        let _ = close(fd as usize);
        return 1;
    }
    let mut fmt = Fmt {
        rate: RATE,
        channels: CHANNELS as u32,
        format: 1,
        frame_bytes: BYTES_PER_FRAME as u32,
    };
    let r = ioctl_ptr(fd as usize, AUDIO_IOC_SET_FORMAT, &mut fmt);
    if r < 0 {
        println!("TONE-FORMAT-FAIL {}", Dec(r as i64));
        let _ = close(fd as usize);
        return 1;
    }
    let mut gain = Gain {
        client: id,
        left: 100,
        right: 100,
        mute: 0,
    };
    let _ = ioctl_ptr(fd as usize, AUDIO_IOC_SET_GAIN, &mut gain);
    println!("TONE-CLIENT id={}", Dec(id as i64));

    let mut buf = [0u8; 4096];
    let mut phase = 0u32;
    let mut frame = 0u32;
    let mut written = 0usize;
    let mut ok = true;
    while frame < FRAMES {
        let n = ((FRAMES - frame) as usize).min(buf.len() / BYTES_PER_FRAME);
        for k in 0..n {
            let sample = SINE[(phase >> 26) as usize];
            phase = phase.wrapping_add(PHASE_STEP);
            let bytes = sample.to_le_bytes();
            let o = k * BYTES_PER_FRAME;
            buf[o] = bytes[0];
            buf[o + 1] = bytes[1];
            buf[o + 2] = bytes[0];
            buf[o + 3] = bytes[1];
        }
        let bytes = n * BYTES_PER_FRAME;
        let w = write_all(fd as usize, &buf[..bytes]);
        written += w;
        if w != bytes {
            println!(
                "TONE-WRITE-FAIL frame={} want={} got={}",
                Dec(frame as i64),
                Dec(bytes as i64),
                Dec(w as i64)
            );
            ok = false;
            break;
        }
        frame += n as u32;
    }
    if !ok {
        let _ = close(fd as usize);
        return 1;
    }
    // Replace the ring's tail with silence before exiting.
    let zeros = [0u8; 4096];
    let mut silent_frames = 0u32;
    let mut silent_bytes = 0usize;
    while silent_frames < SILENCE_FRAMES {
        let n = ((SILENCE_FRAMES - silent_frames) as usize)
            .min(zeros.len() / BYTES_PER_FRAME);
        let bytes = n * BYTES_PER_FRAME;
        let w = write_all(fd as usize, &zeros[..bytes]);
        silent_bytes += w;
        if w != bytes {
            println!(
                "TONE-SILENCE-FAIL frame={} want={} got={}",
                Dec(silent_frames as i64),
                Dec(bytes as i64),
                Dec(w as i64)
            );
            let _ = close(fd as usize);
            return 1;
        }
        silent_frames += n as u32;
    }
    let mut info = Info { words: [0; 26] };
    let stats = ioctl_ptr(fd as usize, AUDIO_IOC_GET_STATS, &mut info);
    let _ = ioctl(fd as usize, AUDIO_IOC_CLOSE, 0);
    let _ = close(fd as usize);
    println!(
        "TONE-WRITE-OK bytes={} frames={} channels={} rate=48000",
        Dec(written as i64),
        Dec(FRAMES as i64),
        Dec(CHANNELS as i64)
    );
    println!(
        "TONE-SILENCE-OK bytes={} frames={}",
        Dec(silent_bytes as i64),
        Dec(SILENCE_FRAMES as i64)
    );
    if stats == 0 {
        println!(
            "TONE-STATS underruns={} overruns={} mixed={}",
            Dec(info.words[16] as i64),
            Dec(info.words[17] as i64),
            Dec(info.words[18] as i64)
        );
    }
    println!("TONE-CLOSE-OK id={}", Dec(id as i64));
    println!("TONE-OK");
    0
}
