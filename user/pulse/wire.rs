//! PulseAudio native-protocol tagstruct and pstream framing.
//!
//! The wire format is the documented PulseAudio native protocol (tagstruct
//! v8..v35).  This module is a from-scratch implementation of the framing:
//!
//!   * a 20-byte big-endian descriptor (length, channel, offset hi/lo, flags);
//!   * a tagstruct payload whose tags are ASCII bytes ('L' u32, 't' string,
//!     'a' sample spec, 'm' channel map, 'v' cvolume, 'P' proplist, ...);
//!   * in-band memblock frames (channel != 0xffffffff) carrying PCM bytes.
//!
//! It does not depend on libpulse; the same constants are used by the
//! FerrumOS client library in `user/pulse-client/`.

use alloc::vec::Vec;

use crate::{poll, write, PollFd, POLLOUT};

// Generic commands.
pub const CMD_ERROR: u32 = 0;
pub const CMD_REPLY: u32 = 2;

// Client -> server commands used by this server.
pub const CMD_CREATE_PLAYBACK: u32 = 3;
pub const CMD_DELETE_PLAYBACK: u32 = 4;
pub const CMD_CREATE_RECORD: u32 = 5;
pub const CMD_DELETE_RECORD: u32 = 6;
pub const CMD_EXIT: u32 = 7;
pub const CMD_AUTH: u32 = 8;
pub const CMD_SET_CLIENT_NAME: u32 = 9;
pub const CMD_LOOKUP_SINK: u32 = 10;
pub const CMD_LOOKUP_SOURCE: u32 = 11;
pub const CMD_DRAIN_PLAYBACK: u32 = 12;
pub const CMD_STAT: u32 = 13;
pub const CMD_GET_PLAYBACK_LATENCY: u32 = 14;
pub const CMD_GET_SERVER_INFO: u32 = 20;
pub const CMD_GET_SINK_INFO: u32 = 21;
pub const CMD_GET_SINK_INFO_LIST: u32 = 22;
pub const CMD_GET_SOURCE_INFO: u32 = 23;
pub const CMD_GET_SOURCE_INFO_LIST: u32 = 24;
pub const CMD_GET_MODULE_INFO: u32 = 25;
pub const CMD_GET_MODULE_INFO_LIST: u32 = 26;
pub const CMD_GET_CLIENT_INFO: u32 = 27;
pub const CMD_GET_CLIENT_INFO_LIST: u32 = 28;
pub const CMD_GET_SINK_INPUT_INFO: u32 = 29;
pub const CMD_GET_SINK_INPUT_INFO_LIST: u32 = 30;
pub const CMD_GET_SOURCE_OUTPUT_INFO: u32 = 31;
pub const CMD_GET_SOURCE_OUTPUT_INFO_LIST: u32 = 32;
pub const CMD_GET_SAMPLE_INFO: u32 = 33;
pub const CMD_GET_SAMPLE_INFO_LIST: u32 = 34;
pub const CMD_SUBSCRIBE: u32 = 35;
pub const CMD_SET_SINK_VOLUME: u32 = 36;
pub const CMD_SET_SINK_INPUT_VOLUME: u32 = 37;
pub const CMD_SET_SINK_INPUT_MUTE: u32 = 69;
pub const CMD_SET_SOURCE_VOLUME: u32 = 38;
pub const CMD_SET_SINK_MUTE: u32 = 39;
pub const CMD_SET_SOURCE_MUTE: u32 = 40;
pub const CMD_CORK_PLAYBACK: u32 = 41;
pub const CMD_FLUSH_PLAYBACK: u32 = 42;
pub const CMD_TRIGGER_PLAYBACK: u32 = 43;
pub const CMD_SET_DEFAULT_SINK: u32 = 44;
pub const CMD_SET_DEFAULT_SOURCE: u32 = 45;
pub const CMD_SET_PLAYBACK_NAME: u32 = 46;
pub const CMD_SET_RECORD_NAME: u32 = 47;
pub const CMD_KILL_CLIENT: u32 = 48;
pub const CMD_KILL_SINK_INPUT: u32 = 49;
pub const CMD_KILL_SOURCE_OUTPUT: u32 = 50;
pub const CMD_GET_RECORD_LATENCY: u32 = 57;
pub const CMD_CORK_RECORD: u32 = 58;
pub const CMD_FLUSH_RECORD: u32 = 59;
pub const CMD_PREBUF_PLAYBACK: u32 = 60;

// Server -> client commands.
pub const CMD_REQUEST: u32 = 61;
pub const CMD_UNDERFLOW: u32 = 63;
pub const CMD_SUBSCRIBE_EVENT: u32 = 66;

// PA_ERR_* values (pulse/def.h).
pub const ERR_ACCESS: u32 = 1;
pub const ERR_COMMAND: u32 = 2;
pub const ERR_INVALID: u32 = 3;
pub const ERR_NOENTITY: u32 = 5;
pub const ERR_VERSION: u32 = 17;
pub const ERR_NOTSUPPORTED: u32 = 19;

pub const INVALID_INDEX: u32 = 0xffff_ffff;
pub const PROTOCOL_VERSION: u32 = 20;
pub const COOKIE_LEN: usize = 256;
pub const MAX_PACKET: usize = 1 << 20;

// Subscription facilities (pulse/def.h).
pub const FACILITY_SINK: u32 = 0;
pub const FACILITY_SOURCE: u32 = 1;
pub const FACILITY_SINK_INPUT: u32 = 2;
pub const FACILITY_SOURCE_OUTPUT: u32 = 3;
pub const FACILITY_CLIENT: u32 = 5;
pub const EVENT_NEW: u32 = 0x00;
pub const EVENT_CHANGE: u32 = 0x10;
pub const EVENT_REMOVE: u32 = 0x20;

// Sample formats.
pub const FMT_U8: u8 = 0;
pub const FMT_S16LE: u8 = 3;
pub const FMT_FLOAT32LE: u8 = 5;
pub const FMT_S32LE: u8 = 7;

// Channel positions.
pub const POS_MONO: u8 = 0;
pub const POS_FRONT_LEFT: u8 = 1;
pub const POS_FRONT_RIGHT: u8 = 2;

// ---------------------------------------------------------------------------
// Big-endian primitives
// ---------------------------------------------------------------------------

pub fn be32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

pub fn be64(b: &[u8], off: usize) -> u64 {
    ((be32(b, off) as u64) << 32) | be32(b, off + 4) as u64
}

fn push_be32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_be_bytes());
}

fn push_be64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_be_bytes());
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

pub struct W {
    pub b: Vec<u8>,
}

impl W {
    pub fn new(cmd: u32, tag: u32) -> Self {
        let mut b = Vec::with_capacity(256);
        b.push(b'L');
        push_be32(&mut b, cmd);
        b.push(b'L');
        push_be32(&mut b, tag);
        W { b }
    }

    pub fn reply(tag: u32) -> Self {
        Self::new(CMD_REPLY, tag)
    }

    pub fn error(tag: u32, code: u32) -> Self {
        let mut w = Self::new(CMD_ERROR, tag);
        w.u32(code);
        w
    }

    pub fn event(cmd: u32) -> Self {
        Self::new(cmd, INVALID_INDEX)
    }

    pub fn u8(&mut self, v: u8) {
        self.b.push(b'B');
        self.b.push(v);
    }

    pub fn u32(&mut self, v: u32) {
        self.b.push(b'L');
        push_be32(&mut self.b, v);
    }

    pub fn u64(&mut self, v: u64) {
        self.b.push(b'R');
        push_be64(&mut self.b, v);
    }

    pub fn s64(&mut self, v: i64) {
        self.b.push(b'r');
        push_be64(&mut self.b, v as u64);
    }

    pub fn boolean(&mut self, v: bool) {
        self.b.push(if v { b'1' } else { b'0' });
    }

    pub fn string(&mut self, s: &[u8]) {
        self.b.push(b't');
        self.b.extend_from_slice(s);
        self.b.push(0);
    }

    pub fn string_null(&mut self) {
        self.b.push(b'N');
    }

    pub fn arbitrary(&mut self, data: &[u8]) {
        self.b.push(b'x');
        push_be32(&mut self.b, data.len() as u32);
        self.b.extend_from_slice(data);
    }

    pub fn sample_spec(&mut self, format: u8, channels: u8, rate: u32) {
        self.b.push(b'a');
        self.b.push(format);
        self.b.push(channels);
        push_be32(&mut self.b, rate);
    }

    pub fn channel_map(&mut self, channels: u8, map: &[u8]) {
        self.b.push(b'm');
        self.b.push(channels);
        for i in 0..channels as usize {
            self.b.push(*map.get(i).unwrap_or(&POS_MONO));
        }
    }

    pub fn cvolume(&mut self, channels: u8, values: &[u32]) {
        self.b.push(b'v');
        self.b.push(channels);
        for i in 0..channels as usize {
            push_be32(&mut self.b, *values.get(i).unwrap_or(&0x10000));
        }
    }

    pub fn volume(&mut self, v: u32) {
        self.b.push(b'V');
        push_be32(&mut self.b, v);
    }

    pub fn usec(&mut self, v: u64) {
        self.b.push(b'U');
        push_be64(&mut self.b, v);
    }

    pub fn timeval(&mut self, sec: u32, usec: u32) {
        self.b.push(b'T');
        push_be32(&mut self.b, sec);
        push_be32(&mut self.b, usec);
    }

    pub fn proplist(&mut self, entries: &[(&[u8], &[u8])]) {
        self.b.push(b'P');
        for (k, v) in entries {
            self.string(k);
            // libpulse stores proplist values NUL-terminated and includes
            // that byte in the wire length (`pa_proplist_get` returns the
            // size including the terminator).  Emitting only the text made
            // pactl render every server property as `hex:...`.
            self.u32(v.len() as u32 + 1);
            self.b.push(b'x');
            push_be32(&mut self.b, v.len() as u32 + 1);
            self.b.extend_from_slice(v);
            self.b.push(0);
        }
        self.string_null();
    }

    pub fn empty_proplist(&mut self) {
        self.b.push(b'P');
        self.string_null();
    }
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

pub struct R<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> R<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        R { b, p: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.b.len().saturating_sub(self.p)
    }

    fn tag(&mut self, t: u8) -> Option<()> {
        if self.p < self.b.len() && self.b[self.p] == t {
            self.p += 1;
            Some(())
        } else {
            None
        }
    }

    pub fn u8(&mut self) -> Option<u8> {
        self.tag(b'B')?;
        if self.p >= self.b.len() {
            return None;
        }
        let v = self.b[self.p];
        self.p += 1;
        Some(v)
    }

    pub fn u32(&mut self) -> Option<u32> {
        self.tag(b'L')?;
        if self.p + 4 > self.b.len() {
            return None;
        }
        let v = be32(self.b, self.p);
        self.p += 4;
        Some(v)
    }

    pub fn u64(&mut self) -> Option<u64> {
        self.tag(b'R')?;
        if self.p + 8 > self.b.len() {
            return None;
        }
        let v = be64(self.b, self.p);
        self.p += 8;
        Some(v)
    }

    pub fn s64(&mut self) -> Option<i64> {
        self.tag(b'r')?;
        if self.p + 8 > self.b.len() {
            return None;
        }
        let v = be64(self.b, self.p) as i64;
        self.p += 8;
        Some(v)
    }

    pub fn boolean(&mut self) -> Option<bool> {
        if self.p >= self.b.len() {
            return None;
        }
        match self.b[self.p] {
            b'1' => {
                self.p += 1;
                Some(true)
            }
            b'0' => {
                self.p += 1;
                Some(false)
            }
            _ => None,
        }
    }

    /// `Some(Some(s))` for a string, `Some(None)` for the null string.
    pub fn string(&mut self) -> Option<Option<&'a [u8]>> {
        if self.p >= self.b.len() {
            return None;
        }
        match self.b[self.p] {
            b'N' => {
                self.p += 1;
                Some(None)
            }
            b't' => {
                self.p += 1;
                let start = self.p;
                while self.p < self.b.len() && self.b[self.p] != 0 {
                    self.p += 1;
                }
                if self.p >= self.b.len() {
                    return None;
                }
                let s = &self.b[start..self.p];
                self.p += 1;
                Some(Some(s))
            }
            _ => None,
        }
    }

    pub fn arbitrary(&mut self) -> Option<&'a [u8]> {
        self.tag(b'x')?;
        if self.p + 4 > self.b.len() {
            return None;
        }
        let n = be32(self.b, self.p) as usize;
        self.p += 4;
        if self.p + n > self.b.len() {
            return None;
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Some(s)
    }

    pub fn sample_spec(&mut self) -> Option<(u8, u8, u32)> {
        self.tag(b'a')?;
        if self.p + 6 > self.b.len() {
            return None;
        }
        let f = self.b[self.p];
        let c = self.b[self.p + 1];
        let r = be32(self.b, self.p + 2);
        self.p += 6;
        Some((f, c, r))
    }

    pub fn channel_map(&mut self) -> Option<([u8; 2], u8)> {
        self.tag(b'm')?;
        if self.p >= self.b.len() {
            return None;
        }
        let ch = self.b[self.p];
        self.p += 1;
        if self.p + ch as usize > self.b.len() {
            return None;
        }
        let mut map = [POS_MONO; 2];
        for i in 0..ch as usize {
            if i < 2 {
                map[i] = self.b[self.p + i];
            }
        }
        self.p += ch as usize;
        Some((map, ch))
    }

    pub fn cvolume(&mut self) -> Option<([u32; 2], u8)> {
        self.tag(b'v')?;
        if self.p >= self.b.len() {
            return None;
        }
        let ch = self.b[self.p];
        self.p += 1;
        if self.p + (ch as usize) * 4 > self.b.len() {
            return None;
        }
        let mut v = [0x10000u32; 2];
        for i in 0..ch as usize {
            let x = be32(self.b, self.p + i * 4);
            if i < 2 {
                v[i] = x;
            }
        }
        self.p += (ch as usize) * 4;
        Some((v, ch))
    }

    pub fn volume(&mut self) -> Option<u32> {
        self.tag(b'V')?;
        if self.p + 4 > self.b.len() {
            return None;
        }
        let v = be32(self.b, self.p);
        self.p += 4;
        Some(v)
    }

    pub fn usec(&mut self) -> Option<u64> {
        self.tag(b'U')?;
        if self.p + 8 > self.b.len() {
            return None;
        }
        let v = be64(self.b, self.p);
        self.p += 8;
        Some(v)
    }

    pub fn timeval(&mut self) -> Option<(u32, u32)> {
        self.tag(b'T')?;
        if self.p + 8 > self.b.len() {
            return None;
        }
        let s = be32(self.b, self.p);
        let u = be32(self.b, self.p + 4);
        self.p += 8;
        Some((s, u))
    }

    /// Parse a proplist, copying `application.name` (or the process binary
    /// name) into `out`.  Returns the copied length.
    pub fn proplist_app(&mut self, out: &mut [u8]) -> Option<usize> {
        self.tag(b'P')?;
        let mut n = 0usize;
        let mut have_name = false;
        loop {
            match self.string()? {
                None => break,
                Some(key) => {
                    let _length = self.u32()?;
                    let mut data = self.arbitrary()?;
                    // libpulse stores proplist values with a trailing NUL in
                    // the wire length on some versions.  The tagstruct string
                    // encoding is already NUL-terminated, so keeping it here
                    // would emit "name\0\0" and desynchronise the client's
                    // tag parser (observed as PA_ERR_PROTOCOL on a
                    // GET_CLIENT_INFO_LIST reply).  Normalise once, at read.
                    if let Some((&0, rest)) = data.split_last() {
                        data = rest;
                    }
                    let take = data.len().min(out.len());
                    if key == b"application.name" {
                        out[..take].copy_from_slice(&data[..take]);
                        n = take;
                        have_name = true;
                    } else if key == b"application.process.binary" && !have_name {
                        // Fallback only: a client that set --client-name must be
                        // identified by it, not by the exec'd binary name.
                        out[..take].copy_from_slice(&data[..take]);
                        n = take;
                    }
                }
            }
        }
        Some(n)
    }

    pub fn skip_proplist(&mut self) -> Option<()> {
        self.tag(b'P')?;
        loop {
            match self.string()? {
                None => return Some(()),
                Some(_) => {
                    let _length = self.u32()?;
                    self.arbitrary()?;
                }
            }
        }
    }

    pub fn eof(&self) -> bool {
        self.p == self.b.len()
    }
}

// ---------------------------------------------------------------------------
// pstream framing
// ---------------------------------------------------------------------------

pub fn header(length: usize, channel: u32, offset: u64, flags: u32) -> [u8; 20] {
    let mut h = [0u8; 20];
    h[0..4].copy_from_slice(&(length as u32).to_be_bytes());
    h[4..8].copy_from_slice(&channel.to_be_bytes());
    h[8..12].copy_from_slice(&((offset >> 32) as u32).to_be_bytes());
    h[12..16].copy_from_slice(&(offset as u32).to_be_bytes());
    h[16..20].copy_from_slice(&flags.to_be_bytes());
    h
}

/// Write one packet.  A stalled peer is bounded by a 2 s POLLOUT wait; the
/// caller closes the connection when this returns false.
pub fn send_packet(fd: usize, payload: &[u8]) -> bool {
    let h = header(payload.len(), INVALID_INDEX, 0, 0);
    if !write_bounded(fd, &h) {
        return false;
    }
    write_bounded(fd, payload)
}

/// Send one in-band PCM memblock on a stream channel.  The server uses this
/// for record streams; playback memblocks travel client -> server instead.
pub fn send_memblock(fd: usize, channel: u32, offset: u64, payload: &[u8]) -> bool {
    let h = header(payload.len(), channel, offset, 0);
    if !write_bounded(fd, &h) {
        return false;
    }
    write_bounded(fd, payload)
}

/// Non-blocking record memblock send.  The server's single event loop must
/// never block on a slow recorder while it is also feeding playback DMA.
/// Returns 1 when the whole packet was written, 0 when the socket has no room
/// (the caller drops this fragment), and -1 when the protocol stream cannot
/// be resynchronised (a partial packet was written).
pub fn send_memblock_try(fd: usize, channel: u32, offset: u64, payload: &[u8]) -> i32 {
    let h = header(payload.len(), channel, offset, 0);
    let mut packet = Vec::with_capacity(20 + payload.len());
    packet.extend_from_slice(&h);
    packet.extend_from_slice(payload);
    let mut p = [PollFd::new(fd as i32, POLLOUT)];
    if poll(&mut p, 0) <= 0 {
        return 0;
    }
    let n = write(fd, &packet);
    if n == packet.len() as isize {
        1
    } else if n < 0 {
        0
    } else {
        -1
    }
}

fn write_bounded(fd: usize, mut data: &[u8]) -> bool {
    let mut waited = 0u32;
    while !data.is_empty() {
        let n = write(fd, data);
        if n > 0 {
            let n = n as usize;
            data = &data[n..];
            waited = 0;
            continue;
        }
        if n == -4 {
            continue; // EINTR
        }
        // EAGAIN or a short/blocked socket: wait for room, bounded.
        if waited >= 2000 {
            return false;
        }
        let mut p = [PollFd::new(fd as i32, POLLOUT)];
        let r = poll(&mut p, 20);
        if r < 0 && r != -4 {
            return false;
        }
        waited += 20;
    }
    true
}
