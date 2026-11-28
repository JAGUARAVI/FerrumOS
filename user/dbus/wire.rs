//! D-Bus wire format for FerrumOS native D-Bus M1.
//!
//! Little-endian messages only: fixed 16-byte header (`l`, type, flags,
//! version 1, body length, serial, header-field array length), an
//! 8-byte-aligned array of `(BYTE, VARIANT)` header fields, then the body.
//!
//! This module is deliberately strict and panic-free on hostile input.  It
//! supports the basic types (`ybnqiuxtd`), `s`, `o`, `g`, `h`, `v`, arrays
//! and structs/dict entries.  It is not a general libdbus implementation.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

pub const MAX_MESSAGE: usize = 256 * 1024;
pub const MAX_BODY: usize = MAX_MESSAGE - 16 - 8 * 1024;
pub const MAX_HEADER_FIELDS: usize = 8 * 1024;
pub const MAX_SIGNATURE: usize = 255;
pub const MAX_DEPTH: usize = 32;
pub const MAX_ARRAY_ELEMS: usize = 64 * 1024;
pub const MAX_FDS: usize = 16;

pub const TYPE_CALL: u8 = 1;
pub const TYPE_RETURN: u8 = 2;
pub const TYPE_ERROR: u8 = 3;
pub const TYPE_SIGNAL: u8 = 4;

pub const FLAG_NO_REPLY: u8 = 0x1;
pub const FLAG_NO_AUTO_START: u8 = 0x2;
pub const FLAG_ALLOW_INTERACTIVE: u8 = 0x4;
pub const FLAG_MASK: u8 = FLAG_NO_REPLY | FLAG_NO_AUTO_START | FLAG_ALLOW_INTERACTIVE;

pub const FIELD_PATH: u8 = 1;
pub const FIELD_INTERFACE: u8 = 2;
pub const FIELD_MEMBER: u8 = 3;
pub const FIELD_ERROR_NAME: u8 = 4;
pub const FIELD_REPLY_SERIAL: u8 = 5;
pub const FIELD_DESTINATION: u8 = 6;
pub const FIELD_SENDER: u8 = 7;
pub const FIELD_SIGNATURE: u8 = 8;
pub const FIELD_UNIX_FDS: u8 = 9;

#[derive(Clone, Copy, Debug)]
pub struct WireError {
    pub text: &'static str,
}

impl WireError {
    pub const fn new(text: &'static str) -> Self {
        WireError { text }
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text)
    }
}

pub type WResult<T> = Result<T, WireError>;

pub fn err<T>(text: &'static str) -> WResult<T> {
    Err(WireError::new(text))
}

fn align_up(v: usize, a: usize) -> usize {
    if a <= 1 {
        v
    } else {
        (v + a - 1) & !(a - 1)
    }
}

#[derive(Clone)]
pub enum Value {
    Byte(u8),
    Bool(bool),
    I16(i16),
    U16(u16),
    I32(i32),
    U32(u32),
    I64(i64),
    U64(u64),
    F64(f64),
    String(String),
    ObjectPath(String),
    Signature(String),
    UnixFd(i32),
    Array(Vec<Value>),
    Struct(Vec<Value>),
    Variant(String, Box<Value>),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) | Value::ObjectPath(s) | Value::Signature(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_u32(&self) -> Option<u32> {
        match self {
            Value::U32(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_i32(&self) -> Option<i32> {
        match self {
            Value::I32(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::U64(v) => Some(*v),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(v) => Some(v),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub enum SigType {
    Byte,
    Bool,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    F64,
    String,
    ObjectPath,
    Signature,
    UnixFd,
    Variant,
    Array(Box<SigType>),
    Struct(Vec<SigType>),
}

impl SigType {
    pub fn alignment(&self) -> usize {
        match self {
            SigType::Byte => 1,
            SigType::Bool | SigType::I32 | SigType::U32 | SigType::UnixFd => 4,
            SigType::I16 | SigType::U16 => 2,
            SigType::I64 | SigType::U64 | SigType::F64 => 8,
            SigType::String | SigType::ObjectPath => 4,
            SigType::Signature => 1,
            SigType::Variant => 1,
            SigType::Array(_) => 4,
            SigType::Struct(_) => 8,
        }
    }
}

fn parse_one(s: &[u8], pos: &mut usize, depth: usize, in_array: bool) -> WResult<SigType> {
    if depth > MAX_DEPTH {
        return err("signature nesting too deep");
    }
    if *pos >= s.len() {
        return err("truncated signature");
    }
    let c = s[*pos];
    *pos += 1;
    let t = match c {
        b'y' => SigType::Byte,
        b'b' => SigType::Bool,
        b'n' => SigType::I16,
        b'q' => SigType::U16,
        b'i' => SigType::I32,
        b'u' => SigType::U32,
        b'x' => SigType::I64,
        b't' => SigType::U64,
        b'd' => SigType::F64,
        b's' => SigType::String,
        b'o' => SigType::ObjectPath,
        b'g' => SigType::Signature,
        b'h' => SigType::UnixFd,
        b'v' => SigType::Variant,
        b'a' => {
            let elem = parse_one(s, pos, depth + 1, true)?;
            SigType::Array(Box::new(elem))
        }
        b'(' => {
            let mut fields = Vec::new();
            loop {
                if *pos >= s.len() {
                    return err("unterminated struct signature");
                }
                if s[*pos] == b')' {
                    *pos += 1;
                    break;
                }
                fields.push(parse_one(s, pos, depth + 1, false)?);
                if fields.len() > 64 {
                    return err("struct too long");
                }
            }
            if fields.is_empty() {
                return err("empty struct signature");
            }
            SigType::Struct(fields)
        }
        b'{' => {
            if !in_array {
                return err("dict entry outside array");
            }
            let key = parse_one(s, pos, depth + 1, false)?;
            if !matches!(
                key,
                SigType::Byte
                    | SigType::Bool
                    | SigType::I16
                    | SigType::U16
                    | SigType::I32
                    | SigType::U32
                    | SigType::I64
                    | SigType::U64
                    | SigType::F64
                    | SigType::String
                    | SigType::ObjectPath
                    | SigType::Signature
                    | SigType::UnixFd
            ) {
                return err("dict key is not basic");
            }
            let val = parse_one(s, pos, depth + 1, false)?;
            if *pos >= s.len() || s[*pos] != b'}' {
                return err("dict entry missing }");
            }
            *pos += 1;
            SigType::Struct(vec![key, val])
        }
        _ => return err("unknown signature type code"),
    };
    Ok(t)
}

pub fn parse_signature(sig: &str) -> WResult<Vec<SigType>> {
    let bytes = sig.as_bytes();
    if bytes.len() > MAX_SIGNATURE {
        return err("signature too long");
    }
    let mut pos = 0usize;
    let mut out = Vec::new();
    while pos < bytes.len() {
        out.push(parse_one(bytes, &mut pos, 0, false)?);
        if out.len() > 64 {
            return err("signature too long");
        }
    }
    Ok(out)
}

#[allow(dead_code)]
pub fn count_fds(types: &[SigType]) -> usize {
    let mut n = 0usize;
    for t in types {
        n += count_fds_one(t);
    }
    n
}

fn count_fds_one(t: &SigType) -> usize {
    match t {
        SigType::UnixFd => 1,
        SigType::Array(e) => count_fds_one(e),
        SigType::Struct(v) => {
            let mut n = 0;
            for f in v {
                n += count_fds_one(f);
            }
            n
        }
        _ => 0,
    }
}

fn check_string(s: &str, object_path: bool) -> WResult<()> {
    if s.as_bytes().contains(&0) {
        return err("NUL in string");
    }
    if object_path {
        if s.is_empty() || !s.starts_with('/') {
            return err("invalid object path");
        }
        if s.len() > 1 && s.ends_with('/') {
            return err("invalid object path");
        }
        let bytes = s.as_bytes();
        for i in 0..bytes.len() {
            let b = bytes[i];
            let ok = (b'a'..=b'z').contains(&b)
                || (b'A'..=b'Z').contains(&b)
                || (b'0'..=b'9').contains(&b)
                || b == b'_'
                || b == b'/';
            if !ok {
                return err("invalid object path character");
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                return err("empty object path element");
            }
        }
    }
    Ok(())
}

struct W {
    buf: Vec<u8>,
}

impl W {
    fn new() -> Self {
        W { buf: Vec::new() }
    }
    fn align(&mut self, a: usize) {
        let n = align_up(self.buf.len(), a);
        while self.buf.len() < n {
            self.buf.push(0);
        }
    }
    fn byte(&mut self, b: u8) {
        self.buf.push(b);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn str_value(&mut self, s: &str) -> WResult<()> {
        if s.len() > u32::MAX as usize {
            return err("string too long");
        }
        self.u32(s.len() as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.byte(0);
        Ok(())
    }
    fn sig_value(&mut self, s: &str) -> WResult<()> {
        let _ = parse_signature(s)?;
        if s.len() > MAX_SIGNATURE {
            return err("signature too long");
        }
        self.byte(s.len() as u8);
        self.buf.extend_from_slice(s.as_bytes());
        self.byte(0);
        Ok(())
    }
}

fn encode_one(t: &SigType, v: &Value, w: &mut W, fds: &mut Vec<i32>, depth: usize) -> WResult<()> {
    if depth > MAX_DEPTH {
        return err("value nesting too deep");
    }
    match t {
        SigType::Byte => match v {
            Value::Byte(x) => {
                w.byte(*x);
                Ok(())
            }
            _ => err("type mismatch byte"),
        },
        SigType::Bool => match v {
            Value::Bool(x) => {
                w.align(4);
                w.u32(if *x { 1 } else { 0 });
                Ok(())
            }
            _ => err("type mismatch bool"),
        },
        SigType::I16 => match v {
            Value::I16(x) => {
                w.align(2);
                w.u16(*x as u16);
                Ok(())
            }
            _ => err("type mismatch i16"),
        },
        SigType::U16 => match v {
            Value::U16(x) => {
                w.align(2);
                w.u16(*x);
                Ok(())
            }
            _ => err("type mismatch u16"),
        },
        SigType::I32 => match v {
            Value::I32(x) => {
                w.align(4);
                w.u32(*x as u32);
                Ok(())
            }
            _ => err("type mismatch i32"),
        },
        SigType::U32 => match v {
            Value::U32(x) => {
                w.align(4);
                w.u32(*x);
                Ok(())
            }
            _ => err("type mismatch u32"),
        },
        SigType::I64 => match v {
            Value::I64(x) => {
                w.align(8);
                w.u64(*x as u64);
                Ok(())
            }
            _ => err("type mismatch i64"),
        },
        SigType::U64 => match v {
            Value::U64(x) => {
                w.align(8);
                w.u64(*x);
                Ok(())
            }
            _ => err("type mismatch u64"),
        },
        SigType::F64 => match v {
            Value::F64(x) => {
                w.align(8);
                w.u64(x.to_bits());
                Ok(())
            }
            _ => err("type mismatch f64"),
        },
        SigType::String | SigType::ObjectPath => match v {
            Value::String(s) | Value::ObjectPath(s) => {
                check_string(s, matches!(t, SigType::ObjectPath))?;
                w.align(4);
                w.str_value(s)
            }
            _ => err("type mismatch string"),
        },
        SigType::Signature => match v {
            Value::Signature(s) => w.sig_value(s),
            _ => err("type mismatch signature"),
        },
        SigType::UnixFd => match v {
            Value::UnixFd(fd) => {
                w.align(4);
                if fds.len() >= MAX_FDS {
                    return err("too many fds");
                }
                w.u32(fds.len() as u32);
                fds.push(*fd);
                Ok(())
            }
            _ => err("type mismatch unix fd"),
        },
        SigType::Variant => match v {
            Value::Variant(sig, inner) => {
                let types = parse_signature(sig)?;
                if types.len() != 1 {
                    return err("variant signature must be one type");
                }
                w.sig_value(sig)?;
                encode_one(&types[0], inner, w, fds, depth + 1)
            }
            _ => err("type mismatch variant"),
        },
        SigType::Array(elem) => match v {
            Value::Array(items) => {
                if items.len() > MAX_ARRAY_ELEMS {
                    return err("array too long");
                }
                w.align(4);
                let len_pos = w.buf.len();
                w.u32(0);
                w.align(elem.alignment());
                let start = w.buf.len();
                for item in items {
                    encode_one(elem, item, w, fds, depth + 1)?;
                    if w.buf.len() > MAX_BODY {
                        return err("body too long");
                    }
                }
                let len = w.buf.len() - start;
                if len > (MAX_BODY as u32) as usize {
                    return err("array too long");
                }
                w.buf[len_pos..len_pos + 4].copy_from_slice(&(len as u32).to_le_bytes());
                Ok(())
            }
            _ => err("type mismatch array"),
        },
        SigType::Struct(fields) => match v {
            Value::Struct(items) => {
                if items.len() != fields.len() {
                    return err("struct arity mismatch");
                }
                w.align(8);
                for (ft, fv) in fields.iter().zip(items.iter()) {
                    encode_one(ft, fv, w, fds, depth + 1)?;
                }
                Ok(())
            }
            _ => err("type mismatch struct"),
        },
    }
}

/// Marshal a signature plus values.  Returns `(body, fds)`.
pub fn marshal(sig: &str, values: &[Value]) -> WResult<(Vec<u8>, Vec<i32>)> {
    let types = parse_signature(sig)?;
    if types.len() != values.len() {
        return err("argument count does not match signature");
    }
    let mut w = W::new();
    let mut fds = Vec::new();
    for (t, v) in types.iter().zip(values.iter()) {
        encode_one(t, v, &mut w, &mut fds, 0)?;
    }
    // The body length is the exact marshalled length.  D-Bus does not pad the
    // body: the host dbus-daemon's Hello reply carries a 9-byte "s" body, and
    // libdbus rejects a body that is longer than the signature describes.
    if w.buf.len() > MAX_BODY {
        return err("body too long");
    }
    Ok((w.buf, fds))
}

struct R<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> R<'a> {
    fn align(&mut self, a: usize) -> WResult<()> {
        let n = align_up(self.pos, a);
        if n > self.b.len() {
            return err("alignment past body");
        }
        self.pos = n;
        Ok(())
    }
    fn take(&mut self, n: usize) -> WResult<&'a [u8]> {
        if n > self.b.len() - self.pos {
            return err("truncated value");
        }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn u8(&mut self) -> WResult<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> WResult<u16> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> WResult<u32> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn u64(&mut self) -> WResult<u64> {
        let s = self.take(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
    fn string(&mut self) -> WResult<String> {
        let n = self.u32()? as usize;
        if n > MAX_BODY {
            return err("string too long");
        }
        let bytes = self.take(n)?;
        let nul = self.u8()?;
        if nul != 0 {
            return err("string missing NUL");
        }
        let s = core::str::from_utf8(bytes).map_err(|_| WireError::new("invalid UTF-8"))?;
        if s.as_bytes().contains(&0) {
            return err("NUL in string");
        }
        Ok(s.to_string())
    }
    fn sig(&mut self) -> WResult<String> {
        let n = self.u8()? as usize;
        if n > MAX_SIGNATURE {
            return err("signature too long");
        }
        let bytes = self.take(n)?;
        if self.u8()? != 0 {
            return err("signature missing NUL");
        }
        let s = core::str::from_utf8(bytes).map_err(|_| WireError::new("invalid signature UTF-8"))?;
        let _ = parse_signature(s)?;
        Ok(s.to_string())
    }
}

fn decode_one(
    t: &SigType,
    r: &mut R<'_>,
    fds: Option<&[i32]>,
    depth: usize,
) -> WResult<Value> {
    if depth > MAX_DEPTH {
        return err("value nesting too deep");
    }
    match t {
        SigType::Byte => Ok(Value::Byte(r.u8()?)),
        SigType::Bool => {
            r.align(4)?;
            let v = r.u32()?;
            if v > 1 {
                return err("boolean is not 0/1");
            }
            Ok(Value::Bool(v == 1))
        }
        SigType::I16 => {
            r.align(2)?;
            Ok(Value::I16(r.u16()? as i16))
        }
        SigType::U16 => {
            r.align(2)?;
            Ok(Value::U16(r.u16()?))
        }
        SigType::I32 => {
            r.align(4)?;
            Ok(Value::I32(r.u32()? as i32))
        }
        SigType::U32 => {
            r.align(4)?;
            Ok(Value::U32(r.u32()?))
        }
        SigType::I64 => {
            r.align(8)?;
            Ok(Value::I64(r.u64()? as i64))
        }
        SigType::U64 => {
            r.align(8)?;
            Ok(Value::U64(r.u64()?))
        }
        SigType::F64 => {
            r.align(8)?;
            Ok(Value::F64(f64::from_bits(r.u64()?)))
        }
        SigType::String => {
            r.align(4)?;
            Ok(Value::String(r.string()?))
        }
        SigType::ObjectPath => {
            r.align(4)?;
            let s = r.string()?;
            check_string(&s, true)?;
            Ok(Value::ObjectPath(s))
        }
        SigType::Signature => Ok(Value::Signature(r.sig()?)),
        SigType::UnixFd => {
            r.align(4)?;
            let idx = r.u32()? as usize;
            match fds {
                Some(list) => {
                    let fd = list.get(idx).copied().ok_or(WireError::new("fd index out of range"))?;
                    Ok(Value::UnixFd(fd))
                }
                None => Ok(Value::UnixFd(idx as i32)),
            }
        }
        SigType::Variant => {
            let sig = r.sig()?;
            let types = parse_signature(&sig)?;
            if types.len() != 1 {
                return err("variant signature must be one type");
            }
            let v = decode_one(&types[0], r, fds, depth + 1)?;
            Ok(Value::Variant(sig, Box::new(v)))
        }
        SigType::Array(elem) => {
            r.align(4)?;
            let len = r.u32()? as usize;
            if len > MAX_BODY {
                return err("array too long");
            }
            r.align(elem.alignment())?;
            let start = r.pos;
            let end = start.checked_add(len).ok_or(WireError::new("array overflow"))?;
            if end > r.b.len() {
                return err("array past body");
            }
            let mut items = Vec::new();
            while r.pos < end {
                items.push(decode_one(elem, r, fds, depth + 1)?);
                if items.len() > MAX_ARRAY_ELEMS {
                    return err("array too long");
                }
                if r.pos > end {
                    return err("array element past end");
                }
            }
            if r.pos != end {
                return err("array length mismatch");
            }
            Ok(Value::Array(items))
        }
        SigType::Struct(fields) => {
            r.align(8)?;
            let mut items = Vec::new();
            for f in fields {
                items.push(decode_one(f, r, fds, depth + 1)?);
            }
            Ok(Value::Struct(items))
        }
    }
}

pub fn unmarshal(sig: &str, body: &[u8], fds: &[i32]) -> WResult<Vec<Value>> {
    unmarshal_impl(sig, body, Some(fds))
}

/// Validate a body and return the number of UNIX_FD values it contains.
pub fn validate_body(sig: &str, body: &[u8]) -> WResult<usize> {
    let vals = unmarshal_impl(sig, body, None)?;
    let mut n = 0usize;
    for v in &vals {
        n += count_value_fds(v);
    }
    Ok(n)
}

fn count_value_fds(v: &Value) -> usize {
    match v {
        Value::UnixFd(_) => 1,
        Value::Array(a) => a.iter().map(count_value_fds).sum(),
        Value::Struct(a) => a.iter().map(count_value_fds).sum(),
        Value::Variant(_, inner) => count_value_fds(inner),
        _ => 0,
    }
}

fn unmarshal_impl(sig: &str, body: &[u8], fds: Option<&[i32]>) -> WResult<Vec<Value>> {
    let types = parse_signature(sig)?;
    let mut r = R { b: body, pos: 0 };
    let mut out = Vec::new();
    for t in &types {
        out.push(decode_one(t, &mut r, fds, 0)?);
    }
    let rest = body.len().saturating_sub(r.pos);
    if rest > 7 {
        return err("trailing bytes in body");
    }
    while r.pos < body.len() {
        if body[r.pos] != 0 {
            return err("non-zero body padding");
        }
        r.pos += 1;
    }
    Ok(out)
}

/// Parsed D-Bus message.  Dropping it closes any attached descriptors.
pub struct Message {
    pub kind: u8,
    pub flags: u8,
    pub serial: u32,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub reply_serial: Option<u32>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub signature: String,
    pub body: Vec<u8>,
    pub fds: Vec<i32>,
    pub fd_count: usize,
}

impl Message {
    pub fn values(&self) -> WResult<Vec<Value>> {
        unmarshal(&self.signature, &self.body, &self.fds)
    }
    pub fn take_fds(&mut self) -> Vec<i32> {
        core::mem::take(&mut self.fds)
    }
    pub fn wants_reply(&self) -> bool {
        self.kind == TYPE_CALL && self.flags & FLAG_NO_REPLY == 0
    }
    #[allow(dead_code)]
    pub fn is_bus(&self, name: &str) -> bool {
        self.destination.as_deref() == Some(name)
    }
}

impl Drop for Message {
    fn drop(&mut self) {
        for fd in self.fds.drain(..) {
            if fd >= 0 {
                let _ = crate::close(fd as usize);
            }
        }
    }
}

struct FieldWriter {
    w: W,
}

impl FieldWriter {
    fn new() -> Self {
        FieldWriter { w: W::new() }
    }
    fn field_start(&mut self) {
        self.w.align(8);
        let at = self.w.buf.len();
        // Entries begin at absolute message offset 16.
        debug_assert_eq!(at % 8, 0);
    }
    fn str_field(&mut self, code: u8, sig: &str, val: &str) -> WResult<()> {
        self.field_start();
        self.w.byte(code);
        self.w.sig_value(sig)?;
        self.w.align(4);
        self.w.str_value(val)
    }
    fn u32_field(&mut self, code: u8, val: u32) -> WResult<()> {
        self.field_start();
        self.w.byte(code);
        self.w.sig_value("u")?;
        self.w.align(4);
        self.w.u32(val);
        Ok(())
    }
    fn signature_field(&mut self, sig: &str) -> WResult<()> {
        self.field_start();
        self.w.byte(FIELD_SIGNATURE);
        self.w.sig_value("g")?;
        self.w.sig_value(sig)
    }
}

pub struct Build<'a> {
    pub kind: u8,
    pub flags: u8,
    pub serial: u32,
    pub path: Option<&'a str>,
    pub interface: Option<&'a str>,
    pub member: Option<&'a str>,
    pub error_name: Option<&'a str>,
    pub reply_serial: Option<u32>,
    pub destination: Option<&'a str>,
    pub sender: Option<&'a str>,
    pub signature: &'a str,
    pub body: &'a [u8],
    /// Number of descriptors attached with SCM_RIGHTS (may include `h`
    /// inside variants, which a static signature walk cannot count).
    pub fd_count: usize,
}

pub fn build(m: &Build<'_>) -> WResult<Vec<u8>> {
    if m.serial == 0 {
        return err("serial must be non-zero");
    }
    if m.flags & !FLAG_MASK != 0 {
        return err("unknown message flags");
    }
    if m.body.len() > MAX_BODY {
        return err("body too long");
    }
    check_string(m.signature, false)?;
    let _types = parse_signature(m.signature)?;
    let fd_count = m.fd_count;
    if fd_count > MAX_FDS {
        return err("too many UNIX_FD arguments");
    }

    let mut fw = FieldWriter::new();
    if let Some(v) = m.path {
        fw.str_field(FIELD_PATH, "o", v)?;
    }
    if let Some(v) = m.interface {
        fw.str_field(FIELD_INTERFACE, "s", v)?;
    }
    if let Some(v) = m.member {
        fw.str_field(FIELD_MEMBER, "s", v)?;
    }
    if let Some(v) = m.error_name {
        fw.str_field(FIELD_ERROR_NAME, "s", v)?;
    }
    if let Some(v) = m.reply_serial {
        if v == 0 {
            return err("reply serial must be non-zero");
        }
        fw.u32_field(FIELD_REPLY_SERIAL, v)?;
    }
    if let Some(v) = m.destination {
        fw.str_field(FIELD_DESTINATION, "s", v)?;
    }
    if let Some(v) = m.sender {
        fw.str_field(FIELD_SENDER, "s", v)?;
    }
    if !m.signature.is_empty() {
        fw.signature_field(m.signature)?;
    }
    if fd_count > 0 {
        fw.u32_field(FIELD_UNIX_FDS, fd_count as u32)?;
    }
    let fields = fw.w.buf;
    if fields.len() > MAX_HEADER_FIELDS {
        return err("header too large");
    }
    let body_off = align_up(16 + fields.len(), 8);
    if body_off + m.body.len() > MAX_MESSAGE {
        return err("message too large");
    }
    let mut out = Vec::with_capacity(body_off + m.body.len());
    out.push(b'l');
    out.push(m.kind);
    out.push(m.flags);
    out.push(1);
    out.extend_from_slice(&(m.body.len() as u32).to_le_bytes());
    out.extend_from_slice(&m.serial.to_le_bytes());
    out.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    out.extend_from_slice(&fields);
    while out.len() < body_off {
        out.push(0);
    }
    out.extend_from_slice(m.body);
    Ok(out)
}

/// Parse one message from `buf`.  `Ok(None)` means the full message has not
/// arrived yet.  A complete but malformed message is an error.
pub fn parse(buf: &[u8]) -> WResult<Option<(Message, usize)>> {
    if buf.len() < 16 {
        return Ok(None);
    }
    if buf[0] != b'l' {
        return err("only little-endian messages are supported");
    }
    let kind = buf[1];
    let flags = buf[2];
    let version = buf[3];
    let body_len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
    let serial = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let fields_len = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]) as usize;
    if version != 1 {
        return err("unsupported protocol version");
    }
    if !matches!(kind, TYPE_CALL | TYPE_RETURN | TYPE_ERROR | TYPE_SIGNAL) {
        return err("unknown message type");
    }
    if flags & !FLAG_MASK != 0 {
        return err("unknown message flags");
    }
    if serial == 0 {
        return err("zero serial");
    }
    if body_len > MAX_BODY {
        return err("body too long");
    }
    if fields_len > MAX_HEADER_FIELDS {
        return err("header fields too long");
    }
    let body_off = match (16 + fields_len).checked_add(7) {
        Some(v) => (v / 8) * 8,
        None => return err("header overflow"),
    };
    let total = match body_off.checked_add(body_len) {
        Some(v) => v,
        None => return err("message length overflow"),
    };
    if total > MAX_MESSAGE {
        return err("message too large");
    }
    if buf.len() < total {
        return Ok(None);
    }
    let fields_end = 16 + fields_len;
    let mut r = R {
        b: &buf[..fields_end],
        pos: 16,
    };
    let mut path = None;
    let mut interface = None;
    let mut member = None;
    let mut error_name = None;
    let mut reply_serial = None;
    let mut destination = None;
    let mut sender = None;
    let mut signature = String::new();
    let mut signature_seen = false;
    let mut unix_fds: Option<u32> = None;
    while r.pos < fields_end {
        r.align(8)?;
        if r.pos >= fields_end {
            break;
        }
        let code = r.u8()?;
        let fsig = r.sig()?;
        if fsig.len() != 1 {
            return err("header variant signature must be one type");
        }
        let ftype = fsig.as_bytes()[0];
        let dup = match code {
            FIELD_PATH => path.is_some(),
            FIELD_INTERFACE => interface.is_some(),
            FIELD_MEMBER => member.is_some(),
            FIELD_ERROR_NAME => error_name.is_some(),
            FIELD_REPLY_SERIAL => reply_serial.is_some(),
            FIELD_DESTINATION => destination.is_some(),
            FIELD_SENDER => sender.is_some(),
            FIELD_SIGNATURE => signature_seen,
            FIELD_UNIX_FDS => unix_fds.is_some(),
            _ => return err("unknown header field code"),
        };
        if dup {
            return err("duplicate header field");
        }
        match code {
            FIELD_PATH => {
                if ftype != b'o' {
                    return err("path field type");
                }
                r.align(4)?;
                let s = r.string()?;
                check_string(&s, true)?;
                path = Some(s);
            }
            FIELD_INTERFACE => {
                if ftype != b's' {
                    return err("interface field type");
                }
                r.align(4)?;
                interface = Some(r.string()?);
            }
            FIELD_MEMBER => {
                if ftype != b's' {
                    return err("member field type");
                }
                r.align(4)?;
                member = Some(r.string()?);
            }
            FIELD_ERROR_NAME => {
                if ftype != b's' {
                    return err("error name field type");
                }
                r.align(4)?;
                error_name = Some(r.string()?);
            }
            FIELD_REPLY_SERIAL => {
                if ftype != b'u' {
                    return err("reply serial field type");
                }
                r.align(4)?;
                let v = r.u32()?;
                if v == 0 {
                    return err("zero reply serial");
                }
                reply_serial = Some(v);
            }
            FIELD_DESTINATION => {
                if ftype != b's' {
                    return err("destination field type");
                }
                r.align(4)?;
                destination = Some(r.string()?);
            }
            FIELD_SENDER => {
                if ftype != b's' {
                    return err("sender field type");
                }
                r.align(4)?;
                sender = Some(r.string()?);
            }
            FIELD_SIGNATURE => {
                if ftype != b'g' {
                    return err("signature field type");
                }
                let s = r.sig()?;
                let _ = parse_signature(&s)?;
                signature_seen = true;
                signature = s;
            }
            FIELD_UNIX_FDS => {
                if ftype != b'u' {
                    return err("unix fds field type");
                }
                r.align(4)?;
                unix_fds = Some(r.u32()?);
            }
            _ => unreachable!(),
        }
        if r.pos > fields_end {
            return err("header field past end");
        }
    }
    if r.pos != fields_end {
        return err("header field array length mismatch");
    }
    let mut p = fields_end;
    while p < body_off {
        if buf[p] != 0 {
            return err("non-zero header padding");
        }
        p += 1;
    }
    let body = buf[body_off..total].to_vec();
    let fd_count = validate_body(&signature, &body)?;
    let declared = unix_fds.unwrap_or(0) as usize;
    if declared != fd_count {
        return err("UNIX_FDS header does not match body");
    }
    let msg = Message {
        kind,
        flags,
        serial,
        path,
        interface,
        member,
        error_name,
        reply_serial,
        destination,
        sender,
        signature,
        body,
        fds: Vec::new(),
        fd_count,
    };
    match kind {
        TYPE_CALL => {
            if msg.path.is_none() || msg.member.is_none() {
                return err("method call missing path/member");
            }
            if msg.destination.is_none() {
                return err("method call missing destination");
            }
            if msg.reply_serial.is_some() || msg.error_name.is_some() {
                return err("method call has reply fields");
            }
        }
        TYPE_RETURN => {
            if msg.reply_serial.is_none() {
                return err("method return missing reply serial");
            }
            if msg.member.is_some() || msg.path.is_some() || msg.error_name.is_some() {
                return err("method return has call fields");
            }
        }
        TYPE_ERROR => {
            if msg.reply_serial.is_none() || msg.error_name.is_none() {
                return err("error missing reply serial/name");
            }
            if msg.member.is_some() || msg.path.is_some() {
                return err("error has call fields");
            }
        }
        TYPE_SIGNAL => {
            if msg.path.is_none() || msg.interface.is_none() || msg.member.is_none() {
                return err("signal missing path/interface/member");
            }
            if msg.reply_serial.is_some() || msg.error_name.is_some() {
                return err("signal has reply fields");
            }
        }
        _ => unreachable!(),
    }
    Ok(Some((msg, total)))
}

/// Human-readable rendering used by the CLI and selftest logs.
pub fn render_value(v: &Value) -> String {
    match v {
        Value::Byte(x) => format!("y {}", x),
        Value::Bool(x) => format!("b {}", if *x { "true" } else { "false" }),
        Value::I16(x) => format!("n {}", x),
        Value::U16(x) => format!("q {}", x),
        Value::I32(x) => format!("i {}", x),
        Value::U32(x) => format!("u {}", x),
        Value::I64(x) => format!("x {}", x),
        Value::U64(x) => format!("t {}", x),
        Value::F64(x) => format!("d {}", x),
        Value::String(s) => format!("s {:?}", s),
        Value::ObjectPath(s) => format!("o {:?}", s),
        Value::Signature(s) => format!("g {:?}", s),
        Value::UnixFd(fd) => format!("h {}", fd),
        Value::Array(items) => {
            let mut s = String::from("a[");
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    s.push_str(", ");
                }
                s.push_str(&render_value(it));
            }
            s.push(']');
            s
        }
        Value::Struct(items) => {
            let mut s = String::from("(");
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    s.push_str(", ");
                }
                s.push_str(&render_value(it));
            }
            s.push(')');
            s
        }
        Value::Variant(sig, inner) => format!("v<{}>{}", sig, render_value(inner)),
    }
}

pub fn value_signature(v: &Value) -> String {
    match v {
        Value::Byte(_) => "y".to_string(),
        Value::Bool(_) => "b".to_string(),
        Value::I16(_) => "n".to_string(),
        Value::U16(_) => "q".to_string(),
        Value::I32(_) => "i".to_string(),
        Value::U32(_) => "u".to_string(),
        Value::I64(_) => "x".to_string(),
        Value::U64(_) => "t".to_string(),
        Value::F64(_) => "d".to_string(),
        Value::String(_) => "s".to_string(),
        Value::ObjectPath(_) => "o".to_string(),
        Value::Signature(_) => "g".to_string(),
        Value::UnixFd(_) => "h".to_string(),
        Value::Variant(_, _) => "v".to_string(),
        Value::Array(items) => match items.first() {
            Some(it) => format!("a{}", value_signature(it)),
            None => "a?".to_string(),
        },
        Value::Struct(items) => {
            let mut s = String::from("(");
            for it in items {
                s.push_str(&value_signature(it));
            }
            s.push(')');
            s
        }
    }
}

/// SCM_RIGHTS control buffer size for up to `MAX_FDS` descriptors.
pub fn control_len(nfds: usize) -> usize {
    16 + 4 * nfds
}

#[allow(dead_code)]
pub fn empty_fds() -> Vec<i32> {
    vec![]
}
