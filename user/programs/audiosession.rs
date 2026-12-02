// audiosession: unprivileged desktop-audio session proof.
//
// This program is launched by the display manager's session launcher after
// PAM authentication and the kernel credential transition, so it runs as the
// logged-in uid/gid (1000) on the DM's logind session.  It does not use root
// or a privileged helper for any audio operation:
//
//   1. stat/open every devtmpfs audio node and assert the root-owned 0666
//      policy is what lets uid 1000 use it;
//   2. hold a PCM substream and prove an honest second-open EBUSY;
//   3. start the native `/bin/pulseaudio` server as uid 1000;
//   4. play known tones through a real dynamically linked libpulse client;
//   5. stop the server and play through real libasound against
//      /dev/snd/pcmC0D0p;
//   6. let the host analyse QEMU's WAV capture independently.
//
// Every step prints a machine-readable marker; the Python gate fails the run
// unless this program exits 0 and the WAV analysis passes.
//
// Usage: audiosession
#![no_std]
#![no_main]

include!("../userlib.rs");

const PULSE_SOCKET: &[u8] = b"/tmp/pulse/native";
const SERVER_COOKIE: &[u8] = b"/disk/etc/pulse/cookie";

fn oct4(mode: u32) -> u32 {
    mode & 0o7777
}

fn wait_socket(path: &[u8], tries: u32) -> bool {
    let mut i = 0u32;
    while i < tries {
        let fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if fd >= 0 {
            let sa = SockAddrUn::path_name(path);
            let r = connect_unix(fd as usize, sa.as_bytes());
            close(fd as usize);
            if r == 0 {
                return true;
            }
        }
        sleep(50);
        i += 1;
    }
    false
}

fn run_linux(path: &[u8], argv: &[&[u8]], env: &[&[u8]], tag: &str) -> bool {
    let mut av = [ExecString { ptr: 0, len: 0 }; EXEC_MAX_STRINGS];
    let mut ev = [ExecString { ptr: 0, len: 0 }; EXEC_MAX_STRINGS];
    for (i, a) in argv.iter().take(EXEC_MAX_STRINGS).enumerate() {
        av[i].ptr = a.as_ptr() as usize;
        av[i].len = a.len();
    }
    for (i, e) in env.iter().take(EXEC_MAX_STRINGS).enumerate() {
        ev[i].ptr = e.as_ptr() as usize;
        ev[i].len = e.len();
    }
    let pid = spawn_linux(
        path,
        &av[..argv.len().min(EXEC_MAX_STRINGS)],
        &ev[..env.len().min(EXEC_MAX_STRINGS)],
        -1,
        -1,
        -1,
    );
    if pid <= 0 {
        println!(
            "AUDIO-SESSION-CLIENT tag={} spawn-fail={}",
            tag,
            Dec(pid as i64)
        );
        return false;
    }
    let code = wait(pid as u32);
    println!(
        "AUDIO-SESSION-CLIENT tag={} pid={} exit={}",
        tag,
        Dec(pid as i64),
        Dec(code as i64)
    );
    code == 0
}

fn check_node(path: &[u8], label: &str, failures: &mut u32) {
    let mut meta = FsMeta::zeroed();
    let r = stat_meta(path, &mut meta);
    if r < 0 {
        println!(
            "AUDIO-SESSION-STAT-FAIL path={} err={}",
            label,
            Dec(r as i64)
        );
        *failures += 1;
        return;
    }
    println!(
        "AUDIO-SESSION-STAT path={} mode=0{:o} uid={} gid={} kind={} ino={}",
        label,
        oct4(meta.mode),
        Dec(meta.uid as i64),
        Dec(meta.gid as i64),
        Dec(meta.kind as i64),
        Dec(meta.ino as i64)
    );
    if oct4(meta.mode) != 0o666 {
        println!(
            "AUDIO-SESSION-STAT-MODE-FAIL path={} mode=0{:o}",
            label,
            oct4(meta.mode)
        );
        *failures += 1;
    }
    if meta.uid != 0 || meta.gid != 0 {
        println!(
            "AUDIO-SESSION-STAT-OWNER-FAIL path={} uid={} gid={}",
            label,
            Dec(meta.uid as i64),
            Dec(meta.gid as i64)
        );
        *failures += 1;
    }
    let fd = open(path, O_RDWR);
    if fd < 0 {
        println!(
            "AUDIO-SESSION-OPEN-FAIL path={} err={}",
            label,
            Dec(fd as i64)
        );
        *failures += 1;
    } else {
        println!(
            "AUDIO-SESSION-OPEN path={} fd={}",
            label,
            Dec(fd as i64)
        );
        let _ = close(fd as usize);
    }
}

fn check_busy(path: &[u8], label: &str, failures: &mut u32) {
    let first = open(path, O_RDWR);
    if first < 0 {
        println!(
            "AUDIO-SESSION-BUSY-FIRST-FAIL path={} err={}",
            label,
            Dec(first as i64)
        );
        *failures += 1;
        return;
    }
    let second = open(path, O_RDWR);
    println!(
        "AUDIO-SESSION-BUSY path={} first={} second={} expect={}",
        label,
        Dec(first as i64),
        Dec(second as i64),
        Dec(EBUSY as i64)
    );
    if second != EBUSY {
        println!(
            "AUDIO-SESSION-BUSY-FAIL path={} second={}",
            label,
            Dec(second as i64)
        );
        *failures += 1;
    }
    if second >= 0 {
        let _ = close(second as usize);
    }
    let _ = close(first as usize);
}

/// `/dev/audio` is the native software mixer, not an exclusive ALSA
/// substream.  A second client is legitimate; report the real result instead
/// of inventing an EBUSY that the mixer does not have.
fn check_mixer_second_open(failures: &mut u32) {
    let first = open(b"/dev/audio", O_RDWR);
    if first < 0 {
        println!(
            "AUDIO-SESSION-MIXER-OPEN-FAIL first={}",
            Dec(first as i64)
        );
        *failures += 1;
        return;
    }
    let second = open(b"/dev/audio", O_RDWR);
    println!(
        "AUDIO-SESSION-MIXER-SECOND first={} second={} note=software-mixer-allows-shared-clients",
        Dec(first as i64),
        Dec(second as i64)
    );
    if second < 0 {
        println!(
            "AUDIO-SESSION-MIXER-SECOND-FAIL second={}",
            Dec(second as i64)
        );
        *failures += 1;
    } else {
        let _ = close(second as usize);
    }
    let _ = close(first as usize);
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let uid = getuid();
    let gid = getgid();
    let mut failures = 0u32;
    println!(
        "AUDIO-SESSION-START uid={} gid={} pid={}",
        Dec(uid as i64),
        Dec(gid as i64),
        Dec(getpid() as i64)
    );
    if uid != 1000 || gid != 1000 {
        println!(
            "AUDIO-SESSION-UID-FAIL uid={} gid={} want=1000/1000",
            Dec(uid as i64),
            Dec(gid as i64)
        );
        failures += 1;
    } else {
        println!("AUDIO-SESSION-UID-OK uid=1000 gid=1000");
    }

    for (path, label) in [
        (&b"/dev/audio"[..], "audio"),
        (&b"/dev/audioctl"[..], "audioctl"),
        (&b"/dev/snd/controlC0"[..], "controlC0"),
        (&b"/dev/snd/pcmC0D0p"[..], "pcmC0D0p"),
        (&b"/dev/snd/pcmC0D0c"[..], "pcmC0D0c"),
        (&b"/dev/snd/timer"[..], "timer"),
    ] {
        check_node(path, label, &mut failures);
    }

    check_busy(b"/dev/snd/pcmC0D0p", "pcmC0D0p", &mut failures);
    check_busy(b"/dev/snd/pcmC0D0c", "pcmC0D0c", &mut failures);
    check_mixer_second_open(&mut failures);

    // Native PulseAudio server as the unprivileged session user.
    let server_argv: [&[u8]; 5] = [
        b"pulseaudio",
        b"--socket",
        PULSE_SOCKET,
        b"--cookie",
        SERVER_COOKIE,
    ];
    let server_env: [&[u8]; 4] = [
        b"HOME=/tmp/home",
        b"USER=ferrum",
        b"PATH=/bin:/disk/bin",
        b"LANG=C",
    ];
    let server = spawn_ex(b"/bin/pulseaudio", &server_argv, &server_env, -1, -1, -1);
    if server <= 0 {
        println!(
            "AUDIO-SESSION-PULSE-SPAWN-FAIL err={}",
            Dec(server as i64)
        );
        failures += 1;
    } else {
        println!(
            "AUDIO-SESSION-PULSE-SPAWN pid={}",
            Dec(server as i64)
        );
        if !wait_socket(PULSE_SOCKET, 200) {
            println!("AUDIO-SESSION-PULSE-SOCKET-FAIL path=/tmp/pulse/native");
            failures += 1;
        } else {
            println!("AUDIO-SESSION-PULSE-SOCKET-OK path=/tmp/pulse/native");
            // Leave the live logind session observable to the host gate
            // (`loginctl list-sessions`) before the tone sequence starts.
            println!("AUDIO-SESSION-LOGIN-WINDOW ms=8000");
            sleep(8000);
        }
    }

    let env: [&[u8]; 6] = [
        b"PULSE_SERVER=unix:/tmp/pulse/native",
        b"PULSE_COOKIE=/disk/etc/pulse-cookie",
        b"HOME=/tmp/home",
        b"USER=ferrum",
        b"PATH=/bin:/disk/bin",
        b"ALSA_CONFIG_PATH=/disk/etc/alsa-min.conf",
    ];

    if server > 0 {
        // Real libpulse (async pa_stream) and pa_simple clients.
        if !run_linux(
            b"/disk/bin/pulse-probe",
            &[b"pulse-probe", b"play", b"1000", b"1200", b"100", b"0"],
            &env,
            "libpulse-play-1000",
        ) {
            failures += 1;
        }
        if !run_linux(
            b"/disk/bin/pulse-probe",
            &[b"pulse-probe", b"play", b"440", b"1200", b"25", b"0"],
            &env,
            "libpulse-play-440-vol25",
        ) {
            failures += 1;
        }
        if !run_linux(
            b"/disk/bin/pulse-probe",
            &[b"pulse-probe", b"play", b"660", b"800", b"100", b"1"],
            &env,
            "libpulse-play-660-mute",
        ) {
            failures += 1;
        }
        if !run_linux(
            b"/disk/bin/pulse-probe",
            &[b"pulse-probe", b"simple", b"523", b"800", b"100", b"0"],
            &env,
            "libpulse-simple-523",
        ) {
            failures += 1;
        }
        if !run_linux(
            b"/disk/bin/pulse-probe",
            &[b"pulse-probe", b"info"],
            &env,
            "libpulse-info",
        ) {
            failures += 1;
        }
        // Ask the server to exit through the protocol, then reap the native
        // child so the next ALSA open has the substream to itself.
        if !run_linux(
            b"/disk/bin/pulse-probe",
            &[b"pulse-probe", b"exit-daemon"],
            &env,
            "libpulse-exit-daemon",
        ) {
            failures += 1;
        }
        if server > 0 {
            let code = wait(server as u32);
            println!("AUDIO-SESSION-PULSE-SERVER-EXIT exit={}", Dec(code as i64));
            if code != 0 {
                failures += 1;
            }
        }
    }

    // Real libasound directly on /dev/snd/pcmC0D0p, still uid 1000.
    if !run_linux(
        b"/disk/bin/alsa-probe",
        &[b"alsa-probe", b"play", b"880", b"1200", b"100"],
        &env,
        "libasound-play-880",
    ) {
        failures += 1;
    }
    if !run_linux(
        b"/disk/bin/alsa-probe",
        &[b"alsa-probe", b"play", b"392", b"1200", b"25"],
        &env,
        "libasound-play-392-vol25",
    ) {
        failures += 1;
    }
    if !run_linux(
        b"/disk/bin/alsa-probe",
        &[b"alsa-probe", b"play", b"294", b"800", b"0"],
        &env,
        "libasound-play-294-mute",
    ) {
        failures += 1;
    }
    if !run_linux(
        b"/disk/bin/alsa-probe",
        &[b"alsa-probe", b"ctl"],
        &env,
        "libasound-ctl-restore",
    ) {
        failures += 1;
    }
    if !run_linux(
        b"/disk/bin/alsa-probe",
        &[b"alsa-probe", b"timer"],
        &env,
        "libasound-timer",
    ) {
        failures += 1;
    }

    println!(
        "AUDIO-SESSION-DONE status={} failures={}",
        Dec(if failures == 0 { 0 } else { 1 }),
        Dec(failures as i64)
    );
    if failures == 0 {
        0
    } else {
        1
    }
}
