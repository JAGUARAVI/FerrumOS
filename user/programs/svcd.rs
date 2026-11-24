// svcd: native FerrumOS service supervisor and control server.
//
// This is a bounded M1 supervisor, not an init system:
//   * it reads a line-oriented config (at most 8 services),
//   * spawns native (`SYS_SPAWN_EX`) or Linux-ABI (`SYS_SPAWN_LINUX`)
//     children without fork,
//   * captures stdout/stderr through an AF_UNIX socketpair, writes a
//     size-bounded log to /tmp/svcd/NAME.log,
//   * reaps native children with `SYS_WAIT_STATUS(WNOHANG)` and Linux
//     children by observing the task table (`SYS_PS`) and then `SYS_WAIT`,
//   * applies a bounded respawn backoff, and
//   * serves a small line protocol on an AF_UNIX socket.
//
// No kernel ABI was added for this.  See docs/USERLAND.md for the protocol,
// the config grammar, and the explicit gaps (not PID 1, no cgroups, no
// dependency graph, no socket activation, no privilege separation).
#![no_std]
#![no_main]

include!("../userlib.rs");

use core::sync::atomic::{AtomicBool, Ordering};

// ---------------------------------------------------------------------------
// bounds
// ---------------------------------------------------------------------------

const MAX_SERVICES: usize = 8;
const NAME_MAX: usize = 24;
const PATH_MAX: usize = 120;
const ARG_MAX: usize = 48;
const MAX_ARGS: usize = 16;
const CONFIG_MAX: usize = 8192;
const LOG_CAP: usize = 8192;
const CTRL_MAX: usize = 128;
const RESPONSE_MAX: usize = 8192;
const BACKOFF_BASE_MS: u64 = 200;
const BACKOFF_MAX_MS: u64 = 5000;
const STABLE_MS: u64 = 5000;

const CONTROL_SOCKET: &[u8] = b"/run/svcd.sock";
const CONTROL_FALLBACK: &[u8] = b"/tmp/svcd.sock";
const LOG_DIR: &[u8] = b"/tmp/svcd";

// Task states returned by SYS_PS (kernel/src/sched.rs).
const TASK_ZOMBIE: u8 = 5;

// ---------------------------------------------------------------------------
// signal state
// ---------------------------------------------------------------------------

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static SIGCHLD_SEEN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_sig: u64) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

extern "C" fn on_chld(_sig: u64) {
    SIGCHLD_SEEN.store(true, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// service model
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Native,
    Linux,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    Respawn,
    Once,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Stopped,
    Running,
    Restarting,
    Exited,
    Failed,
}

impl State {
    fn name(self) -> &'static [u8] {
        match self {
            State::Stopped => b"stopped",
            State::Running => b"running",
            State::Restarting => b"restarting",
            State::Exited => b"exited",
            State::Failed => b"failed",
        }
    }
}

#[derive(Clone, Copy)]
struct Service {
    used: bool,
    name: [u8; NAME_MAX],
    name_len: usize,
    path: [u8; PATH_MAX],
    path_len: usize,
    args: [[u8; ARG_MAX]; MAX_ARGS],
    arg_len: [usize; MAX_ARGS],
    argc: usize,
    kind: Kind,
    policy: Policy,
    state: State,
    stopping: bool,
    pid: u32,
    log_initialized: bool,
    log_bytes: usize,
    log_truncated: bool,
    log_truncations: u32,
    starts: u32,
    restarts: u32,
    exits: u32,
    failures: u32,
    has_exit: bool,
    last_exit: i32,
    last_signal: u32,
    retry_level: u32,
    restart_at: u64,
    run_started: u64,
}

impl Service {
    const fn empty() -> Self {
        Service {
            used: false,
            name: [0; NAME_MAX],
            name_len: 0,
            path: [0; PATH_MAX],
            path_len: 0,
            args: [[0; ARG_MAX]; MAX_ARGS],
            arg_len: [0; MAX_ARGS],
            argc: 0,
            kind: Kind::Native,
            policy: Policy::Once,
            state: State::Stopped,
            stopping: false,
            pid: 0,
            log_initialized: false,
            log_bytes: 0,
            log_truncated: false,
            log_truncations: 0,
            starts: 0,
            restarts: 0,
            exits: 0,
            failures: 0,
            has_exit: false,
            last_exit: 0,
            last_signal: 0,
            retry_level: 0,
            restart_at: 0,
            run_started: 0,
        }
    }

    fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len]
    }

    fn path_bytes(&self) -> &[u8] {
        &self.path[..self.path_len]
    }
}

struct Daemon {
    services: [Service; MAX_SERVICES],
    count: usize,
    listen_fd: i32,
    shutting_down: bool,
}

impl Daemon {
    const fn new() -> Self {
        Daemon {
            services: [Service::empty(); MAX_SERVICES],
            count: 0,
            listen_fd: -1,
            shutting_down: false,
        }
    }

    fn find(&self, name: &[u8]) -> Option<usize> {
        let mut i = 0;
        while i < self.count {
            if self.services[i].name_bytes() == name {
                return Some(i);
            }
            i += 1;
        }
        None
    }
}

#[derive(Clone, Copy)]
enum Action {
    None,
    Start(usize),
    Stop(usize),
    Restart(usize),
    Shutdown,
}

// ---------------------------------------------------------------------------
// small helpers
// ---------------------------------------------------------------------------

fn eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

fn eq_ignore_case(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        let x = a[i].to_ascii_uppercase();
        let y = b[i].to_ascii_uppercase();
        if x != y {
            return false;
        }
        i += 1;
    }
    true
}

fn trim(mut s: &[u8]) -> &[u8] {
    while !s.is_empty() && (s[0] == b' ' || s[0] == b'\t' || s[0] == b'\r') {
        s = &s[1..];
    }
    while !s.is_empty() {
        let last = s[s.len() - 1];
        if last == b' ' || last == b'\t' || last == b'\r' {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

fn valid_name(name: &[u8]) -> bool {
    if name.is_empty() || name.len() > NAME_MAX {
        return false;
    }
    let mut i = 0;
    while i < name.len() {
        let c = name[i];
        if !(c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'-') {
            return false;
        }
        i += 1;
    }
    true
}


/// Fixed-capacity response builder.  Overflow is flagged and the buffer is
/// simply truncated; all callers stay well below RESPONSE_MAX.
struct Out {
    buf: [u8; RESPONSE_MAX],
    len: usize,
    overflow: bool,
}

impl Out {
    fn new() -> Self {
        Out {
            buf: [0; RESPONSE_MAX],
            len: 0,
            overflow: false,
        }
    }

    fn put(&mut self, s: &[u8]) {
        if self.len + s.len() > self.buf.len() {
            self.overflow = true;
            return;
        }
        self.buf[self.len..self.len + s.len()].copy_from_slice(s);
        self.len += s.len();
    }

    fn put_dec(&mut self, v: u64) {
        let mut tmp = [0u8; 24];
        let mut n = 0;
        let mut value = v;
        if value == 0 {
            self.put(b"0");
            return;
        }
        while value != 0 {
            tmp[n] = b'0' + (value % 10) as u8;
            value /= 10;
            n += 1;
        }
        let mut i = n;
        while i > 0 {
            i -= 1;
            let b = [tmp[i]];
            self.put(&b);
        }
    }

    fn put_i32(&mut self, v: i32) {
        if v < 0 {
            self.put(b"-");
            self.put_dec((-(v as i64)) as u64);
        } else {
            self.put_dec(v as u64);
        }
    }

    fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

fn append(buf: &mut [u8], pos: &mut usize, s: &[u8]) {
    let room = buf.len().saturating_sub(*pos);
    let n = s.len().min(room);
    buf[*pos..*pos + n].copy_from_slice(&s[..n]);
    *pos += n;
}

fn append_dec(buf: &mut [u8], pos: &mut usize, v: u64) {
    let mut tmp = [0u8; 24];
    let mut n = 0;
    let mut value = v;
    if value == 0 {
        append(buf, pos, b"0");
        return;
    }
    while value != 0 {
        tmp[n] = b'0' + (value % 10) as u8;
        value /= 10;
        n += 1;
    }
    while n > 0 {
        n -= 1;
        append(buf, pos, &[tmp[n]]);
    }
}

fn now_ms() -> u64 {
    uptime()
}

fn sleep_ms(ms: u64) {
    let mut left = ms;
    while left > 0 {
        let chunk = left.min(20);
        let _ = sleep(chunk);
        left -= chunk;
    }
}

// ---------------------------------------------------------------------------
// log capture
// ---------------------------------------------------------------------------

fn log_path(svc: &Service, out: &mut [u8; 128]) -> usize {
    let mut n = 0;
    append(out, &mut n, LOG_DIR);
    append(out, &mut n, b"/");
    append(out, &mut n, svc.name_bytes());
    append(out, &mut n, b".log");
    n
}

fn open_log_for_child(svc: &mut Service) -> isize {
    let mut path = [0u8; 128];
    let n = log_path(svc, &mut path);
    let mut flags = O_WRONLY | O_CREAT | O_APPEND;
    if !svc.log_initialized {
        flags |= O_TRUNC;
    }
    // No O_CLOEXEC: SYS_SPAWN_EX duplicates child stdio from the inherited
    // table, so the source descriptor must survive copy_for_spawn().
    let fd = open(&path[..n], flags);
    if fd >= 0 {
        if !svc.log_initialized {
            svc.log_initialized = true;
            svc.log_bytes = 0;
        }
    }
    fd
}

/// Append a supervisor event through a short-lived descriptor.  The log file
/// is only ever held open across spawn_service() for the child's own stdio.
fn log_write(svc: &mut Service, data: &[u8]) {
    if data.is_empty() {
        return;
    }
    let mut path = [0u8; 128];
    let n = log_path(svc, &mut path);
    let fd = open(
        &path[..n],
        O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC,
    );
    if fd < 0 {
        return;
    }
    let _ = write_all(fd as usize, data);
    let _ = close(fd as usize);
}

fn log_size(svc: &Service) -> Option<u64> {
    let mut path = [0u8; 128];
    let n = log_path(svc, &mut path);
    let mut st = FsStat {
        size: 0,
        kind: 0,
        _pad: 0,
    };
    if stat_ex(&path[..n], &mut st) == 0 {
        Some(st.size)
    } else {
        None
    }
}

/// Keep a service log at or below LOG_CAP.  The child writes with O_APPEND,
/// so truncating the file here makes its next write start at offset zero.
fn refresh_log(svc: &mut Service, enforce: bool) {
    if let Some(size) = log_size(svc) {
        svc.log_bytes = size as usize;
        if enforce && size > LOG_CAP as u64 {
            let mut path = [0u8; 128];
            let n = log_path(svc, &mut path);
            let fd = open(&path[..n], O_WRONLY | O_TRUNC | O_CLOEXEC);
            if fd >= 0 {
                let _ = close(fd as usize);
                svc.log_bytes = 0;
                svc.log_truncated = true;
                svc.log_truncations = svc.log_truncations.saturating_add(1);
            }
        }
    }
}

fn log_event_start(svc: &mut Service, auto_restart: bool) {
    let mut buf = [0u8; 192];
    let mut n = 0;
    append(&mut buf, &mut n, b"[svcd] start name=");
    append(&mut buf, &mut n, svc.name_bytes());
    append(&mut buf, &mut n, b" pid=");
    append_dec(&mut buf, &mut n, svc.pid as u64);
    if auto_restart {
        append(&mut buf, &mut n, b" auto=");
        append_dec(&mut buf, &mut n, svc.restarts as u64);
    }
    append(&mut buf, &mut n, b"\n");
    log_write(svc, &buf[..n]);
}

fn log_event_exit(svc: &mut Service, code: i32, sig: u32, ran_ms: u64) {
    let mut buf = [0u8; 224];
    let mut n = 0;
    append(&mut buf, &mut n, b"[svcd] exit name=");
    append(&mut buf, &mut n, svc.name_bytes());
    append(&mut buf, &mut n, b" code=");
    append_dec(&mut buf, &mut n, code as u64);
    append(&mut buf, &mut n, b" signal=");
    append_dec(&mut buf, &mut n, sig as u64);
    append(&mut buf, &mut n, b" ran_ms=");
    append_dec(&mut buf, &mut n, ran_ms);
    append(&mut buf, &mut n, b"\n");
    log_write(svc, &buf[..n]);
}

fn log_event_failure(svc: &mut Service, err: isize) {
    let mut buf = [0u8; 192];
    let mut n = 0;
    append(&mut buf, &mut n, b"[svcd] spawn-failed name=");
    append(&mut buf, &mut n, svc.name_bytes());
    append(&mut buf, &mut n, b" err=");
    append_dec(&mut buf, &mut n, (-err) as u64);
    append(&mut buf, &mut n, b"\n");
    log_write(svc, &buf[..n]);
}

// ---------------------------------------------------------------------------
// config
// ---------------------------------------------------------------------------

fn load_config(path: &[u8], daemon: &mut Daemon) -> bool {
    let fd = open(path, O_RDONLY | O_CLOEXEC);
    if fd < 0 {
        println!(
            "SVCD-CONFIG-ERROR missing or unreadable config (err={})",
            Dec(fd as i64)
        );
        return false;
    }
    let mut buf = [0u8; CONFIG_MAX + 1];
    let mut n = 0usize;
    loop {
        if n >= buf.len() {
            let _ = close(fd as usize);
            println!("SVCD-CONFIG-ERROR config larger than {} bytes", Dec(CONFIG_MAX as i64));
            return false;
        }
        let r = read(fd as usize, &mut buf[n..]);
        if r < 0 {
            let _ = close(fd as usize);
            println!("SVCD-CONFIG-ERROR read failed (err={})", Dec(r as i64));
            return false;
        }
        if r == 0 {
            break;
        }
        n += r as usize;
    }
    let _ = close(fd as usize);
    if n > CONFIG_MAX {
        println!("SVCD-CONFIG-ERROR config larger than {} bytes", Dec(CONFIG_MAX as i64));
        return false;
    }

    let mut line_no = 0usize;
    let mut start = 0usize;
    while start < n {
        line_no += 1;
        let mut end = start;
        while end < n && buf[end] != b'\n' {
            end += 1;
        }
        let raw = &buf[start..end];
        let line = trim(if !raw.is_empty() && raw[raw.len() - 1] == b'\r' {
            &raw[..raw.len() - 1]
        } else {
            raw
        });
        if !line.is_empty() && line[0] != b'#' {
            if !parse_service_line(line, daemon) {
                println!("SVCD-CONFIG-ERROR line={}", Dec(line_no as i64));
                return false;
            }
        }
        start = if end < n { end + 1 } else { n };
    }
    if daemon.count == 0 {
        println!("SVCD-CONFIG-WARN no services configured");
    }
    true
}

fn parse_service_line(line: &[u8], daemon: &mut Daemon) -> bool {
    let mut toks: [&[u8]; 24] = [b""; 24];
    let mut nt = 0usize;
    let mut i = 0usize;
    while i < line.len() {
        while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
            i += 1;
        }
        if i >= line.len() {
            break;
        }
        let begin = i;
        while i < line.len() && line[i] != b' ' && line[i] != b'\t' {
            i += 1;
        }
        if nt == toks.len() {
            return false;
        }
        toks[nt] = &line[begin..i];
        nt += 1;
    }
    // service NAME native|linux once|respawn PATH [ARGS...]
    if nt < 5 || !eq(toks[0], b"service") {
        return false;
    }
    let name = toks[1];
    if !valid_name(name) {
        return false;
    }
    if daemon.count >= MAX_SERVICES {
        return false;
    }
    if daemon.find(name).is_some() {
        return false;
    }

    let kind = if eq(toks[2], b"native") {
        Kind::Native
    } else if eq(toks[2], b"linux") {
        Kind::Linux
    } else {
        return false;
    };
    let policy = if eq(toks[3], b"once") {
        Policy::Once
    } else if eq(toks[3], b"respawn") {
        Policy::Respawn
    } else {
        return false;
    };
    let path = toks[4];
    if path.is_empty()
        || path.len() > PATH_MAX
        || path[0] != b'/'
        || path.contains(&0)
    {
        return false;
    }
    let argc = nt - 5;
    if argc > MAX_ARGS {
        return false;
    }
    let mut a = 0usize;
    while a < argc {
        if toks[5 + a].is_empty() || toks[5 + a].len() > ARG_MAX || toks[5 + a].contains(&0) {
            return false;
        }
        a += 1;
    }

    let svc = &mut daemon.services[daemon.count];
    *svc = Service::empty();
    svc.used = true;
    svc.name[..name.len()].copy_from_slice(name);
    svc.name_len = name.len();
    svc.path[..path.len()].copy_from_slice(path);
    svc.path_len = path.len();
    svc.kind = kind;
    svc.policy = policy;
    svc.argc = argc;
    a = 0;
    while a < argc {
        let arg = toks[5 + a];
        svc.args[a][..arg.len()].copy_from_slice(arg);
        svc.arg_len[a] = arg.len();
        a += 1;
    }
    daemon.count += 1;
    true
}

// ---------------------------------------------------------------------------
// lifecycle
// ---------------------------------------------------------------------------

fn make_log_dir() {
    let r = mkdir(LOG_DIR);
    if r < 0 && r != EEXIST {
        println!("SVCD-WARN cannot create /tmp/svcd (err={})", Dec(r as i64));
    }
}

fn spawn_service(daemon: &mut Daemon, idx: usize, auto_restart: bool) -> bool {
    let shutting_down = daemon.shutting_down;
    let svc = &mut daemon.services[idx];
    if !svc.used {
        return false;
    }
    if svc.state == State::Running {
        return true;
    }
    if !auto_restart {
        svc.retry_level = 0;
    }
    let logfd = open_log_for_child(svc);
    if logfd < 0 {
        println!(
            "SVCD-SPAWN-FAIL name={} reason=log-open",
            core::str::from_utf8(svc.name_bytes()).unwrap_or("?")
        );
        svc.failures = svc.failures.saturating_add(1);
        svc.state = State::Failed;
        return false;
    }
    // Native stdio must be a descriptor present in the child's inherited
    // table.  Both of these are deliberately non-CLOEXEC and closed again as
    // soon as spawn returns.
    let devnull = open(b"/dev/null", O_RDONLY);
    if devnull < 0 {
        let _ = close(logfd as usize);
        println!(
            "SVCD-SPAWN-FAIL name={} reason=/dev/null",
            core::str::from_utf8(svc.name_bytes()).unwrap_or("?")
        );
        svc.failures = svc.failures.saturating_add(1);
        svc.state = State::Failed;
        return false;
    }

    // argv = configured args, argv[0] is the executable path.
    let mut argv_buf: [&[u8]; MAX_ARGS + 1] = [b""; MAX_ARGS + 1];
    argv_buf[0] = svc.path_bytes();
    let mut a = 0usize;
    while a < svc.argc {
        argv_buf[a + 1] = &svc.args[a][..svc.arg_len[a]];
        a += 1;
    }
    let argc = svc.argc + 1;

    let mut service_env = [0u8; NAME_MAX + 16];
    let mut en = 0usize;
    append(&mut service_env, &mut en, b"SVCD_SERVICE=");
    append(&mut service_env, &mut en, svc.name_bytes());
    let envp: [&[u8]; 3] = [
        &service_env[..en],
        b"PATH=/bin:/disk/bin",
        b"HOME=/root",
    ];

    let pid = match svc.kind {
        Kind::Native => spawn_ex(
            svc.path_bytes(),
            &argv_buf[..argc],
            &envp,
            devnull as isize,
            logfd as isize,
            logfd as isize,
        ),
        Kind::Linux => {
            let mut args = [ExecString { ptr: 0, len: 0 }; MAX_ARGS + 1];
            let mut envs = [ExecString { ptr: 0, len: 0 }; 3];
            let mut ai = 0usize;
            while ai < argc {
                args[ai].ptr = argv_buf[ai].as_ptr() as usize;
                args[ai].len = argv_buf[ai].len();
                ai += 1;
            }
            let mut ei = 0usize;
            while ei < envp.len() {
                envs[ei].ptr = envp[ei].as_ptr() as usize;
                envs[ei].len = envp[ei].len();
                ei += 1;
            }
            spawn_linux(
                svc.path_bytes(),
                &args[..argc],
                &envs[..envp.len()],
                devnull as i32,
                logfd as i32,
                logfd as i32,
            )
        }
    };

    let _ = close(logfd as usize);
    let _ = close(devnull as usize);
    if pid < 0 {
        log_event_failure(svc, pid);
        svc.failures = svc.failures.saturating_add(1);
        println!(
            "SVCD-SPAWN-FAIL name={} err={}",
            core::str::from_utf8(svc.name_bytes()).unwrap_or("?"),
            Dec(pid as i64)
        );
        if svc.policy == Policy::Respawn && !shutting_down {
            schedule_restart(svc, now_ms());
        } else {
            svc.state = State::Failed;
        }
        return false;
    }

    svc.pid = pid as u32;
    svc.state = State::Running;
    svc.stopping = false;
    svc.starts = svc.starts.saturating_add(1);
    if auto_restart {
        svc.restarts = svc.restarts.saturating_add(1);
    }
    svc.run_started = now_ms();
    svc.restart_at = 0;
    log_event_start(svc, auto_restart);
    println!(
        "SVCD-START name={} pid={} auto={} starts={}",
        core::str::from_utf8(svc.name_bytes()).unwrap_or("?"),
        Dec(svc.pid as i64),
        Dec(auto_restart as i64),
        Dec(svc.starts as i64)
    );
    true
}

fn schedule_restart(svc: &mut Service, now: u64) {
    if svc.policy != Policy::Respawn || svc.stopping {
        svc.state = if svc.policy == Policy::Once {
            State::Exited
        } else {
            State::Stopped
        };
        return;
    }
    let mut delay = BACKOFF_BASE_MS << svc.retry_level.min(5);
    if delay > BACKOFF_MAX_MS {
        delay = BACKOFF_MAX_MS;
    }
    svc.retry_level = svc.retry_level.saturating_add(1).min(8);
    svc.restart_at = now.saturating_add(delay);
    svc.state = State::Restarting;
}

fn ps_state(pid: u32) -> Option<u8> {
    let mut entries = [PsEntry::zeroed(); 64];
    let n = ps(&mut entries);
    if n < 0 {
        return None;
    }
    let mut i = 0usize;
    while i < n as usize {
        if entries[i].pid == pid {
            return Some(entries[i].state);
        }
        i += 1;
    }
    None
}

fn on_child_exit(daemon: &mut Daemon, idx: usize, code: i32, sig: u32) {
    let svc = &mut daemon.services[idx];
    if svc.pid == 0 {
        return;
    }
    let now = now_ms();
    let ran_ms = now.saturating_sub(svc.run_started);
    if ran_ms >= STABLE_MS {
        svc.retry_level = 0;
    }
    svc.pid = 0;
    svc.exits = svc.exits.saturating_add(1);
    svc.has_exit = true;
    svc.last_exit = code;
    svc.last_signal = sig;
    refresh_log(svc, true);
    log_event_exit(svc, code, sig, ran_ms);
    refresh_log(svc, false);
    if svc.stopping || daemon.shutting_down {
        svc.state = State::Stopped;
        svc.stopping = false;
        svc.restart_at = 0;
    } else if svc.policy == Policy::Once {
        svc.state = State::Exited;
    } else {
        schedule_restart(svc, now);
    }
    println!(
        "SVCD-SERVICE-EXIT name={} code={} sig={} state={}",
        core::str::from_utf8(svc.name_bytes()).unwrap_or("?"),
        Dec(code as i64),
        Dec(sig as i64),
        core::str::from_utf8(svc.state.name()).unwrap_or("?")
    );
}

fn reap_children(daemon: &mut Daemon) {
    let mut i = 0usize;
    while i < daemon.count {
        let pid = daemon.services[i].pid;
        if pid != 0 {
            let kind = daemon.services[i].kind;
            match kind {
                Kind::Native => {
                    let mut status = 0u32;
                    let r = wait_status(pid as usize, WNOHANG, &mut status);
                    if r == pid as isize {
                        if wifexited(status) {
                            let code = wexitstatus(status) as i32;
                            on_child_exit(daemon, i, code, 0);
                        } else if wifsignaled(status) {
                            let sig = wtermsig(status);
                            on_child_exit(daemon, i, 128 + sig as i32, sig);
                        } else {
                            // Stopped/continued events were not requested, but
                            // tolerate them without treating them as exit.
                        }
                    } else if r == ENOENT {
                        // The task is no longer a child; do not spin forever.
                        on_child_exit(daemon, i, -1, 0);
                    }
                }
                Kind::Linux => {
                    match ps_state(pid) {
                        Some(TASK_ZOMBIE) => {
                            // A native task cannot call Linux wait4.  The task
                            // table already shows the zombie, so the legacy
                            // native SYS_WAIT can reap it without blocking.
                            let code = wait(pid);
                            let code = if code < 0 { -1 } else { code as i32 };
                            on_child_exit(daemon, i, code, 0);
                        }
                        None => {
                            // Gone between scans (for example an external
                            // reaper); report it rather than waiting forever.
                            on_child_exit(daemon, i, -1, 0);
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        i += 1;
    }

    // Fire due respawns only outside shutdown.
    if !daemon.shutting_down {
        let now = now_ms();
        i = 0;
        while i < daemon.count {
            let due = {
                let svc = &daemon.services[i];
                svc.pid == 0 && svc.state == State::Restarting && now >= svc.restart_at
            };
            if due {
                let _ = spawn_service(daemon, i, true);
            }
            i += 1;
        }
    }
}

fn stop_service(daemon: &mut Daemon, idx: usize) {
    if idx >= daemon.count {
        return;
    }
    {
        let svc = &mut daemon.services[idx];
        if svc.pid == 0 {
            if svc.state == State::Restarting {
                svc.state = State::Stopped;
                svc.restart_at = 0;
            }
            svc.stopping = false;
            return;
        }
        svc.stopping = true;
        let _ = kill_sig(svc.pid as i32, SIGTERM);
    }

    let deadline = now_ms().saturating_add(1000);
    while now_ms() < deadline {
        reap_children(daemon);
        refresh_all_logs(daemon);
        if daemon.services[idx].pid == 0 {
            daemon.services[idx].stopping = false;
            return;
        }
        sleep_ms(10);
    }

    let pid = daemon.services[idx].pid;
    if pid != 0 {
        let _ = kill_sig(pid as i32, SIGKILL);
    }
    let deadline = now_ms().saturating_add(1000);
    while now_ms() < deadline {
        reap_children(daemon);
        refresh_all_logs(daemon);
        if daemon.services[idx].pid == 0 {
            daemon.services[idx].stopping = false;
            return;
        }
        sleep_ms(10);
    }
    // Leave the pid visible and let the final report count it as unreaped.
    daemon.services[idx].state = State::Failed;
    println!(
        "SVCD-STOP-FAIL name={} pid={}",
        core::str::from_utf8(daemon.services[idx].name_bytes()).unwrap_or("?"),
        Dec(daemon.services[idx].pid as i64)
    );
}

fn refresh_all_logs(daemon: &mut Daemon) {
    let mut i = 0usize;
    while i < daemon.count {
        if daemon.services[i].used {
            refresh_log(&mut daemon.services[i], true);
        }
        i += 1;
    }
}

fn shutdown_all(daemon: &mut Daemon) -> (usize, usize) {
    daemon.shutting_down = true;
    let mut stops = 0usize;
    let mut i = 0usize;
    while i < daemon.count {
        if daemon.services[i].pid != 0 || daemon.services[i].state == State::Restarting {
            stop_service(daemon, i);
            stops += 1;
        }
        i += 1;
    }
    // Final sweep, including a Linux child that was already a zombie before
    // the stop loop ran.
    let mut guard = 0;
    while guard < 50 {
        reap_children(daemon);
        let mut live = 0usize;
        let mut j = 0usize;
        while j < daemon.count {
            if daemon.services[j].pid != 0 {
                live += 1;
            }
            j += 1;
        }
        if live == 0 {
            break;
        }
        sleep_ms(20);
        guard += 1;
    }
    let mut live = 0usize;
    let mut zombies = 0usize;
    let me = getpid() as u32;
    let mut entries = [PsEntry::zeroed(); 64];
    let n = ps(&mut entries);
    if n > 0 {
        let mut j = 0usize;
        while j < n as usize {
            if entries[j].ppid == me {
                if entries[j].state == TASK_ZOMBIE {
                    zombies += 1;
                } else {
                    live += 1;
                }
            }
            j += 1;
        }
    }
    (stops, live + zombies)
}

// ---------------------------------------------------------------------------
// control protocol
// ---------------------------------------------------------------------------

fn lookup_name<'a>(args: &'a [&'a [u8]]) -> Option<&'a [u8]> {
    if args.len() != 2 {
        return None;
    }
    Some(args[1])
}

fn write_response(fd: usize, out: &Out) {
    if out.overflow {
        let _ = write_all(fd, b"ERR response overflow\n");
    } else {
        let _ = write_all(fd, out.bytes());
    }
}

fn list_response(daemon: &Daemon, out: &mut Out) {
    out.put(b"OK ");
    out.put_dec(daemon.count as u64);
    out.put(b"\n");
    let mut i = 0usize;
    while i < daemon.count {
        let svc = &daemon.services[i];
        out.put(svc.name_bytes());
        out.put(b" ");
        out.put(svc.state.name());
        out.put(b" pid=");
        out.put_dec(svc.pid as u64);
        out.put(b" policy=");
        out.put(if svc.policy == Policy::Respawn {
            b"respawn"
        } else {
            b"once"
        });
        out.put(b" restarts=");
        out.put_dec(svc.restarts as u64);
        out.put(b"\n");
        i += 1;
    }
    out.put(b"END\n");
}

fn status_response(daemon: &Daemon, idx: usize, out: &mut Out) {
    let svc = &daemon.services[idx];
    let mut logpath = [0u8; 128];
    let logn = log_path(svc, &mut logpath);
    out.put(b"OK\nname=");
    out.put(svc.name_bytes());
    out.put(b" state=");
    out.put(svc.state.name());
    out.put(b" pid=");
    out.put_dec(svc.pid as u64);
    out.put(b" policy=");
    out.put(if svc.policy == Policy::Respawn {
        b"respawn"
    } else {
        b"once"
    });
    out.put(b" restarts=");
    out.put_dec(svc.restarts as u64);
    out.put(b" starts=");
    out.put_dec(svc.starts as u64);
    out.put(b" exits=");
    out.put_dec(svc.exits as u64);
    out.put(b" failures=");
    out.put_dec(svc.failures as u64);
    out.put(b" last_exit=");
    if svc.has_exit {
        out.put_i32(svc.last_exit);
    } else {
        out.put(b"none");
    }
    out.put(b" last_signal=");
    out.put_dec(svc.last_signal as u64);
    out.put(b" log=");
    out.put(&logpath[..logn]);
    out.put(b" log_bytes=");
    out.put_dec(svc.log_bytes as u64);
    out.put(b" log_truncated=");
    out.put(if svc.log_truncated { b"1" } else { b"0" });
    out.put(b" log_truncations=");
    out.put_dec(svc.log_truncations as u64);
    out.put(b"\nEND\n");
}

fn serve_client(daemon: &mut Daemon, fd: usize) -> Action {
    let mut fds = [PollFd::new(fd as i32, POLLIN)];
    let r = poll(&mut fds, 1000);
    if r <= 0 || fds[0].revents & POLLIN == 0 {
        let _ = write_all(fd, b"ERR request timeout\n");
        return Action::None;
    }
    let mut buf = [0u8; CTRL_MAX];
    let n = read(fd, &mut buf);
    if n <= 0 {
        let _ = write_all(fd, b"ERR empty request\n");
        return Action::None;
    }
    let n = n as usize;
    let mut line = &buf[..n];
    let mut complete = false;
    let mut j = 0usize;
    while j < line.len() {
        if line[j] == b'\n' {
            line = &line[..j];
            complete = true;
            break;
        }
        if line[j] == 0 {
            let _ = write_all(fd, b"ERR invalid request\n");
            return Action::None;
        }
        j += 1;
    }
    if !complete && n == CTRL_MAX {
        let _ = write_all(fd, b"ERR request too long\n");
        return Action::None;
    }
    if !line.is_empty() && line[line.len() - 1] == b'\r' {
        line = &line[..line.len() - 1];
    }
    if line.is_empty() {
        let _ = write_all(fd, b"ERR empty request\n");
        return Action::None;
    }

    let mut toks: [&[u8]; 4] = [b""; 4];
    let mut nt = 0usize;
    let mut i = 0usize;
    while i < line.len() {
        while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
            i += 1;
        }
        if i >= line.len() {
            break;
        }
        let begin = i;
        while i < line.len() && line[i] != b' ' && line[i] != b'\t' {
            i += 1;
        }
        if nt == toks.len() {
            let _ = write_all(fd, b"ERR too many arguments\n");
            return Action::None;
        }
        toks[nt] = &line[begin..i];
        nt += 1;
    }

    let mut out = Out::new();
    let cmd = toks[0];

    if eq_ignore_case(cmd, b"PING") {
        if nt != 1 {
            out.put(b"ERR usage: PING\n");
        } else {
            out.put(b"PONG\n");
        }
        write_response(fd, &out);
        return Action::None;
    }

    if eq_ignore_case(cmd, b"LIST") {
        if nt != 1 {
            out.put(b"ERR usage: LIST\n");
        } else {
            list_response(daemon, &mut out);
        }
        write_response(fd, &out);
        return Action::None;
    }

    if eq_ignore_case(cmd, b"SHUTDOWN") {
        if nt != 1 {
            out.put(b"ERR usage: SHUTDOWN\n");
            write_response(fd, &out);
            return Action::None;
        }
        let (stops, unreaped) = shutdown_all(daemon);
        out.put(b"OK shutdown stops=");
        out.put_dec(stops as u64);
        out.put(b" unreaped=");
        out.put_dec(unreaped as u64);
        out.put(b"\n");
        write_response(fd, &out);
        println!(
            "SVCD-SHUTDOWN stops={} unreaped={}",
            Dec(stops as i64),
            Dec(unreaped as i64)
        );
        return Action::Shutdown;
    }

    if eq_ignore_case(cmd, b"STATUS") {
        let Some(name) = lookup_name(&toks[..nt]) else {
            out.put(b"ERR usage: STATUS NAME\n");
            write_response(fd, &out);
            return Action::None;
        };
        match daemon.find(name) {
            Some(idx) => status_response(daemon, idx, &mut out),
            None => {
                out.put(b"ERR unknown service\n");
            }
        }
        write_response(fd, &out);
        return Action::None;
    }

    if eq_ignore_case(cmd, b"START") || eq_ignore_case(cmd, b"STOP") || eq_ignore_case(cmd, b"RESTART") {
        let Some(name) = lookup_name(&toks[..nt]) else {
            out.put(b"ERR usage: ");
            out.put(cmd);
            out.put(b" NAME\n");
            write_response(fd, &out);
            return Action::None;
        };
        let Some(idx) = daemon.find(name) else {
            out.put(b"ERR unknown service\n");
            write_response(fd, &out);
            return Action::None;
        };
        if eq_ignore_case(cmd, b"START") {
            if daemon.services[idx].state == State::Running {
                out.put(b"OK already running\n");
                write_response(fd, &out);
                return Action::None;
            }
            out.put(b"OK start requested\n");
            write_response(fd, &out);
            return Action::Start(idx);
        }
        if eq_ignore_case(cmd, b"STOP") {
            if daemon.services[idx].pid == 0 && daemon.services[idx].state != State::Restarting {
                out.put(b"OK already stopped\n");
                write_response(fd, &out);
                return Action::None;
            }
            out.put(b"OK stop requested\n");
            write_response(fd, &out);
            return Action::Stop(idx);
        }
        out.put(b"OK restart requested\n");
        write_response(fd, &out);
        return Action::Restart(idx);
    }

    out.put(b"ERR unknown command\n");
    write_response(fd, &out);
    Action::None
}

fn accept_control(daemon: &mut Daemon) -> Action {
    let fd = accept(daemon.listen_fd as usize, 0, 0);
    if fd < 0 {
        if fd != EINTR {
            println!("SVCD-WARN accept failed err={}", Dec(fd as i64));
        }
        return Action::None;
    }
    let action = serve_client(daemon, fd as usize);
    // Close the request socket before any spawn.  An accepted socket has no
    // CLOEXEC flag, so it must never be live across spawn_service().
    let _ = close(fd as usize);
    action
}

// ---------------------------------------------------------------------------
// server setup
// ---------------------------------------------------------------------------

fn socket_alive(path: &[u8]) -> bool {
    let fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if fd < 0 {
        return false;
    }
    let addr = SockAddrUn::path_name(path);
    let r = connect_unix(fd as usize, addr.as_bytes());
    let _ = close(fd as usize);
    r == 0
}

fn bind_control() -> (i32, &'static [u8]) {
    let mut fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if fd < 0 {
        println!("SVCD-FAIL socket err={}", Dec(fd as i64));
        return (-1, b"");
    }
    let mut chosen = CONTROL_SOCKET;
    let mut addr = SockAddrUn::path_name(CONTROL_SOCKET);
    let mut r = bind(fd as usize, addr.as_bytes());
    if r < 0 {
        let _ = close(fd as usize);
        // Never start a second supervisor behind a live one: the /tmp
        // fallback is for a name that cannot be bound, not for a conflict
        // with another svcd.
        if socket_alive(CONTROL_SOCKET) {
            println!("SVCD-FAIL another supervisor owns /run/svcd.sock");
            return (-1, b"");
        }
        fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if fd < 0 {
            println!("SVCD-FAIL fallback socket err={}", Dec(fd as i64));
            return (-1, b"");
        }
        chosen = CONTROL_FALLBACK;
        addr = SockAddrUn::path_name(CONTROL_FALLBACK);
        r = bind(fd as usize, addr.as_bytes());
    }
    if r < 0 {
        println!("SVCD-FAIL bind err={}", Dec(r as i64));
        let _ = close(fd as usize);
        return (-1, b"");
    }
    let l = listen(fd as usize, 8);
    if l < 0 {
        println!("SVCD-FAIL listen err={}", Dec(l as i64));
        let _ = close(fd as usize);
        return (-1, b"");
    }
    (fd as i32, chosen)
}

// ---------------------------------------------------------------------------
// entry
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let _ = signal(SIGTERM, on_term as *const () as usize);
    let _ = signal(SIGINT, on_term as *const () as usize);
    let _ = signal(SIGCHLD, on_chld as *const () as usize);

    make_log_dir();

    // Bind before starting services: a second supervisor must fail cleanly
    // instead of spawning duplicate children.
    let (listen_fd, sockpath) = bind_control();
    if listen_fd < 0 {
        println!("SVCD-FAIL bind control socket");
        return 3;
    }

    let config_path: &[u8] = if argc >= 2 {
        match unsafe { argv_get(argc, argv, 1) } {
            Some(p) if !p.is_empty() => p,
            _ => b"/etc/svcd.conf",
        }
    } else {
        b"/etc/svcd.conf"
    };

    let mut daemon = Daemon::new();
    daemon.listen_fd = listen_fd;
    if !load_config(config_path, &mut daemon) {
        let _ = close(listen_fd as usize);
        return 2;
    }

    println!(
        "SVCD-CONFIG path={} services={}",
        core::str::from_utf8(config_path).unwrap_or("?"),
        Dec(daemon.count as i64)
    );

    let mut i = 0usize;
    while i < daemon.count {
        let _ = spawn_service(&mut daemon, i, false);
        i += 1;
    }

    println!(
        "SVCD-READY socket={} pid={} services={}",
        core::str::from_utf8(sockpath).unwrap_or("?"),
        Dec(getpid() as i64),
        Dec(daemon.count as i64)
    );

    loop {
        if STOP_REQUESTED.swap(false, Ordering::Relaxed) {
            println!("SVCD-SIGNAL shutdown requested");
            break;
        }
        let saw_chld = SIGCHLD_SEEN.swap(false, Ordering::Relaxed);
        if saw_chld {
            reap_children(&mut daemon);
        }

        // A short listen poll bounds the status/restart latency without a
        // busy loop.  Service output goes directly to its log file.
        refresh_all_logs(&mut daemon);
        let mut pfd = [PollFd::new(daemon.listen_fd, POLLIN)];
        let pr = poll(&mut pfd, 50);
        if pr > 0 && pfd[0].revents & POLLIN != 0 {
            match accept_control(&mut daemon) {
                Action::None => {}
                Action::Start(idx) => {
                    let _ = spawn_service(&mut daemon, idx, false);
                }
                Action::Stop(idx) => {
                    stop_service(&mut daemon, idx);
                }
                Action::Restart(idx) => {
                    stop_service(&mut daemon, idx);
                    let _ = spawn_service(&mut daemon, idx, false);
                }
                Action::Shutdown => break,
            }
        }

        reap_children(&mut daemon);
        refresh_all_logs(&mut daemon);
    }

    if !daemon.shutting_down {
        let (stops, unreaped) = shutdown_all(&mut daemon);
        println!(
            "SVCD-SHUTDOWN stops={} unreaped={}",
            Dec(stops as i64),
            Dec(unreaped as i64)
        );
    }

    // Verify the supervisor's own child set really is gone.
    let me = getpid() as u32;
    let mut entries = [PsEntry::zeroed(); 64];
    let n = ps(&mut entries);
    let mut zombies = 0usize;
    let mut live = 0usize;
    if n > 0 {
        let mut j = 0usize;
        while j < n as usize {
            if entries[j].ppid == me {
                if entries[j].state == TASK_ZOMBIE {
                    zombies += 1;
                } else {
                    live += 1;
                }
            }
            j += 1;
        }
    }
    let _ = close(listen_fd as usize);
    println!(
        "SVCD-EXIT services={} zombies={} live={}",
        Dec(daemon.count as i64),
        Dec(zombies as i64),
        Dec(live as i64)
    );
    if zombies != 0 || live != 0 {
        return 1;
    }
    0
}
