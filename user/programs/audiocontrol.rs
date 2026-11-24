// audiocontrol: native control client for the FerrumOS /dev/audioctl mixer.
//
// Usage:
//   audiocontrol info
//   audiocontrol gain <client_id> <left 0..100> <right 0..100> <mute 0|1>
//   audiocontrol master <left> <right> <mute>
//   audiocontrol query <client_id>
//   audiocontrol silence
//
// This is a private FerrumOS ioctl ABI (docs/DRIVERS.md), not OSS /dev/mixer and
// not ALSA/PulseAudio.
#![no_std]
#![no_main]

include!("../userlib.rs");

const AUDIOCTL_IOC_GET_INFO: usize = 0x4110;
const AUDIOCTL_IOC_SET_MASTER: usize = 0x4111;
const AUDIOCTL_IOC_SET_CLIENT: usize = 0x4112;
const AUDIOCTL_IOC_QUERY_CLIENT: usize = 0x4113;
const AUDIOCTL_IOC_FLUSH_SILENCE: usize = 0x4114;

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

#[repr(C)]
struct State {
    words: [u64; 16],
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

fn open_ctl() -> Result<usize, i32> {
    let fd = open(b"/dev/audioctl", O_RDWR);
    if fd < 0 {
        println!("AUDIOCONTROL-OPEN-FAIL {}", Dec(fd as i64));
        Err(fd as i32)
    } else {
        Ok(fd as usize)
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 2 {
        println!("usage: audiocontrol info|gain|master|query|silence ...");
        return 2;
    }
    let get = |i: usize| unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
    let cmd = get(1);
    let fd = match open_ctl() {
        Ok(fd) => fd,
        Err(_) => return 1,
    };
    let mut rc = 0;
    if cmd == b"info" {
        let mut info = Info { words: [0; 26] };
        let r = ioctl_ptr(fd, AUDIOCTL_IOC_GET_INFO, &mut info);
        if r < 0 {
            println!("AUDIOCONTROL-INFO-FAIL {}", Dec(r as i64));
            rc = 1;
        } else {
            println!(
                "AUDIOCONTROL-INFO version={} rate={} ch={} fmt={} slots={} master={}/{} mute={} clients={} mixed={} underruns={} overruns={} ring={} started={}",
                Dec(info.words[0] as i64),
                Dec(info.words[1] as i64),
                Dec(info.words[2] as i64),
                Dec(info.words[3] as i64),
                Dec(info.words[4] as i64),
                Dec(info.words[5] as i64),
                Dec(info.words[6] as i64),
                Dec(info.words[7] as i64),
                Dec(info.words[8] as i64),
                Dec(info.words[9] as i64),
                Dec(info.words[10] as i64),
                Dec(info.words[11] as i64),
                Dec(info.words[12] as i64),
                Dec(info.words[13] as i64)
            );
            println!(
                "AUDIOCONTROL-HW write={} played={} lpib={} running={} hw_underruns={} broken={}",
                Dec(info.words[20] as i64),
                Dec(info.words[21] as i64),
                Dec(info.words[22] as i64),
                Dec(info.words[23] as i64),
                Dec(info.words[24] as i64),
                Dec(info.words[25] as i64)
            );
        }
    } else if cmd == b"gain" {
        if argc < 6 {
            println!("usage: audiocontrol gain id left right mute");
            rc = 2;
        } else {
            let mut g = Gain {
                client: parse_u64(get(2)) as u32,
                left: parse_u64(get(3)).min(100) as u32,
                right: parse_u64(get(4)).min(100) as u32,
                mute: parse_u64(get(5)).min(1) as u32,
            };
            let r = ioctl_ptr(fd, AUDIOCTL_IOC_SET_CLIENT, &mut g);
            if r < 0 {
                println!("AUDIOCONTROL-GAIN-FAIL {}", Dec(r as i64));
                rc = 1;
            } else {
                println!(
                    "AUDIOCONTROL-GAIN-OK id={} left={} right={} mute={}",
                    Dec(g.client as i64),
                    Dec(g.left as i64),
                    Dec(g.right as i64),
                    Dec(g.mute as i64)
                );
            }
        }
    } else if cmd == b"master" {
        if argc < 5 {
            println!("usage: audiocontrol master left right mute");
            rc = 2;
        } else {
            let mut g = Gain {
                client: 0,
                left: parse_u64(get(2)).min(100) as u32,
                right: parse_u64(get(3)).min(100) as u32,
                mute: parse_u64(get(4)).min(1) as u32,
            };
            let r = ioctl_ptr(fd, AUDIOCTL_IOC_SET_MASTER, &mut g);
            if r < 0 {
                println!("AUDIOCONTROL-MASTER-FAIL {}", Dec(r as i64));
                rc = 1;
            } else {
                println!(
                    "AUDIOCONTROL-MASTER-OK left={} right={} mute={}",
                    Dec(g.left as i64),
                    Dec(g.right as i64),
                    Dec(g.mute as i64)
                );
            }
        }
    } else if cmd == b"query" {
        if argc < 3 {
            println!("usage: audiocontrol query id");
            rc = 2;
        } else {
            let mut st = State { words: [0; 16] };
            st.words[0] = parse_u64(get(2)) as u64;
            let r = ioctl_ptr(fd, AUDIOCTL_IOC_QUERY_CLIENT, &mut st);
            if r < 0 {
                println!("AUDIOCONTROL-QUERY-FAIL id={} err={}", Dec(st.words[0] as i64), Dec(r as i64));
                rc = 1;
            } else {
                println!(
                    "AUDIOCONTROL-QUERY id={} used={} pid={} rate={} ch={} fmt={} vol={}/{} mute={} buffered={} played={} underruns={} overruns={} eof={} writes={}",
                    Dec(st.words[0] as i64),
                    Dec(st.words[1] as i64),
                    Dec(st.words[2] as i64),
                    Dec(st.words[3] as i64),
                    Dec(st.words[4] as i64),
                    Dec(st.words[5] as i64),
                    Dec(st.words[6] as i64),
                    Dec(st.words[7] as i64),
                    Dec(st.words[8] as i64),
                    Dec(st.words[9] as i64),
                    Dec(st.words[10] as i64),
                    Dec(st.words[11] as i64),
                    Dec(st.words[12] as i64),
                    Dec(st.words[13] as i64),
                    Dec(st.words[14] as i64)
                );
            }
        }
    } else if cmd == b"silence" {
        let r = ioctl(fd, AUDIOCTL_IOC_FLUSH_SILENCE, 0);
        if r < 0 {
            println!("AUDIOCONTROL-SILENCE-FAIL {}", Dec(r as i64));
            rc = 1;
        } else {
            println!("AUDIOCONTROL-SILENCE-OK");
        }
    } else {
        println!("audiocontrol: unknown command");
        rc = 2;
    }
    let _ = close(fd);
    rc
}
