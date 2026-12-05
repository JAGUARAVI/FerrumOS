//! `libpam.so.0`: the native FerrumOS PAM implementation.
//!
//! The client-facing ABI is the ordinary Linux-PAM one (`pam_start`,
//! `pam_end`, `pam_authenticate`, `pam_setcred`, `pam_open_session`,
//! `pam_close_session`, `pam_chauthtok`, items, conversation, `pam_strerror`,
//! `pam_get_user`).  The module side is native: FerrumOS has no `dlopen`, so
//! the twenty-one module DSOs are DT_NEEDED dependencies of this library and
//! each exports one `FERRUM_PAM_MODULE_*` descriptor.
//! `/etc/pam.d/<service>` (or the writable `/disk/etc/pam.d/<service>` seed)
//! selects which descriptor runs and in which control order.  The parser
//! implements include, substack, the four simple controls and Linux-PAM's
//! bracketed controls (`success=done`, `default=ignore`, numeric jumps, ...).
//!
//! Deliberate limits, stated rather than hidden:
//!   * no `.so` discovery by name at runtime (the module set is fixed and
//!     loaded with this library);
//!   * no Linux PAM module ABI (`pam_sm_*`/`dlopen`), `pam_exec`,
//!     `pam_selinux` or LSM; unknown module names fail closed with
//!     PAM_MODULE_UNKNOWN;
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
const MAX_RULES: usize = 96;
const MAX_RULE_ARGS: usize = 6;
const MAX_ARG_LEN: usize = 96;
const MAX_SERVICE: usize = 64;
const MAX_USER: usize = 64;
const MAX_TTY: usize = 64;
const MAX_RHOST: usize = 128;
const MAX_RUSER: usize = 64;
const MAX_PROMPT: usize = 64;
const MAX_TOKEN: usize = 256;
const MAX_ENV: usize = 64;
const MAX_ENV_LEN: usize = 256;
const MAX_CONFIG: usize = 16384;
const MAX_INCLUDE_DEPTH: usize = 6;

const KIND_AUTH: u8 = 0;
const KIND_ACCOUNT: u8 = 1;
const KIND_PASSWORD: u8 = 2;
const KIND_SESSION: u8 = 3;

// Control actions, matching Linux-PAM's pam_dispatch action model.  The
// numeric values are private to this library; `ACT_JUMP + n` means "skip the
// next n entries of this management group".  `ACT_UNDEF` marks an unset
// bracketed status until the default action is filled in.
const ACT_IGNORE: u8 = 0;
const ACT_OK: u8 = 1;
const ACT_DONE: u8 = 2;
const ACT_BAD: u8 = 3;
const ACT_DIE: u8 = 4;
const ACT_RESET: u8 = 5;
const ACT_JUMP: u8 = 8;
const ACT_UNDEF: u8 = 0xff;
const MAX_JUMP: u8 = 48;
const PAM_RETURN_VALUES: usize = 32;

const MOD_UNIX: u8 = 0;
const MOD_PERMIT: u8 = 1;
const MOD_DENY: u8 = 2;
const MOD_LIMITS: u8 = 3;
const MOD_ENV: u8 = 4;
const MOD_NOLOGIN: u8 = 5;
const MOD_SYSTEMD: u8 = 6;
const MOD_LOGINUID: u8 = 7;
const MOD_SECURETTY: u8 = 8;
const MOD_MOTD: u8 = 9;
const MOD_MAIL: u8 = 10;
const MOD_UMASK: u8 = 11;
const MOD_FAILLOCK: u8 = 12;
const MOD_PWQUALITY: u8 = 13;
const MOD_KEYINIT: u8 = 14;
const MOD_GNOME_KEYRING: u8 = 15;
const MOD_ACCESS: u8 = 16;
const MOD_TIME: u8 = 17;
const MOD_GROUP: u8 = 18;
const MOD_FAILDELAY: u8 = 19;
const MOD_MKHOMEDIR: u8 = 20;
const MOD_SUBSTACK: u8 = 0xfe;
const MOD_COUNT: usize = 21;

// ---------------------------------------------------------------------------
// fixed-size handle
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Control {
    /// Action for each PAM return code (0..31).  `ACT_UNDEF` marks a status
    /// that was not named by a bracketed control; those use `default_action`.
    actions: [u8; PAM_RETURN_VALUES],
    default_action: u8,
}

impl Control {
    const fn simple(actions: [u8; PAM_RETURN_VALUES], default_action: u8) -> Self {
        Control { actions, default_action }
    }

    fn action(&self, rc: c_int) -> u8 {
        if rc >= 0 && (rc as usize) < PAM_RETURN_VALUES {
            let a = self.actions[rc as usize];
            if a != ACT_UNDEF {
                return a;
            }
        }
        self.default_action
    }
}

const fn simple_control(required: bool, requisite: bool, sufficient: bool, optional: bool) -> Control {
    let mut a = [ACT_BAD; PAM_RETURN_VALUES];
    let mut default = ACT_BAD;
    if required {
        a[PAM_SUCCESS as usize] = ACT_OK;
        a[PAM_NEW_AUTHTOK_REQD as usize] = ACT_OK;
        a[PAM_IGNORE as usize] = ACT_IGNORE;
    } else if requisite {
        a[PAM_SUCCESS as usize] = ACT_OK;
        a[PAM_NEW_AUTHTOK_REQD as usize] = ACT_OK;
        a[PAM_IGNORE as usize] = ACT_IGNORE;
        default = ACT_DIE;
    } else if sufficient {
        let mut i = 0usize;
        while i < PAM_RETURN_VALUES {
            a[i] = ACT_IGNORE;
            i += 1;
        }
        a[PAM_SUCCESS as usize] = ACT_DONE;
        a[PAM_NEW_AUTHTOK_REQD as usize] = ACT_DONE;
        default = ACT_IGNORE;
    } else {
        let mut i = 0usize;
        while i < PAM_RETURN_VALUES {
            a[i] = ACT_IGNORE;
            i += 1;
        }
        a[PAM_SUCCESS as usize] = ACT_OK;
        a[PAM_NEW_AUTHTOK_REQD as usize] = ACT_OK;
        default = ACT_IGNORE;
    }
    let _ = optional;
    Control::simple(a, default)
}

#[derive(Clone, Copy)]
struct Rule {
    kind: u8,
    control: Control,
    module: u8,
    silent: bool,
    /// Substack nesting level: 0 is the service stack, 1 is the body of the
    /// first enclosing `substack` line, and so on.  Include lines are copied
    /// at the caller's level.
    depth: u8,
    nargs: u8,
    args: [[u8; MAX_ARG_LEN]; MAX_RULE_ARGS],
}

impl Rule {
    const fn empty() -> Self {
        Rule {
            kind: 0,
            control: simple_control(true, false, false, false),
            module: MOD_DENY,
            silent: false,
            depth: 0,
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

const MAX_MODULE_DATA: usize = 16;

#[derive(Clone, Copy)]
struct ModuleData {
    name: [u8; 48],
    name_len: usize,
    used: bool,
    data: *mut c_void,
    cleanup: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, c_int)>,
}

impl ModuleData {
    const fn empty() -> Self {
        ModuleData {
            name: [0; 48],
            name_len: 0,
            used: false,
            data: core::ptr::null_mut(),
            cleanup: None,
        }
    }
    fn matches(&self, key: &[u8]) -> bool {
        self.used && self.name_len == key.len() && &self.name[..self.name_len] == key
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
    /// True only while a module entry point is running.  Linux-PAM keeps
    /// PAM_AUTHTOK/PAM_OLDAUTHTOK inaccessible to application code and this
    /// flag is the equivalent of its `__PAM_FROM_MODULE` state.
    from_module: bool,
    rules: [Rule; MAX_RULES],
    nrules: usize,
    config_err: c_int,
    env: [EnvEntry; MAX_ENV],
    nenv: usize,
    /// Stable pointer array returned by the FerrumOS-native
    /// `pam_ferrum_getenvlist`; entries point into `env` and stay valid until
    /// `pam_end`/the next environment mutation.
    env_ptrs: [*mut c_char; MAX_ENV + 1],
    /// Module-private data slots.  Linux-PAM stores these per handle and the
    /// owning module's cleanup runs at `pam_end` (or replacement).
    module_data: [ModuleData; MAX_MODULE_DATA],
    /// Set while the stack is running so `pam_get_data`/`pam_set_data` only
    /// succeed from inside a module entry point, matching Linux-PAM.
    from_module_chain: bool,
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
            from_module: false,
            rules: [Rule::empty(); MAX_RULES],
            nrules: 0,
            config_err: 0,
            env: [EnvEntry::empty(); MAX_ENV],
            nenv: 0,
            env_ptrs: [core::ptr::null_mut(); MAX_ENV + 1],
            module_data: [ModuleData::empty(); MAX_MODULE_DATA],
            from_module_chain: false,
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

fn status_code(name: &[u8]) -> Option<usize> {
    Some(match name {
        b"success" => PAM_SUCCESS as usize,
        b"open_err" => PAM_OPEN_ERR as usize,
        b"symbol_err" => PAM_SYMBOL_ERR as usize,
        b"service_err" => PAM_SERVICE_ERR as usize,
        b"system_err" => PAM_SYSTEM_ERR as usize,
        b"buf_err" => PAM_BUF_ERR as usize,
        b"perm_denied" => PAM_PERM_DENIED as usize,
        b"auth_err" => PAM_AUTH_ERR as usize,
        b"cred_insufficient" => PAM_CRED_INSUFFICIENT as usize,
        b"authinfo_unavail" => PAM_AUTHINFO_UNAVAIL as usize,
        b"user_unknown" => PAM_USER_UNKNOWN as usize,
        b"maxtries" => PAM_MAXTRIES as usize,
        b"new_authtok_reqd" => PAM_NEW_AUTHTOK_REQD as usize,
        b"acct_expired" => PAM_ACCT_EXPIRED as usize,
        b"session_err" => PAM_SESSION_ERR as usize,
        b"cred_unavail" => PAM_CRED_UNAVAIL as usize,
        b"cred_expired" => PAM_CRED_EXPIRED as usize,
        b"cred_err" => PAM_CRED_ERR as usize,
        b"no_module_data" => PAM_NO_MODULE_DATA as usize,
        b"conv_err" => PAM_CONV_ERR as usize,
        b"authtok_err" => PAM_AUTHTOK_ERR as usize,
        b"authtok_recover_err" => PAM_AUTHTOK_RECOVERY_ERR as usize,
        b"authtok_lock_busy" => PAM_AUTHTOK_LOCK_BUSY as usize,
        b"authtok_disable_aging" => PAM_AUTHTOK_DISABLE_AGING as usize,
        b"try_again" => PAM_TRY_AGAIN as usize,
        b"ignore" => PAM_IGNORE as usize,
        b"abort" => PAM_ABORT as usize,
        b"authtok_expired" => PAM_AUTHTOK_EXPIRED as usize,
        b"module_unknown" => PAM_MODULE_UNKNOWN as usize,
        b"bad_item" => PAM_BAD_ITEM as usize,
        b"conv_again" => PAM_CONV_AGAIN as usize,
        b"incomplete" => PAM_INCOMPLETE as usize,
        _ => return None,
    })
}

fn parse_action(tok: &[u8]) -> Option<u8> {
    match tok {
        b"ignore" => Some(ACT_IGNORE),
        b"ok" => Some(ACT_OK),
        b"done" => Some(ACT_DONE),
        b"bad" => Some(ACT_BAD),
        b"die" => Some(ACT_DIE),
        b"reset" => Some(ACT_RESET),
        _ => {
            let n = parse_u32_bytes(tok)?;
            if n == 0 || n > MAX_JUMP as u32 {
                return None;
            }
            Some(ACT_JUMP + n as u8)
        }
    }
}

fn parse_u32_bytes(s: &[u8]) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(v)
}

/// Parse `required`, `requisite`, `sufficient`, `optional` or the Linux-PAM
/// bracketed form `[success=done new_authtok_reqd=done default=ignore]`.
fn parse_control(tok: &[u8]) -> Option<Control> {
    match tok {
        b"required" => return Some(simple_control(true, false, false, false)),
        b"requisite" => return Some(simple_control(false, true, false, false)),
        b"sufficient" => return Some(simple_control(false, false, true, false)),
        b"optional" => return Some(simple_control(false, false, false, true)),
        _ => {}
    }
    if tok.len() < 3 || tok[0] != b'[' || tok[tok.len() - 1] != b']' {
        return None;
    }
    let body = trim(&tok[1..tok.len() - 1]);
    if body.is_empty() {
        return None;
    }
    let mut actions = [ACT_UNDEF; PAM_RETURN_VALUES];
    let mut default = ACT_UNDEF;
    for field in body.split(|&c| c == b' ' || c == b'\t') {
        let field = trim(field);
        if field.is_empty() {
            continue;
        }
        let Some(eq) = field.iter().position(|&c| c == b'=') else {
            return None;
        };
        let key = trim(&field[..eq]);
        let value = trim(&field[eq + 1..]);
        let action = parse_action(value)?;
        if key == b"default" {
            default = action;
        } else {
            let status = status_code(key)?;
            actions[status] = action;
        }
    }
    if default == ACT_UNDEF {
        // Linux-PAM fills every unnamed status with `bad` unless `default=`
        // says otherwise.
        default = ACT_BAD;
    }
    for slot in actions.iter_mut() {
        if *slot == ACT_UNDEF {
            *slot = default;
        }
    }
    Some(Control::simple(actions, default))
}

/// Strip a module path down to its FerrumOS registry name.  Both
/// `/lib/security/pam_unix.so` and `pam_unix.so` are accepted; the module
/// bytes themselves come from the DT_NEEDED set (there is no dlopen).
fn parse_module(tok: &[u8]) -> Option<u8> {
    let base = match tok.iter().rposition(|&c| c == b'/') {
        Some(i) => &tok[i + 1..],
        None => tok,
    };
    let mut t = base;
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
        b"systemd" => Some(MOD_SYSTEMD),
        b"loginuid" => Some(MOD_LOGINUID),
        b"securetty" => Some(MOD_SECURETTY),
        b"motd" => Some(MOD_MOTD),
        b"mail" => Some(MOD_MAIL),
        b"umask" => Some(MOD_UMASK),
        b"faillock" | b"tally2" | b"tally" => Some(MOD_FAILLOCK),
        b"pwquality" | b"cracklib" => Some(MOD_PWQUALITY),
        b"keyinit" => Some(MOD_KEYINIT),
        b"gnome_keyring" => Some(MOD_GNOME_KEYRING),
        b"access" => Some(MOD_ACCESS),
        b"time" => Some(MOD_TIME),
        b"group" => Some(MOD_GROUP),
        b"faildelay" => Some(MOD_FAILDELAY),
        b"mkhomedir" => Some(MOD_MKHOMEDIR),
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

fn service_path(service: &[u8], out: &mut [u8; 192]) -> Option<usize> {
    if service.is_empty() {
        return None;
    }
    if service[0] == b'/' {
        if service.len() >= out.len() {
            return None;
        }
        out[..service.len()].copy_from_slice(service);
        let fd = open(&out[..service.len()], O_RDONLY);
        if fd >= 0 {
            close(fd as usize);
            return Some(service.len());
        }
        return None;
    }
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

/// Split a pam.d line into tokens while keeping a bracketed control together
/// even though it contains spaces.
fn tokenize<'a>(line: &'a [u8], toks: &mut [&'a [u8]; 24]) -> Option<usize> {
    let mut nt = 0usize;
    let mut i = 0usize;
    while i < line.len() {
        while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
            i += 1;
        }
        if i >= line.len() {
            break;
        }
        let start = i;
        if line[i] == b'[' {
            let mut j = i + 1;
            while j < line.len() && line[j] != b']' {
                j += 1;
            }
            if j >= line.len() {
                return None;
            }
            i = j + 1;
        } else {
            while i < line.len() && line[i] != b' ' && line[i] != b'\t' {
                i += 1;
            }
        }
        if nt >= toks.len() {
            return None;
        }
        toks[nt] = &line[start..i];
        nt += 1;
    }
    Some(nt)
}

/// Parse a pam.d file (or include target) into the flat, depth-tagged rule
/// array.  `depth` is the substack level; `only_kind` filters type-prefixed
/// includes and substacks the way Linux-PAM's loader does.
fn parse_into(
    data: &[u8],
    rules: &mut [Rule; MAX_RULES],
    count: &mut usize,
    depth: usize,
    include_level: usize,
    only_kind: Option<u8>,
) -> Result<(), c_int> {
    if include_level > MAX_INCLUDE_DEPTH || depth >= MAX_INCLUDE_DEPTH {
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
        let mut toks = [&[][..]; 24];
        let Some(nt) = tokenize(line, &mut toks) else {
            return Err(PAM_SERVICE_ERR);
        };
        if nt == 0 {
            continue;
        }
        // `@include service` and Linux-PAM's `type include service` /
        // `type substack service`.
        let mut include_name: Option<&[u8]> = None;
        let mut include_kind: Option<u8> = None;
        let mut is_substack = false;
        if toks[0] == b"@include" {
            if nt != 2 {
                return Err(PAM_SERVICE_ERR);
            }
            include_name = Some(toks[1]);
        } else if nt >= 3 && (toks[1] == b"include" || toks[1] == b"substack") {
            let Some((kind, _silent)) = parse_kind(toks[0]) else {
                return Err(PAM_SERVICE_ERR);
            };
            include_kind = Some(kind);
            include_name = Some(toks[2]);
            is_substack = toks[1] == b"substack";
        }
        if let Some(name) = include_name {
            let mut path = [0u8; 192];
            let Some(plen) = service_path(name, &mut path) else {
                return Err(PAM_SERVICE_ERR);
            };
            let mut buf = [0u8; MAX_CONFIG];
            let Some(n) = read_file(&path[..plen], &mut buf) else {
                return Err(PAM_SERVICE_ERR);
            };
            if is_substack {
                if *count >= MAX_RULES {
                    return Err(PAM_SERVICE_ERR);
                }
                let mut marker = Rule::empty();
                marker.kind = include_kind.unwrap_or(KIND_AUTH);
                // Included modules carry their own controls; the marker
                // bounds the nested scope and counts as one entry.
                marker.control = simple_control(true, false, false, false);
                marker.module = MOD_SUBSTACK;
                marker.depth = depth as u8;
                rules[*count] = marker;
                *count += 1;
                parse_into(
                    &buf[..n],
                    rules,
                    count,
                    depth + 1,
                    include_level + 1,
                    include_kind,
                )?;
            } else {
                parse_into(
                    &buf[..n],
                    rules,
                    count,
                    depth,
                    include_level + 1,
                    include_kind,
                )?;
            }
            continue;
        }
        if nt < 3 {
            return Err(PAM_SERVICE_ERR);
        }
        let Some((kind, silent)) = parse_kind(toks[0]) else {
            return Err(PAM_SERVICE_ERR);
        };
        if let Some(want) = only_kind {
            if kind != want {
                continue;
            }
        }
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
        rule.depth = depth as u8;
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
    let mut path = [0u8; 192];
    let Some(plen) = service_path(service, &mut path) else {
        return Err(PAM_SERVICE_ERR);
    };
    let mut buf = [0u8; MAX_CONFIG];
    let Some(n) = read_file(&path[..plen], &mut buf) else {
        return Err(PAM_SERVICE_ERR);
    };
    h.nrules = 0;
    parse_into(&buf[..n], &mut h.rules, &mut h.nrules, 0, 0, None)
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
    static FERRUM_PAM_MODULE_SYSTEMD: PamModule;
    static FERRUM_PAM_MODULE_LOGINUID: PamModule;
    static FERRUM_PAM_MODULE_SECURETTY: PamModule;
    static FERRUM_PAM_MODULE_MOTD: PamModule;
    static FERRUM_PAM_MODULE_MAIL: PamModule;
    static FERRUM_PAM_MODULE_UMASK: PamModule;
    static FERRUM_PAM_MODULE_FAILLOCK: PamModule;
    static FERRUM_PAM_MODULE_PWQUALITY: PamModule;
    static FERRUM_PAM_MODULE_KEYINIT: PamModule;
    static FERRUM_PAM_MODULE_GNOME_KEYRING: PamModule;
    static FERRUM_PAM_MODULE_ACCESS: PamModule;
    static FERRUM_PAM_MODULE_TIME: PamModule;
    static FERRUM_PAM_MODULE_GROUP: PamModule;
    static FERRUM_PAM_MODULE_FAILDELAY: PamModule;
    static FERRUM_PAM_MODULE_MKHOMEDIR: PamModule;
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
            MOD_SYSTEMD => core::ptr::addr_of!(FERRUM_PAM_MODULE_SYSTEMD),
            MOD_LOGINUID => core::ptr::addr_of!(FERRUM_PAM_MODULE_LOGINUID),
            MOD_SECURETTY => core::ptr::addr_of!(FERRUM_PAM_MODULE_SECURETTY),
            MOD_MOTD => core::ptr::addr_of!(FERRUM_PAM_MODULE_MOTD),
            MOD_MAIL => core::ptr::addr_of!(FERRUM_PAM_MODULE_MAIL),
            MOD_UMASK => core::ptr::addr_of!(FERRUM_PAM_MODULE_UMASK),
            MOD_FAILLOCK => core::ptr::addr_of!(FERRUM_PAM_MODULE_FAILLOCK),
            MOD_PWQUALITY => core::ptr::addr_of!(FERRUM_PAM_MODULE_PWQUALITY),
            MOD_KEYINIT => core::ptr::addr_of!(FERRUM_PAM_MODULE_KEYINIT),
            MOD_GNOME_KEYRING => core::ptr::addr_of!(FERRUM_PAM_MODULE_GNOME_KEYRING),
            MOD_ACCESS => core::ptr::addr_of!(FERRUM_PAM_MODULE_ACCESS),
            MOD_TIME => core::ptr::addr_of!(FERRUM_PAM_MODULE_TIME),
            MOD_GROUP => core::ptr::addr_of!(FERRUM_PAM_MODULE_GROUP),
            MOD_FAILDELAY => core::ptr::addr_of!(FERRUM_PAM_MODULE_FAILDELAY),
            MOD_MKHOMEDIR => core::ptr::addr_of!(FERRUM_PAM_MODULE_MKHOMEDIR),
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

/// Result accumulator with Linux-PAM's impression/status semantics.
#[derive(Clone, Copy)]
struct StackState {
    impression: i8,
    status: c_int,
}

impl StackState {
    const fn new() -> Self {
        StackState { impression: 0, status: PAM_PERM_DENIED }
    }
}

fn invoke(
    h: &mut Handle,
    rule: &Rule,
    op: Op,
    flags: c_int,
) -> c_int {
    let Some(mp) = module_ptr(rule.module) else {
        return PAM_MODULE_UNKNOWN;
    };
    let Some(func) = module_fn(mp, op) else {
        // A module that does not implement this management group is a
        // successful no-op in this native module ABI; every in-tree module
        // defines all six entry points anyway.
        return PAM_SUCCESS;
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
    let hp = h as *mut Handle as *mut c_void;
    h.from_module = true;
    let rc = unsafe { func(hp, call_flags, argv.as_mut_ptr()) };
    h.from_module = false;
    rc
}

/// First index after the substack/module entry at `i` at `depth`.  A substack
/// marker owns every following rule with a greater depth.
fn next_entry(rules: &[Rule], i: usize, end: usize, depth: u8) -> usize {
    if rules[i].module != MOD_SUBSTACK || rules[i].depth != depth {
        return i + 1;
    }
    let mut j = i + 1;
    while j < end && rules[j].depth > depth {
        j += 1;
    }
    j
}

/// Evaluate one scope (`depth`) of a management group.  Substack markers
/// recurse into their nested rules and fold the child result through the
/// marker's control, which is the documented Linux-PAM substack contract.
/// Returns the accumulated status and whether a `done`/jump decision was made.
fn eval_scope(
    h: &mut Handle,
    kind: u8,
    op: Op,
    flags: c_int,
    start: usize,
    end: usize,
    depth: u8,
) -> c_int {
    let mut state = StackState::new();
    let mut any = false;
    let mut skip = 0u8;
    let mut i = start;
    while i < end {
        if h.rules[i].depth < depth {
            break;
        }
        if h.rules[i].depth != depth {
            i += 1;
            continue;
        }
        let is_marker = h.rules[i].module == MOD_SUBSTACK;
        let next = next_entry(&h.rules, i, end, depth);
        let rule = h.rules[i];
        if rule.kind != kind {
            i = next;
            continue;
        }
        if skip > 0 {
            skip -= 1;
            i = next;
            continue;
        }
        any = true;
        let rc = if is_marker {
            eval_scope(h, kind, op, flags, i + 1, next, depth + 1)
        } else {
            invoke(h, &rule, op, flags)
        };
        if op == Op::Change && flags & PAM_UPDATE_AUTHTOK != 0
            && rc != PAM_SUCCESS && rc != PAM_IGNORE
        {
            // The update pass mutates the credential database.  Stop before a
            // later module can write a token that an earlier quality/policy
            // module rejected.
            return rc;
        }
        let action = rule.control.action(rc);
        match action {
            ACT_IGNORE => {}
            ACT_OK | ACT_DONE => {
                if state.impression == 0
                    || (state.impression > 0 && state.status == PAM_SUCCESS)
                {
                    state.impression = 1;
                    state.status = rc;
                }
                if action == ACT_DONE {
                    // Linux-PAM's `done` jumps straight to the decision, even
                    // when an earlier module left a negative impression: the
                    // accumulated status is returned and no later entry may
                    // reset it.
                    break;
                }
            }
            ACT_BAD | ACT_DIE => {
                if state.impression >= 0 {
                    state.impression = -1;
                    state.status = if rc == PAM_IGNORE { PAM_PERM_DENIED } else { rc };
                }
                if action == ACT_DIE {
                    return state.status;
                }
            }
            ACT_RESET => {
                state = StackState::new();
            }
            _ => {
                // Jump action: count only entries of this management group.
                let n = action.saturating_sub(ACT_JUMP);
                skip = n.min(MAX_JUMP);
            }
        }
        i = next;
    }
    if skip != 0 {
        // A jump past the end of the stack is a configuration error, matching
        // Linux-PAM's "bad jump in stack" failure.
        state.impression = -1;
        state.status = PAM_PERM_DENIED;
    }
    if !any {
        return PAM_PERM_DENIED;
    }
    if state.status == PAM_SUCCESS && state.impression <= 0 {
        state.status = PAM_PERM_DENIED;
    }
    state.status
}

fn run_stack(h: &mut Handle, kind: u8, op: Op, flags: c_int) -> c_int {
    if h.config_err != 0 {
        return h.config_err;
    }
    // A service with no rules for this group is a configuration error, not an
    // implicit allow.
    if !h.rules[..h.nrules].iter().any(|r| r.kind == kind) {
        return PAM_SERVICE_ERR;
    }
    h.from_module_chain = true;
    let rc = eval_scope(h, kind, op, flags, 0, h.nrules, 0);
    h.from_module_chain = false;
    rc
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
        // Informational messages expect no reply: a conversation function may
        // (and this kit's client does) leave resp NULL for PAM_TEXT_INFO and
        // PAM_ERROR_MSG.  Linux-PAM treats that as success; returning
        // PAM_CONV_ERR here made pam_motd/pam_mail's pam_info() fail after the
        // text had already been printed, so the log showed unprefixed text
        // followed by a spurious "Authentication failure".
        if style == PAM_TEXT_INFO || style == PAM_ERROR_MSG {
            out[0] = 0;
            return Ok(0);
        }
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

fn lowercase_bytes(buf: &mut [u8], len: usize) {
    for b in &mut buf[..len] {
        if b.is_ascii_uppercase() {
            *b = b.to_ascii_lowercase();
        }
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
    h.user_prompt.set_bytes(b"login:");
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
    // Run each module's cleanup in Linux-PAM's reverse-registration order.
    let mut i = MAX_MODULE_DATA;
    while i > 0 {
        i -= 1;
        let slot = h.module_data[i];
        if slot.used {
            if let Some(f) = slot.cleanup {
                f(pamh, slot.data, status);
            }
            h.module_data[i] = ModuleData::empty();
        }
    }
    h.used = false;
    h.service.clear();
    h.user.clear();
    h.tty.clear();
    h.rhost.clear();
    h.ruser.clear();
    h.authtok.clear();
    h.oldauthtok.clear();
    h.conv = PamConv::empty();
    h.from_module = false;
    h.nrules = 0;
    h.config_err = 0;
    h.nenv = 0;
    h.from_module_chain = false;
    status
}

#[no_mangle]
pub unsafe extern "C" fn pam_get_item(
    pamh: *mut c_void,
    item_type: c_int,
    item: *mut *const c_void,
) -> c_int {
    if item.is_null() {
        // Linux-PAM reports a missing result pointer as permission denied.
        return PAM_PERM_DENIED;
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
        // Linux-PAM exposes the fail delay only to modules; an application
        // gets PAM_SUCCESS with a NULL item rather than the live value.
        if h.from_module {
            *item = &h.fail_delay as *const c_int as *const c_void;
        }
        return PAM_SUCCESS;
    }
    // The token items are module-private in Linux-PAM.  An application gets
    // PAM_BAD_ITEM whether or not a module has stored a token.
    if (item_type == PAM_AUTHTOK || item_type == PAM_OLDAUTHTOK) && !h.from_module {
        return PAM_BAD_ITEM;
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
            // Linux-PAM refuses to clear the conversation function.
            return PAM_PERM_DENIED;
        }
        h.conv = *(item as *const PamConv);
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
    if (item_type == PAM_AUTHTOK || item_type == PAM_OLDAUTHTOK) && !h.from_module {
        // Applications must supply passwords through the conversation, not
        // by writing the module-private token items.
        return PAM_BAD_ITEM;
    }
    if item_type == PAM_SERVICE {
        if item.is_null() {
            h.service.clear();
        } else {
            let bytes = c_slice(item as *const c_char);
            h.service.set_bytes(bytes);
            lowercase_bytes(&mut h.service.buf, h.service.len);
        }
        // Linux-PAM marks the handler chain stale; reload it before the next
        // management call rather than keeping the old service's rules.
        let mut svc = [0u8; MAX_SERVICE];
        let sl = h.service.len.min(MAX_SERVICE);
        svc[..sl].copy_from_slice(&h.service.buf[..sl]);
        h.config_err = load_config(h, &svc[..sl]).err().unwrap_or(0);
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
    if h.conv.conv.is_none() {
        return PAM_SYSTEM_ERR;
    }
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
        pbuf[..6].copy_from_slice(b"login:");
        6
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
    if !h.from_module {
        // pam_get_authtok is a module entry point in Linux-PAM.
        return PAM_BAD_ITEM;
    }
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
    let rc = run_stack(h, KIND_AUTH, Op::Auth, flags);
    // Linux-PAM honours PAM_FAIL_DELAY after a failed authentication: the
    // application sleeps before it can retry or report the failure.  The
    // delay is a bounded microsecond count so a policy file cannot wedge a
    // login path (pam_faildelay caps it at 5 s).
    if rc != PAM_SUCCESS && h.fail_delay > 0 {
        let us = (h.fail_delay as u64).min(5_000_000);
        // Native sleep is millisecond-granular; round up so a short delay is
        // not silently dropped.
        let ms = (us + 999) / 1000;
        sleep(ms);
    }
    rc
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
    h.authtok.clear();
    h.oldauthtok.clear();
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
        // Linux-PAM uses "NAME" without '=' to unset the entry.
        if bytes.is_empty() || bytes.len() >= MAX_ENV_LEN || bytes.contains(&0) {
            return PAM_BAD_ITEM;
        }
        let mut i = 0usize;
        while i < h.nenv {
            if h.env[i].used && eq(h.env[i].name(), bytes) {
                for j in i..h.nenv.saturating_sub(1) {
                    h.env[j] = h.env[j + 1];
                }
                h.nenv -= 1;
                h.env[h.nenv] = EnvEntry::empty();
                return PAM_SUCCESS;
            }
            i += 1;
        }
        return PAM_SUCCESS;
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
/// caller cannot free.  Native FerrumOS session managers use
/// `pam_ferrum_getenvlist` below, whose ownership is explicit.
#[no_mangle]
pub unsafe extern "C" fn pam_getenvlist(_pamh: *mut c_void) -> *mut *mut c_char {
    core::ptr::null_mut()
}

/// FerrumOS-native environment enumeration (not a Linux-PAM symbol).
///
/// Returns a NULL-terminated array of `NAME=value` pointers into the PAM
/// handle.  The array and strings are owned by the handle: the caller must
/// not free or modify them, and they remain valid until `pam_end` or the next
/// `pam_putenv` mutation.  This gives the native display manager the complete
/// PAM session environment without pretending to implement Linux-PAM's
/// malloc/free ownership contract.
#[no_mangle]
pub unsafe extern "C" fn pam_ferrum_getenvlist(pamh: *mut c_void) -> *mut *mut c_char {
    let Some(h) = handle(pamh) else {
        return core::ptr::null_mut();
    };
    let mut k = 0usize;
    let mut i = 0usize;
    while i < h.nenv && k < MAX_ENV {
        if h.env[i].used {
            h.env_ptrs[k] = h.env[i].buf.as_mut_ptr() as *mut c_char;
            k += 1;
        }
        i += 1;
    }
    h.env_ptrs[k] = core::ptr::null_mut();
    h.env_ptrs.as_mut_ptr()
}

#[no_mangle]
pub unsafe extern "C" fn pam_get_data(
    pamh: *mut c_void,
    module_data_name: *const c_char,
    data: *mut *const c_void,
) -> c_int {
    if data.is_null() {
        return PAM_SYSTEM_ERR;
    }
    *data = core::ptr::null();
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    if module_data_name.is_null() {
        return PAM_SYSTEM_ERR;
    }
    let key = c_slice(module_data_name);
    for slot in h.module_data.iter() {
        if slot.matches(key) {
            *data = slot.data;
            return PAM_SUCCESS;
        }
    }
    PAM_NO_MODULE_DATA
}

#[no_mangle]
pub unsafe extern "C" fn pam_set_data(
    pamh: *mut c_void,
    module_data_name: *const c_char,
    data: *mut c_void,
    cleanup: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, c_int)>,
) -> c_int {
    let Some(h) = handle(pamh) else {
        return PAM_SYSTEM_ERR;
    };
    if module_data_name.is_null() || !(h.from_module || h.from_module_chain) {
        // Linux-PAM only lets a running module attach data.
        return PAM_SYSTEM_ERR;
    }
    let key = c_slice(module_data_name);
    if key.is_empty() || key.len() >= 48 {
        return PAM_SYSTEM_ERR;
    }
    // Replacing an existing slot runs the previous cleanup with the new data,
    // which is Linux-PAM's documented behaviour.  The slot is copied out
    // first: the cleanup may set data again through this same handle.
    let hp = h as *mut Handle as *mut c_void;
    let mut free_slot = None;
    for (i, slot) in h.module_data.iter().enumerate() {
        if slot.matches(key) {
            let old = *slot;
            h.module_data[i].data = data;
            h.module_data[i].cleanup = cleanup;
            if let Some(f) = old.cleanup {
                f(hp, old.data, PAM_SUCCESS);
            }
            return PAM_SUCCESS;
        }
        if !slot.used && free_slot.is_none() {
            free_slot = Some(i);
        }
    }
    let Some(i) = free_slot else {
        return PAM_BUF_ERR;
    };
    let slot = &mut h.module_data[i];
    slot.name = [0; 48];
    slot.name[..key.len()].copy_from_slice(key);
    slot.name_len = key.len();
    slot.used = true;
    slot.data = data;
    slot.cleanup = cleanup;
    PAM_SUCCESS
}

/// Linux-PAM's `pam_get_user`/`pam_get_authtok` are module-facing helpers but
/// the library also exports `pam_get_item(PAM_FAIL_DELAY)`; `pam_misc`'s
/// `pam_misc_setenv` equivalent is `pam_putenv` above.  This symbol exists so
/// a client that links `-lpam_misc` sees the name; it is the documented
/// FerrumOS failure for the unsupported `pam_misc_conv` wait loop.
#[no_mangle]
pub unsafe extern "C" fn pam_misc_conv(
    _num_msg: c_int,
    _msg: *mut *const PamMessage,
    _resp: *mut *mut PamResponse,
    _data: *mut c_void,
) -> c_int {
    PAM_CONV_ERR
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
