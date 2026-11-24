//! Native FerrumOS wire-protocol test client for the native compositor.
//!
//! No libwayland, no libc and no Linux ABI: the AF_UNIX socket, memfd,
//! `SCM_RIGHTS` send/recv, `MAP_SHARED` mmap and poll all enter through
//! `int 0x80`/native `syscall`.  It creates an xdg toplevel with an ARGB8888
//! `wl_shm` buffer, commits it, waits for configure/ack, buffer release and
//! frame callback, then waits for native evdev pointer/keyboard input and the
//! ESC-driven `xdg_toplevel.close`.
//!
//! Usage: wlclient-native [--socket PATH] [--brief]
//! Prints WL-NATIVE-* markers consumed by tests/wayland/native_test.py.

#![no_std]
#![no_main]

extern crate alloc;

include!("../userlib.rs");

#[path = "native_alloc.rs"]
mod native_alloc;
#[path = "sys_native.rs"]
mod sys;

mod wire;

use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_int;

use crate::wire::{Reader, Writer};

const MAX_OBJ: usize = 128;
const MAX_GLOBALS: usize = 16;
const RX_CAP: usize = 128 * 1024;
const MAX_FDS: usize = 8;

const OT_REGISTRY: u8 = 0;
const OT_CALLBACK: u8 = 1;
const OT_COMPOSITOR: u8 = 2;
const OT_SHM: u8 = 3;
const OT_POOL: u8 = 4;
const OT_BUFFER: u8 = 5;
const OT_SURFACE: u8 = 6;
const OT_SEAT: u8 = 7;
const OT_POINTER: u8 = 8;
const OT_KEYBOARD: u8 = 9;
const OT_OUTPUT: u8 = 10;
const OT_XDG_BASE: u8 = 11;
const OT_XDG_SURFACE: u8 = 12;
const OT_XDG_TOPLEVEL: u8 = 13;

const WIDTH: i32 = 640;
const HEIGHT: i32 = 480;
const STRIDE: i32 = WIDTH * 4;

struct Global {
    name: u32,
    interface: String,
    version: u32,
}

struct Object {
    id: u32,
    kind: u8,
}

struct Client {
    fd: c_int,
    next_id: u32,
    objects: Vec<Object>,
    globals: Vec<Global>,
    compositor: u32,
    shm: u32,
    seat: u32,
    output: u32,
    xdg: u32,
    pointer: u32,
    keyboard: u32,
    wait_cb: u32,
    wait_done: bool,
    frame_cb: u32,
    frame_done: bool,
    release_count: u32,
    configured: bool,
    configure_serial: u32,
    cfg_w: i32,
    cfg_h: i32,
    cfg_states: u32,
    close_requested: bool,
    pointer_enter: u32,
    pointer_motion: u32,
    pointer_button: u32,
    key_seen: u32,
    got_error: bool,
    err_obj: u32,
    err_code: u32,
    rx: Vec<u8>,
    pending_fds: Vec<i32>,
}

fn die(what: &str, code: i32) -> ! {
    println!("WL-NATIVE-FAIL {} code={}", what, crate::Dec(code as i64));
    crate::exit(2)
}

fn now_ms() -> u32 {
    (crate::uptime() & 0xffff_ffff) as u32
}

impl Client {
    fn alloc_id(&mut self) -> u32 {
        if self.next_id == 0 || self.next_id >= 0xfe00_0000 {
            die("object-id-exhausted", 0);
        }
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn add_object(&mut self, id: u32, kind: u8) {
        if self.objects.len() >= MAX_OBJ {
            die("object-table-full", 0);
        }
        self.objects.push(Object { id, kind });
    }

    fn kind(&self, id: u32) -> Option<u8> {
        self.objects.iter().find(|o| o.id == id).map(|o| o.kind)
    }

    fn remove_object(&mut self, id: u32) {
        if let Some(pos) = self.objects.iter().position(|o| o.id == id) {
            self.objects.remove(pos);
        }
    }

    fn send(&self, w: &mut Writer) -> bool {
        let (data, _) = w.finish();
        match wire::send_msg(self.fd, &data, &[]) {
            Ok(()) => true,
            Err(e) => {
                println!("WL-NATIVE-SEND-FAIL errno={}", crate::Dec(e as i64));
                false
            }
        }
    }

    fn send_fd(&self, w: &mut Writer, fd: i32) -> bool {
        let (data, _) = w.finish();
        match wire::send_msg(self.fd, &data, &[fd]) {
            Ok(()) => true,
            Err(e) => {
                println!("WL-NATIVE-SEND-FAIL errno={}", crate::Dec(e as i64));
                false
            }
        }
    }

    fn request(&mut self, object: u32, opcode: u16, args: &[u32]) -> bool {
        let mut w = Writer::new(object, opcode);
        for v in args {
            w.u32(*v);
        }
        self.send(&mut w)
    }

    fn request_str(&mut self, object: u32, opcode: u16, s: &str) -> bool {
        let mut w = Writer::new(object, opcode);
        w.string(s);
        self.send(&mut w)
    }

    fn find_global(&self, name: &str) -> Option<&Global> {
        self.globals.iter().find(|g| g.interface == name)
    }

    fn bind_global(&mut self, iface: &str, want: u32, kind: u8) -> u32 {
        let Some(g) = self.find_global(iface) else {
            println!("WL-NATIVE-FAIL missing-global {}", iface);
            crate::exit(2);
        };
        let name = g.name;
        let version = g.version.min(want);
        let id = self.alloc_id();
        let mut w = Writer::new(2, 0); // wl_registry.bind
        w.u32(name).string(iface).u32(version).u32(id);
        if !self.send(&mut w) {
            crate::exit(2);
        }
        self.add_object(id, kind);
        id
    }

    fn sync(&mut self) -> u32 {
        let cb = self.alloc_id();
        let mut w = Writer::new(1, 0); // wl_display.sync
        w.u32(cb);
        if !self.send(&mut w) {
            crate::exit(2);
        }
        self.add_object(cb, OT_CALLBACK);
        self.wait_cb = cb;
        self.wait_done = false;
        cb
    }

    fn wait_until(&mut self, pred: fn(&Client) -> bool, timeout_ms: u32) -> bool {
        let deadline = now_ms().wrapping_add(timeout_ms);
        while !pred(self) {
            let left = deadline.wrapping_sub(now_ms());
            if (left as i32) <= 0 {
                return false;
            }
            let step = if left < 50 { left } else { 50 };
            if !self.pump(step as i32) {
                return false;
            }
        }
        true
    }

    /// Poll once and parse every complete event.  Returns false on EOF/error.
    fn pump(&mut self, timeout_ms: i32) -> bool {
        let mut pfd = [crate::PollFd::new(self.fd, crate::POLLIN)];
        let n = crate::poll(&mut pfd, timeout_ms as i64);
        if n < 0 {
            if n == crate::EINTR {
                return true;
            }
            return false;
        }
        if n == 0 {
            return true;
        }
        if pfd[0].revents & (crate::POLLERR | crate::POLLHUP | crate::POLLNVAL) != 0 && pfd[0].revents & crate::POLLIN == 0 {
            return false;
        }
        let mut buf = [0u8; 8192];
        loop {
            match wire::recv_msg(self.fd, &mut buf) {
                Ok(Some((0, fds))) => {
                    for fd in fds {
                        crate::sys::close(fd);
                    }
                    return false;
                }
                Ok(Some((n, fds))) => {
                    if self.rx.len() + n > RX_CAP {
                        println!("WL-NATIVE-FAIL rx-overflow");
                        return false;
                    }
                    self.rx.extend_from_slice(&buf[..n]);
                    for fd in fds {
                        if self.pending_fds.len() >= MAX_FDS {
                            crate::sys::close(fd);
                        } else {
                            self.pending_fds.push(fd);
                        }
                    }
                    if n == 0 {
                        self.parse();
                        return true;
                    }
                }
                Ok(None) => {
                    self.parse();
                    return true;
                }
                Err(_) => return false,
            }
        }
    }

    fn parse(&mut self) {
        let mut off = 0usize;
        while self.rx.len().saturating_sub(off) >= 8 {
            let object = u32::from_le_bytes(self.rx[off..off + 4].try_into().unwrap());
            let opcode = u16::from_le_bytes(self.rx[off + 4..off + 6].try_into().unwrap());
            let size = u16::from_le_bytes(self.rx[off + 6..off + 8].try_into().unwrap()) as usize;
            if size < 8 || size % 4 != 0 || off + size > self.rx.len() {
                break;
            }
            let payload = self.rx[off + 8..off + size].to_vec();
            self.handle_event(object, opcode, &payload);
            off += size;
            if self.got_error {
                self.rx.clear();
                return;
            }
        }
        if off > 0 {
            self.rx.drain(..off);
        }
    }

    fn take_fd(&mut self) -> i32 {
        if self.pending_fds.is_empty() {
            -1
        } else {
            self.pending_fds.remove(0)
        }
    }

    fn handle_event(&mut self, object: u32, opcode: u16, payload: &[u8]) {
        let mut r = Reader::new(payload);
        if object == 1 {
            match opcode {
                0 => {
                    if let (Ok(o), Ok(c), Ok(m)) = (r.u32(), r.u32(), r.string(object)) {
                        self.got_error = true;
                        self.err_obj = o;
                        self.err_code = c;
                        println!(
                            "WL-PROTOCOL-ERROR object={} code={} msg=\"{}\"",
                            o,
                            c,
                            m
                        );
                    }
                }
                1 => {
                    if let Ok(id) = r.u32() {
                        self.remove_object(id);
                    }
                }
                _ => {}
            }
            return;
        }
        let Some(kind) = self.kind(object) else { return };
        match kind {
            OT_REGISTRY => {
                if opcode == 0 {
                    if let (Ok(name), Ok(iface), Ok(version)) =
                        (r.u32(), r.string(object), r.u32())
                    {
                        if self.globals.len() < MAX_GLOBALS {
                            self.globals.push(Global { name, interface: iface.clone(), version });
                        }
                        println!("WL-GLOBAL name={} interface={} version={}", name, iface, version);
                    }
                }
            }
            OT_CALLBACK => {
                if opcode == 0 {
                    if let Ok(serial) = r.u32() {
                        println!("WL-CALLBACK id={} serial={}", object, serial);
                        if object == self.wait_cb {
                            self.wait_done = true;
                        }
                        if object == self.frame_cb {
                            self.frame_done = true;
                        }
                    }
                }
            }
            OT_SHM => {
                if opcode == 0 {
                    if let Ok(format) = r.u32() {
                        println!("WL-SHM-FORMAT format={}", format);
                    }
                }
            }
            OT_SEAT => match opcode {
                0 => {
                    if let Ok(caps) = r.u32() {
                        println!("WL-SEAT-CAPS caps={}", caps);
                    }
                }
                1 => {
                    if let Ok(name) = r.string(object) {
                        println!("WL-SEAT-NAME name={}", name);
                    }
                }
                _ => {}
            },
            OT_OUTPUT => match opcode {
                0 => {
                    let _ = (r.i32(), r.i32(), r.i32(), r.i32(), r.i32());
                    if let (Ok(a), Ok(b)) = (r.string(object), r.string(object)) {
                        let _ = (a, b);
                    }
                    let _ = r.u32();
                    println!("WL-OUTPUT-GEOMETRY");
                }
                1 => {
                    let _ = r.u32();
                    if let (Ok(w), Ok(h), Ok(refresh)) = (r.i32(), r.i32(), r.u32()) {
                        println!("WL-OUTPUT-MODE {}x{} refresh={}", w, h, refresh);
                    }
                }
                2 => println!("WL-OUTPUT-DONE"),
                3 => {
                    if let Ok(scale) = r.i32() {
                        println!("WL-OUTPUT-SCALE {}", scale);
                    }
                }
                _ => {}
            },
            OT_POINTER => match opcode {
                0 => {
                    if let (Ok(serial), Ok(surface), Ok(x), Ok(y)) =
                        (r.u32(), r.u32(), r.i32(), r.i32())
                    {
                        self.pointer_enter += 1;
                        println!(
                            "WL-POINTER-ENTER serial={} surface={} x={} y={}",
                            serial,
                            surface,
                            x / 256,
                            y / 256
                        );
                    }
                }
                1 => {
                    let _ = (r.u32(), r.u32());
                }
                2 => {
                    if let (Ok(time), Ok(x), Ok(y)) = (r.u32(), r.i32(), r.i32()) {
                        self.pointer_motion += 1;
                        println!(
                            "WL-POINTER-MOTION time={} x={} y={}",
                            time,
                            x / 256,
                            y / 256
                        );
                    }
                }
                3 => {
                    if let (Ok(serial), Ok(time), Ok(button), Ok(state)) =
                        (r.u32(), r.u32(), r.u32(), r.u32())
                    {
                        self.pointer_button += 1;
                        println!(
                            "WL-POINTER-BUTTON serial={} time={} button={} state={}",
                            serial,
                            time,
                            button,
                            state
                        );
                    }
                }
                4 => {
                    let _ = (r.u32(), r.u32(), r.i32());
                }
                5 => println!("WL-POINTER-FRAME"),
                _ => {}
            },
            OT_KEYBOARD => match opcode {
                0 => {
                    let fd = self.take_fd();
                    let _ = r.u32();
                    let _ = r.u32();
                    println!("WL-KEYMAP fd={}", fd);
                    if fd >= 0 {
                        crate::sys::close(fd);
                    }
                }
                1 => {
                    let _ = (r.u32(), r.u32());
                    let _ = r.skip_array(object);
                }
                2 => {
                    let _ = (r.u32(), r.u32());
                }
                3 => {
                    if let (Ok(serial), Ok(time), Ok(key), Ok(state)) =
                        (r.u32(), r.u32(), r.u32(), r.u32())
                    {
                        self.key_seen += 1;
                        println!(
                            "WL-KEY serial={} time={} key={} state={}",
                            serial,
                            time,
                            key,
                            state
                        );
                    }
                }
                4 => {
                    let _ = (r.u32(), r.u32(), r.u32(), r.u32(), r.u32());
                }
                5 => {
                    let _ = (r.u32(), r.u32());
                }
                _ => {}
            },
            OT_XDG_BASE => {
                if opcode == 0 {
                    if let Ok(serial) = r.u32() {
                        let _ = self.request(object, 3, &[serial]); // xdg_wm_base.pong
                        println!("WL-PING serial={}", serial);
                    }
                }
            }
            OT_XDG_SURFACE => {
                if opcode == 0 {
                    if let Ok(serial) = r.u32() {
                        self.configure_serial = serial;
                        self.configured = true;
                        println!("WL-XDG-CONFIGURE serial={}", serial);
                    }
                }
            }
            OT_XDG_TOPLEVEL => match opcode {
                0 => {
                    if let (Ok(w), Ok(h), Ok(states)) = (r.i32(), r.i32(), r.array(object)) {
                        self.cfg_w = w;
                        self.cfg_h = h;
                        self.cfg_states = 0;
                        for c in states.chunks_exact(4) {
                            self.cfg_states |=
                                u32::from_le_bytes(c.try_into().unwrap());
                        }
                        println!(
                            "WL-TOPLEVEL-CONFIGURE {}x{} states={}",
                            w,
                            h,
                            self.cfg_states
                        );
                    }
                }
                1 => {
                    self.close_requested = true;
                    println!("WL-CLOSE");
                }
                _ => {}
            },
            OT_BUFFER => {
                if opcode == 0 {
                    self.release_count += 1;
                    println!("WL-BUFFER-RELEASE count={}", self.release_count);
                }
            }
            _ => {}
        }
    }
}

fn draw(pixels: &mut [u8], width: i32, height: i32, stride: i32) {
    let mut y = 0;
    while y < height {
        let mut x = 0;
        while x < width {
            let c = if x < width / 2 && y < height / 2 {
                0xffff_0000u32 // opaque red
            } else if x >= width / 2 && y < height / 2 {
                0xff00_ff00 // opaque green
            } else if x < width / 2 {
                0xff00_00ff // opaque blue
            } else {
                0xffff_ffff // opaque white
            };
            let off = (y * stride + x * 4) as usize;
            if off + 4 <= pixels.len() {
                pixels[off..off + 4].copy_from_slice(&c.to_le_bytes());
            }
            x += 1;
        }
        y += 1;
    }
    // Magenta centre marker, alpha = 255.
    let cx = width / 2;
    let cy = height / 2;
    let mut y = cy - 32;
    while y < cy + 32 {
        let mut x = cx - 32;
        while x < cx + 32 {
            let off = (y * stride + x * 4) as usize;
            if off + 4 <= pixels.len() {
                pixels[off..off + 4].copy_from_slice(&0xffff_00ffu32.to_le_bytes());
            }
            x += 1;
        }
        y += 1;
    }
}

unsafe fn argv_bytes<'a>(argc: usize, argv: *const *const u8, i: usize) -> Option<&'a [u8]> {
    if i >= argc || argv.is_null() {
        return None;
    }
    let p = *argv.add(i);
    if p.is_null() {
        return None;
    }
    let mut n = 0usize;
    while n < 256 && *p.add(n) != 0 {
        n += 1;
    }
    Some(core::slice::from_raw_parts(p, n))
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut path = [0u8; 108];
    let mut path_len = b"/run/wayland-0".len();
    path[..path_len].copy_from_slice(b"/run/wayland-0");
    let mut brief = false;
    let mut frames = 0usize;

    let mut i = 1usize;
    while i < argc {
        let Some(a) = (unsafe { argv_bytes(argc, argv, i) }) else {
            break;
        };
        if a == b"--socket" {
            i += 1;
            let Some(v) = (unsafe { argv_bytes(argc, argv, i) }) else {
                break;
            };
            if v.is_empty() || v.len() > 107 {
                die("bad-socket", 0);
            }
            path = [0u8; 108];
            path[..v.len()].copy_from_slice(v);
            path_len = v.len();
        } else if a == b"--brief" {
            brief = true;
        } else if a == b"--frames" {
            i += 1;
            let Some(v) = (unsafe { argv_bytes(argc, argv, i) }) else {
                break;
            };
            let mut n = 0usize;
            for &b in v {
                if !b.is_ascii_digit() || n > 100_000 {
                    die("bad-frames", 0);
                }
                n = n * 10 + (b - b'0') as usize;
            }
            frames = n;
        } else {
            println!("wlclient-native: unknown argument");
            return 2;
        }
        i += 1;
    }

    let fd = crate::socket(crate::AF_UNIX, crate::SOCK_STREAM | crate::SOCK_CLOEXEC, 0);
    if fd < 0 {
        die("socket", fd as i32);
    }
    let fd = fd as c_int;
    let sa = crate::SockAddrUn::path_name(&path[..path_len]);
    let r = crate::connect_unix(fd as usize, sa.as_bytes());
    if r < 0 {
        die("connect", r as i32);
    }
    println!(
        "WL-NATIVE-CONNECTED socket={}",
        core::str::from_utf8(&path[..path_len]).unwrap_or("?")
    );

    let mut c = Client {
        fd,
        next_id: 2,
        objects: Vec::new(),
        globals: Vec::new(),
        compositor: 0,
        shm: 0,
        seat: 0,
        output: 0,
        xdg: 0,
        pointer: 0,
        keyboard: 0,
        wait_cb: 0,
        wait_done: false,
        frame_cb: 0,
        frame_done: false,
        release_count: 0,
        configured: false,
        configure_serial: 0,
        cfg_w: 0,
        cfg_h: 0,
        cfg_states: 0,
        close_requested: false,
        pointer_enter: 0,
        pointer_motion: 0,
        pointer_button: 0,
        key_seen: 0,
        got_error: false,
        err_obj: 0,
        err_code: 0,
        rx: Vec::new(),
        pending_fds: Vec::new(),
    };

    // Initial registry + sync.
    let reg = c.alloc_id();
    let mut w = Writer::new(1, 1); // wl_display.get_registry
    w.u32(reg);
    if !c.send(&mut w) {
        return 2;
    }
    c.add_object(reg, OT_REGISTRY);
    c.sync();
    if !c.wait_until(|c| c.wait_done, 10000) {
        die("initial-sync", 0);
    }
    println!("WL-NATIVE-REGISTRY globals={}", c.globals.len());

    c.compositor = c.bind_global("wl_compositor", 4, OT_COMPOSITOR);
    c.shm = c.bind_global("wl_shm", 1, OT_SHM);
    c.seat = c.bind_global("wl_seat", 5, OT_SEAT);
    c.output = c.bind_global("wl_output", 3, OT_OUTPUT);
    c.xdg = c.bind_global("xdg_wm_base", 1, OT_XDG_BASE);

    // Pointer and keyboard objects.
    let p = c.alloc_id();
    let mut w = Writer::new(c.seat, 0); // wl_seat.get_pointer
    w.u32(p);
    if !c.send(&mut w) {
        return 2;
    }
    c.add_object(p, OT_POINTER);
    c.pointer = p;
    let k = c.alloc_id();
    let mut w = Writer::new(c.seat, 1); // wl_seat.get_keyboard
    w.u32(k);
    if !c.send(&mut w) {
        return 2;
    }
    c.add_object(k, OT_KEYBOARD);
    c.keyboard = k;

    c.sync();
    if !c.wait_until(|c| c.wait_done, 10000) {
        die("bind-sync", 0);
    }

    // xdg toplevel.
    let surface = c.alloc_id();
    let mut w = Writer::new(c.compositor, 0); // wl_compositor.create_surface
    w.u32(surface);
    if !c.send(&mut w) {
        return 2;
    }
    c.add_object(surface, OT_SURFACE);
    let xdg_surface = c.alloc_id();
    let mut w = Writer::new(c.xdg, 2); // xdg_wm_base.get_xdg_surface
    w.u32(xdg_surface).u32(surface);
    if !c.send(&mut w) {
        return 2;
    }
    c.add_object(xdg_surface, OT_XDG_SURFACE);
    let toplevel = c.alloc_id();
    let mut w = Writer::new(xdg_surface, 1); // xdg_surface.get_toplevel
    w.u32(toplevel);
    if !c.send(&mut w) {
        return 2;
    }
    c.add_object(toplevel, OT_XDG_TOPLEVEL);
    c.request_str(toplevel, 2, "wlclient-native"); // set_title
    c.request_str(toplevel, 3, "ferrum.test.native"); // set_app_id
    c.request(surface, 6, &[]); // wl_surface.commit (no buffer)
    if !c.wait_until(|c| c.configured, 10000) {
        die("xdg-configure", 0);
    }
    let cfg_serial = c.configure_serial;
    c.request(xdg_surface, 4, &[cfg_serial]); // ack_configure

    // memfd shm pool.
    let size = (STRIDE * HEIGHT) as u64;
    let mfd = crate::memfd_create(b"wayland-native-shm", crate::MFD_CLOEXEC);
    if mfd < 0 {
        die("memfd_create", mfd as i32);
    }
    let mfd = mfd as c_int;
    if crate::ftruncate(mfd as usize, size) < 0 {
        die("ftruncate", 0);
    }
    let map = crate::mmap_fd(
        mfd as usize,
        size as usize,
        crate::PROT_READ | crate::PROT_WRITE,
        crate::MAP_SHARED,
        0,
    );
    if map < 0 {
        die("mmap-shm", map as i32);
    }
    let pixels = unsafe {
        core::slice::from_raw_parts_mut(map as *mut u8, size as usize)
    };
    draw(pixels, WIDTH, HEIGHT, STRIDE);

    let pool = c.alloc_id();
    let mut w = Writer::new(c.shm, 0); // wl_shm.create_pool
    w.u32(pool).u32(size as u32);
    if !c.send_fd(&mut w, mfd) {
        return 2;
    }
    c.add_object(pool, OT_POOL);
    let buffer = c.alloc_id();
    let mut w = Writer::new(pool, 0); // wl_shm_pool.create_buffer
    w.u32(buffer)
        .u32(0)
        .u32(WIDTH as u32)
        .u32(HEIGHT as u32)
        .u32(STRIDE as u32)
        .u32(0); // ARGB8888
    if !c.send(&mut w) {
        return 2;
    }
    c.add_object(buffer, OT_BUFFER);

    c.request(surface, 1, &[buffer, 0, 0]); // attach
    c.request(surface, 2, &[0, 0, WIDTH as u32, HEIGHT as u32]); // damage
    let frame_cb = c.alloc_id();
    let mut w = Writer::new(surface, 3); // wl_surface.frame
    w.u32(frame_cb);
    if !c.send(&mut w) {
        return 2;
    }
    c.add_object(frame_cb, OT_CALLBACK);
    c.frame_cb = frame_cb;
    c.request(surface, 6, &[]); // commit
    if !c.wait_until(|c| c.release_count > 0 && c.frame_done, 20000) {
        die("buffer-release-frame", 0);
    }
    println!(
        "WL-NATIVE-READY name=wlclient-native w={} h={} released={} frame={}",
        WIDTH,
        HEIGHT,
        c.release_count,
        c.frame_done as u8
    );

    if frames > 0 {
        // Presentation-only loop: the buffer content is unchanged, so the
        // measurement isolates commit/composite/frame-callback cost rather
        // than client-side shm painting.  A real client reuses a released
        // buffer the same way.
        let t0 = crate::uptime();
        let mut n = 0usize;
        while n < frames {
            c.frame_done = false;
            let cb = c.alloc_id();
            let mut w = Writer::new(surface, 3); // wl_surface.frame
            w.u32(cb);
            if !c.send(&mut w) {
                return 2;
            }
            c.add_object(cb, OT_CALLBACK);
            c.frame_cb = cb;
            c.request(surface, 2, &[0, 0, WIDTH as u32, HEIGHT as u32]); // damage
            c.request(surface, 6, &[]); // commit
            if !c.wait_until(|c| c.frame_done, 20000) {
                die("bench-frame", 0);
            }
            n += 1;
        }
        let dt = crate::uptime().saturating_sub(t0);
        println!(
            "WL-NATIVE-BENCH frames={} ms={} us_per_frame={} released={}",
            frames,
            dt,
            if frames > 0 { dt * 1000 / frames as u64 } else { 0 },
            c.release_count
        );
        let _ = crate::close(fd as usize);
        return 0;
    }

    if brief {
        println!("WL-NATIVE-DONE brief=1");
        let _ = crate::close(fd as usize);
        return 0;
    }

    println!("WL-NATIVE-WAIT-INPUT");
    let deadline = now_ms().wrapping_add(30000);
    while !c.close_requested {
        let left = deadline.wrapping_sub(now_ms());
        if (left as i32) <= 0 {
            println!("WL-NATIVE-TIMEOUT");
            return 4;
        }
        let step = if left < 100 { left } else { 100 };
        if !c.pump(step as i32) {
            if c.got_error {
                println!("WL-NATIVE-ERROR code={}", c.err_code);
                return 5;
            }
            println!("WL-NATIVE-EOF");
            return 5;
        }
    }
    println!(
        "WL-NATIVE-CLOSE pointer_enter={} motion={} button={} keys={}",
        c.pointer_enter,
        c.pointer_motion,
        c.pointer_button,
        c.key_seen
    );
    let _ = crate::close(fd as usize);
    0
}
