//! `libpam.so.0`: the native FerrumOS PAM implementation.
//!
//! The client-facing ABI is the ordinary Linux-PAM one (`pam_start`,
//! `pam_end`, `pam_authenticate`, `pam_setcred`, `pam_open_session`,
//! `pam_close_session`, `pam_chauthtok`, items, conversation, `pam_strerror`,
//! `pam_get_user`).  The module side is native: FerrumOS has no `dlopen`, so
//! the six module DSOs are DT_NEEDED dependencies of this library and each
//! exports one `FERRUM_PAM_MODULE_*` descriptor.  `/etc/pam.d/<service>` (or
//! the writable `/disk/etc/pam.d/<service>` seed) selects which descriptor
//! runs and in which control order.
//!
//! Deliberate limits, stated rather than hidden:
//!   * no `.so` discovery by name at runtime (the module set is fixed and
//!     loaded with this library);
//!   * no `pam_exec`, `pam_selinux`, `pam_systemd`, LSM, keyring or
//!     `pam_mkhomedir`; unknown module names fail closed;
//!   * conversation responses are copied but not `free(3)`d: the native ABI
//!     has no libc allocator contract, so a conversation function must keep
//!     its response storage alive at least until `pam_end`;
//!   * no `pam_getenvlist` allocation (returns null) and no variadic
//!     `pam_prompt`; `pam_error`/`pam_info` and the internal prompt helper are
//!     fixed-message native extensions.

#![no_std]
#![no_main]

include!("../userlib.rs");

#[path = "types.rs"]
pub mod types;

use core::sync::atomic::{AtomicBool, Ordering};

pub use types::*;

// ---------------------------------------------------------------------------
// bounds
// ---------------------------------------------------------------------------

const MAX_HANDLES: usize = 4;
const MAX_RULES: usize = 64;
const MAX_RULE_ARGS: usize = 4;
const MAX_ARG_LEN: usize = 64;
const MAX_SERVICE: usize = 64;
const MAX_USER: usize = 64;
const MAX_TTY: usize = 64;
const MAX_RHOST: usize = 128;
const MAX_RUSER: usize = 64;
const MAX_PROMPT: usize = 64;
const MAX_TOKEN: usize = 256;
const MAX_ENV: usize = 16;
const MAX_ENV_LEN: usize = 160;
const MAX_CONFIG: usize = 8192;
const MAX_INCLUDE_DEPTH: usize = 4;

const KIND_AUTH: u8 = 0;
const KIND_ACCOUNT: u8 = 1;
const KIND_PASSWORD: u8 = 2;
const KIND_SESSION: u8 = 3;

const CTRL_REQUIRED: u8 = 0;
const CTRL_REQUISITE: u8 = 1;
const CTRL_SUFFICIENT: u8 = 2;
const CTRL_OPTIONAL: u8 = 3;

const MOD_UNIX: u8 = 0;
const MOD_PERMIT: u8 = 1;
const MOD_DENY: u8 = 2;
const MOD_LIMITS: u8 = 3;
const MOD_ENV: u8 = 4;
const MOD_NOLOGIN: u8 = 5;
const MOD_COUNT: usize = 6;

// ---------------------------------------------------------------------------
// fixed-size handle
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Rule {
    kind: u8,
    control: u8,
    module: u8,
    silent: bool,
    nargs: u8,
    args: [[u8; MAX_ARG_LEN]; MAX_RULE_ARGS],
}

impl Rule {
    const fn empty() -> Self {
        Rule {
            kind: 0,
            control: CTRL_REQUIRED,
            module: MOD_DENY,
            silent: false,
            nargs: 0,
            args: [[0; MAX_ARG_LEN]; MAX_RULE_ARGS],
        }
    }
}

#[derive(Clone, Copy)]
struct Str {
    buf: [u8; MAX_TOKEN],
    len: usize,
    set: bool,
}

impl Str {
    const fn empty() -> Self {
        Str { buf: [0; MAX_TOKEN], len: 0, set: false }
    }
    fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
    fn cptr(&self) -> *const c_char {
        self.buf.as_ptr() as *const c_char
    }
    unsafe fn set_bytes(&mut self, src: &[u8]) {
        let n = src.len().min(MAX_TOKEN - 1);
        self.buf = [0; MAX_TOKEN];
        self.buf[..n].copy_from_slice(&src[..n]);
        self.len = n;
        self.set = n != 0;
    }
    fn clear(&mut self) {
        self.buf = [0; MAX_TOKEN];
        self.len = 0;
        self.set = false;
    }
}

#[derive(Clone, Copy)]
struct EnvEntry {
    buf: [u8; MAX_ENV_LEN],
    len: usize,
    used: bool,
}

impl EnvEntry {
    const fn empty() -> Self {
        EnvEntry { buf: [0; MAX_ENV_LEN], len: 0, used: false }
    }
    fn name(&self) -> &[u8] {
        let b = &self.buf[..self.len];
        match b.iter().position(|&c| c == b'=') {
            Some(i) => &b[..i],
            None => b,
        }
    }
    fn value_ptr(&self) -> *const c_char {
        let b = &self.buf[..self.len];
        match b.iter().position(|&c| c == b'=') {
            Some(i) => self.buf[i + 1..].as_ptr() as *const c_char,
            None => self.buf[self.len..].as_ptr() as *const c_char,
        }
    }
}

struct Handle {
    used: bool,
    service: Str,
    user: Str,
    tty: Str,
    rhost: Str,
    ruser: Str,
    user_prompt: Str,
    authtok: Str,
    oldauthtok: Str,
    authtok_type: Str,
    xdisplay: Str,
    conv: PamConv,
    fail_delay: c_int,
    rules: [Rule; MAX_RULES],
    nrules: usize,
    config_err: c_int,
    env: [EnvEntry; MAX_ENV],
    nenv: usize,
}

impl Handle {
    const fn empty() -> Self {
        Handle {
            used: false,
            service: Str::empty(),
            user: Str::empty(),
            tty: Str::empty(),
            rhost: Str::empty(),
            ruser: Str::empty(),
            user_prompt: Str::empty(),
            authtok: Str::empty(),
            oldauthtok: Str::empty(),
            authtok_type: Str::empty(),
            xdisplay: Str::empty(),
            conv: PamConv::empty(),
            fail_delay: 0,
            rules: [Rule::empty(); MAX_RULES],
            nrules: 0,
            config_err: 0,
            env: [EnvEntry::empty(); MAX_ENV],
            nenv: 0,
        }
    }
}

static HANDLE_LOCK: AtomicBool = AtomicBool::new(false);
static mut HANDLES: [Handle; MAX_HANDLES] = [const { Handle::empty() }; MAX_HANDLES];

fn lock() {
    while HANDLE_LOCK
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
}

fn unlock() {
    HANDLE_LOCK.store(false, Ordering::Release);
}

/// Resolve a caller-supplied handle pointer against the static table.  A
/// pointer that is not exactly one of our live slots is rejected, so a stale
/// or forged handle cannot be turned into a wild write.
fn handle<'a>(p: *mut c_void) -> Option<&'a mut Handle> {
    if p.is_null() {
        return None;
    }
    let base = core::ptr::addr_of!(HANDLES) as usize;
    let addr = p as usize;
    let stride = core::mem::size_of::<Handle>();
    if addr < base || addr >= base + stride * MAX_HANDLES {
        return None;
    }
    let off = addr - base;
    if off % stride != 0 {
        return None;
    }
    let idx = off / stride;
    let h = unsafe { &mut HANDLES[idx] };
    if h.used {
        Some(h)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// small C-string helpers
// ---------------------------------------------------------------------------

unsafe fn c_len(p: *const c_char) -> usize {
    if p.is_null() {
        return 0;
    }
    let mut n = 0usize;
    while n < 4096 && *p.add(n) != 0 {
        n += 1;
    }
    n
}

unsafe fn c_slice<'a>(p: *const c_char) -> &'a [u8] {
    if p.is_null() {
        return &[];
    }
    core::slice::from_raw_parts(p as *const u8, c_len(p))
}

fn eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a == b
}

fn starts(a: &[u8], b: &[u8]) -> bool {
    a.len() >= b.len() && &a[..b.len()] == b
}

fn trim(mut s: &[u8]) -> &[u8] {
    while !s.is_empty() && (s[0] == b' ' || s[0] == b'\t' || s[0] == b'\r') {
        s = &s[1..];
    }
    while !s.is_empty()
        && (s[s.len() - 1] == b' ' || s[s.len() - 1] == b'\t' || s[s.len() - 1] == b'\r')
    {
        s = &s[..s.len() - 1];
    }
    s
}

// ---------------------------------------------------------------------------
// configuration parser
// ---------------------------------------------------------------------------

fn parse_kind(tok: &[u8]) -> Option<(u8, bool)> {
    let (silent, t) = if !tok.is_empty() && tok[0] == b'-' {
        (true, &tok[1..])
    } else {
        (false, tok)
    };
    let k = match t {
        b"auth" => KIND_AUTH,
        b"account" => KIND_ACCOUNT,
        b"password" => KIND_PASSWORD,
        b"session" => KIND_SESSION,
        _ => return None,
    };
    Some((k, silent))
}

fn parse_control(tok: &[u8]) -> Option<u8> {
    match tok {
        b"required" => Some(CTRL_REQUIRED),
        b"requisite" => Some(CTRL_REQUISITE),
        b"sufficient" => Some(CTRL_SUFFICIENT),
        b"optional" => Some(CTRL_OPTIONAL),
        _ => None,
    }
}

fn parse_module(tok: &[u8]) -> Option<u8> {
    let mut t = tok;
    if t.len() > 3 && &t[t.len() - 3..] == b".so" {
        t = &t[..t.len() - 3];
    }
    if starts(t, b"pam_") {
        t = &t[4..];
    }
    match t {
        b"unix" => Some(MOD_UNIX),
        b"permit" => Some(MOD_PERMIT),
        b"deny" => Some(MOD_DENY),
        b"limits" => Some(MOD_LIMITS),
        b"env" => Some(MOD_ENV),
        b"nologin" => Some(MOD_NOLOGIN),
        _ => None,
    }
}

fn read_file(path: &[u8], out: &mut [u8]) -> Option<usize> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut n = 0usize;
    while n < out.len() {
        let r = read(fd as usize, &mut out[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    close(fd as usize);
    if n == 0 { None } else { Some(n) }
}

fn service_path(service: &[u8], out: &mut [u8; 128]) -> Option<usize> {
    for prefix in [&b"/disk/etc/pam.d/"[..], &b"/etc/pam.d/"[..]] {
        if prefix.len() + service.len() > out.len() {
            continue;
        }
        out[..prefix.len()].copy_from_slice(prefix);
        out[prefix.len()..prefix.len() + service.len()].copy_from_slice(service);
        let n = prefix.len() + service.len();
        let fd = open(&out[..n], O_RDONLY);
        if fd >= 0 {
            close(fd as usize);
            return Some(n);
        }
    }
    None
}

fn parse_into(
    data: &[u8],
    rules: &mut [Rule; MAX_RULES],
    count: &mut usize,
    depth: usize,
) -> Result<(), c_int> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err(PAM_SERVICE_ERR);
    }
    let mut pos = 0usize;
    while pos < data.len() {
        let end = data[pos..]
            .iter()
            .position(|&c| c == b'\n')
            .map(|i| pos + i)
            .unwrap_or(data.len());
        let mut line = &data[pos..end];
        pos = if end < data.len() { end + 1 } else { data.len() };
        if !line.is_empty() && line[line.len() - 1] == b'\r' {
            line = &line[..line.len() - 1];
        }
        let line = trim(line);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let mut toks = [&[][..]; 16];
        let mut nt = 0usize;
        for t in line.split(|&c| c == b' ' || c == b'\t') {
            let t = trim(t);
            if !t.is_empty() {
                if nt == toks.len() {
                    return Err(PAM_SERVICE_ERR);
                }
                toks[nt] = t;
                nt += 1;
            }
        }
        if nt == 0 {
            continue;
        }
        // `@include service` and Linux-PAM's `type include service`.
        let include_name: Option<&[u8]> = if toks[0] == b"@include" && nt == 2 {
            Some(toks[1])
        } else if nt >= 3 && toks[1] == b"include" {
            Some(toks[2])
        } else {
            None
        };
        if let Some(name) = include_name {
            let mut path = [0u8; 128];
            let Some(plen) = service_path(name, &mut path) else {
                return Err(PAM_SERVICE_ERR);
            };
            let mut buf = [0u8; MAX_CONFIG];
            let Some(n) = read_file(&path[..plen], &mut buf) else {
                return Err(PAM_SERVICE_ERR);
            };
            parse_into(&buf[..n], rules, count, depth + 1)?;
            continue;
        }
        if nt < 3 {
            return Err(PAM_SERVICE_ERR);
        }
        let Some((kind, silent)) = parse_kind(toks[0]) else {
            return Err(PAM_SERVICE_ERR);
        };
        let Some(control) = parse_control(toks[1]) else {
            return Err(PAM_SERVICE_ERR);
        };
        let Some(module) = parse_module(toks[2]) else {
            return Err(PAM_MODULE_UNKNOWN);
        };
        if *count >= MAX_RULES {
            return Err(PAM_SERVICE_ERR);
        }
        if nt - 3 > MAX_RULE_ARGS {
            return Err(PAM_SERVICE_ERR);
        }
        let mut rule = Rule::empty();
        rule.kind = kind;
        rule.control = control;
        rule.module = module;
        rule.silent = silent;
        for i in 0..(nt - 3) {
            let a = toks[3 + i];
            if a.len() >= MAX_ARG_LEN {
                return Err(PAM_SERVICE_ERR);
            }
            rule.args[i][..a.len()].copy_from_slice(a);
            rule.nargs += 1;
        }
        rules[*count] = rule;
        *count += 1;
    }
    Ok(())
}

fn load_config(h: &mut Handle, service: &[u8]) -> Result<(), c_int> {
    let mut path = [0u8; 128];
    let Some(plen) = service_path(service, &mut path) else {
        return Err(PAM_SERVICE_ERR);
    };
    let mut buf = [0u8; MAX_CONFIG];
    let Some(n) = read_file(&path[..plen], &mut buf) else {
        return Err(PAM_SERVICE_ERR);
    };
    h.nrules = 0;
    parse_into(&buf[..n], &mut h.rules, &mut h.nrules, 0)
}

// ---------------------------------------------------------------------------
// module registry
// ---------------------------------------------------------------------------

extern "C" {
    static FERRUM_PAM_MODULE_UNIX: PamModule;
    static FERRUM_PAM_MODULE_PERMIT: PamModule;
    static FERRUM_PAM_MODULE_DENY: PamModule;
    static FERRUM_PAM_MODULE_LIMITS: PamModule;
    static FERRUM_PAM_MODULE_ENV: PamModule;
    static FERRUM_PAM_MODULE_NOLOGIN: PamModule;
}

fn module_ptr(id: u8) -> Option<*const PamModule> {
    let p = unsafe {
        match id {
            MOD_UNIX => core::ptr::addr_of!(FERRUM_PAM_MODULE_UNIX),
            MOD_PERMIT => core::ptr::addr_of!(FERRUM_PAM_MODULE_PERMIT),
            MOD_DENY => core::ptr::addr_of!(FERRUM_PAM_MODULE_DENY),
            MOD_LIMITS => core::ptr::addr_of!(FERRUM_PAM_MODULE_LIMITS),
            MOD_ENV => core::ptr::addr_of!(FERRUM_PAM_MODULE_ENV),
            MOD_NOLOGIN => core::ptr::addr_of!(FERRUM_PAM_MODULE_NOLOGIN),
            _ => return None,
        }
    };
    Some(p)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Auth,
    SetCred,
    Acct,
    Open,
    Close,
    Change,
}

fn module_fn(m: *const PamModule, op: Op) -> Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *const c_char) -> c_int> {
    let m = unsafe { &*m };
    match op {
        Op::Auth => m.authenticate,
        Op::SetCred => m.setcred,
        Op::Acct => m.acct_mgmt,
        Op::Open => m.open_session,
        Op::Close => m.close_session,
        Op::Change => m.chauthtok,
    }
}

fn run_stack(h: &mut Handle, kind: u8, op: Op, flags: c_int) -> c_int {
    if h.config_err != 0 {
        return h.config_err;
    }
    let hp = h as *mut Handle as *mut c_void;
    let mut any = false;
    let mut success = false;
    let mut overall = PAM_SUCCESS;
    let mut last_fail = PAM_SUCCESS;
    let mut i = 0usize;
    while i < h.nrules {
        let rule = h.rules[i];
        i += 1;
        if rule.kind != kind {
            continue;
        }
        any = true;
        let Some(mp) = module_ptr(rule.module) else {
            return PAM_MODULE_UNKNOWN;
        };
        let Some(func) = module_fn(mp, op) else {
            // A module that does not implement this management group is a
            // successful no-op, matching Linux-PAM's module dispatch.
            success = true;
            continue;
        };
        let mut argv: [*const c_char; MAX_RULE_ARGS + 1] =
            [core::ptr::null(); MAX_RULE_ARGS + 1];
        for a in 0..rule.nargs as usize {
            argv[a] = rule.args[a].as_ptr() as *const c_char;
        }
        let mut call_flags = flags;
        if rule.silent {
            call_flags |= PAM_SILENT;
        }
        let rc = unsafe { func(hp, call_flags, argv.as_mut_ptr()) };
        match rc {
            PAM_SUCCESS => success = true,
            PAM_IGNORE => {}
            _ => {
                last_fail = rc;
                match rule.control {
                    CTRL_REQUISITE => return rc,
                    CTRL_REQUIRED => {
                        if overall == PAM_SUCCESS {
                            overall = rc;
                        }
                    }
                    CTRL_SUFFICIENT => {
                        // A sufficient module cannot rescue an earlier
                        // required failure; otherwise it ends the stack.
                        if overall == PAM_SUCCESS {
                            return PAM_SUCCESS;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if !any {
        return PAM_SERVICE_ERR;
    }
    if overall != PAM_SUCCESS {
        return overall;
    }
    if success {
        PAM_SUCCESS
    } else if last_fail != PAM_SUCCESS {
        last_fail
    } else {
        PAM_PERM_DENIED
    }
}

// ---------------------------------------------------------------------------
// conversation and items
// ---------------------------------------------------------------------------

unsafe fn converse_one(
    h: &mut Handle,
    style: c_int,
    msg: &[u8],
    out: &mut [u8],
) -> Result<usize, c_int> {
    let Some(conv) = h.conv.conv else {
        return Err(PAM_CONV_ERR);
    };
    let mut text = [0u8; 256];
    let n = msg.len().min(text.len() - 1);
    text[..n].copy_from_slice(&msg[..n]);
    let m = PamMessage { msg_style: style, msg: text.as_ptr() as *const c_char };
    let mut mp: *const PamMessage = &m;
    let mut rp: *mut PamResponse = core::ptr::null_mut();
    let rc = conv(
        1,
        &mut mp as *mut *const PamMessage,
        &mut rp as *mut *mut PamResponse,
        h.conv.appdata_ptr,
    );
    if rc != PAM_SUCCESS || rp.is_null() {
        return Err(if rc != PAM_SUCCESS { rc } else { PAM_CONV_ERR });
    }
    let r = &*rp;
    if r.resp.is_null() {
        return Err(PAM_CONV_ERR);
    }
    let n = c_len(r.resp).min(out.len().saturating_sub(1));
    out[..n].copy_from_slice(core::slice::from_raw_parts(r.resp as *const u8, n));
    out[n] = 0;
    Ok(n)
}

unsafe fn prompt_into(h: &mut Handle, style: c_int, msg: &[u8], out: &mut [u8]) -> Result<usize, c_int> {
    match converse_one(h, style, msg, out) {
        Ok(n) => Ok(n),
        Err(PAM_CONV_ERR) => Err(PAM_CONV_ERR),
        Err(e) => Err(e),
    }
}

fn item_str<'a>(h: &'a Handle, item_type: c_int) -> Option<&'a Str> {
    match item_type {
        PAM_SERVICE => Some(&h.service),
        PAM_USER => Some(&h.user),
        PAM_TTY => Some(&h.tty),
        PAM_RHOST => Some(&h.rhost),
        PAM_RUSER => Some(&h.ruser),
        PAM_USER_PROMPT => Some(&h.user_prompt),
        PAM_AUTHTOK => Some(&h.authtok),
        PAM_OLDAUTHTOK => Some(&h.oldauthtok),
        PAM_AUTHTOK_TYPE => Some(&h.authtok_type),
        PAM_XDISPLAY => Some(&h.xdisplay),
        _ => None,
    }
}

fn item_str_mut(h: &mut Handle, item_type: c_int) -> Option<&mut Str> {
    match item_type {
        PAM_SERVICE => Some(&mut h.service),
        PAM_USER => Some(&mut h.user),
        PAM_TTY => Some(&mut h.tty),
        PAM_RHOST => Some(&mut h.rhost),
        PAM_RUSER => Some(&mut h.ruser),
        PAM_USER_PROMPT => Some(&mut h.user_prompt),
        PAM_AUTHTOK => Some(&mut h.authtok),
        PAM_OLDAUTHTOK => Some(&mut h.oldauthtok),
        PAM_AUTHTOK_TYPE => Some(&mut h.authtok_type),
        PAM_XDISPLAY => Some(&mut h.xdisplay),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// exported client API
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "C" fn pam_start(
    service: *const c_char,
    user: *const c_char,
    conv: *const PamConv,
    pamh: *mut *mut c_void,
) -> c_int {
    if pamh.is_null() {
        return PAM_SYSTEM_ERR;
    }
    *pamh = core::ptr::null_mut();
    if service.is_null() || c_len(service) == 0 {
        return PAM_SERVICE_ERR;
    }
    lock();
    let mut slot = None;
    for i in 0..MAX_HANDLES {
        if !HANDLES[i].used {
            slot = Some(i);
            break;
        }
    }
    let Some(i) = slot else {
        unlock();
        return PAM_BUF_ERR;
    };
    let h = &mut HANDLES[i];
    *h = Handle::empty();
    h.used = true;
    h.user_prompt.set_bytes(b"login: ");
    h.service.set_bytes(c_slice(service));
    if !user.is_null() && c_len(user) > 0 {
        h.user.set_bytes(c_slice(user));
    }
    if !conv.is_null() {
        h.conv = *conv;
    }
    let mut svc = [0u8; MAX_SERVICE];
    let sl = h.service.len.min(MAX_SERVICE);
    svc[..sl].copy_from_slice(&h.service.buf[..sl]);
    // Linux-PAM's `pam_start` allocates the handle without parsing the service
    // file; a missing or malformed stack is reported by the management call.
    // Keep that shape so a client can inspect items and call pam_end even for
    // an unknown service.
    h.config_err = load_config(h, &svc[..sl]).err().unwrap_or(0);
    *pamh = h as *mut Handle as *mut c_void;
    unlock();
    PAM_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn pam_end(pamh: *mut c_void, status: c_int) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    h.used = false;
    h.service.clear();
    h.user.clear();
    h.tty.clear();
    h.rhost.clear();
    h.ruser.clear();
    h.authtok.clear();
    h.oldauthtok.clear();
    h.conv = PamConv::empty();
    h.nrules = 0;
    h.config_err = 0;
    h.nenv = 0;
    status
}

#[no_mangle]
pub unsafe extern "C" fn pam_get_item(
    pamh: *mut c_void,
    item_type: c_int,
    item: *mut *const c_void,
) -> c_int {
    if item.is_null() {
        return PAM_SYSTEM_ERR;
    }
    *item = core::ptr::null();
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    if item_type == PAM_CONV {
        *item = &h.conv as *const PamConv as *const c_void;
        return PAM_SUCCESS;
    }
    if item_type == PAM_FAIL_DELAY {
        *item = &h.fail_delay as *const c_int as *const c_void;
        return PAM_SUCCESS;
    }
    let Some(s) = item_str(h, item_type) else {
        return PAM_BAD_ITEM;
    };
    if s.set {
        *item = s.cptr() as *const c_void;
    }
    PAM_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn pam_set_item(
    pamh: *mut c_void,
    item_type: c_int,
    item: *const c_void,
) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    if item_type == PAM_CONV {
        if item.is_null() {
            h.conv = PamConv::empty();
        } else {
            h.conv = *(item as *const PamConv);
        }
        return PAM_SUCCESS;
    }
    if item_type == PAM_FAIL_DELAY {
        if item.is_null() {
            h.fail_delay = 0;
        } else {
            h.fail_delay = *(item as *const c_int);
        }
        return PAM_SUCCESS;
    }
    let Some(s) = item_str_mut(h, item_type) else {
        return PAM_BAD_ITEM;
    };
    if item.is_null() {
        s.clear();
    } else {
        let bytes = c_slice(item as *const c_char);
        s.set_bytes(bytes);
    }
    PAM_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn pam_get_user(
    pamh: *mut c_void,
    user: *mut *const c_char,
    prompt: *const c_char,
) -> c_int {
    if user.is_null() {
        return PAM_SYSTEM_ERR;
    }
    *user = core::ptr::null();
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    if h.user.set {
        *user = h.user.cptr();
        return PAM_SUCCESS;
    }
    let mut pbuf = [0u8; MAX_PROMPT];
    let plen = if !prompt.is_null() && c_len(prompt) > 0 {
        let p = c_slice(prompt);
        let n = p.len().min(pbuf.len() - 1);
        pbuf[..n].copy_from_slice(&p[..n]);
        n
    } else if h.user_prompt.set {
        let n = h.user_prompt.len.min(pbuf.len() - 1);
        pbuf[..n].copy_from_slice(&h.user_prompt.buf[..n]);
        n
    } else {
        pbuf[..7].copy_from_slice(b"login: ");
        7
    };
    let mut out = [0u8; MAX_USER];
    match prompt_into(h, PAM_PROMPT_ECHO_ON, &pbuf[..plen], &mut out) {
        Ok(n) if n > 0 => {
            h.user.set_bytes(&out[..n]);
            *user = h.user.cptr();
            PAM_SUCCESS
        }
        Ok(_) => PAM_USER_UNKNOWN,
        Err(e) => e,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pam_get_authtok(
    pamh: *mut c_void,
    item_type: c_int,
    authtok: *mut *const c_char,
    prompt: *const c_char,
) -> c_int {
    if authtok.is_null() {
        return PAM_SYSTEM_ERR;
    }
    *authtok = core::ptr::null();
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    let is_old = item_type == PAM_OLDAUTHTOK;
    let existing = if is_old { &h.oldauthtok } else { &h.authtok };
    if existing.set {
        *authtok = existing.cptr();
        return PAM_SUCCESS;
    }
    let p: &[u8] = if !prompt.is_null() && c_len(prompt) > 0 {
        c_slice(prompt)
    } else if is_old {
        b"Current password: "
    } else {
        b"Password: "
    };
    let mut out = [0u8; MAX_TOKEN];
    match prompt_into(h, PAM_PROMPT_ECHO_OFF, p, &mut out) {
        Ok(n) => {
            let target = if is_old { &mut h.oldauthtok } else { &mut h.authtok };
            target.set_bytes(&out[..n]);
            *authtok = target.cptr();
            PAM_SUCCESS
        }
        Err(e) => e,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pam_authenticate(pamh: *mut c_void, flags: c_int) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    if !h.user.set {
        let mut u: *const c_char = core::ptr::null();
        let rc = pam_get_user(h as *mut Handle as *mut c_void, &mut u, core::ptr::null());
        if rc != PAM_SUCCESS {
            return rc;
        }
    }
    run_stack(h, KIND_AUTH, Op::Auth, flags)
}

#[no_mangle]
pub unsafe extern "C" fn pam_setcred(pamh: *mut c_void, flags: c_int) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    run_stack(h, KIND_AUTH, Op::SetCred, flags)
}

#[no_mangle]
pub unsafe extern "C" fn pam_acct_mgmt(pamh: *mut c_void, flags: c_int) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    run_stack(h, KIND_ACCOUNT, Op::Acct, flags)
}

#[no_mangle]
pub unsafe extern "C" fn pam_open_session(pamh: *mut c_void, flags: c_int) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    run_stack(h, KIND_SESSION, Op::Open, flags)
}

#[no_mangle]
pub unsafe extern "C" fn pam_close_session(pamh: *mut c_void, flags: c_int) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    run_stack(h, KIND_SESSION, Op::Close, flags)
}

#[no_mangle]
pub unsafe extern "C" fn pam_chauthtok(pamh: *mut c_void, flags: c_int) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    let rc = run_stack(h, KIND_PASSWORD, Op::Change, flags | PAM_PRELIM_CHECK);
    if rc != PAM_SUCCESS {
        return rc;
    }
    // The update pass must ask for a new token, not reuse the old one that a
    // preceding authentication module may have stored in PAM_AUTHTOK.
    let _ = pam_set_item(
        h as *mut Handle as *mut c_void,
        PAM_AUTHTOK,
        core::ptr::null(),
    );
    run_stack(h, KIND_PASSWORD, Op::Change, flags | PAM_UPDATE_AUTHTOK)
}

// ---------------------------------------------------------------------------
// native extensions used by modules and dm
// ---------------------------------------------------------------------------

#[no_mangle]
pub unsafe extern "C" fn pam_error(pamh: *mut c_void, msg: *const c_char) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    let mut out = [0u8; MAX_TOKEN];
    match converse_one(h, PAM_ERROR_MSG, c_slice(msg), &mut out) {
        Ok(_) => PAM_SUCCESS,
        Err(e) => e,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pam_info(pamh: *mut c_void, msg: *const c_char) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    let mut out = [0u8; MAX_TOKEN];
    match converse_one(h, PAM_TEXT_INFO, c_slice(msg), &mut out) {
        Ok(_) => PAM_SUCCESS,
        Err(e) => e,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pam_putenv(pamh: *mut c_void, name_value: *const c_char) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    let bytes = c_slice(name_value);
    let Some(eqpos) = bytes.iter().position(|&c| c == b'=') else {
        return PAM_BAD_ITEM;
    };
    if eqpos == 0 || bytes.len() >= MAX_ENV_LEN {
        return PAM_BAD_ITEM;
    }
    let name = &bytes[..eqpos];
    for i in 0..h.nenv {
        if h.env[i].used && eq(h.env[i].name(), name) {
            h.env[i].buf = [0; MAX_ENV_LEN];
            h.env[i].buf[..bytes.len()].copy_from_slice(bytes);
            h.env[i].len = bytes.len();
            return PAM_SUCCESS;
        }
    }
    if h.nenv >= MAX_ENV {
        return PAM_BUF_ERR;
    }
    let i = h.nenv;
    h.env[i].buf = [0; MAX_ENV_LEN];
    h.env[i].buf[..bytes.len()].copy_from_slice(bytes);
    h.env[i].len = bytes.len();
    h.env[i].used = true;
    h.nenv += 1;
    PAM_SUCCESS
}

#[no_mangle]
pub unsafe extern "C" fn pam_getenv(pamh: *mut c_void, name: *const c_char) -> *const c_char {
    let Some(h) = handle(pamh) else {
        return core::ptr::null();
    };
    let want = c_slice(name);
    for i in 0..h.nenv {
        if h.env[i].used && eq(h.env[i].name(), want) {
            return h.env[i].value_ptr();
        }
    }
    core::ptr::null()
}

/// Linux-PAM's `pam_getenvlist` would allocate a NULL-terminated array.  The
/// native ABI has no caller-compatible allocator contract, so this bounded
/// implementation reports "not supported" instead of returning memory the
/// caller cannot free.
#[no_mangle]
pub unsafe extern "C" fn pam_getenvlist(_pamh: *mut c_void) -> *mut *mut c_char {
    core::ptr::null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn pam_strerror(_pamh: *mut c_void, errnum: c_int) -> *const c_char {
    let s: &[u8] = match errnum {
        PAM_SUCCESS => b"Success\0",
        PAM_OPEN_ERR => b"Could not open configuration\0",
        PAM_SYMBOL_ERR => b"Symbol error\0",
        PAM_SERVICE_ERR => b"Service error\0",
        PAM_SYSTEM_ERR => b"System error\0",
        PAM_BUF_ERR => b"Memory buffer error\0",
        PAM_PERM_DENIED => b"Permission denied\0",
        PAM_AUTH_ERR => b"Authentication failure\0",
        PAM_CRED_INSUFFICIENT => b"Insufficient credentials\0",
        PAM_AUTHINFO_UNAVAIL => b"Authentication service unavailable\0",
        PAM_USER_UNKNOWN => b"Unknown user\0",
        PAM_MAXTRIES => b"Maximum number of tries exceeded\0",
        PAM_NEW_AUTHTOK_REQD => b"New authentication token required\0",
        PAM_ACCT_EXPIRED => b"Account expired\0",
        PAM_SESSION_ERR => b"Session error\0",
        PAM_CRED_UNAVAIL => b"Credentials unavailable\0",
        PAM_CRED_EXPIRED => b"Credentials expired\0",
        PAM_CRED_ERR => b"Credential error\0",
        PAM_NO_MODULE_DATA => b"No module data\0",
        PAM_CONV_ERR => b"Conversation error\0",
        PAM_AUTHTOK_ERR => b"Authentication token error\0",
        PAM_AUTHTOK_RECOVERY_ERR => b"Authentication token recovery error\0",
        PAM_AUTHTOK_LOCK_BUSY => b"Authentication token lock busy\0",
        PAM_AUTHTOK_DISABLE_AGING => b"Authentication token aging disabled\0",
        PAM_TRY_AGAIN => b"Try again\0",
        PAM_IGNORE => b"Ignore\0",
        PAM_ABORT => b"Abort\0",
        PAM_AUTHTOK_EXPIRED => b"Authentication token expired\0",
        PAM_MODULE_UNKNOWN => b"Unknown module\0",
        PAM_BAD_ITEM => b"Bad item\0",
        PAM_CONV_AGAIN => b"Conversation again\0",
        PAM_INCOMPLETE => b"Incomplete\0",
        _ => b"Unknown PAM error\0",
    };
    s.as_ptr() as *const c_char
}

// ---------------------------------------------------------------------------
// DSO bookkeeping
// ---------------------------------------------------------------------------

/// `userlib.rs` supplies the native `_start` entry point; a shared library is
/// never entered there, but the symbol reference must resolve.  This stub is
/// intentionally unreachable.
#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
