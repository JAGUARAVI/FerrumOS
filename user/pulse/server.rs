//! PulseAudio native-protocol server core for FerrumOS.
//!
//! Bounded M1: one playback sink backed by `/dev/snd/pcmC0D0p` and one monitor
//! source backed by `/dev/snd/pcmC0D0c`, up to eight simultaneous clients,
//! eight playback streams and eight record streams, 48 kHz S16LE output with
//! server-side linear resampling from 8..192 kHz and mono/stereo U8/S16LE/
//! F32LE/S32LE input.  Sink and per-stream volume/mute, memblock credits
//! (`PA_COMMAND_REQUEST`), drain/flush/cork, latency and subscription events
//! are real protocol operations.
//!
//! Capture is a sink monitor: the kernel capture node delivers the post-gain
//! frames actually played into the HDA DMA engine (from this server, libasound
//! or the native `/dev/audio` mixer), paced by the playback position.  The
//! source is `ferrum_hda.monitor` and record streams are in-band PCM
//! memblocks.  There is no codec ADC/microphone and no server-side record
//! resampler (48 kHz S16LE, mono or stereo only).
//!
//! The server negotiates protocol v20 (no SHM/memfd transport), so every
//! memblock is carried in-band on the AF_UNIX stream.  This avoids the
//! `/dev/shm` dependency the ALSA lane documented while keeping the wire
//! protocol interoperable with real libpulse clients.

use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::alsa::{Backend, Capture};
use crate::wire::*;
use crate::{
    accept, bind, close, getgid, getuid, listen, open, poll, read, signal, socket, uptime, Dec,
    PollFd, SockAddrUn, AF_UNIX, POLLERR, POLLHUP, POLLIN, POLLOUT, SIGINT, SIGTERM, SOCK_STREAM,
};

pub const MAX_CLIENTS: usize = 8;
pub const MAX_STREAMS: usize = 8;
pub const MAX_RECORDS: usize = 8;
pub const RING_FRAMES: usize = 8192;
pub const MAX_INBUF: usize = MAX_PACKET + 4096;
/// One server feed chunk: 1024 stereo frames.  A record fragsize may split it.
const CAPTURE_CHUNK_FRAMES: usize = 1024;
const DEFAULT_FRAGSIZE: u32 = 3840;
const MAX_RECORD_LENGTH: u32 = 4 * 1024 * 1024;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_sig: u64) {
    STOP.store(true, Ordering::Relaxed);
}

struct Client {
    fd: i32,
    authed: bool,
    version: u32,
    index: u32,
    app: [u8; 64],
    app_len: usize,
    sub_mask: u32,
    inbuf: Vec<u8>,
}

impl Client {
    fn new(fd: i32, index: u32) -> Self {
        Client {
            fd,
            authed: false,
            version: 0,
            index,
            app: [0; 64],
            app_len: 0,
            sub_mask: 0,
            inbuf: Vec::with_capacity(65536),
        }
    }

    fn app_str(&self) -> &str {
        core::str::from_utf8(&self.app[..self.app_len]).unwrap_or("client")
    }
}

struct Stream {
    client: usize,
    index: u32,
    format: u8,
    channels: u8,
    rate: u32,
    map: [u8; 2],
    volume: [u32; 2],
    mute: bool,
    corked: bool,
    draining: bool,
    drain_tag: u32,
    drain_deadline: u64,
    ring: Vec<i16>,
    r: usize,
    w: usize,
    count: usize,
    inbuf: Vec<i32>,
    in_r: usize,
    in_count: usize,
    pos: u64,
    step: u64,
    granted: u64,
    received: u64,
    target: u64,
    write_offset: u64,
    started: bool,
    media: [u8; 64],
    media_len: usize,
}

/// One record stream (a PulseAudio source output) from the monitor source.
/// Record memblocks are sent unsolicited, as the native protocol specifies;
/// the server has no record-side credit queue.
struct Record {
    client: usize,
    index: u32,
    format: u8,
    channels: u8,
    rate: u32,
    map: [u8; 2],
    fragsize: u32,
    maxlength: u32,
    corked: bool,
    started: bool,
    sent: u64,
    dropped: u64,
    media: [u8; 64],
    media_len: usize,
}

static mut LISTEN_FD: i32 = -1;
static mut COOKIE: [u8; COOKIE_LEN] = [0; COOKIE_LEN];
static mut COOKIE_U32: u32 = 0;
static mut ANONYMOUS: bool = false;
static mut SINK_NAME: [u8; 32] = [0; 32];
static mut SINK_NAME_LEN: usize = 0;
static mut SOURCE_NAME: [u8; 40] = [0; 40];
static mut SOURCE_NAME_LEN: usize = 0;
static mut SINK_VOL: [u32; 2] = [0x10000, 0x10000];
static mut SINK_MUTE: bool = false;
static mut CLIENTS: [Option<Client>; MAX_CLIENTS] = [const { None }; MAX_CLIENTS];
static mut STREAMS: [Option<Stream>; MAX_STREAMS] = [const { None }; MAX_STREAMS];
static mut RECORDS: [Option<Record>; MAX_RECORDS] = [const { None }; MAX_RECORDS];
static mut NEXT_STREAM: u32 = 1;
static mut NEXT_RECORD: u32 = 1;
static mut NEXT_CLIENT: u32 = 1;
static mut ALSA: Backend = Backend::new();
static mut CAPTURE: Capture = Capture::new();
static mut SOURCE_VOL: [u32; 2] = [0x10000, 0x10000];
static mut SOURCE_MUTE: bool = false;
static mut START_MS: u64 = 0;

fn sink_name() -> &'static [u8] {
    unsafe { &SINK_NAME[..SINK_NAME_LEN] }
}

fn source_name() -> &'static [u8] {
    unsafe { &SOURCE_NAME[..SOURCE_NAME_LEN] }
}

fn client_ref(i: usize) -> Option<&'static Client> {
    unsafe { CLIENTS[i].as_ref() }
}

fn client_mut(i: usize) -> Option<&'static mut Client> {
    unsafe { CLIENTS[i].as_mut() }
}

fn stream_ref(i: usize) -> Option<&'static Stream> {
    unsafe { STREAMS[i].as_ref() }
}

fn stream_mut(i: usize) -> Option<&'static mut Stream> {
    unsafe { STREAMS[i].as_mut() }
}

fn alsa() -> &'static mut Backend {
    unsafe { &mut *core::ptr::addr_of_mut!(ALSA) }
}

fn capture() -> &'static mut Capture {
    unsafe { &mut *core::ptr::addr_of_mut!(CAPTURE) }
}

fn record_ref(i: usize) -> Option<&'static Record> {
    unsafe { RECORDS[i].as_ref() }
}

fn record_mut(i: usize) -> Option<&'static mut Record> {
    unsafe { RECORDS[i].as_mut() }
}

fn source_vol() -> [u32; 2] {
    unsafe { SOURCE_VOL }
}

fn source_mute() -> bool {
    unsafe { SOURCE_MUTE }
}

fn sink_vol() -> [u32; 2] {
    unsafe { SINK_VOL }
}

fn sink_mute() -> bool {
    unsafe { SINK_MUTE }
}

fn pct(v: u32) -> u32 {
    ((v.min(0x10000) as u64 * 100 + 32768) / 65536) as u32
}

fn from_pct(v: u32) -> u32 {
    ((v.min(100) as u64 * 65536 + 50) / 100) as u32
}

fn apply_sink() {
    let v = sink_vol();
    let _ = alsa().set_master(pct(v[0]), pct(v[1]), sink_mute());
}

fn notify(facility: u32, kind: u32, index: u32) {
    let bit = 1u32 << facility;
    let mut fds = [-1i32; MAX_CLIENTS];
    let mut n = 0usize;
    for i in 0..MAX_CLIENTS {
        if let Some(c) = client_ref(i) {
            if c.authed && c.sub_mask & bit != 0 {
                fds[n] = c.fd;
                n += 1;
            }
        }
    }
    for &fd in fds.iter().take(n) {
        let mut w = W::event(CMD_SUBSCRIBE_EVENT);
        w.u32(facility | kind);
        w.u32(index);
        let _ = send_packet(fd as usize, &w.b);
    }
}

fn send_w(fd: usize, w: &W) -> bool {
    send_packet(fd, &w.b)
}

fn send_error(fd: usize, tag: u32, code: u32) {
    let w = W::error(tag, code);
    let _ = send_w(fd, &w);
}

fn send_empty(fd: usize, tag: u32) {
    let w = W::reply(tag);
    let _ = send_w(fd, &w);
}

// ---------------------------------------------------------------------------
// Stream lifecycle
// ---------------------------------------------------------------------------

fn free_stream_slot() -> Option<usize> {
    (0..MAX_STREAMS).find(|&i| unsafe { STREAMS[i].is_none() })
}

fn any_streams() -> bool {
    (0..MAX_STREAMS).any(|i| stream_ref(i).is_some())
}

fn any_records() -> bool {
    (0..MAX_RECORDS).any(|i| record_ref(i).is_some())
}

fn free_record_slot() -> Option<usize> {
    (0..MAX_RECORDS).find(|&i| unsafe { RECORDS[i].is_none() })
}

fn find_record(client: usize, channel: u32) -> Option<usize> {
    (0..MAX_RECORDS).find(|&i| {
        record_ref(i)
            .map(|r| r.client == client && r.index == channel)
            .unwrap_or(false)
    })
}

fn remove_record(ri: usize) {
    let (index, client) = match record_ref(ri) {
        Some(r) => (r.index, r.client),
        None => return,
    };
    unsafe {
        RECORDS[ri] = None;
    }
    println!("PULSE-RECORD-DEL index={}", Dec(index as i64));
    notify(FACILITY_SOURCE_OUTPUT, EVENT_REMOVE, index);
    if !any_records() {
        capture().close_capture();
    }
}

fn remove_stream(si: usize) {
    let (index, client) = match stream_ref(si) {
        Some(s) => (s.index, s.client),
        None => return,
    };
    unsafe {
        STREAMS[si] = None;
    }
    println!("PULSE-STREAM-DEL index={}", Dec(index as i64));
    notify(FACILITY_SINK_INPUT, EVENT_REMOVE, index);
    if !any_streams() {
        alsa().close_pcm();
    }
    let _ = client;
}

fn find_stream(client: usize, channel: u32) -> Option<usize> {
    (0..MAX_STREAMS).find(|&i| {
        stream_ref(i)
            .map(|s| s.client == client && s.index == channel)
            .unwrap_or(false)
    })
}

fn close_client(ci: usize) {
    let (fd, index) = match client_ref(ci) {
        Some(c) => (c.fd, c.index),
        None => return,
    };
    let mut owned = [usize::MAX; MAX_STREAMS];
    let mut n = 0usize;
    for i in 0..MAX_STREAMS {
        if let Some(s) = stream_ref(i) {
            if s.client == ci {
                owned[n] = i;
                n += 1;
            }
        }
    }
    for &si in owned.iter().take(n) {
        remove_stream(si);
    }
    let mut owned_rec = [usize::MAX; MAX_RECORDS];
    let mut rn = 0usize;
    for i in 0..MAX_RECORDS {
        if let Some(r) = record_ref(i) {
            if r.client == ci {
                owned_rec[rn] = i;
                rn += 1;
            }
        }
    }
    for &ri in owned_rec.iter().take(rn) {
        remove_record(ri);
    }
    let _ = close(fd as usize);
    unsafe {
        CLIENTS[ci] = None;
    }
    println!(
        "PULSE-CLIENT-CLOSE index={} fd={}",
        Dec(index as i64),
        Dec(fd as i64)
    );
}

// ---------------------------------------------------------------------------
// Tagstruct builders
// ---------------------------------------------------------------------------

fn send_server_info(fd: usize, tag: u32) {
    let mut w = W::reply(tag);
    w.string(b"FerrumOS PulseAudio");
    w.string(b"0.1.3");
    w.string(b"root");
    w.string(b"ferrum");
    w.sample_spec(FMT_S16LE, 2, 48000);
    w.string(sink_name());
    w.string(source_name());
    let cookie = unsafe { COOKIE_U32 };
    w.u32(cookie);
    w.channel_map(2, &[POS_FRONT_LEFT, POS_FRONT_RIGHT]);
    let _ = send_w(fd, &w);
}

fn fill_sink_info(w: &mut W) {
    let v = sink_vol();
    w.u32(0); // sink index
    w.string(sink_name());
    w.string(b"Ferrum HDA Analog Stereo");
    w.sample_spec(FMT_S16LE, 2, 48000);
    w.channel_map(2, &[POS_FRONT_LEFT, POS_FRONT_RIGHT]);
    w.u32(INVALID_INDEX); // module
    w.cvolume(2, &v);
    w.boolean(sink_mute());
    w.u32(0); // monitor source index
    w.string(source_name());
    w.usec(20_000); // configured sink latency
    w.string(b"Ferrum HDA");
    w.u32(0); // sink flags
    w.proplist(&[
        (b"device.description", b"Ferrum HDA Analog Stereo"),
        (b"device.class", b"sound"),
        (b"device.api", b"alsa"),
        (b"alsa.driver_name", b"FerrumHDA"),
    ]);
    w.usec(0); // requested latency
    w.volume(0x10000); // base volume
    w.u32(0); // PA_SINK_RUNNING
    w.u32(101); // volume steps
    w.u32(INVALID_INDEX); // card
    w.u32(1); // ports
    w.string(b"analog-output");
    w.string(b"Analog Output");
    w.u32(100);
    w.string(b"analog-output"); // active port
}

fn send_sink_info(fd: usize, tag: u32) {
    let mut w = W::reply(tag);
    fill_sink_info(&mut w);
    let _ = send_w(fd, &w);
}

fn fill_source_info(w: &mut W) {
    let v = source_vol();
    w.u32(0); // source index
    w.string(source_name());
    w.string(b"Monitor of Ferrum HDA Analog Stereo");
    w.sample_spec(FMT_S16LE, 2, 48000);
    w.channel_map(2, &[POS_FRONT_LEFT, POS_FRONT_RIGHT]);
    w.u32(INVALID_INDEX); // module
    w.cvolume(2, &v);
    w.boolean(source_mute());
    w.u32(0); // monitor_of_sink
    w.string(sink_name());
    w.usec(20_000); // source latency
    w.string(b"FerrumHDA");
    w.u32(0); // source flags
    w.proplist(&[
        (b"device.description", b"Monitor of Ferrum HDA Analog Stereo"),
        (b"device.class", b"monitor"),
        (b"device.api", b"alsa"),
        (b"alsa.driver_name", b"FerrumHDA"),
    ]);
    w.usec(0); // requested latency
    w.volume(0x10000); // base volume
    w.u32(0); // PA_SOURCE_RUNNING
    w.u32(101); // volume steps
    w.u32(INVALID_INDEX); // card
    w.u32(1); // ports
    w.string(b"monitor");
    w.string(b"Monitor Source");
    w.u32(100);
    w.string(b"monitor"); // active port
}

fn send_source_info(fd: usize, tag: u32) {
    let mut w = W::reply(tag);
    fill_source_info(&mut w);
    let _ = send_w(fd, &w);
}

fn stream_latency_usec(s: &Stream) -> u64 {
    let queued = (s.count as u64) * 1_000_000 / 48000;
    let hw = alsa().delay_frames() * 1_000_000 / 48000;
    queued.saturating_add(hw)
}

fn fill_sink_input_info(w: &mut W, si: usize) {
    let s = match stream_ref(si) {
        Some(s) => s,
        None => return,
    };
    let client_index = client_ref(s.client).map(|c| c.index).unwrap_or(INVALID_INDEX);
    let latency = stream_latency_usec(s);
    let media = if s.media_len > 0 {
        &s.media[..s.media_len]
    } else {
        b"PulseAudio stream" as &[u8]
    };
    let app = client_ref(s.client).map(|c| c.app_str()).unwrap_or("client");
    w.u32(s.index);
    w.string(media);
    w.u32(INVALID_INDEX); // module
    w.u32(client_index);
    w.u32(0); // sink
    w.sample_spec(s.format, s.channels, s.rate);
    w.channel_map(s.channels, &s.map);
    w.cvolume(s.channels, &s.volume);
    w.usec(latency);
    w.usec(20_000); // sink latency
    w.string(b"trivial");
    w.string(b"protocol-native.c");
    w.boolean(s.mute);
    w.proplist(&[
        (b"media.name", media),
        (b"application.name", app.as_bytes()),
    ]);
    w.boolean(s.corked);
    w.boolean(true); // has_volume
    w.boolean(true); // volume_writable
}

fn send_sink_input_info(fd: usize, tag: u32, si: usize) {
    let mut w = W::reply(tag);
    fill_sink_input_info(&mut w, si);
    let _ = send_w(fd, &w);
}

fn fill_source_output_info(w: &mut W, ri: usize) {
    let r = match record_ref(ri) {
        Some(r) => r,
        None => return,
    };
    let client_index = client_ref(r.client).map(|c| c.index).unwrap_or(INVALID_INDEX);
    let media = if r.media_len > 0 {
        &r.media[..r.media_len]
    } else {
        b"PulseAudio record stream" as &[u8]
    };
    w.u32(r.index);
    w.string(media);
    w.u32(INVALID_INDEX); // module
    w.u32(client_index);
    w.u32(0); // source
    w.sample_spec(r.format, r.channels, r.rate);
    w.channel_map(r.channels, &r.map);
    w.usec(0); // latency
    w.usec(20_000); // source latency
    w.string(b"trivial");
    w.string(b"protocol-native.c");
    w.proplist(&[
        (b"media.name", media),
        (
            b"application.name",
            client_ref(r.client)
                .map(|c| c.app_str().as_bytes())
                .unwrap_or(b"client" as &[u8]),
        ),
    ]);
    w.boolean(r.corked); // v19+
}

fn send_source_output_info(fd: usize, tag: u32, ri: usize) {
    let mut w = W::reply(tag);
    fill_source_output_info(&mut w, ri);
    let _ = send_w(fd, &w);
}

fn fill_client_info(w: &mut W, ci: usize) {
    let c = match client_ref(ci) {
        Some(c) => c,
        None => return,
    };
    w.u32(c.index);
    w.string(c.app_str().as_bytes());
    w.u32(INVALID_INDEX); // module
    w.string(b"protocol-native.c");
    w.proplist(&[(b"application.name", c.app_str().as_bytes())]);
}

fn send_client_info(fd: usize, tag: u32, ci: usize) {
    let mut w = W::reply(tag);
    fill_client_info(&mut w, ci);
    let _ = send_w(fd, &w);
}

// ---------------------------------------------------------------------------
// Request handlers
// ---------------------------------------------------------------------------

fn handle_auth(ci: usize, tag: u32, r: &mut R) {
    let fd = match client_ref(ci) {
        Some(c) => c.fd as usize,
        None => return,
    };
    let version = match r.u32() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let cookie = match r.arbitrary() {
        Some(c) => c,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let ver = version & 0xffff;
    if ver < 8 {
        send_error(fd, tag, ERR_VERSION);
        println!("PULSE-AUTH-FAIL version={}", Dec(ver as i64));
        return;
    }
    if cookie.len() != COOKIE_LEN {
        send_error(fd, tag, ERR_INVALID);
        println!("PULSE-AUTH-FAIL cookie-len={}", Dec(cookie.len() as i64));
        return;
    }
    let anonymous = unsafe { ANONYMOUS };
    if !anonymous && cookie != unsafe { &COOKIE[..] } {
        send_error(fd, tag, ERR_ACCESS);
        println!("PULSE-AUTH-FAIL wrong-cookie");
        return;
    }
    let negotiated = if ver > PROTOCOL_VERSION { PROTOCOL_VERSION } else { ver };
    if let Some(c) = client_mut(ci) {
        c.authed = true;
        c.version = negotiated;
    }
    let mut w = W::reply(tag);
    w.u32(PROTOCOL_VERSION);
    let _ = send_w(fd, &w);
    println!(
        "PULSE-AUTH-OK version={} anonymous={}",
        Dec(negotiated as i64),
        if anonymous { "yes" } else { "no" }
    );
}

fn handle_set_client_name(ci: usize, tag: u32, r: &mut R) {
    let fd = match client_ref(ci) {
        Some(c) => c.fd as usize,
        None => return,
    };
    let version = client_ref(ci).map(|c| c.version).unwrap_or(0);
    let mut app = [0u8; 64];
    let mut app_len = 0usize;
    if version >= 13 {
        match r.proplist_app(&mut app) {
            Some(n) => app_len = n,
            None => {
                send_error(fd, tag, ERR_INVALID);
                return;
            }
        }
    } else {
        match r.string() {
            Some(Some(s)) => {
                let n = s.len().min(app.len());
                app[..n].copy_from_slice(&s[..n]);
                app_len = n;
            }
            _ => {
                send_error(fd, tag, ERR_INVALID);
                return;
            }
        }
    }
    let index = client_ref(ci).map(|c| c.index).unwrap_or(INVALID_INDEX);
    if let Some(c) = client_mut(ci) {
        c.app = app;
        c.app_len = app_len;
    }
    let mut w = W::reply(tag);
    w.u32(index);
    let _ = send_w(fd, &w);
    let name = core::str::from_utf8(&app[..app_len]).unwrap_or("client");
    println!(
        "PULSE-CLIENT-NAME index={} app={}",
        Dec(index as i64),
        name
    );
}

fn supported_format(f: u8) -> bool {
    matches!(f, FMT_U8 | FMT_S16LE | FMT_FLOAT32LE | FMT_S32LE)
}

fn frame_bytes(format: u8, channels: u8) -> usize {
    let bps = match format {
        FMT_U8 => 1,
        FMT_S16LE => 2,
        FMT_FLOAT32LE => 4,
        FMT_S32LE => 4,
        _ => 2,
    };
    bps * channels as usize
}

fn handle_create_playback(ci: usize, fd: usize, version: u32, tag: u32, r: &mut R) {
    let ss = match r.sample_spec() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let (map, map_ch) = match r.channel_map() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let sink_index = match r.u32() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let sink_name_in = match r.string() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let maxlength = r.u32().unwrap_or(0);
    let corked = r.boolean().unwrap_or(false);
    let tlength = r.u32().unwrap_or(0);
    let prebuf = r.u32().unwrap_or(0);
    let minreq = r.u32().unwrap_or(0);
    let _syncid = r.u32().unwrap_or(0);
    let (volume, vol_ch) = match r.cvolume() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    // v12 flags, v13 proplist, v14/v15/v17/v18 fields.  A v20 client sends all
    // of these; parse them so a malformed tail is rejected instead of ignored.
    let mut ok = true;
    if version >= 12 {
        for _ in 0..7 {
            ok &= r.boolean().is_some();
        }
    }
    let mut muted = false;
    if version >= 13 {
        muted = r.boolean().unwrap_or(false);
        ok &= r.boolean().is_some(); // adjust_latency
        ok &= r.skip_proplist().is_some();
    }
    if version >= 14 {
        ok &= r.boolean().is_some(); // volume_set
        ok &= r.boolean().is_some(); // early_requests
    }
    if version >= 15 {
        ok &= r.boolean().is_some(); // muted_set
        ok &= r.boolean().is_some(); // dont_inhibit_auto_suspend
        ok &= r.boolean().is_some(); // fail_on_suspend
    }
    if version >= 17 {
        ok &= r.boolean().is_some(); // relative_volume
    }
    if version >= 18 {
        ok &= r.boolean().is_some(); // passthrough
    }
    if !ok || !r.eof() {
        send_error(fd, tag, ERR_INVALID);
        return;
    }
    let (format, channels, rate) = ss;
    if !supported_format(format)
        || !(channels == 1 || channels == 2)
        || !(8000..=192_000).contains(&rate)
        || map_ch != channels
        || vol_ch != channels
    {
        send_error(fd, tag, ERR_INVALID);
        return;
    }
    if sink_index != INVALID_INDEX && sink_index != 0 {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    }
    if let Some(name) = sink_name_in {
        if name != sink_name() {
            send_error(fd, tag, ERR_NOENTITY);
            println!(
                "PULSE-UNKNOWN-SINK name={}",
                core::str::from_utf8(name).unwrap_or("?")
            );
            return;
        }
    }
    let Some(slot) = free_stream_slot() else {
        send_error(fd, tag, ERR_INVALID);
        return;
    };
    if !alsa().open_pcm() {
        send_error(fd, tag, ERR_NOTSUPPORTED);
        return;
    }
    let fb = frame_bytes(format, channels) as u64;
    let ring_bytes = RING_FRAMES as u64 * fb;
    let mut target = if tlength > 0 { tlength as u64 } else { 32768 };
    target = target.clamp(8192, 65536).min(ring_bytes);
    let maxlen = (target * 2).min(131072);
    let minreq = if minreq > 0 { minreq.min(8192) } else { 1024 };
    let index = unsafe {
        let v = NEXT_STREAM;
        NEXT_STREAM = NEXT_STREAM.wrapping_add(1).max(1);
        v
    };
    // Input frames advanced per 48 kHz output frame: 44100 -> 0.91875,
    // 96000 -> 2.0.  (The inverse would make the stream run at the wrong
    // pitch and emit one output sample per input sample.)
    let step = ((rate as u64) << 32) / 48000;
    let mut media = [0u8; 64];
    let mut media_len = 0usize;
    // The media name is carried in the v13 proplist; use the sink name as a
    // bounded default when the client did not send one.
    let default_media = b"PulseAudio stream";
    media[..default_media.len()].copy_from_slice(default_media);
    media_len = default_media.len();
    let s = Stream {
        client: ci,
        index,
        format,
        channels,
        rate,
        map,
        volume,
        mute: muted,
        corked,
        draining: false,
        drain_tag: 0,
        drain_deadline: 0,
        ring: vec![0i16; RING_FRAMES * 2],
        r: 0,
        w: 0,
        count: 0,
        inbuf: vec![0i32; 16384 * 2],
        in_r: 0,
        in_count: 0,
        pos: 0,
        step,
        granted: target,
        received: 0,
        target,
        write_offset: 0,
        started: false,
        media,
        media_len,
    };
    unsafe {
        STREAMS[slot] = Some(s);
    }
    apply_sink();
    let client_index = client_ref(ci).map(|c| c.index).unwrap_or(INVALID_INDEX);
    let mut w = W::reply(tag);
    w.u32(index);
    w.u32(index); // sink input index
    w.u32(target as u32); // initial requested bytes
    w.u32(maxlen as u32);
    w.u32(target as u32);
    w.u32(prebuf.min(target as u32));
    w.u32(minreq);
    w.sample_spec(format, channels, rate);
    w.channel_map(channels, &map);
    w.u32(0); // sink index
    w.string(sink_name());
    w.boolean(false); // suspended
    w.usec(20_000); // configured sink latency
    let _ = send_w(fd, &w);
    notify(FACILITY_SINK_INPUT, EVENT_NEW, index);
    println!(
        "PULSE-STREAM-NEW index={} client={} rate={} ch={} fmt={} target={}",
        Dec(index as i64),
        Dec(client_index as i64),
        Dec(rate as i64),
        Dec(channels as i64),
        Dec(format as i64),
        Dec(target as i64)
    );
}


fn handle_create_record(ci: usize, fd: usize, version: u32, tag: u32, r: &mut R) {
    let ss = match r.sample_spec() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let (map, map_ch) = match r.channel_map() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let source_index = match r.u32() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let source_name_in = match r.string() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let maxlength = r.u32().unwrap_or(MAX_RECORD_LENGTH);
    let corked = r.boolean().unwrap_or(false);
    let fragsize = r.u32().unwrap_or(DEFAULT_FRAGSIZE);
    let mut ok = true;
    if version >= 12 {
        for _ in 0..7 {
            ok &= r.boolean().is_some();
        }
    }
    if version >= 13 {
        ok &= r.boolean().is_some(); // peak_detect
        ok &= r.boolean().is_some(); // adjust_latency
        ok &= r.skip_proplist().is_some();
        ok &= r.u32().is_some(); // direct_on_input index
    }
    if version >= 14 {
        ok &= r.boolean().is_some(); // early_requests
    }
    if version >= 15 {
        ok &= r.boolean().is_some(); // dont_inhibit_auto_suspend
        ok &= r.boolean().is_some(); // fail_on_suspend
    }
    if !ok || !r.eof() {
        send_error(fd, tag, ERR_INVALID);
        return;
    }
    let (format, channels, rate) = ss;
    if format != FMT_S16LE
        || !(channels == 1 || channels == 2)
        || rate != 48000
        || map_ch != channels
    {
        println!(
            "PULSE-RECORD-FORMAT-UNSUPPORTED fmt={} ch={} rate={}",
            Dec(format as i64),
            Dec(channels as i64),
            Dec(rate as i64)
        );
        send_error(fd, tag, ERR_INVALID);
        return;
    }
    let named_ok = match source_name_in {
        Some(n) => n == source_name(),
        None => true,
    };
    if (source_index != INVALID_INDEX && source_index != 0) || !named_ok {
        println!(
            "PULSE-UNKNOWN-SOURCE name={}",
            source_name_in
                .map(|n| core::str::from_utf8(n).unwrap_or("?"))
                .unwrap_or("(null)")
        );
        send_error(fd, tag, ERR_NOENTITY);
        return;
    }
    let Some(slot) = free_record_slot() else {
        send_error(fd, tag, ERR_INVALID);
        return;
    };
    if !capture().open_capture() {
        send_error(fd, tag, ERR_NOTSUPPORTED);
        return;
    }
    let fb = frame_bytes(format, channels) as u32;
    let frag = if fragsize == 0 || fragsize == u32::MAX {
        DEFAULT_FRAGSIZE
    } else {
        fragsize.clamp(256, 65536)
    };
    let frag = (frag / fb).max(1) * fb;
    let maxlen = if maxlength == 0 || maxlength == u32::MAX {
        MAX_RECORD_LENGTH
    } else {
        maxlength.max(frag).min(MAX_RECORD_LENGTH)
    };
    let index = unsafe {
        let v = NEXT_RECORD;
        NEXT_RECORD = NEXT_RECORD.wrapping_add(1).max(1);
        v
    };
    let mut media = [0u8; 64];
    let default_media = b"PulseAudio record stream";
    media[..default_media.len()].copy_from_slice(default_media);
    let rec = Record {
        client: ci,
        index,
        format,
        channels,
        rate,
        map,
        fragsize: frag,
        maxlength: maxlen,
        corked,
        started: false,
        sent: 0,
        dropped: 0,
        media,
        media_len: default_media.len(),
    };
    unsafe {
        RECORDS[slot] = Some(rec);
    }
    let client_index = client_ref(ci).map(|c| c.index).unwrap_or(INVALID_INDEX);
    let mut w = W::reply(tag);
    w.u32(index); // stream channel
    w.u32(index); // source output index
    w.u32(maxlen);
    w.u32(frag);
    w.sample_spec(format, channels, rate);
    w.channel_map(channels, &map);
    w.u32(0); // source index
    w.string(source_name());
    w.boolean(false); // suspended
    w.usec(20_000); // configured source latency
    let _ = send_w(fd, &w);
    notify(FACILITY_SOURCE_OUTPUT, EVENT_NEW, index);
    println!(
        "PULSE-RECORD-NEW index={} client={} rate={} ch={} fmt={} frag={} max={} source={}",
        Dec(index as i64),
        Dec(client_index as i64),
        Dec(rate as i64),
        Dec(channels as i64),
        Dec(format as i64),
        Dec(frag as i64),
        Dec(maxlen as i64),
        core::str::from_utf8(source_name()).unwrap_or("?")
    );
}

fn handle_delete_playback(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let Some(si) = find_stream(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    send_empty(fd, tag);
    remove_stream(si);
}


fn handle_delete_record(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let Some(ri) = find_record(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    send_empty(fd, tag);
    remove_record(ri);
}

fn handle_cork_record(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let cork = r.boolean().unwrap_or(false);
    let Some(ri) = find_record(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    if let Some(rec) = record_mut(ri) {
        rec.corked = cork;
        if !cork {
            rec.started = true;
        }
    }
    send_empty(fd, tag);
    println!(
        "PULSE-RECORD-CORK index={} corked={}",
        Dec(channel as i64),
        if cork { "yes" } else { "no" }
    );
}

fn handle_flush_record(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    if find_record(ci, channel).is_none() {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    }
    send_empty(fd, tag);
}

fn handle_get_record_latency(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let tv = r.timeval().unwrap_or((0, 0));
    let Some(ri) = find_record(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    let playing = record_ref(ri).map(|x| !x.corked).unwrap_or(false);
    let now_ms = uptime();
    let now_s = now_ms / 1000;
    let now_us = (now_ms % 1000) * 1000;
    let mut w = W::reply(tag);
    w.usec(20_000); // monitor latency
    w.usec(0); // on-the-fly latency
    w.boolean(playing);
    w.timeval(tv.0, tv.1);
    w.timeval(now_s as u32, now_us as u32);
    w.s64(0); // write index
    w.s64(0); // read index
    let _ = send_w(fd, &w);
}

fn handle_set_record_name(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let name = r.string().unwrap_or(None);
    let Some(ri) = find_record(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    if let Some(rec) = record_mut(ri) {
        if let Some(n) = name {
            let take = n.len().min(rec.media.len());
            rec.media[..take].copy_from_slice(&n[..take]);
            rec.media_len = take;
        }
    }
    send_empty(fd, tag);
}

fn handle_get_source_info(fd: usize, tag: u32, r: &mut R) {
    let idx = r.u32().unwrap_or(INVALID_INDEX);
    let name = r.string().unwrap_or(None);
    let ok_idx = idx == INVALID_INDEX || idx == 0;
    let ok_name = match name {
        Some(n) => n == source_name(),
        None => true,
    };
    if !ok_idx || !ok_name {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    }
    send_source_info(fd, tag);
}

fn handle_get_source_output_info(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let idx = r.u32().unwrap_or(INVALID_INDEX);
    let Some(ri) = find_record(ci, idx) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    send_source_output_info(fd, tag, ri);
}

fn handle_set_source_volume(fd: usize, tag: u32, r: &mut R) {
    let idx = r.u32().unwrap_or(INVALID_INDEX);
    let name = match r.string() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let Some((v, ch)) = r.cvolume() else {
        send_error(fd, tag, ERR_INVALID);
        return;
    };
    let named_ok = match name {
        Some(n) => n == source_name(),
        None => true,
    };
    if (idx != INVALID_INDEX && idx != 0) || !named_ok || ch != 2 {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    }
    unsafe {
        SOURCE_VOL = v;
    }
    send_empty(fd, tag);
    notify(FACILITY_SOURCE, EVENT_CHANGE, 0);
    println!(
        "PULSE-SOURCE-VOLUME l={} r={}",
        Dec(v[0] as i64),
        Dec(v[1] as i64)
    );
}

fn handle_set_source_mute(fd: usize, tag: u32, r: &mut R) {
    let idx = r.u32().unwrap_or(INVALID_INDEX);
    let name = match r.string() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let mute = r.boolean().unwrap_or(false);
    let named_ok = match name {
        Some(n) => n == source_name(),
        None => true,
    };
    if (idx != INVALID_INDEX && idx != 0) || !named_ok {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    }
    unsafe {
        SOURCE_MUTE = mute;
    }
    send_empty(fd, tag);
    notify(FACILITY_SOURCE, EVENT_CHANGE, 0);
    println!("PULSE-SOURCE-MUTE mute={}", if mute { "yes" } else { "no" });
}

fn handle_drain(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let Some(si) = find_stream(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    if let Some(s) = stream_mut(si) {
        s.draining = true;
        s.drain_tag = tag;
        s.drain_deadline = 0;
    }
    let _ = fd;
}

fn handle_flush(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let Some(si) = find_stream(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    if let Some(s) = stream_mut(si) {
        s.r = 0;
        s.w = 0;
        s.count = 0;
        s.in_r = 0;
        s.in_count = 0;
        s.pos = 0;
    }
    send_empty(fd, tag);
}

fn handle_cork(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let cork = r.boolean().unwrap_or(false);
    let Some(si) = find_stream(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    if let Some(s) = stream_mut(si) {
        s.corked = cork;
        if !cork {
            s.started = true;
        }
    }
    send_empty(fd, tag);
    println!(
        "PULSE-CORK index={} corked={}",
        Dec(channel as i64),
        if cork { "yes" } else { "no" }
    );
}

fn handle_set_sink_volume(fd: usize, tag: u32, r: &mut R) {
    let idx = r.u32().unwrap_or(INVALID_INDEX);
    let name = match r.string() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let Some((v, ch)) = r.cvolume() else {
        send_error(fd, tag, ERR_INVALID);
        return;
    };
    let named_ok = match name {
        Some(n) => n == sink_name(),
        None => true,
    };
    if (idx != INVALID_INDEX && idx != 0) || !named_ok || ch != 2 {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    }
    unsafe {
        SINK_VOL = v;
    }
    apply_sink();
    send_empty(fd, tag);
    notify(FACILITY_SINK, EVENT_CHANGE, 0);
    println!(
        "PULSE-SINK-VOLUME l={} r={}",
        Dec(v[0] as i64),
        Dec(v[1] as i64)
    );
}

fn handle_set_sink_mute(fd: usize, tag: u32, r: &mut R) {
    let idx = r.u32().unwrap_or(INVALID_INDEX);
    let name = match r.string() {
        Some(v) => v,
        None => {
            send_error(fd, tag, ERR_INVALID);
            return;
        }
    };
    let mute = r.boolean().unwrap_or(false);
    let named_ok = match name {
        Some(n) => n == sink_name(),
        None => true,
    };
    if (idx != INVALID_INDEX && idx != 0) || !named_ok {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    }
    unsafe {
        SINK_MUTE = mute;
    }
    apply_sink();
    send_empty(fd, tag);
    notify(FACILITY_SINK, EVENT_CHANGE, 0);
    println!("PULSE-SINK-MUTE mute={}", if mute { "yes" } else { "no" });
}

fn handle_set_sink_input_volume(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let Some((v, ch)) = r.cvolume() else {
        send_error(fd, tag, ERR_INVALID);
        return;
    };
    let Some(si) = find_stream(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    if let Some(s) = stream_mut(si) {
        if ch == s.channels {
            s.volume = v;
        }
    }
    send_empty(fd, tag);
    notify(FACILITY_SINK_INPUT, EVENT_CHANGE, channel);
}

fn handle_set_sink_input_mute(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let mute = r.boolean().unwrap_or(false);
    let Some(si) = find_stream(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    if let Some(s) = stream_mut(si) {
        s.mute = mute;
    }
    send_empty(fd, tag);
    notify(FACILITY_SINK_INPUT, EVENT_CHANGE, channel);
}

fn handle_set_playback_name(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let name = r.string().unwrap_or(None);
    let Some(si) = find_stream(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    if let Some(s) = stream_mut(si) {
        if let Some(n) = name {
            let take = n.len().min(s.media.len());
            s.media[..take].copy_from_slice(&n[..take]);
            s.media_len = take;
        }
    }
    send_empty(fd, tag);
}

fn handle_get_sink_info(fd: usize, tag: u32, r: &mut R) {
    let idx = r.u32().unwrap_or(INVALID_INDEX);
    let name = r.string().unwrap_or(None);
    let ok_idx = idx == INVALID_INDEX || idx == 0;
    let ok_name = match name {
        Some(n) => n == sink_name(),
        None => true,
    };
    if !ok_idx || !ok_name {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    }
    send_sink_info(fd, tag);
}

fn handle_get_client_info(fd: usize, tag: u32, r: &mut R) {
    let idx = r.u32().unwrap_or(INVALID_INDEX);
    let Some(ci) = (0..MAX_CLIENTS).find(|&i| {
        client_ref(i)
            .map(|c| c.index == idx)
            .unwrap_or(false)
    }) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    send_client_info(fd, tag, ci);
}

fn handle_get_sink_input_info(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let idx = r.u32().unwrap_or(INVALID_INDEX);
    let Some(si) = find_stream(ci, idx) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    send_sink_input_info(fd, tag, si);
}

fn handle_get_latency(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let channel = r.u32().unwrap_or(INVALID_INDEX);
    let tv = r.timeval().unwrap_or((0, 0));
    let Some(si) = find_stream(ci, channel) else {
        send_error(fd, tag, ERR_NOENTITY);
        return;
    };
    let s = match stream_ref(si) {
        Some(s) => s,
        None => {
            send_error(fd, tag, ERR_NOENTITY);
            return;
        }
    };
    let latency = stream_latency_usec(s);
    let queued_bytes = (s.count as u64) * frame_bytes(s.format, s.channels) as u64;
    let write_index = s.received as i64;
    let read_index = (s.received.saturating_sub(queued_bytes)) as i64;
    let now_ms = uptime();
    let now_s = now_ms / 1000;
    let now_us = (now_ms % 1000) * 1000;
    let mut w = W::reply(tag);
    w.usec(latency);
    w.usec(0);
    w.boolean(s.started && !s.corked);
    w.timeval(tv.0, tv.1);
    w.timeval(now_s as u32, now_us as u32);
    w.s64(write_index);
    w.s64(read_index);
    w.u64(0); // underrun_for
    w.u64(now_ms.saturating_sub(unsafe { START_MS }) * 1000); // playing_for
    let _ = send_w(fd, &w);
}

fn handle_stat(fd: usize, tag: u32) {
    let mut streams = 0u32;
    let mut queued = 0u32;
    for i in 0..MAX_STREAMS {
        if let Some(s) = stream_ref(i) {
            streams += 1;
            queued += (s.count as u32) * 4;
        }
    }
    let mut w = W::reply(tag);
    w.u32(streams);
    w.u32(queued);
    w.u32(0);
    w.u32(0);
    w.u32(0);
    let _ = send_w(fd, &w);
}

fn handle_subscribe(ci: usize, fd: usize, tag: u32, r: &mut R) {
    let mask = r.u32().unwrap_or(0);
    if let Some(c) = client_mut(ci) {
        c.sub_mask = mask;
    }
    send_empty(fd, tag);
}

fn handle_packet(ci: usize, payload: &[u8]) {
    let mut r = R::new(payload);
    let cmd = match r.u32() {
        Some(v) => v,
        None => {
            close_client(ci);
            return;
        }
    };
    let tag = match r.u32() {
        Some(v) => v,
        None => {
            close_client(ci);
            return;
        }
    };
    if cmd == CMD_AUTH {
        handle_auth(ci, tag, &mut r);
        return;
    }
    let (fd, authed, version) = match client_ref(ci) {
        Some(c) => (c.fd as usize, c.authed, c.version),
        None => return,
    };
    if !authed {
        send_error(fd, tag, ERR_ACCESS);
        return;
    }
    match cmd {
        CMD_SET_CLIENT_NAME => handle_set_client_name(ci, tag, &mut r),
        CMD_CREATE_PLAYBACK => handle_create_playback(ci, fd, version, tag, &mut r),
        CMD_DELETE_PLAYBACK => handle_delete_playback(ci, fd, tag, &mut r),
        CMD_DRAIN_PLAYBACK => handle_drain(ci, fd, tag, &mut r),
        CMD_GET_PLAYBACK_LATENCY => handle_get_latency(ci, fd, tag, &mut r),
        CMD_GET_SERVER_INFO => send_server_info(fd, tag),
        CMD_GET_SINK_INFO => handle_get_sink_info(fd, tag, &mut r),
        CMD_GET_SINK_INFO_LIST => {
            let mut w = W::reply(tag);
            fill_sink_info(&mut w);
            let _ = send_w(fd, &w);
        }
        CMD_GET_SOURCE_INFO => handle_get_source_info(fd, tag, &mut r),
        CMD_GET_SOURCE_INFO_LIST => {
            let mut w = W::reply(tag);
            fill_source_info(&mut w);
            let _ = send_w(fd, &w);
        }
        CMD_GET_MODULE_INFO => send_error(fd, tag, ERR_NOENTITY),
        CMD_GET_MODULE_INFO_LIST => send_empty(fd, tag),
        CMD_GET_CLIENT_INFO => handle_get_client_info(fd, tag, &mut r),
        CMD_GET_CLIENT_INFO_LIST => {
            let mut w = W::reply(tag);
            for i in 0..MAX_CLIENTS {
                if client_ref(i).is_some() {
                    fill_client_info(&mut w, i);
                }
            }
            let _ = send_w(fd, &w);
        }
        CMD_GET_SINK_INPUT_INFO => handle_get_sink_input_info(ci, fd, tag, &mut r),
        CMD_GET_SINK_INPUT_INFO_LIST => {
            let mut w = W::reply(tag);
            for i in 0..MAX_STREAMS {
                if stream_ref(i).is_some() {
                    fill_sink_input_info(&mut w, i);
                }
            }
            let _ = send_w(fd, &w);
        }
        CMD_GET_SOURCE_OUTPUT_INFO => handle_get_source_output_info(ci, fd, tag, &mut r),
        CMD_GET_SOURCE_OUTPUT_INFO_LIST => {
            let mut w = W::reply(tag);
            for i in 0..MAX_RECORDS {
                if record_ref(i).is_some() {
                    fill_source_output_info(&mut w, i);
                }
            }
            let _ = send_w(fd, &w);
        }
        CMD_GET_SAMPLE_INFO => send_error(fd, tag, ERR_NOENTITY),
        CMD_GET_SAMPLE_INFO_LIST => send_empty(fd, tag),
        CMD_STAT => handle_stat(fd, tag),
        CMD_SUBSCRIBE => handle_subscribe(ci, fd, tag, &mut r),
        CMD_SET_SINK_VOLUME => handle_set_sink_volume(fd, tag, &mut r),
        CMD_SET_SINK_MUTE => handle_set_sink_mute(fd, tag, &mut r),
        CMD_SET_SINK_INPUT_VOLUME => handle_set_sink_input_volume(ci, fd, tag, &mut r),
        CMD_SET_SINK_INPUT_MUTE => handle_set_sink_input_mute(ci, fd, tag, &mut r),
        CMD_SET_SOURCE_VOLUME => handle_set_source_volume(fd, tag, &mut r),
        CMD_SET_SOURCE_MUTE => handle_set_source_mute(fd, tag, &mut r),
        CMD_CORK_PLAYBACK => handle_cork(ci, fd, tag, &mut r),
        CMD_FLUSH_PLAYBACK => handle_flush(ci, fd, tag, &mut r),
        CMD_TRIGGER_PLAYBACK | CMD_PREBUF_PLAYBACK => {
            let channel = r.u32().unwrap_or(INVALID_INDEX);
            if find_stream(ci, channel).is_none() {
                send_error(fd, tag, ERR_NOENTITY);
            } else {
                if let Some(si) = find_stream(ci, channel) {
                    if let Some(s) = stream_mut(si) {
                        s.corked = false;
                        s.started = true;
                    }
                }
                send_empty(fd, tag);
            }
        }
        CMD_SET_DEFAULT_SINK => {
            let _ = r.string();
            send_empty(fd, tag);
        }
        CMD_SET_DEFAULT_SOURCE => {
            let name = r.string().unwrap_or(None);
            let ok = match name {
                Some(n) => n == source_name(),
                None => true,
            };
            if ok {
                send_empty(fd, tag);
            } else {
                send_error(fd, tag, ERR_NOENTITY);
            }
        }
        CMD_SET_PLAYBACK_NAME => handle_set_playback_name(ci, fd, tag, &mut r),
        CMD_SET_RECORD_NAME => handle_set_record_name(ci, fd, tag, &mut r),
        CMD_LOOKUP_SINK => {
            let name = r.string().unwrap_or(None);
            if name.map(|n| n == sink_name()).unwrap_or(false) {
                let mut w = W::reply(tag);
                w.u32(0);
                let _ = send_w(fd, &w);
            } else {
                send_error(fd, tag, ERR_NOENTITY);
            }
        }
        CMD_LOOKUP_SOURCE => {
            let name = r.string().unwrap_or(None);
            if name.map(|n| n == source_name()).unwrap_or(false) {
                let mut w = W::reply(tag);
                w.u32(0);
                let _ = send_w(fd, &w);
            } else {
                send_error(fd, tag, ERR_NOENTITY);
            }
        }
        CMD_CREATE_RECORD => handle_create_record(ci, fd, version, tag, &mut r),
        CMD_DELETE_RECORD => handle_delete_record(ci, fd, tag, &mut r),
        CMD_GET_RECORD_LATENCY => handle_get_record_latency(ci, fd, tag, &mut r),
        CMD_CORK_RECORD => handle_cork_record(ci, fd, tag, &mut r),
        CMD_FLUSH_RECORD => handle_flush_record(ci, fd, tag, &mut r),
        // The native protocol has no client-side record credit request; the
        // descriptor's NULL handler means "silently accept".  Playback credits
        // are server -> client and never reach this match.
        CMD_REQUEST => {}
        CMD_KILL_CLIENT => {
            let idx = r.u32().unwrap_or(INVALID_INDEX);
            let target = (0..MAX_CLIENTS).find(|&i| {
                client_ref(i)
                    .map(|c| c.index == idx)
                    .unwrap_or(false)
            });
            if let Some(t) = target {
                send_empty(fd, tag);
                if t != ci {
                    close_client(t);
                }
            } else {
                send_error(fd, tag, ERR_NOENTITY);
            }
        }
        CMD_KILL_SINK_INPUT => {
            let idx = r.u32().unwrap_or(INVALID_INDEX);
            let target = (0..MAX_STREAMS).find(|&i| {
                stream_ref(i)
                    .map(|s| s.index == idx)
                    .unwrap_or(false)
            });
            if let Some(t) = target {
                send_empty(fd, tag);
                remove_stream(t);
            } else {
                send_error(fd, tag, ERR_NOENTITY);
            }
        }
        CMD_KILL_SOURCE_OUTPUT => {
            let idx = r.u32().unwrap_or(INVALID_INDEX);
            let target = (0..MAX_RECORDS).find(|&i| {
                record_ref(i)
                    .map(|x| x.index == idx)
                    .unwrap_or(false)
            });
            if let Some(t) = target {
                send_empty(fd, tag);
                remove_record(t);
            } else {
                send_error(fd, tag, ERR_NOENTITY);
            }
        }
        CMD_EXIT => {
            send_empty(fd, tag);
            close_client(ci);
            shutdown_and_exit();
        }
        _ => {
            println!(
                "PULSE-UNSUPPORTED cmd={} tag={}",
                Dec(cmd as i64),
                Dec(tag as i64)
            );
            send_error(fd, tag, ERR_NOTSUPPORTED);
        }
    }
}

fn handle_memblock(ci: usize, channel: u32, _offset: u64, flags: u32, data: &[u8]) {
    if flags & 0x8000_0000 != 0 {
        // We never advertise SHM/memfd, so this is a protocol violation.
        println!("PULSE-SHM-UNSUPPORTED");
        close_client(ci);
        return;
    }
    let Some(si) = find_stream(ci, channel) else {
        println!(
            "PULSE-MEMBLOCK-UNKNOWN channel={}",
            Dec(channel as i64)
        );
        return;
    };
    let s = match stream_mut(si) {
        Some(s) => s,
        None => return,
    };
    s.received = s.received.saturating_add(data.len() as u64);
    if s.received > s.granted {
        s.granted = s.received;
    }
    let fb = frame_bytes(s.format, s.channels);
    let frames = data.len() / fb;
    let mut off = 0usize;
    for _ in 0..frames {
        let (l, r) = match decode_frame(s.format, s.channels, &data[off..off + fb]) {
            Some(v) => v,
            None => break,
        };
        off += fb;
        if s.rate == 48000 {
            push_frame(s, l, r);
        } else {
            resample_push(s, l, r);
        }
    }
    if s.rate != 48000 {
        resample_run(s);
    }
    s.write_offset = s.write_offset.saturating_add(data.len() as u64);
}

fn decode_frame(format: u8, channels: u8, b: &[u8]) -> Option<(i32, i32)> {
    let mono = channels == 1;
    match format {
        FMT_U8 => {
            if b.len() < channels as usize {
                return None;
            }
            let l = ((b[0] as i32) - 128) << 8;
            let r = if mono {
                l
            } else {
                ((b[1] as i32) - 128) << 8
            };
            Some((l, r))
        }
        FMT_S16LE => {
            if b.len() < 2 * channels as usize {
                return None;
            }
            let l = i16::from_le_bytes([b[0], b[1]]) as i32;
            let r = if mono {
                l
            } else {
                i16::from_le_bytes([b[2], b[3]]) as i32
            };
            Some((l, r))
        }
        FMT_FLOAT32LE => {
            if b.len() < 4 * channels as usize {
                return None;
            }
            let l = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            let r = if mono {
                l
            } else {
                f32::from_le_bytes([b[4], b[5], b[6], b[7]])
            };
            Some((float_to_i16(l) as i32, float_to_i16(r) as i32))
        }
        FMT_S32LE => {
            if b.len() < 4 * channels as usize {
                return None;
            }
            let l = i32::from_le_bytes([b[0], b[1], b[2], b[3]]) >> 16;
            let r = if mono {
                l
            } else {
                i32::from_le_bytes([b[4], b[5], b[6], b[7]]) >> 16
            };
            Some((l, r))
        }
        _ => None,
    }
}

fn float_to_i16(v: f32) -> i16 {
    let x = if v > 1.0 {
        1.0
    } else if v < -1.0 {
        -1.0
    } else {
        v
    };
    (x * 32767.0) as i16
}

fn push_frame(s: &mut Stream, l: i32, r: i32) {
    if s.count >= RING_FRAMES {
        return;
    }
    let i = s.w * 2;
    s.ring[i] = l.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    s.ring[i + 1] = r.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    s.w = (s.w + 1) % RING_FRAMES;
    s.count += 1;
}

fn resample_push(s: &mut Stream, l: i32, r: i32) {
    if s.in_r + s.in_count >= 16384 {
        if s.in_r > 0 {
            let end = (s.in_r + s.in_count) * 2;
            s.inbuf.copy_within(s.in_r * 2..end, 0);
            s.in_r = 0;
        }
        if s.in_count >= 16384 {
            return;
        }
    }
    let i = (s.in_r + s.in_count) * 2;
    s.inbuf[i] = l;
    s.inbuf[i + 1] = r;
    s.in_count += 1;
}

fn resample_run(s: &mut Stream) {
    let one = 1u64 << 32;
    loop {
        let idx = (s.pos >> 32) as usize;
        if idx + 1 >= s.in_count {
            break;
        }
        let frac = s.pos & (one - 1);
        let i0 = (s.in_r + idx) * 2;
        let i1 = i0 + 2;
        if i1 + 1 >= s.inbuf.len() {
            break;
        }
        let l0 = s.inbuf[i0] as i64;
        let l1 = s.inbuf[i1] as i64;
        let r0 = s.inbuf[i0 + 1] as i64;
        let r1 = s.inbuf[i1 + 1] as i64;
        let l = l0 + (((l1 - l0) * frac as i64) >> 32);
        let r = r0 + (((r1 - r0) * frac as i64) >> 32);
        push_frame(s, l as i32, r as i32);
        s.pos += s.step;
    }
    let consumed = ((s.pos >> 32) as usize).min(s.in_count);
    if consumed > 0 {
        s.in_r += consumed;
        s.in_count -= consumed;
        s.pos -= (consumed as u64) << 32;
        if s.in_r > 4096 {
            let end = (s.in_r + s.in_count) * 2;
            s.inbuf.copy_within(s.in_r * 2..end, 0);
            s.in_r = 0;
        }
    }
}

fn maybe_request(si: usize) {
    let (fd, index, bytes, granted) = match stream_ref(si) {
        Some(s) => {
            let outstanding = s.granted.saturating_sub(s.received);
            let fb = frame_bytes(s.format, s.channels) as u64;
            let free_bytes = (RING_FRAMES - s.count) as u64 * fb;
            if outstanding >= s.target / 2 || free_bytes == 0 {
                return;
            }
            let grant = (s.target - outstanding).min(free_bytes);
            if grant == 0 {
                return;
            }
            let c = match client_ref(s.client) {
                Some(c) => c,
                None => return,
            };
            (c.fd as usize, s.index, grant, s.granted)
        }
        None => return,
    };
    let mut w = W::event(CMD_REQUEST);
    w.u32(index);
    w.u32(bytes as u32);
    if send_w(fd, &w) {
        if let Some(s) = stream_mut(si) {
            s.granted = granted + bytes;
        }
    }
}

// ---------------------------------------------------------------------------
// Audio feed
// ---------------------------------------------------------------------------

fn mix_period(out: &mut [i16; 4096]) {
    let mut acc = [0i32; 4096];
    let mut active = false;
    for i in 0..MAX_STREAMS {
        let s = match stream_mut(i) {
            Some(s) => s,
            None => continue,
        };
        if s.corked || s.count == 0 {
            continue;
        }
        let n = s.count.min(2048);
        let (mut gl, mut gr) = (s.volume[0] as i64, s.volume[1] as i64);
        if s.mute {
            gl = 0;
            gr = 0;
        }
        for f in 0..n {
            let idx = ((s.r + f) % RING_FRAMES) * 2;
            acc[f * 2] += ((s.ring[idx] as i64 * gl) / 65536) as i32;
            acc[f * 2 + 1] += ((s.ring[idx + 1] as i64 * gr) / 65536) as i32;
        }
        s.r = (s.r + n) % RING_FRAMES;
        s.count -= n;
        s.started = true;
        active = true;
    }
    let mute = sink_mute();
    for i in 0..4096 {
        let v = acc[i].clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        out[i] = if mute { 0 } else { v };
    }
    let _ = active;
}

fn feed_audio() {
    if !alsa().open {
        return;
    }
    if !any_streams() {
        alsa().close_pcm();
        return;
    }
    let mut out = [0i16; 4096];
    let mut fed = 0u32;
    while fed < 8 && alsa().writable() {
        mix_period(&mut out);
        if !alsa().write_period(&out) {
            break;
        }
        fed += 1;
    }
    for i in 0..MAX_STREAMS {
        if stream_ref(i).is_some() {
            maybe_request(i);
        }
    }
}


/// Convert one captured stereo chunk to the record stream's format (S16LE,
/// mono or stereo) with the monitor source volume/mute applied, then send it
/// as one or more native-protocol memblocks.  A record stream is unidirectional
/// server -> client, so no playback credit accounting is involved.
fn deliver_record(samples: &[i16]) {
    let vol = source_vol();
    let mute = source_mute();
    let frames = samples.len() / 2;
    let mut dropped = [usize::MAX; MAX_RECORDS];
    let mut dropped_n = 0usize;
    let mut fatal = [usize::MAX; MAX_RECORDS];
    let mut fatal_n = 0usize;
    for i in 0..MAX_RECORDS {
        let (client, fd, index, channels, fragsize, corked) = match record_ref(i) {
            Some(r) => (
                r.client,
                client_ref(r.client).map(|c| c.fd as usize).unwrap_or(usize::MAX),
                r.index,
                r.channels,
                r.fragsize as usize,
                r.corked,
            ),
            None => continue,
        };
        if corked || fd == usize::MAX || fragsize < 2 {
            continue;
        }
        let mut out: Vec<u8> = Vec::with_capacity(frames * channels as usize * 2);
        for f in 0..frames {
            let l = (samples[f * 2] as i64 * vol[0] as i64 / 65536) as i32;
            let r = (samples[f * 2 + 1] as i64 * vol[1] as i64 / 65536) as i32;
            let (l, r) = if mute { (0, 0) } else { (l, r) };
            if channels == 2 {
                out.extend_from_slice(&(l.clamp(-32768, 32767) as i16).to_le_bytes());
                out.extend_from_slice(&(r.clamp(-32768, 32767) as i16).to_le_bytes());
            } else {
                let m = (l + r) / 2;
                out.extend_from_slice(&(m.clamp(-32768, 32767) as i16).to_le_bytes());
            }
        }
        let mut sent = 0usize;
        let mut ok = true;
        for chunk in out.chunks(fragsize) {
            match send_memblock_try(fd, index, 0, chunk) {
                1 => sent += chunk.len(),
                0 => {
                    ok = false;
                    break;
                }
                _ => {
                    // A partial packet cannot be resynchronised; drop the
                    // connection only in this truly corrupt case.
                    fatal[fatal_n] = client;
                    fatal_n += 1;
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            if let Some(rec) = record_mut(i) {
                rec.sent = rec.sent.saturating_add(sent as u64);
                rec.started = true;
            }
        } else {
            // A momentarily full or unread record socket is not a reason to
            // kill the client: the record direction has no credit protocol
            // and the next feed can continue.  EOF/HUP is what removes a
            // disconnected client.
            if let Some(rec) = record_mut(i) {
                rec.dropped = rec.dropped.saturating_add((out.len() - sent) as u64);
            }
            dropped[dropped_n] = i;
            dropped_n += 1;
        }
    }
    for &ri in dropped.iter().take(dropped_n) {
        if let Some(rec) = record_ref(ri) {
            println!(
                "PULSE-RECORD-DROP index={} client={}",
                Dec(rec.index as i64),
                Dec(rec.client as i64)
            );
        }
    }
    for &ci in fatal.iter().take(fatal_n) {
        if ci != usize::MAX {
            println!("PULSE-RECORD-FATAL client={}", Dec(ci as i64));
            close_client(ci);
        }
    }
}

fn feed_capture() {
    if !capture().open {
        return;
    }
    if !any_records() {
        capture().close_capture();
        return;
    }
    let mut buf = [0i16; CAPTURE_CHUNK_FRAMES * 2];
    let mut fed = 0u32;
    while fed < 4 && capture().readable() {
        let n = capture().read_frames(&mut buf);
        if n <= 0 {
            break;
        }
        deliver_record(&buf[..(n as usize) * 2]);
        fed += 1;
    }
}

fn service_drains() {
    for i in 0..MAX_STREAMS {
        let (ready, fd, tag, index) = {
            let s = match stream_mut(i) {
                Some(s) => s,
                None => continue,
            };
            if !s.draining {
                continue;
            }
            if s.count != 0 {
                s.drain_deadline = 0;
                continue;
            }
            if s.drain_deadline == 0 {
                let hw_ms = alsa().delay_frames() * 1000 / 48000;
                s.drain_deadline = uptime().saturating_add(hw_ms.max(1) + 20);
            }
            let cfd = client_ref(s.client).map(|c| c.fd as usize).unwrap_or(usize::MAX);
            (uptime() >= s.drain_deadline, cfd, s.drain_tag, s.index)
        };
        if ready {
            if let Some(s) = stream_mut(i) {
                s.draining = false;
                s.drain_deadline = 0;
            }
            if fd != usize::MAX {
                send_empty(fd, tag);
            }
            println!("PULSE-DRAIN index={}", Dec(index as i64));
        }
    }
}

// ---------------------------------------------------------------------------
// Socket loop
// ---------------------------------------------------------------------------

fn accept_one() {
    let fd = accept(unsafe { LISTEN_FD as usize }, 0, 0);
    if fd < 0 {
        return;
    }
    let slot = (0..MAX_CLIENTS).find(|&i| client_ref(i).is_none());
    let Some(slot) = slot else {
        let _ = close(fd as usize);
        return;
    };
    let index = unsafe {
        let v = NEXT_CLIENT;
        NEXT_CLIENT = NEXT_CLIENT.wrapping_add(1).max(1);
        v
    };
    unsafe {
        CLIENTS[slot] = Some(Client::new(fd as i32, index));
    }
    println!(
        "PULSE-CLIENT-ACCEPT index={} fd={}",
        Dec(index as i64),
        Dec(fd as i64)
    );
}

fn read_client(ci: usize) {
    let fd = match client_ref(ci) {
        Some(c) => c.fd as usize,
        None => return,
    };
    let mut tmp = [0u8; 16384];
    let n = read(fd, &mut tmp);
    if n <= 0 {
        if n == -4 {
            return;
        }
        close_client(ci);
        return;
    }
    let n = n as usize;
    let too_big = {
        let c = match client_mut(ci) {
            Some(c) => c,
            None => return,
        };
        c.inbuf.extend_from_slice(&tmp[..n]);
        c.inbuf.len() > MAX_INBUF
    };
    if too_big {
        println!("PULSE-CLIENT-OVERRUN");
        close_client(ci);
        return;
    }
    loop {
        let (total, channel, offset, flags) = {
            let c = match client_ref(ci) {
                Some(c) => c,
                None => return,
            };
            if c.inbuf.len() < 20 {
                return;
            }
            let b = &c.inbuf;
            let len = be32(b, 0) as usize;
            if len > MAX_PACKET {
                println!("PULSE-PACKET-OVERSIZE len={}", Dec(len as i64));
                close_client(ci);
                return;
            }
            let total = 20 + len;
            if b.len() < total {
                return;
            }
            (total, be32(b, 4), be64(b, 8), be32(b, 16))
        };
        let payload = {
            let c = match client_ref(ci) {
                Some(c) => c,
                None => return,
            };
            c.inbuf[20..total].to_vec()
        };
        if let Some(c) = client_mut(ci) {
            c.inbuf.drain(..total);
        }
        if channel == INVALID_INDEX {
            handle_packet(ci, &payload);
        } else {
            handle_memblock(ci, channel, offset, flags, &payload);
        }
        if client_ref(ci).is_none() {
            return;
        }
    }
}

fn load_cookie(path: &[u8], anonymous: bool) -> bool {
    let fd = open(path, 0);
    if fd >= 0 {
        let mut buf = [0u8; COOKIE_LEN];
        let mut got = 0usize;
        while got < COOKIE_LEN {
            let n = read(fd as usize, &mut buf[got..]);
            if n <= 0 {
                break;
            }
            got += n as usize;
        }
        let _ = close(fd as usize);
        if got == COOKIE_LEN {
            unsafe {
                COOKIE = buf;
                COOKIE_U32 = be32(&buf, 0);
            }
            return true;
        }
        println!("PULSE-COOKIE-SHORT got={}", Dec(got as i64));
    }
    if anonymous {
        unsafe {
            COOKIE = [0; COOKIE_LEN];
            COOKIE_U32 = 0;
        }
        return true;
    }
    // No cookie file: create one from /dev/urandom so a fresh image has a
    // real 256-byte key.  The client must use the same file (or PULSE_COOKIE).
    let rfd = open(b"/dev/urandom", 0);
    if rfd < 0 {
        println!("PULSE-COOKIE-NO-RANDOM");
        return false;
    }
    let mut buf = [0u8; COOKIE_LEN];
    let mut got = 0usize;
    while got < COOKIE_LEN {
        let n = read(rfd as usize, &mut buf[got..]);
        if n <= 0 {
            break;
        }
        got += n as usize;
    }
    let _ = close(rfd as usize);
    if got != COOKIE_LEN {
        println!("PULSE-COOKIE-RANDOM-SHORT");
        return false;
    }
    let wfd = open(path, crate::O_WRONLY | crate::O_CREAT | crate::O_TRUNC);
    if wfd < 0 {
        println!("PULSE-COOKIE-WRITE-FAIL ret={}", Dec(wfd as i64));
        return false;
    }
    let _ = crate::write_all(wfd as usize, &buf);
    let _ = close(wfd as usize);
    let _ = crate::chmod(path, 0o600);
    unsafe {
        COOKIE = buf;
        COOKIE_U32 = be32(&buf, 0);
    }
    println!("PULSE-COOKIE-CREATED path={}", core::str::from_utf8(path).unwrap_or("?"));
    true
}

fn set_sink_name(name: &[u8]) {
    let n = name.len().min(31);
    unsafe {
        SINK_NAME = [0; 32];
        SINK_NAME[..n].copy_from_slice(&name[..n]);
        SINK_NAME_LEN = n;
        // PulseAudio's monitor convention: "<sink>.monitor".
        let m = (n + 8).min(39);
        SOURCE_NAME = [0; 40];
        SOURCE_NAME[..n].copy_from_slice(&SINK_NAME[..n]);
        SOURCE_NAME[n..m].copy_from_slice(b".monitor");
        SOURCE_NAME_LEN = m;
    }
}

fn shutdown_and_exit() -> ! {
    println!("PULSE-EXIT-BEGIN");
    for i in 0..MAX_CLIENTS {
        if client_ref(i).is_some() {
            close_client(i);
        }
    }
    println!("PULSE-EXIT-CLIENTS");
    capture().close_capture();
    alsa().close_pcm();
    println!("PULSE-EXIT-ALSA");
    if unsafe { LISTEN_FD } >= 0 {
        let _ = close(unsafe { LISTEN_FD } as usize);
        unsafe {
            LISTEN_FD = -1;
        }
    }
    println!("PULSE-EXIT-LISTEN");
    println!("PULSE-SERVER-EXIT");
    crate::exit(0)
}

pub fn run(socket_path: &[u8], cookie_path: &[u8], anonymous: bool, sink: &[u8]) -> i32 {
    let _ = signal(SIGTERM, on_term as *const () as usize);
    let _ = signal(SIGINT, on_term as *const () as usize);
    unsafe {
        START_MS = uptime();
        ANONYMOUS = anonymous;
    }
    set_sink_name(sink);
    if !load_cookie(cookie_path, anonymous) {
        println!("PULSE-SERVER-FAIL cookie");
        return 2;
    }
    let fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if fd < 0 {
        println!("PULSE-SERVER-FAIL socket={}", Dec(fd as i64));
        return 2;
    }
    let addr = SockAddrUn::path_name(socket_path);
    let r = bind(fd as usize, addr.as_bytes());
    if r < 0 {
        println!(
            "PULSE-SERVER-FAIL bind path={} ret={}",
            core::str::from_utf8(socket_path).unwrap_or("?"),
            Dec(r as i64)
        );
        let _ = close(fd as usize);
        return 2;
    }
    let r = listen(fd as usize, 16);
    if r < 0 {
        println!("PULSE-SERVER-FAIL listen={}", Dec(r as i64));
        let _ = close(fd as usize);
        return 2;
    }
    unsafe {
        LISTEN_FD = fd as i32;
    }
    let hda = alsa().open_control();
    if hda {
        if let Some((l, r, m)) = alsa().read_master() {
            unsafe {
                SINK_VOL = [from_pct(l), from_pct(r)];
                SINK_MUTE = m && l == 0 && r == 0;
            }
        }
    }
    println!(
        "PULSE-SERVER-READY path={} version={} hda={} capture=monitor uid={} gid={}",
        core::str::from_utf8(socket_path).unwrap_or("?"),
        Dec(PROTOCOL_VERSION as i64),
        if hda { "yes" } else { "no" },
        Dec(getuid() as i64),
        Dec(getgid() as i64)
    );

    while !STOP.load(Ordering::Relaxed) {
        let mut fds: Vec<PollFd> = Vec::with_capacity(MAX_CLIENTS + 2);
        fds.push(PollFd::new(unsafe { LISTEN_FD }, POLLIN));
        let mut map = [-1i32; MAX_CLIENTS];
        for i in 0..MAX_CLIENTS {
            if let Some(c) = client_ref(i) {
                map[i] = fds.len() as i32;
                fds.push(PollFd::new(c.fd, POLLIN));
            }
        }
        let alsa_idx = if alsa().open {
            fds.push(PollFd::new(alsa().fd, POLLOUT));
            Some(fds.len() - 1)
        } else {
            None
        };
        let cap_idx = if capture().open {
            fds.push(PollFd::new(capture().fd, POLLIN));
            Some(fds.len() - 1)
        } else {
            None
        };
        let r = poll(&mut fds, 10);
        if STOP.load(Ordering::Relaxed) {
            break;
        }
        if r < 0 {
            if r == -4 {
                continue;
            }
            println!("PULSE-POLL-FAIL ret={}", Dec(r as i64));
            break;
        }
        if fds[0].revents & POLLIN != 0 {
            accept_one();
        }
        for i in 0..MAX_CLIENTS {
            if map[i] < 0 {
                continue;
            }
            let p = fds[map[i] as usize];
            if p.revents & (POLLIN | POLLHUP | POLLERR) != 0 {
                read_client(i);
            }
        }
        let _ = alsa_idx;
        let _ = cap_idx;
        feed_audio();
        feed_capture();
        // A record send may have consumed this iteration's time budget; top
        // the playback ring up again before going back to poll.
        feed_audio();
        service_drains();
    }

    for i in 0..MAX_CLIENTS {
        if client_ref(i).is_some() {
            close_client(i);
        }
    }
    capture().close_capture();
    alsa().close_pcm();
    if unsafe { LISTEN_FD } >= 0 {
        let _ = close(unsafe { LISTEN_FD } as usize);
        unsafe {
            LISTEN_FD = -1;
        }
    }
    println!("PULSE-SERVER-EXIT");
    0
}
