//! pulseaudio: native FerrumOS PulseAudio-protocol sound server.
//!
//! This is the server side of the PulseAudio native protocol (v20
//! negotiated), backed by the Intel HDA ALSA playback substream.  It is a
//! normal native ring-3 program: AF_UNIX sockets, poll and /dev/snd ioctls
//! through the native ABI; no libpulse, no libc, no Linux syscall.
//!
//! Usage:
//!   pulseaudio [--socket PATH] [--cookie PATH] [--sink NAME]
//!              [--anonymous] [--help]
//!
//! Defaults: `/tmp/pulse/native`, `/disk/etc/pulse/cookie`, `ferrum_hda`.
//! The server prints `PULSE-SERVER-READY ...` after bind/listen and exits on
//! SIGTERM/SIGINT after closing every client and the ALSA stream.

#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");

#[path = "../dbus/alloc.rs"]
mod native_alloc;
#[path = "../pulse/wire.rs"]
mod wire;
#[path = "../pulse/alsa.rs"]
mod alsa;
#[path = "../pulse/server.rs"]
mod server;

use alloc::vec::Vec;

fn arg<'a>(argc: usize, argv: *const *const u8, i: usize) -> &'a [u8] {
    unsafe { argv_get(argc, argv, i) }.unwrap_or(b"")
}

fn usage() {
    println!("usage: pulseaudio [--socket PATH] [--cookie PATH] [--sink NAME] [--anonymous]");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut socket = Vec::from(b"/tmp/pulse/native".as_slice());
    let mut cookie = Vec::from(b"/disk/etc/pulse/cookie".as_slice());
    let mut sink = Vec::from(b"ferrum_hda".as_slice());
    let mut anonymous = false;
    let mut i = 1usize;
    while i < argc {
        let a = arg(argc, argv, i);
        if a == b"--socket" || a == b"--cookie" || a == b"--sink" {
            if i + 1 >= argc {
                usage();
                return 2;
            }
            let v = arg(argc, argv, i + 1).to_vec();
            if a == b"--socket" {
                socket = v;
            } else if a == b"--cookie" {
                cookie = v;
            } else {
                sink = v;
            }
            i += 2;
            continue;
        }
        if a == b"--anonymous" {
            anonymous = true;
            i += 1;
            continue;
        }
        if a == b"--help" || a == b"-h" {
            usage();
            return 0;
        }
        if a == b"--version" {
            println!("FerrumOS PulseAudio server 0.1.2 (native protocol v20)");
            return 0;
        }
        println!(
            "pulseaudio: unknown argument {}",
            core::str::from_utf8(a).unwrap_or("?")
        );
        usage();
        return 2;
    }
    server::run(&socket, &cookie, anonymous, &sink)
}
