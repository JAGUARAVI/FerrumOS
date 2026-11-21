// A compact ES5-subset JavaScript interpreter for the FerrumOS browser.
//
// This is deliberately *not* a full JavaScript engine.  It is a small
// recursive-descent interpreter with fixed, zero-allocation arenas:
//
//   * literals: numbers, strings, true/false, null/undefined
//   * var/let/const, assignment (+= -= *= /= %=), ++/--
//   * arithmetic, comparison, logical and ternary operators
//   * string concatenation
//   * if/else, while, for (with break/continue), blocks
//   * function declarations, calls, parameters and return
//   * arrays with indexing and .length
//   * document.write()/writeln(), document.title, document.getElementById()
//   * element.textContent / element.innerHTML setters
//
// Missing on purpose (see README/docs): closures, prototypes, object
// literals, events, timers, exceptions, regular expressions, external
// scripts, DOM traversal beyond getElementById, and a real event loop.
//
// The browser calls run() once per page *after* the HTML tree is parsed, so
// getElementById can see the document.  document.write() output is collected
// per <script> block and spliced into the HTML buffer after the block's
// </script> tag; the page is then parsed again so the injected markup flows
// through the normal CSS/layout path.

use crate::html::{self, Node, NONE};
use crate::util::Buf;

const MAX_VARS: usize = 192;
const GLOBAL_VARS: usize = 64;
const MAX_FUNCS: usize = 24;
const MAX_ARRAYS: usize = 12;
const ARRAY_SLOTS: usize = 32;
const MAX_SCRIPTS: usize = 12;
const MAX_MUTS: usize = 24;
const MAX_DEPTH: usize = 8;
const MAX_STR: usize = 48 * 1024;
const MAX_OUT: usize = 64 * 1024;
const MAX_TITLE: usize = 192;
const NAME_CAP: usize = 24;
const MAX_STEPS: u32 = 400_000;
const MAX_ARGS: usize = 6;
const MAX_PARAMS: usize = 4;

// Error codes reported on the serial diagnostic line.
const E_SYNTAX: u8 = 1;
const E_NAME: u8 = 2;
const E_DEPTH: u8 = 3;
const E_STEPS: u8 = 4;
const E_ARRAY: u8 = 5;
const E_CALL: u8 = 7;

#[derive(Clone, Copy)]
enum Value {
    Undef,
    Null,
    Bool(bool),
    Num(f64),
    Str(Str),
    Arr(u8),
    Elem(Str),
    ElemProp(Str, u8), // id, 1=textContent 2=innerHTML
    AIndex(u8, i32),   // lazy array reference so arr[i] = v can work
    DocTitle,
}

#[derive(Clone, Copy)]
struct Str {
    off: u32,
    len: u32,
}

impl Str {
    const fn empty() -> Self {
        Str { off: 0, len: 0 }
    }
}

#[derive(Clone, Copy)]
struct Name {
    d: [u8; NAME_CAP],
    n: u8,
}

impl Name {
    const fn empty() -> Self {
        Name {
            d: [0; NAME_CAP],
            n: 0,
        }
    }
    fn as_bytes(&self) -> &[u8] {
        &self.d[..self.n as usize]
    }
    fn is(&self, s: &[u8]) -> bool {
        self.n as usize == s.len() && &self.d[..s.len()] == s
    }
}

#[derive(Clone, Copy)]
struct Var {
    name: [u8; NAME_CAP],
    n: u8,
    val: Value,
}

impl Var {
    const fn empty() -> Self {
        Var {
            name: [0; NAME_CAP],
            n: 0,
            val: Value::Undef,
        }
    }
    fn is(&self, s: &[u8]) -> bool {
        self.n as usize == s.len() && &self.name[..s.len()] == s
    }
}

#[derive(Clone, Copy)]
struct Func {
    name: [u8; NAME_CAP],
    n: u8,
    params: [[u8; NAME_CAP]; MAX_PARAMS],
    plen: [u8; MAX_PARAMS],
    np: u8,
    body_start: u32,
    body_end: u32,
    used: bool,
}

impl Func {
    const fn empty() -> Self {
        Func {
            name: [0; NAME_CAP],
            n: 0,
            params: [[0; NAME_CAP]; MAX_PARAMS],
            plen: [0; MAX_PARAMS],
            np: 0,
            body_start: 0,
            body_end: 0,
            used: false,
        }
    }
    fn is(&self, s: &[u8]) -> bool {
        self.used && self.n as usize == s.len() && &self.name[..s.len()] == s
    }
}

#[derive(Clone, Copy)]
struct ArrSlot {
    items: [Value; ARRAY_SLOTS],
    len: u16,
}

impl ArrSlot {
    const fn empty() -> Self {
        ArrSlot {
            items: [Value::Undef; ARRAY_SLOTS],
            len: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct Mut {
    id: Str,
    text: Str,
}

impl Mut {
    const fn empty() -> Self {
        Mut {
            id: Str::empty(),
            text: Str::empty(),
        }
    }
}

#[derive(Clone, Copy)]
struct Script {
    body_start: u32,
    body_end: u32,
    tag_end: u32,
    out_start: u32,
    out_len: u32,
}

impl Script {
    const fn empty() -> Self {
        Script {
            body_start: 0,
            body_end: 0,
            tag_end: 0,
            out_start: 0,
            out_len: 0,
        }
    }
}

static mut VARS: [Var; MAX_VARS] = [Var::empty(); MAX_VARS];
static mut GLOBAL_N: usize = 0;
static mut VAR_TOP: usize = GLOBAL_VARS;
static mut FRAME_BASE: [usize; MAX_DEPTH + 1] = [0; MAX_DEPTH + 1];
static mut FRAME_N: [usize; MAX_DEPTH + 1] = [0; MAX_DEPTH + 1];
static mut DEPTH: usize = 0;

static mut FUNCS: [Func; MAX_FUNCS] = [Func::empty(); MAX_FUNCS];
static mut FUNC_N: usize = 0;

static mut ARRAYS: [ArrSlot; MAX_ARRAYS] = [ArrSlot::empty(); MAX_ARRAYS];
static mut ARR_N: usize = 0;

static mut STR_BUF: [u8; MAX_STR] = [0; MAX_STR];
static mut STR_N: usize = 0;

static mut OUT_BUF: [u8; MAX_OUT] = [0; MAX_OUT];
static mut OUT_N: usize = 0;
static mut WRITE_N: usize = 0;

static mut MUTS: [Mut; MAX_MUTS] = [Mut::empty(); MAX_MUTS];
static mut MUT_N: usize = 0;

static mut SCRIPTS: [Script; MAX_SCRIPTS] = [Script::empty(); MAX_SCRIPTS];
static mut SCRIPT_N: usize = 0;
static mut CURRENT_SCRIPT: usize = 0;

static mut TITLE_BUF: [u8; MAX_TITLE] = [0; MAX_TITLE];
static mut TITLE_N: usize = 0;

static mut ERR: u8 = 0;
static mut ERR_N: usize = 0;

fn str_buf() -> &'static [u8] {
    unsafe { &*core::ptr::addr_of!(STR_BUF) }
}
fn str_buf_mut() -> &'static mut [u8] {
    unsafe { &mut *core::ptr::addr_of_mut!(STR_BUF) }
}
fn out_buf() -> &'static [u8] {
    unsafe { &*core::ptr::addr_of!(OUT_BUF) }
}
fn out_buf_mut() -> &'static mut [u8] {
    unsafe { &mut *core::ptr::addr_of_mut!(OUT_BUF) }
}

pub struct Stats {
    pub scripts: usize,
    pub writes: usize,
    pub mutations: usize,
    pub errors: usize,
}

pub fn reset() {
    unsafe {
        GLOBAL_N = 0;
        VAR_TOP = GLOBAL_VARS;
        DEPTH = 0;
        let mut i = 0;
        while i <= MAX_DEPTH {
            FRAME_BASE[i] = 0;
            FRAME_N[i] = 0;
            i += 1;
        }
        FUNC_N = 0;
        ARR_N = 0;
        STR_N = 0;
        OUT_N = 0;
        WRITE_N = 0;
        MUT_N = 0;
        SCRIPT_N = 0;
        CURRENT_SCRIPT = 0;
        TITLE_N = 0;
        ERR = 0;
        ERR_N = 0;
    }
}

pub fn title() -> &'static [u8] {
    unsafe { &TITLE_BUF[..TITLE_N] }
}

pub fn has_writes() -> bool {
    unsafe {
        if OUT_N == 0 {
            return false;
        }
        let mut i = 0;
        while i < SCRIPT_N {
            if SCRIPTS[i].out_len > 0 {
                return true;
            }
            i += 1;
        }
        false
    }
}

fn alloc_str(bytes: &[u8]) -> Str {
    unsafe {
        let room = MAX_STR.saturating_sub(STR_N);
        let n = bytes.len().min(room);
        if n == 0 {
            return Str::empty();
        }
        let d = str_buf_mut();
        d[STR_N..STR_N + n].copy_from_slice(&bytes[..n]);
        let s = Str {
            off: STR_N as u32,
            len: n as u32,
        };
        STR_N += n;
        s
    }
}

fn bytes(s: Str) -> &'static [u8] {
    let d = str_buf();
    let off = (s.off as usize).min(d.len());
    let end = (off + s.len as usize).min(d.len());
    &d[off..end]
}

fn str_eq(a: Str, b: Str) -> bool {
    bytes(a) == bytes(b)
}

fn concat(a: Str, b: Str) -> Str {
    let ab = bytes(a);
    let bb = bytes(b);
    unsafe {
        let room = MAX_STR.saturating_sub(STR_N);
        let total = ab.len() + bb.len();
        if total > room {
            return Str::empty();
        }
        let d = str_buf_mut();
        d[STR_N..STR_N + ab.len()].copy_from_slice(ab);
        d[STR_N + ab.len()..STR_N + total].copy_from_slice(bb);
        let s = Str {
            off: STR_N as u32,
            len: total as u32,
        };
        STR_N += total;
        s
    }
}

fn fmt_num(v: f64) -> Buf<48> {
    let mut b = Buf::<48>::new();
    if v.is_nan() {
        b.push_str("NaN");
        return b;
    }
    if v.is_infinite() {
        if v < 0.0 {
            b.push(b'-');
        }
        b.push_str("Infinity");
        return b;
    }
    if v == 0.0 {
        b.push(b'0');
        return b;
    }
    let neg = v < 0.0;
    if neg {
        b.push(b'-');
    }
    let a = if neg { -v } else { v };
    let ip = a as u64 as f64;
    if ip >= 1.0e15 || (ip > 0.0 && ip < 1.0e-6) {
        // Values outside the fixed formatter's comfortable range are printed
        // with six significant digits.  This is honest and bounded.
        let mut x = a;
        let mut exp = 0i32;
        while x >= 10.0 && exp < 300 {
            x /= 10.0;
            exp += 1;
        }
        while x < 1.0 && exp > -300 {
            x *= 10.0;
            exp -= 1;
        }
        let mut k = 0;
        while k < 6 {
            let d = x as u8;
            b.push(b'0' + d.min(9));
            x = (x - d as f64) * 10.0;
            k += 1;
        }
        b.push(b'e');
        b.i64(exp as i64);
        return b;
    }
    b.u64(ip as u64);
    let mut frac = a - ip;
    if frac > 1.0e-9 {
        b.push(b'.');
        let mut k = 0;
        while k < 6 && frac > 1.0e-9 {
            frac *= 10.0;
            let d = frac as u8;
            b.push(b'0' + d.min(9));
            frac -= d as f64;
            k += 1;
        }
    }
    b
}

fn num_str(v: f64) -> Str {
    let b = fmt_num(v);
    alloc_str(b.as_bytes())
}

fn parse_num_bytes(s: &[u8]) -> f64 {
    let s = trim_all(s);
    if s.is_empty() {
        return f64::NAN;
    }
    let mut i = 0usize;
    let mut sign = 1.0;
    if s[i] == b'+' || s[i] == b'-' {
        if s[i] == b'-' {
            sign = -1.0;
        }
        i += 1;
    }
    if i + 2 <= s.len() && s[i] == b'0' && (s[i + 1] == b'x' || s[i + 1] == b'X') {
        let mut v = 0.0;
        i += 2;
        let mut any = false;
        while i < s.len() {
            let d = match s[i] {
                b'0'..=b'9' => (s[i] - b'0') as f64,
                b'a'..=b'f' => (s[i] - b'a' + 10) as f64,
                b'A'..=b'F' => (s[i] - b'A' + 10) as f64,
                _ => break,
            };
            v = v * 16.0 + d;
            any = true;
            i += 1;
        }
        return if any { sign * v } else { f64::NAN };
    }
    let mut v = 0.0f64;
    let mut any = false;
    while i < s.len() && s[i].is_ascii_digit() {
        v = v * 10.0 + (s[i] - b'0') as f64;
        any = true;
        i += 1;
    }
    if i < s.len() && s[i] == b'.' {
        i += 1;
        let mut scale = 0.1;
        while i < s.len() && s[i].is_ascii_digit() {
            v += (s[i] - b'0') as f64 * scale;
            scale *= 0.1;
            any = true;
            i += 1;
        }
    }
    if any && i < s.len() && (s[i] == b'e' || s[i] == b'E') {
        i += 1;
        let mut esign = 1i32;
        if i < s.len() && (s[i] == b'+' || s[i] == b'-') {
            if s[i] == b'-' {
                esign = -1;
            }
            i += 1;
        }
        let mut e = 0i32;
        while i < s.len() && s[i].is_ascii_digit() {
            e = e.saturating_mul(10).saturating_add((s[i] - b'0') as i32);
            i += 1;
        }
        let mut k = 0;
        while k < e.min(300) {
            v = if esign < 0 { v / 10.0 } else { v * 10.0 };
            k += 1;
        }
    }
    if !any || i != s.len() {
        f64::NAN
    } else {
        sign * v
    }
}

fn trim_all(mut s: &[u8]) -> &[u8] {
    while !s.is_empty() && matches!(s[0], b' ' | b'\t' | b'\r' | b'\n') {
        s = &s[1..];
    }
    while !s.is_empty() && matches!(s[s.len() - 1], b' ' | b'\t' | b'\r' | b'\n') {
        s = &s[..s.len() - 1];
    }
    s
}

fn truthy(v: Value) -> bool {
    match deref(v) {
        Value::Undef | Value::Null => false,
        Value::Bool(b) => b,
        Value::Num(n) => n != 0.0 && !n.is_nan(),
        Value::Str(s) => s.len > 0,
        _ => true,
    }
}

fn to_num(v: Value) -> f64 {
    match deref(v) {
        Value::Undef => f64::NAN,
        Value::Null => 0.0,
        Value::Bool(b) => {
            if b {
                1.0
            } else {
                0.0
            }
        }
        Value::Num(n) => n,
        Value::Str(s) => parse_num_bytes(bytes(s)),
        _ => f64::NAN,
    }
}

fn to_str(v: Value) -> Str {
    match deref(v) {
        Value::Undef => alloc_str(b"undefined"),
        Value::Null => alloc_str(b"null"),
        Value::Bool(b) => alloc_str(if b { b"true" } else { b"false" }),
        Value::Num(n) => num_str(n),
        Value::Str(s) => s,
        Value::Elem(s) => s,
        Value::ElemProp(s, _) => s,
        Value::DocTitle => {
            let t = title();
            alloc_str(t)
        }
        Value::Arr(a) => {
            // Join with commas, like Array.prototype.toString.
            let n = array_len(a);
            let mut b = Buf::<512>::new();
            let mut i = 0usize;
            while i < n {
                if i > 0 {
                    b.push(b',');
                }
                let s = to_str(array_get(a, i as i32));
                b.push_bytes(bytes(s));
                i += 1;
            }
            alloc_str(b.as_bytes())
        }
        Value::AIndex(a, i) => to_str(array_get(a, i)),
    }
}

fn deref(v: Value) -> Value {
    match v {
        Value::AIndex(a, i) => array_get(a, i),
        _ => v,
    }
}

fn array_len(a: u8) -> usize {
    unsafe {
        if (a as usize) < ARR_N {
            ARRAYS[a as usize].len as usize
        } else {
            0
        }
    }
}

fn array_get(a: u8, i: i32) -> Value {
    if i < 0 {
        return Value::Undef;
    }
    unsafe {
        if (a as usize) < ARR_N && (i as usize) < ARRAYS[a as usize].len as usize {
            ARRAYS[a as usize].items[i as usize]
        } else {
            Value::Undef
        }
    }
}

fn array_set(a: u8, i: i32, v: Value) {
    if i < 0 {
        return;
    }
    unsafe {
        if (a as usize) < ARR_N && (i as usize) < ARRAY_SLOTS {
            let slot = a as usize;
            let idx = i as usize;
            ARRAYS[slot].items[idx] = v;
            if idx >= ARRAYS[slot].len as usize {
                ARRAYS[slot].len = (idx + 1) as u16;
            }
        }
    }
}

fn new_array() -> Value {
    unsafe {
        if ARR_N >= MAX_ARRAYS {
            return Value::Undef;
        }
        let i = ARR_N;
        ARRAYS[i] = ArrSlot::empty();
        ARR_N += 1;
        Value::Arr(i as u8)
    }
}

fn num(v: f64) -> Value {
    Value::Num(v)
}

fn bool_val(v: bool) -> Value {
    Value::Bool(v)
}

fn add_values(a: Value, b: Value) -> Value {
    let a = deref(a);
    let b = deref(b);
    if matches!(a, Value::Str(_)) || matches!(b, Value::Str(_)) {
        Value::Str(concat(to_str(a), to_str(b)))
    } else {
        Value::Num(to_num(a) + to_num(b))
    }
}

fn sub_values(a: Value, b: Value) -> Value {
    Value::Num(to_num(a) - to_num(b))
}

fn mul_values(a: Value, b: Value) -> Value {
    Value::Num(to_num(a) * to_num(b))
}

fn div_values(a: Value, b: Value) -> Value {
    Value::Num(to_num(a) / to_num(b))
}

fn mod_values(a: Value, b: Value) -> Value {
    Value::Num(to_num(a) % to_num(b))
}

fn eq_values(a: Value, b: Value, strict: bool) -> bool {
    let a = deref(a);
    let b = deref(b);
    match (a, b) {
        (Value::Null, Value::Undef) | (Value::Undef, Value::Null) => !strict,
        (Value::Undef, Value::Undef) => true,
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Num(x), Value::Num(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => str_eq(x, y),
        (Value::Elem(x), Value::Elem(y)) => str_eq(x, y),
        (Value::Arr(x), Value::Arr(y)) => x == y,
        _ if !strict => {
            let a_num = matches!(a, Value::Num(_) | Value::Bool(_) | Value::Null | Value::Undef);
            let b_num = matches!(b, Value::Num(_) | Value::Bool(_) | Value::Null | Value::Undef);
            if a_num && b_num {
                to_num(a) == to_num(b)
            } else if matches!(a, Value::Str(_)) && b_num {
                to_num(a) == to_num(b)
            } else if matches!(b, Value::Str(_)) && a_num {
                to_num(a) == to_num(b)
            } else {
                false
            }
        }
        _ => false,
    }
}

fn cmp_values(a: Value, b: Value) -> i8 {
    let a = deref(a);
    let b = deref(b);
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => {
            let xb = bytes(x);
            let yb = bytes(y);
            let mut i = 0usize;
            while i < xb.len() && i < yb.len() {
                if xb[i] < yb[i] {
                    return -1;
                }
                if xb[i] > yb[i] {
                    return 1;
                }
                i += 1;
            }
            if xb.len() < yb.len() {
                -1
            } else if xb.len() > yb.len() {
                1
            } else {
                0
            }
        }
        _ => {
            let x = to_num(a);
            let y = to_num(b);
            if x < y {
                -1
            } else if x > y {
                1
            } else if x == y {
                0
            } else {
                2
            }
        }
    }
}

fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}
fn is_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn block_end(src: &[u8], start: usize, end: usize) -> Option<usize> {
    let mut depth = 1i32;
    let mut i = start;
    while i < end {
        match src[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'"' | b'\'' => {
                i = skip_str(src, i, end);
                continue;
            }
            b'/' if i + 1 < end && src[i + 1] == b'/' => {
                while i < end && src[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < end && src[i + 1] == b'*' => {
                i += 2;
                while i + 1 < end && !(src[i] == b'*' && src[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(end);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn skip_str(src: &[u8], mut i: usize, end: usize) -> usize {
    let q = src[i];
    i += 1;
    while i < end {
        if src[i] == b'\\' {
            i += 2;
            continue;
        }
        if src[i] == q {
            return i + 1;
        }
        i += 1;
    }
    end
}

fn paren_end(src: &[u8], start: usize, end: usize) -> Option<usize> {
    let mut depth = 1i32;
    let mut i = start;
    while i < end {
        match src[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'"' | b'\'' => {
                i = skip_str(src, i, end);
                continue;
            }
            b'/' if i + 1 < end && src[i + 1] == b'/' => {
                while i < end && src[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < end && src[i + 1] == b'*' => {
                i += 2;
                while i + 1 < end && !(src[i] == b'*' && src[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(end);
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Find the end of an expression without evaluating it: the first `term`
/// byte at bracket depth zero.  Used to record for/while condition and
/// increment source ranges without running their side effects during setup.
fn expr_end(src: &[u8], start: usize, end: usize, term: u8) -> Option<usize> {
    let mut par = 0i32;
    let mut brk = 0i32;
    let mut cur = 0i32;
    let mut i = start;
    while i < end {
        match src[i] {
            b'"' | b'\'' => {
                i = skip_str(src, i, end);
                continue;
            }
            b'/' if i + 1 < end && src[i + 1] == b'/' => {
                while i < end && src[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < end && src[i + 1] == b'*' => {
                i += 2;
                while i + 1 < end && !(src[i] == b'*' && src[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(end);
                continue;
            }
            b'(' => par += 1,
            b')' => {
                if term == b')' && par == 0 && brk == 0 && cur == 0 {
                    return Some(i);
                }
                if par > 0 {
                    par -= 1;
                } else {
                    return None;
                }
            }
            b'[' => brk += 1,
            b']' => brk -= 1,
            b'{' => cur += 1,
            b'}' => cur -= 1,
            t if t == term && par == 0 && brk == 0 && cur == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

fn scan_scripts(src: &[u8]) {
    let len = src.len();
    let mut i = 0usize;
    unsafe {
        SCRIPT_N = 0;
    }
    while i < len {
        let rel = match crate::util::find_ci(&src[i..], b"<script") {
            Some(r) => r,
            None => break,
        };
        let tag = i + rel;
        let after = tag + 7;
        if after < len {
            let b = src[after];
            if !(b == b'>' || b == b'/' || matches!(b, b' ' | b'\t' | b'\r' | b'\n')) {
                i = after;
                continue;
            }
        }
        let mut j = after;
        while j < len && src[j] != b'>' {
            j += 1;
        }
        if j >= len {
            break;
        }
        let body_start = j + 1;
        let rel2 = match crate::util::find_ci(&src[body_start..], b"</script") {
            Some(r) => r,
            None => break,
        };
        let body_end = body_start + rel2;
        let mut k = body_end;
        while k < len && src[k] != b'>' {
            k += 1;
        }
        if k >= len {
            break;
        }
        let tag_end = k + 1;
        unsafe {
            if SCRIPT_N < MAX_SCRIPTS {
                SCRIPTS[SCRIPT_N] = Script {
                    body_start: body_start as u32,
                    body_end: body_end as u32,
                    tag_end: tag_end as u32,
                    out_start: 0,
                    out_len: 0,
                };
                SCRIPT_N += 1;
            }
        }
        i = tag_end;
    }
}

struct Interp<'a> {
    src: &'a [u8],
    pos: usize,
    end: usize,
    nodes: &'a [Node],
    count: usize,
    steps: u32,
}

enum Flow {
    Normal,
    Break,
    Continue,
    Return(Value),
}

pub fn run(src: &[u8], nodes: &[Node], count: usize) -> Stats {
    reset();
    scan_scripts(src);
    let mut i = 0usize;
    while i < unsafe { SCRIPT_N } {
        unsafe {
            CURRENT_SCRIPT = i;
        }
        let (bs, be) = unsafe {
            (
                SCRIPTS[i].body_start as usize,
                SCRIPTS[i].body_end as usize,
            )
        };
        let start_out = unsafe { OUT_N };
        let mut it = Interp {
            src,
            pos: bs,
            end: be.min(src.len()),
            nodes,
            count,
            steps: 0,
        };
        let mut flow = Flow::Normal;
        loop {
            it.skip();
            if it.pos >= it.end || unsafe { ERR } != 0 {
                break;
            }
            flow = it.exec_stmt();
            if !matches!(flow, Flow::Normal) {
                break;
            }
        }
        let _ = flow;
        unsafe {
            SCRIPTS[i].out_start = start_out as u32;
            SCRIPTS[i].out_len = (OUT_N - start_out) as u32;
        }
        i += 1;
    }
    unsafe {
        Stats {
            scripts: SCRIPT_N,
            writes: WRITE_N,
            mutations: MUT_N,
            errors: ERR_N,
        }
    }
}

impl<'a> Interp<'a> {
    fn fail(&mut self, code: u8) {
        unsafe {
            if ERR == 0 {
                ERR = code;
            }
            ERR_N += 1;
        }
        self.pos = self.end;
    }

    fn bump(&mut self) -> bool {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            self.fail(E_STEPS);
            return false;
        }
        unsafe { ERR == 0 }
    }

    fn skip(&mut self) {
        loop {
            while self.pos < self.end
                && matches!(self.src[self.pos], b' ' | b'\t' | b'\r' | b'\n')
            {
                self.pos += 1;
            }
            if self.pos + 1 < self.end && self.src[self.pos] == b'/' && self.src[self.pos + 1] == b'/'
            {
                self.pos += 2;
                while self.pos < self.end && self.src[self.pos] != b'\n' {
                    self.pos += 1;
                }
                continue;
            }
            if self.pos + 1 < self.end && self.src[self.pos] == b'/' && self.src[self.pos + 1] == b'*'
            {
                self.pos += 2;
                while self.pos + 1 < self.end
                    && !(self.src[self.pos] == b'*' && self.src[self.pos + 1] == b'/')
                {
                    self.pos += 1;
                }
                if self.pos + 1 < self.end {
                    self.pos += 2;
                } else {
                    self.pos = self.end;
                }
                continue;
            }
            break;
        }
    }

    fn peek(&mut self) -> u8 {
        self.skip();
        if self.pos < self.end {
            self.src[self.pos]
        } else {
            0
        }
    }

    fn eat(&mut self, b: u8) -> bool {
        self.skip();
        if self.pos < self.end && self.src[self.pos] == b {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, b: u8) -> bool {
        if self.eat(b) {
            true
        } else {
            self.fail(E_SYNTAX);
            false
        }
    }

    fn kw(&mut self, w: &[u8]) -> bool {
        self.skip();
        if self.pos + w.len() <= self.end && &self.src[self.pos..self.pos + w.len()] == w {
            let next = if self.pos + w.len() < self.end {
                self.src[self.pos + w.len()]
            } else {
                0
            };
            if !is_name_char(next) {
                self.pos += w.len();
                return true;
            }
        }
        false
    }

    fn parse_name(&mut self) -> Option<Name> {
        self.skip();
        if self.pos >= self.end || !is_name_start(self.src[self.pos]) {
            return None;
        }
        let mut n = Name::empty();
        while self.pos < self.end && is_name_char(self.src[self.pos]) {
            if (n.n as usize) < NAME_CAP - 1 {
                n.d[n.n as usize] = self.src[self.pos];
                n.n += 1;
            }
            self.pos += 1;
        }
        Some(n)
    }

    fn assign_op(&mut self) -> Option<u8> {
        self.skip();
        if self.pos >= self.end {
            return None;
        }
        let c = self.src[self.pos];
        if c == b'=' {
            if self.pos + 1 < self.end && self.src[self.pos + 1] == b'=' {
                return None;
            }
            self.pos += 1;
            return Some(0);
        }
        if self.pos + 1 < self.end && self.src[self.pos + 1] == b'=' {
            let op = match c {
                b'+' => 1,
                b'-' => 2,
                b'*' => 3,
                b'/' => 4,
                b'%' => 5,
                _ => return None,
            };
            self.pos += 2;
            return Some(op);
        }
        None
    }

    // ------------------------------------------------------------------
    // statements
    // ------------------------------------------------------------------

    fn exec_stmt(&mut self) -> Flow {
        if !self.bump() {
            return Flow::Normal;
        }
        self.skip();
        if self.pos >= self.end {
            return Flow::Normal;
        }
        if self.src[self.pos] == b'{' {
            self.pos += 1;
            loop {
                self.skip();
                if self.pos >= self.end {
                    return Flow::Normal;
                }
                if self.src[self.pos] == b'}' {
                    self.pos += 1;
                    return Flow::Normal;
                }
                let f = self.exec_stmt();
                if !matches!(f, Flow::Normal) {
                    return f;
                }
                if unsafe { ERR } != 0 {
                    return Flow::Normal;
                }
            }
        }
        if self.src[self.pos] == b';' {
            self.pos += 1;
            return Flow::Normal;
        }
        if self.kw(b"var") || self.kw(b"let") || self.kw(b"const") {
            self.exec_var_decls();
            return Flow::Normal;
        }
        if self.kw(b"function") {
            self.exec_func_decl();
            return Flow::Normal;
        }
        if self.kw(b"if") {
            return self.exec_if();
        }
        if self.kw(b"while") {
            return self.exec_while();
        }
        if self.kw(b"for") {
            return self.exec_for();
        }
        if self.kw(b"return") {
            self.skip();
            let v = if self.pos < self.end && self.src[self.pos] == b';' {
                Value::Undef
            } else {
                self.parse_expr()
            };
            self.eat(b';');
            return Flow::Return(v);
        }
        if self.kw(b"break") {
            self.eat(b';');
            return Flow::Break;
        }
        if self.kw(b"continue") {
            self.eat(b';');
            return Flow::Continue;
        }
        // expression statement
        let _ = self.parse_expr();
        self.eat(b';');
        Flow::Normal
    }

    fn exec_var_decls(&mut self) {
        loop {
            let name = match self.parse_name() {
                Some(n) => n,
                None => {
                    self.fail(E_SYNTAX);
                    return;
                }
            };
            let mut val = Value::Undef;
            self.skip();
            if self.pos < self.end && self.src[self.pos] == b'=' {
                self.pos += 1;
                val = deref(self.parse_assign());
            }
            self.declare(&name, val);
            if self.eat(b',') {
                continue;
            }
            self.eat(b';');
            return;
        }
    }

    fn exec_func_decl(&mut self) {
        let name = match self.parse_name() {
            Some(n) => n,
            None => {
                self.fail(E_SYNTAX);
                return;
            }
        };
        if !self.expect(b'(') {
            return;
        }
        let mut params = [[0u8; NAME_CAP]; MAX_PARAMS];
        let mut plen = [0u8; MAX_PARAMS];
        let mut np = 0usize;
        self.skip();
        if !self.eat(b')') {
            loop {
                let p = match self.parse_name() {
                    Some(p) => p,
                    None => {
                        self.fail(E_SYNTAX);
                        return;
                    }
                };
                if np < MAX_PARAMS {
                    params[np] = p.d;
                    plen[np] = p.n;
                    np += 1;
                }
                if self.eat(b',') {
                    continue;
                }
                if !self.expect(b')') {
                    return;
                }
                break;
            }
        }
        if !self.expect(b'{') {
            return;
        }
        let body_start = self.pos;
        let body_end = match block_end(self.src, body_start, self.end) {
            Some(e) => e,
            None => {
                self.fail(E_SYNTAX);
                return;
            }
        };
        self.pos = body_end + 1;
        unsafe {
            let mut slot = None;
            let mut i = 0usize;
            while i < FUNC_N {
                if FUNCS[i].used && FUNCS[i].is(name.as_bytes()) {
                    slot = Some(i);
                    break;
                }
                i += 1;
            }
            let idx = match slot {
                Some(s) => s,
                None => {
                    if FUNC_N >= MAX_FUNCS {
                        return;
                    }
                    let s = FUNC_N;
                    FUNC_N += 1;
                    s
                }
            };
            FUNCS[idx].name = [0; NAME_CAP];
            FUNCS[idx].name[..name.n as usize].copy_from_slice(name.as_bytes());
            FUNCS[idx].n = name.n;
            FUNCS[idx].params = params;
            FUNCS[idx].plen = plen;
            FUNCS[idx].np = np as u8;
            FUNCS[idx].body_start = body_start as u32;
            FUNCS[idx].body_end = body_end as u32;
            FUNCS[idx].used = true;
        }
    }

    fn exec_if(&mut self) -> Flow {
        if !self.expect(b'(') {
            return Flow::Normal;
        }
        let cond = self.parse_expr();
        if !self.expect(b')') {
            return Flow::Normal;
        }
        let then_start = self.pos;
        if truthy(cond) {
            let f = self.exec_stmt();
            if !matches!(f, Flow::Normal) {
                return f;
            }
            self.skip();
            if self.kw(b"else") {
                self.skip_stmt();
            }
        } else {
            self.pos = then_start;
            self.skip_stmt();
            self.skip();
            if self.kw(b"else") {
                return self.exec_stmt();
            }
        }
        Flow::Normal
    }

    fn exec_while(&mut self) -> Flow {
        if !self.expect(b'(') {
            return Flow::Normal;
        }
        let cond_start = self.pos;
        let cond_end = match expr_end(self.src, cond_start, self.end, b')') {
            Some(e) => e,
            None => {
                self.fail(E_SYNTAX);
                return Flow::Normal;
            }
        };
        self.pos = cond_end;
        if !self.expect(b')') {
            return Flow::Normal;
        }
        let body_start = self.pos;
        self.pos = body_start;
        self.skip_stmt();
        let body_end = self.pos;
        loop {
            self.pos = cond_start;
            let cond = self.parse_expr();
            self.pos = cond_end;
            if !truthy(cond) {
                break;
            }
            self.pos = body_start;
            let f = self.exec_stmt();
            match f {
                Flow::Break => break,
                Flow::Return(v) => {
                    self.pos = body_end;
                    return Flow::Return(v);
                }
                Flow::Continue | Flow::Normal => {}
            }
            if unsafe { ERR } != 0 {
                break;
            }
        }
        self.pos = body_end;
        Flow::Normal
    }

    fn exec_for(&mut self) -> Flow {
        if !self.expect(b'(') {
            return Flow::Normal;
        }
        if !self.eat(b';') {
            if self.kw(b"var") || self.kw(b"let") || self.kw(b"const") {
                self.exec_var_decls();
            } else {
                let _ = self.parse_expr();
                self.eat(b';');
            }
        }
        let cond_start = self.pos;
        let has_cond = self.peek() != b';';
        let cond_end = if has_cond {
            match expr_end(self.src, cond_start, self.end, b';') {
                Some(e) => e,
                None => {
                    self.fail(E_SYNTAX);
                    return Flow::Normal;
                }
            }
        } else {
            cond_start
        };
        self.pos = cond_end;
        if !self.expect(b';') {
            return Flow::Normal;
        }
        let incr_start = self.pos;
        let has_incr = self.peek() != b')';
        let incr_end = if has_incr {
            match expr_end(self.src, incr_start, self.end, b')') {
                Some(e) => e,
                None => {
                    self.fail(E_SYNTAX);
                    return Flow::Normal;
                }
            }
        } else {
            incr_start
        };
        self.pos = incr_end;
        if !self.expect(b')') {
            return Flow::Normal;
        }
        let body_start = self.pos;
        self.pos = body_start;
        self.skip_stmt();
        let body_end = self.pos;
        loop {
            if has_cond {
                self.pos = cond_start;
                let cond = self.parse_expr();
                self.pos = cond_end;
                if !truthy(cond) {
                    break;
                }
            }
            self.pos = body_start;
            let f = self.exec_stmt();
            match f {
                Flow::Break => break,
                Flow::Return(v) => {
                    self.pos = body_end;
                    return Flow::Return(v);
                }
                Flow::Continue | Flow::Normal => {}
            }
            if unsafe { ERR } != 0 {
                break;
            }
            if has_incr {
                self.pos = incr_start;
                let _ = self.parse_expr();
                self.pos = incr_end;
            }
        }
        self.pos = body_end;
        Flow::Normal
    }

    fn skip_stmt(&mut self) {
        self.skip();
        if self.pos >= self.end {
            return;
        }
        if self.src[self.pos] == b'{' {
            self.pos += 1;
            if let Some(e) = block_end(self.src, self.pos, self.end) {
                self.pos = e + 1;
            } else {
                self.pos = self.end;
            }
            return;
        }
        if self.src[self.pos] == b';' {
            self.pos += 1;
            return;
        }
        if self.kw(b"if") {
            if self.eat(b'(') {
                if let Some(e) = paren_end(self.src, self.pos, self.end) {
                    self.pos = e + 1;
                } else {
                    self.pos = self.end;
                    return;
                }
            }
            self.skip_stmt();
            if self.kw(b"else") {
                self.skip_stmt();
            }
            return;
        }
        if self.kw(b"while") || self.kw(b"for") {
            if self.eat(b'(') {
                if let Some(e) = paren_end(self.src, self.pos, self.end) {
                    self.pos = e + 1;
                } else {
                    self.pos = self.end;
                    return;
                }
            }
            self.skip_stmt();
            return;
        }
        if self.kw(b"function") {
            let _ = self.parse_name();
            if self.eat(b'(') {
                if let Some(e) = paren_end(self.src, self.pos, self.end) {
                    self.pos = e + 1;
                } else {
                    self.pos = self.end;
                    return;
                }
            }
            self.skip();
            if self.eat(b'{') {
                if let Some(e) = block_end(self.src, self.pos, self.end) {
                    self.pos = e + 1;
                } else {
                    self.pos = self.end;
                }
            }
            return;
        }
        // simple statement: consume until ';' or '}' at depth 0
        let mut depth = 0i32;
        while self.pos < self.end {
            match self.src[self.pos] {
                b'"' | b'\'' => {
                    self.pos = skip_str(self.src, self.pos, self.end);
                    continue;
                }
                b';' if depth == 0 => {
                    self.pos += 1;
                    return;
                }
                b'}' if depth == 0 => return,
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            self.pos += 1;
        }
    }

    // ------------------------------------------------------------------
    // expressions
    // ------------------------------------------------------------------

    fn parse_expr(&mut self) -> Value {
        self.parse_assign()
    }

    fn parse_assign(&mut self) -> Value {
        if !self.bump() {
            return Value::Undef;
        }
        self.skip();
        // prefix ++/--
        if self.pos + 1 < self.end
            && (self.src[self.pos] == b'+' || self.src[self.pos] == b'-')
            && self.src[self.pos + 1] == self.src[self.pos]
        {
            let plus = self.src[self.pos] == b'+';
            self.pos += 2;
            let name = match self.parse_name() {
                Some(n) => n,
                None => {
                    self.fail(E_SYNTAX);
                    return Value::Undef;
                }
            };
            let old = self.lookup(name.as_bytes()).unwrap_or(Value::Undef);
            let nv = if plus {
                add_values(old, num(1.0))
            } else {
                sub_values(old, num(1.0))
            };
            self.set_var(&name, nv);
            return deref(nv);
        }
        let save = self.pos;
        if let Some(name) = self.parse_name() {
            if let Some(op) = self.assign_op() {
                let rhs = self.parse_assign();
                return self.assign_name(&name, op, rhs);
            }
            self.skip();
            if self.pos + 1 < self.end
                && (self.src[self.pos] == b'+' || self.src[self.pos] == b'-')
                && self.src[self.pos + 1] == self.src[self.pos]
            {
                let plus = self.src[self.pos] == b'+';
                self.pos += 2;
                let old = self.lookup(name.as_bytes()).unwrap_or(Value::Undef);
                let nv = if plus {
                    add_values(old, num(1.0))
                } else {
                    sub_values(old, num(1.0))
                };
                self.set_var(&name, nv);
                return deref(old);
            }
            self.pos = save;
        }
        let lhs = self.parse_ternary();
        if let Some(op) = self.assign_op() {
            let rhs = self.parse_assign();
            return self.assign_value(lhs, op, rhs);
        }
        lhs
    }

    fn parse_ternary(&mut self) -> Value {
        let cond = self.parse_or();
        self.skip();
        if self.pos < self.end && self.src[self.pos] == b'?' {
            self.pos += 1;
            let a = self.parse_assign();
            if !self.expect(b':') {
                return Value::Undef;
            }
            let b = self.parse_assign();
            return if truthy(cond) {
                deref(a)
            } else {
                deref(b)
            };
        }
        cond
    }

    fn parse_or(&mut self) -> Value {
        let mut lhs = self.parse_and();
        loop {
            self.skip();
            if self.pos + 1 < self.end
                && self.src[self.pos] == b'|'
                && self.src[self.pos + 1] == b'|'
            {
                self.pos += 2;
                let rhs = self.parse_and();
                lhs = if truthy(lhs) { lhs } else { rhs };
                continue;
            }
            break;
        }
        lhs
    }

    fn parse_and(&mut self) -> Value {
        let mut lhs = self.parse_eq();
        loop {
            self.skip();
            if self.pos + 1 < self.end
                && self.src[self.pos] == b'&'
                && self.src[self.pos + 1] == b'&'
            {
                self.pos += 2;
                let rhs = self.parse_eq();
                lhs = if truthy(lhs) { rhs } else { lhs };
                continue;
            }
            break;
        }
        lhs
    }

    fn parse_eq(&mut self) -> Value {
        let mut lhs = self.parse_rel();
        loop {
            self.skip();
            if self.pos + 3 <= self.end && &self.src[self.pos..self.pos + 3] == b"===" {
                self.pos += 3;
                let rhs = self.parse_rel();
                lhs = bool_val(eq_values(lhs, rhs, true));
            } else if self.pos + 3 <= self.end && &self.src[self.pos..self.pos + 3] == b"!==" {
                self.pos += 3;
                let rhs = self.parse_rel();
                lhs = bool_val(!eq_values(lhs, rhs, true));
            } else if self.pos + 2 <= self.end && &self.src[self.pos..self.pos + 2] == b"==" {
                self.pos += 2;
                let rhs = self.parse_rel();
                lhs = bool_val(eq_values(lhs, rhs, false));
            } else if self.pos + 2 <= self.end && &self.src[self.pos..self.pos + 2] == b"!=" {
                self.pos += 2;
                let rhs = self.parse_rel();
                lhs = bool_val(!eq_values(lhs, rhs, false));
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_rel(&mut self) -> Value {
        let mut lhs = self.parse_add();
        loop {
            self.skip();
            if self.pos + 2 <= self.end && &self.src[self.pos..self.pos + 2] == b"<=" {
                self.pos += 2;
                let rhs = self.parse_add();
                let c = cmp_values(lhs, rhs);
                lhs = bool_val(c <= 0 && c != 2);
            } else if self.pos + 2 <= self.end && &self.src[self.pos..self.pos + 2] == b">=" {
                self.pos += 2;
                let rhs = self.parse_add();
                let c = cmp_values(lhs, rhs);
                lhs = bool_val(c >= 0 && c != 2);
            } else if self.pos < self.end && self.src[self.pos] == b'<' {
                self.pos += 1;
                let rhs = self.parse_add();
                let c = cmp_values(lhs, rhs);
                lhs = bool_val(c < 0 && c != 2);
            } else if self.pos < self.end && self.src[self.pos] == b'>' {
                self.pos += 1;
                let rhs = self.parse_add();
                let c = cmp_values(lhs, rhs);
                lhs = bool_val(c > 0 && c != 2);
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_add(&mut self) -> Value {
        let mut lhs = self.parse_mul();
        loop {
            self.skip();
            if self.pos < self.end && self.src[self.pos] == b'+' {
                self.pos += 1;
                let rhs = self.parse_mul();
                lhs = add_values(lhs, rhs);
            } else if self.pos < self.end && self.src[self.pos] == b'-' {
                self.pos += 1;
                let rhs = self.parse_mul();
                lhs = sub_values(lhs, rhs);
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_mul(&mut self) -> Value {
        let mut lhs = self.parse_unary();
        loop {
            self.skip();
            if self.pos < self.end && self.src[self.pos] == b'*' {
                self.pos += 1;
                let rhs = self.parse_unary();
                lhs = mul_values(lhs, rhs);
            } else if self.pos < self.end && self.src[self.pos] == b'/' {
                self.pos += 1;
                let rhs = self.parse_unary();
                lhs = div_values(lhs, rhs);
            } else if self.pos < self.end && self.src[self.pos] == b'%' {
                self.pos += 1;
                let rhs = self.parse_unary();
                lhs = mod_values(lhs, rhs);
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_unary(&mut self) -> Value {
        if !self.bump() {
            return Value::Undef;
        }
        self.skip();
        if self.pos < self.end {
            match self.src[self.pos] {
                b'!' => {
                    self.pos += 1;
                    let v = self.parse_unary();
                    return bool_val(!truthy(v));
                }
                b'-' => {
                    self.pos += 1;
                    let v = self.parse_unary();
                    return num(-to_num(v));
                }
                b'+' => {
                    self.pos += 1;
                    let v = self.parse_unary();
                    return num(to_num(v));
                }
                _ => {}
            }
        }
        if self.kw(b"typeof") {
            let v = self.parse_unary();
            let s = match deref(v) {
                Value::Undef => "undefined",
                Value::Null => "object",
                Value::Bool(_) => "boolean",
                Value::Num(_) => "number",
                Value::Str(_) => "string",
                _ => "object",
            };
            return Value::Str(alloc_str(s.as_bytes()));
        }
        let v = self.parse_primary();
        self.parse_postfix(v)
    }

    fn parse_primary(&mut self) -> Value {
        self.skip();
        if self.pos >= self.end {
            self.fail(E_SYNTAX);
            return Value::Undef;
        }
        let c = self.src[self.pos];
        if c.is_ascii_digit() || (c == b'.' && self.pos + 1 < self.end && self.src[self.pos + 1].is_ascii_digit()) {
            return num(self.parse_number());
        }
        if c == b'"' || c == b'\'' {
            return Value::Str(self.parse_string());
        }
        if c == b'(' {
            self.pos += 1;
            let v = self.parse_expr();
            if !self.expect(b')') {
                return Value::Undef;
            }
            return v;
        }
        if c == b'[' {
            self.pos += 1;
            let arr = new_array();
            let a = match arr {
                Value::Arr(a) => a,
                _ => {
                    self.fail(E_ARRAY);
                    return Value::Undef;
                }
            };
            let mut idx = 0usize;
            self.skip();
            if !self.eat(b']') {
                loop {
                    let v = deref(self.parse_assign());
                    if idx < ARRAY_SLOTS {
                        unsafe {
                            ARRAYS[a as usize].items[idx] = v;
                        }
                        idx += 1;
                    }
                    if self.eat(b',') {
                        continue;
                    }
                    if !self.expect(b']') {
                        return Value::Undef;
                    }
                    break;
                }
            }
            unsafe {
                ARRAYS[a as usize].len = idx as u16;
            }
            return Value::Arr(a);
        }
        if self.kw(b"true") {
            return Value::Bool(true);
        }
        if self.kw(b"false") {
            return Value::Bool(false);
        }
        if self.kw(b"null") {
            return Value::Null;
        }
        if self.kw(b"undefined") {
            return Value::Undef;
        }
        let name = match self.parse_name() {
            Some(n) => n,
            None => {
                self.fail(E_SYNTAX);
                return Value::Undef;
            }
        };
        if name.is(b"document") {
            return self.parse_document();
        }
        self.skip();
        if self.pos < self.end && self.src[self.pos] == b'(' {
            self.pos += 1;
            let mut args = [Value::Undef; MAX_ARGS];
            let n = self.parse_args(&mut args);
            return self.call_user(&name, &args, n);
        }
        self.lookup(name.as_bytes()).unwrap_or(Value::Undef)
    }

    fn parse_number(&mut self) -> f64 {
        let start = self.pos;
        if self.src[self.pos] == b'0'
            && self.pos + 1 < self.end
            && (self.src[self.pos + 1] == b'x' || self.src[self.pos + 1] == b'X')
        {
            self.pos += 2;
            while self.pos < self.end && self.src[self.pos].is_ascii_hexdigit() {
                self.pos += 1;
            }
            return parse_num_bytes(&self.src[start..self.pos]);
        }
        while self.pos < self.end && self.src[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos < self.end && self.src[self.pos] == b'.' {
            self.pos += 1;
            while self.pos < self.end && self.src[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        if self.pos < self.end && (self.src[self.pos] == b'e' || self.src[self.pos] == b'E') {
            self.pos += 1;
            if self.pos < self.end && (self.src[self.pos] == b'+' || self.src[self.pos] == b'-') {
                self.pos += 1;
            }
            while self.pos < self.end && self.src[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
        }
        parse_num_bytes(&self.src[start..self.pos])
    }

    fn parse_string(&mut self) -> Str {
        let q = self.src[self.pos];
        self.pos += 1;
        let mut b = Buf::<512>::new();
        while self.pos < self.end {
            let c = self.src[self.pos];
            self.pos += 1;
            if c == q {
                break;
            }
            if c == b'\\' && self.pos < self.end {
                let e = self.src[self.pos];
                self.pos += 1;
                match e {
                    b'n' => b.push(b'\n'),
                    b't' => b.push(b'\t'),
                    b'r' => b.push(b'\r'),
                    b'b' => b.push(8),
                    b'f' => b.push(12),
                    b'v' => b.push(11),
                    b'0' => b.push(0),
                    b'\\' => b.push(b'\\'),
                    b'"' => b.push(b'"'),
                    b'\'' => b.push(b'\''),
                    b'u' => {
                        let mut v = 0u32;
                        let mut k = 0;
                        while k < 4 && self.pos < self.end {
                            let d = self.src[self.pos];
                            let dv = match d {
                                b'0'..=b'9' => (d - b'0') as u32,
                                b'a'..=b'f' => (d - b'a' + 10) as u32,
                                b'A'..=b'F' => (d - b'A' + 10) as u32,
                                _ => break,
                            };
                            v = v * 16 + dv;
                            self.pos += 1;
                            k += 1;
                        }
                        b.push(if (0x20..=0x7e).contains(&v) { v as u8 } else { b'?' });
                    }
                    _ => b.push(e),
                }
            } else {
                b.push(c);
            }
        }
        alloc_str(b.as_bytes())
    }

    fn parse_args(&mut self, args: &mut [Value; MAX_ARGS]) -> usize {
        let mut n = 0usize;
        self.skip();
        if self.eat(b')') {
            return 0;
        }
        loop {
            let v = self.parse_assign();
            if n < MAX_ARGS {
                args[n] = deref(v);
                n += 1;
            }
            if self.eat(b',') {
                continue;
            }
            if !self.expect(b')') {
                return n;
            }
            break;
        }
        n
    }

    fn parse_postfix(&mut self, mut v: Value) -> Value {
        loop {
            self.skip();
            if self.pos < self.end && self.src[self.pos] == b'.' {
                self.pos += 1;
                let name = match self.parse_name() {
                    Some(n) => n,
                    None => {
                        self.fail(E_SYNTAX);
                        return Value::Undef;
                    }
                };
                v = match v {
                    Value::Str(s) if name.is(b"length") => num(s.len as f64),
                    Value::Arr(a) if name.is(b"length") => num(array_len(a) as f64),
                    Value::Elem(id) => {
                        if name.is(b"textContent") {
                            Value::ElemProp(id, 1)
                        } else if name.is(b"innerHTML") {
                            Value::ElemProp(id, 2)
                        } else if name.is(b"id") {
                            Value::Str(id)
                        } else {
                            Value::Undef
                        }
                    }
                    _ => Value::Undef,
                };
                continue;
            }
            if self.pos < self.end && self.src[self.pos] == b'[' {
                self.pos += 1;
                let idx = self.parse_expr();
                if !self.expect(b']') {
                    return Value::Undef;
                }
                v = match v {
                    Value::Arr(a) => {
                        let i = to_num(idx);
                        if i.is_nan() {
                            Value::Undef
                        } else {
                            Value::AIndex(a, i as i32)
                        }
                    }
                    Value::Str(s) => {
                        let i = to_num(idx);
                        if i < 0.0 || i.is_nan() {
                            Value::Undef
                        } else {
                            let b = bytes(s);
                            let i = i as usize;
                            if i < b.len() {
                                Value::Str(alloc_str(&b[i..i + 1]))
                            } else {
                                Value::Undef
                            }
                        }
                    }
                    _ => Value::Undef,
                };
                continue;
            }
            break;
        }
        v
    }

    fn parse_document(&mut self) -> Value {
        self.skip();
        if !self.eat(b'.') {
            return Value::Undef;
        }
        let name = match self.parse_name() {
            Some(n) => n,
            None => {
                self.fail(E_SYNTAX);
                return Value::Undef;
            }
        };
        if name.is(b"write") || name.is(b"writeln") {
            if !self.expect(b'(') {
                return Value::Undef;
            }
            let mut args = [Value::Undef; MAX_ARGS];
            let n = self.parse_args(&mut args);
            self.write_args(&args, n, name.is(b"writeln"));
            return Value::Undef;
        }
        if name.is(b"getElementById") {
            if !self.expect(b'(') {
                return Value::Undef;
            }
            let v = self.parse_expr();
            if !self.expect(b')') {
                return Value::Undef;
            }
            let id = to_str(v);
            return Value::Elem(id);
        }
        if name.is(b"title") {
            return Value::DocTitle;
        }
        Value::Undef
    }

    // ------------------------------------------------------------------
    // variables / functions / document side effects
    // ------------------------------------------------------------------

    fn lookup(&self, name: &[u8]) -> Option<Value> {
        unsafe {
            let mut d = DEPTH;
            loop {
                if d == 0 {
                    let mut i = 0usize;
                    while i < GLOBAL_N {
                        if VARS[i].is(name) {
                            return Some(VARS[i].val);
                        }
                        i += 1;
                    }
                } else {
                    let base = FRAME_BASE[d];
                    let n = FRAME_N[d];
                    let mut i = base;
                    while i < base + n && i < MAX_VARS {
                        if VARS[i].is(name) {
                            return Some(VARS[i].val);
                        }
                        i += 1;
                    }
                }
                if d == 0 {
                    break;
                }
                d -= 1;
            }
        }
        None
    }

    fn find_slot(&self, name: &[u8]) -> Option<usize> {
        unsafe {
            let mut d = DEPTH;
            loop {
                if d == 0 {
                    let mut i = 0usize;
                    while i < GLOBAL_N {
                        if VARS[i].is(name) {
                            return Some(i);
                        }
                        i += 1;
                    }
                } else {
                    let base = FRAME_BASE[d];
                    let n = FRAME_N[d];
                    let mut i = base;
                    while i < base + n && i < MAX_VARS {
                        if VARS[i].is(name) {
                            return Some(i);
                        }
                        i += 1;
                    }
                }
                if d == 0 {
                    break;
                }
                d -= 1;
            }
        }
        None
    }

    fn declare(&mut self, name: &Name, val: Value) {
        unsafe {
            if DEPTH == 0 {
                let mut i = 0usize;
                while i < GLOBAL_N {
                    if VARS[i].is(name.as_bytes()) {
                        if !matches!(val, Value::Undef) {
                            VARS[i].val = val;
                        }
                        return;
                    }
                    i += 1;
                }
                if GLOBAL_N >= GLOBAL_VARS {
                    self.fail(E_NAME);
                    return;
                }
                let slot = GLOBAL_N;
                GLOBAL_N += 1;
                VARS[slot] = Var::empty();
                VARS[slot].name[..name.n as usize].copy_from_slice(name.as_bytes());
                VARS[slot].n = name.n;
                VARS[slot].val = val;
            } else {
                let d = DEPTH;
                let base = FRAME_BASE[d];
                let n = FRAME_N[d];
                let mut i = base;
                while i < base + n {
                    if VARS[i].is(name.as_bytes()) {
                        if !matches!(val, Value::Undef) {
                            VARS[i].val = val;
                        }
                        return;
                    }
                    i += 1;
                }
                if VAR_TOP >= MAX_VARS {
                    self.fail(E_NAME);
                    return;
                }
                let slot = VAR_TOP;
                VAR_TOP += 1;
                FRAME_N[d] += 1;
                VARS[slot] = Var::empty();
                VARS[slot].name[..name.n as usize].copy_from_slice(name.as_bytes());
                VARS[slot].n = name.n;
                VARS[slot].val = val;
            }
        }
    }

    fn set_var(&mut self, name: &Name, val: Value) {
        if let Some(slot) = self.find_slot(name.as_bytes()) {
            unsafe {
                VARS[slot].val = val;
            }
            return;
        }
        unsafe {
            if DEPTH == 0 {
                if GLOBAL_N >= GLOBAL_VARS {
                    self.fail(E_NAME);
                    return;
                }
                let slot = GLOBAL_N;
                GLOBAL_N += 1;
                VARS[slot] = Var::empty();
                VARS[slot].name[..name.n as usize].copy_from_slice(name.as_bytes());
                VARS[slot].n = name.n;
                VARS[slot].val = val;
            } else {
                if VAR_TOP >= MAX_VARS {
                    self.fail(E_NAME);
                    return;
                }
                let d = DEPTH;
                let slot = VAR_TOP;
                VAR_TOP += 1;
                FRAME_N[d] += 1;
                VARS[slot] = Var::empty();
                VARS[slot].name[..name.n as usize].copy_from_slice(name.as_bytes());
                VARS[slot].n = name.n;
                VARS[slot].val = val;
            }
        }
    }

    fn assign_name(&mut self, name: &Name, op: u8, rhs: Value) -> Value {
        let rhs = deref(rhs);
        if op == 0 {
            self.set_var(name, rhs);
            return rhs;
        }
        let old = self.lookup(name.as_bytes()).unwrap_or(Value::Undef);
        let nv = match op {
            1 => add_values(old, rhs),
            2 => sub_values(old, rhs),
            3 => mul_values(old, rhs),
            4 => div_values(old, rhs),
            5 => mod_values(old, rhs),
            _ => rhs,
        };
        self.set_var(name, nv);
        deref(nv)
    }

    fn assign_value(&mut self, lhs: Value, op: u8, rhs: Value) -> Value {
        let rhs_v = deref(rhs);
        let old = match lhs {
            Value::AIndex(a, i) => array_get(a, i),
            Value::ElemProp(_, _) => Value::Str(Str::empty()),
            Value::DocTitle => Value::Str(alloc_str(title())),
            _ => Value::Undef,
        };
        let nv = if op == 0 {
            rhs_v
        } else {
            match op {
                1 => add_values(old, rhs_v),
                2 => sub_values(old, rhs_v),
                3 => mul_values(old, rhs_v),
                4 => div_values(old, rhs_v),
                5 => mod_values(old, rhs_v),
                _ => rhs_v,
            }
        };
        match lhs {
            Value::AIndex(a, i) => {
                array_set(a, i, nv);
                deref(nv)
            }
            Value::ElemProp(id, _prop) => {
                self.add_mutation(id, nv);
                deref(nv)
            }
            Value::DocTitle => {
                self.set_title(nv);
                deref(nv)
            }
            _ => {
                self.fail(E_SYNTAX);
                Value::Undef
            }
        }
    }

    fn call_user(&mut self, name: &Name, args: &[Value; MAX_ARGS], n: usize) -> Value {
        unsafe {
            let mut found = None;
            let mut i = 0usize;
            while i < FUNC_N {
                if FUNCS[i].is(name.as_bytes()) {
                    found = Some(i);
                    break;
                }
                i += 1;
            }
            let fi = match found {
                Some(f) => f,
                None => {
                    self.fail(E_CALL);
                    return Value::Undef;
                }
            };
            if DEPTH >= MAX_DEPTH {
                self.fail(E_DEPTH);
                return Value::Undef;
            }
            let f = FUNCS[fi];
            DEPTH += 1;
            let base = VAR_TOP;
            FRAME_BASE[DEPTH] = base;
            FRAME_N[DEPTH] = 0;
            let mut k = 0usize;
            while k < f.np as usize {
                let mut pn = Name::empty();
                let len = f.plen[k] as usize;
                pn.d[..len].copy_from_slice(&f.params[k][..len]);
                pn.n = f.plen[k];
                let v = if k < n { args[k] } else { Value::Undef };
                self.declare(&pn, v);
                k += 1;
            }
            let mut it = Interp {
                src: self.src,
                pos: f.body_start as usize,
                end: f.body_end as usize,
                nodes: self.nodes,
                count: self.count,
                steps: 0,
            };
            let mut flow = Flow::Normal;
            loop {
                it.skip();
                if it.pos >= it.end || ERR != 0 {
                    break;
                }
                flow = it.exec_stmt();
                if !matches!(flow, Flow::Normal) {
                    break;
                }
            }
            VAR_TOP = base;
            DEPTH -= 1;
            match flow {
                Flow::Return(v) => deref(v),
                _ => Value::Undef,
            }
        }
    }

    fn out_append(&mut self, b: &[u8]) {
        unsafe {
            let room = MAX_OUT.saturating_sub(OUT_N);
            let n = b.len().min(room);
            if n > 0 {
                let d = out_buf_mut();
                d[OUT_N..OUT_N + n].copy_from_slice(&b[..n]);
                OUT_N += n;
            }
        }
    }

    fn write_args(&mut self, args: &[Value; MAX_ARGS], n: usize, newline: bool) {
        unsafe {
            WRITE_N += 1;
        }
        let mut i = 0usize;
        while i < n {
            let s = to_str(args[i]);
            let b = bytes(s);
            self.out_append(b);
            i += 1;
        }
        if newline {
            self.out_append(b"\n");
        }
    }

    fn add_mutation(&mut self, id: Str, val: Value) {
        let text = match val {
            Value::Undef | Value::Null => Str::empty(),
            _ => to_str(val),
        };
        unsafe {
            if MUT_N < MAX_MUTS {
                MUTS[MUT_N] = Mut { id, text };
                MUT_N += 1;
            }
        }
    }

    fn set_title(&mut self, val: Value) {
        let s = to_str(val);
        let b = bytes(s);
        unsafe {
            let n = b.len().min(MAX_TITLE - 1);
            TITLE_BUF[..n].copy_from_slice(&b[..n]);
            TITLE_N = n;
        }
    }
}

// ---------------------------------------------------------------------------
// document.write() HTML splicing
// ---------------------------------------------------------------------------

/// Splice each script's document.write() output into the page buffer, just
/// after that script's closing tag.  The source is shifted backwards in place,
/// so no second page-sized buffer is needed.  Returns the new length (the
/// original length if nothing can be spliced).
pub fn rewrite_in_place(buf: &mut [u8], len: usize) -> usize {
    if len > buf.len() {
        return len;
    }
    unsafe {
        let mut total = 0usize;
        let mut i = 0usize;
        while i < SCRIPT_N {
            total += SCRIPTS[i].out_len as usize;
            i += 1;
        }
        if total == 0 {
            return len;
        }
        if len + total > buf.len() {
            return len;
        }
        let mut cum = total;
        let mut old_end = len;
        i = SCRIPT_N;
        while i > 0 {
            i -= 1;
            let tag_end = SCRIPTS[i].tag_end as usize;
            let out_len = SCRIPTS[i].out_len as usize;
            let out_start = SCRIPTS[i].out_start as usize;
            if tag_end > old_end || out_len > cum {
                return len;
            }
            if old_end > tag_end {
                buf.copy_within(tag_end..old_end, tag_end + cum);
            }
            let dst = tag_end + cum - out_len;
            if dst + out_len <= buf.len() && out_start + out_len <= MAX_OUT {
                buf[dst..dst + out_len].copy_from_slice(&out_buf()[out_start..out_start + out_len]);
            }
            cum -= out_len;
            old_end = tag_end;
        }
        len + total
    }
}

/// Apply element.textContent / element.innerHTML assignments to the parsed
/// tree.  A setter replaces an element's direct children with one text node.
/// This is a small DOM text map, not a full DOM: innerHTML content is inserted
/// as text rather than parsed as markup.
pub fn apply_dom(
    nodes: &mut [Node],
    count: &mut usize,
    text: &mut [u8],
    html: &[u8],
) -> bool {
    let mut changed = false;
    unsafe {
        if MUT_N == 0 {
            return false;
        }
        let mut used = 0usize;
        let mut i = 0usize;
        while i < *count {
            let end = nodes[i].text_off as usize + nodes[i].text_len as usize;
            if end > used {
                used = end;
            }
            i += 1;
        }
        let mut m = 0usize;
        while m < MUT_N {
            let id = MUTS[m].id;
            let txt = MUTS[m].text;
            let ib = bytes(id);
            let tb = bytes(txt);
            let mut elem = NONE;
            let mut j = 1usize;
            while j < *count {
                let n = &nodes[j];
                if n.id_len as usize == ib.len() && n.id_off as usize + ib.len() <= html.len() {
                    if &html[n.id_off as usize..n.id_off as usize + ib.len()] == ib {
                        elem = j as u16;
                        break;
                    }
                }
                j += 1;
            }
            if elem != NONE {
                let room = text.len().saturating_sub(used);
                let n = tb.len().min(room);
                if n > 0 {
                    text[used..used + n].copy_from_slice(&tb[..n]);
                }
                let reuse = nodes[elem as usize].first;
                if reuse != NONE && nodes[reuse as usize].kind == html::KIND_TEXT {
                    nodes[reuse as usize].text_off = used as u32;
                    nodes[reuse as usize].text_len = n as u32;
                    nodes[reuse as usize].next = NONE;
                    nodes[elem as usize].first = reuse;
                    nodes[elem as usize].last = reuse;
                    used += n;
                    changed = true;
                } else if *count < nodes.len() {
                    let idx = *count as u16;
                    let k = idx as usize;
                    nodes[k] = Node::empty();
                    nodes[k].kind = html::KIND_TEXT;
                    nodes[k].tag = html::T_UNKNOWN;
                    nodes[k].parent = elem;
                    nodes[k].text_off = used as u32;
                    nodes[k].text_len = n as u32;
                    nodes[elem as usize].first = idx;
                    nodes[elem as usize].last = idx;
                    *count += 1;
                    used += n;
                    changed = true;
                }
            }
            m += 1;
        }
    }
    changed
}
