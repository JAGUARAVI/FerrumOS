// PNG image cache for the in-tree browser.
//
// One bounded arena (16 MiB) holds decoded RGBA8 images and one 4 MiB scratch
// buffer holds the compressed PNG while it is fetched and decoded.  Both are
// anonymous mmaps: the browser image is already close to the native 16 MiB
// image-map bound, so large static arrays are not an option.
//
// The cache is per page: `begin_page` resets it, and `load_url` fetches once
// per distinct URL.  Scroll and repaint only read the decoded pixels, so they
// never touch the network or the filesystem.  Images that do not fit stay
// placeholders; the arena is never silently cleared because earlier nodes
// already reference its pixels.

use crate::fs;
use crate::net;
use crate::png;
use crate::util::{eq_ci, trim};

pub const MAX_IMAGES: usize = 8;
pub const ARENA_BYTES: usize = 16 * 1024 * 1024;
pub const FETCH_BYTES: usize = png::MAX_COMPRESSED + 4096;
const NODE_TABLE: usize = 1024;

#[derive(Clone, Copy)]
struct Entry {
    used: bool,
    url_len: u16,
    url: [u8; 512],
    w: u16,
    h: u16,
    off: u32,
    size: u32,
}

impl Entry {
    const fn empty() -> Self {
        Entry {
            used: false,
            url_len: 0,
            url: [0; 512],
            w: 0,
            h: 0,
            off: 0,
            size: 0,
        }
    }
}

static mut ENTRIES: [Entry; MAX_IMAGES] = [Entry::empty(); MAX_IMAGES];
static mut ENTRY_N: usize = 0;
static mut ARENA: usize = 0;
static mut ARENA_USED: usize = 0;
static mut FETCH: usize = 0;
static mut NODES: [u16; NODE_TABLE] = [0; NODE_TABLE];

pub fn init() -> bool {
    unsafe {
        if ARENA != 0 && FETCH != 0 {
            return true;
        }
        if ARENA == 0 {
            let a = crate::mmap(ARENA_BYTES, 1);
            if a < 0 {
                return false;
            }
            ARENA = a as usize;
        }
        if FETCH == 0 {
            let f = crate::mmap(FETCH_BYTES, 1);
            if f < 0 {
                return false;
            }
            FETCH = f as usize;
            ARENA_USED = 0;
            ENTRY_N = 0;
        }
    }
    true
}

pub fn available() -> bool {
    unsafe { ARENA != 0 && FETCH != 0 }
}

/// Drop every decoded image and every node binding.  Called once per page.
pub fn begin_page() {
    unsafe {
        ENTRY_N = 0;
        ARENA_USED = 0;
        NODES.fill(0);
        for e in ENTRIES.iter_mut() {
            *e = Entry::empty();
        }
    }
}

pub fn set_node(node: u16, image: u16) {
    let i = node as usize;
    if i < NODE_TABLE {
        unsafe {
            NODES[i] = image;
        }
    }
}

pub fn node_image(node: u16) -> u16 {
    let i = node as usize;
    if i < NODE_TABLE {
        unsafe { NODES[i] }
    } else {
        0
    }
}

pub fn info(id: u16) -> Option<(i32, i32)> {
    if id == 0 || id as usize > MAX_IMAGES {
        return None;
    }
    unsafe {
        let e = &ENTRIES[id as usize - 1];
        if e.used {
            Some((e.w as i32, e.h as i32))
        } else {
            None
        }
    }
}

pub fn pixels(id: u16) -> Option<(&'static [u8], i32, i32)> {
    if id == 0 || id as usize > MAX_IMAGES {
        return None;
    }
    unsafe {
        let e = &ENTRIES[id as usize - 1];
        if !e.used || ARENA == 0 {
            return None;
        }
        let len = e.w as usize * e.h as usize * 4;
        if len > e.size as usize {
            return None;
        }
        let ptr = (ARENA + e.off as usize) as *const u8;
        Some((
            core::slice::from_raw_parts(ptr, len),
            e.w as i32,
            e.h as i32,
        ))
    }
}

pub fn cache_bytes() -> usize {
    unsafe { ARENA_USED }
}

fn lookup(url: &[u8]) -> Option<u16> {
    if url.len() > 512 {
        return None;
    }
    unsafe {
        let mut i = 0usize;
        while i < ENTRY_N {
            let e = &ENTRIES[i];
            if e.used
                && e.url_len as usize == url.len()
                && &e.url[..url.len()] == url
            {
                return Some((i + 1) as u16);
            }
            i += 1;
        }
    }
    None
}

fn file_path(url: &[u8], out: &mut [u8; 512]) -> Option<usize> {
    let mut rest = if url.len() >= 7 && eq_ci(&url[..7], b"file://") {
        &url[7..]
    } else {
        url
    };
    if rest.starts_with(b"//") {
        rest = &rest[1..];
    }
    if rest.is_empty() {
        out[0] = b'/';
        return Some(1);
    }
    let mut n = 0usize;
    if rest[0] != b'/' {
        out[0] = b'/';
        n = 1;
    }
    if rest.len() + n > out.len() {
        return None;
    }
    out[n..n + rest.len()].copy_from_slice(rest);
    Some(n + rest.len())
}

fn fetch(url: &[u8]) -> Result<usize, &'static str> {
    unsafe {
        if FETCH == 0 {
            return Err("mmap");
        }
        let buf = core::slice::from_raw_parts_mut(FETCH as *mut u8, FETCH_BYTES);
        if (url.len() >= 8 && eq_ci(&url[..8], b"https://"))
            || (url.len() >= 7 && eq_ci(&url[..7], b"http://"))
        {
            // A polled e1000 + slirp test bench occasionally drops the SYN of
            // a back-to-back request.  Real browsers retry image GETs, so do a
            // bounded number of attempts here; this never blocks forever.
            let mut last = "http";
            let mut attempt = 0usize;
            while attempt < 3 {
                let res = net::http_get(url, buf);
                if res.err == 0 {
                    if res.status < 200 || res.status >= 300 {
                        return Err(if res.status == 0 { "http" } else { "http-status" });
                    }
                    if res.body_len == 0 {
                        return Err("http-empty");
                    }
                    if res.body_len > png::MAX_COMPRESSED {
                        return Err("size");
                    }
                    return Ok(res.body_len);
                }
                if res.err == net::E_TLS {
                    return Err("tls-cert");
                }
                if res.err == net::E_BADURL || res.err == net::E_PROTOCOL {
                    return Err("http");
                }
                last = match res.err {
                    net::E_TIMEOUT => "http-timeout",
                    net::E_CONNECT => "http-connect",
                    net::E_SEND => "http-send",
                    net::E_DOWNGRADE => "tls-downgrade",
                    _ => "http",
                };
                attempt += 1;
                if attempt < 3 {
                    crate::sleep(200);
                }
            }
            return Err(last);
        }
        if url.len() >= 7 && eq_ci(&url[..7], b"file://") {
            let mut path = [0u8; 512];
            let n = file_path(url, &mut path).ok_or("url")?;
            let r = fs::read_file(&path[..n], buf);
            if r < 0 {
                return Err("file");
            }
            let r = r as usize;
            if r == 0 {
                return Err("file");
            }
            if r > png::MAX_COMPRESSED {
                return Err("size");
            }
            return Ok(r);
        }
        Err("scheme")
    }
}

fn decode_url(url: &[u8], data: &[u8]) -> Result<u16, &'static str> {
    // Validate the header/palette ordering and size before reserving anything.
    png::inspect(data).map_err(png::err_str)?;
    let need = png::required_buffer(data).map_err(png::err_str)?;
    if need == 0 || need > ARENA_BYTES {
        return Err("size");
    }
    unsafe {
        if ENTRY_N >= MAX_IMAGES || ARENA == 0 {
            return Err("cache");
        }
        if ARENA_USED + need > ARENA_BYTES {
            return Err("cache");
        }
        let off = ARENA_USED;
        let dst = core::slice::from_raw_parts_mut((ARENA + off) as *mut u8, need);
        let info = png::decode(data, dst).map_err(png::err_str)?;
        let id = (ENTRY_N + 1) as u16;
        let mut e = Entry {
            used: true,
            url_len: url.len() as u16,
            url: [0; 512],
            w: info.width as u16,
            h: info.height as u16,
            off: off as u32,
            size: need as u32,
        };
        e.url[..url.len()].copy_from_slice(url);
        ENTRIES[ENTRY_N] = e;
        ENTRY_N += 1;
        ARENA_USED += need;
        Ok(id)
    }
}

/// Fetch and decode `url` (http:// or file://), or return a cached id.
pub fn load_url(url: &[u8]) -> Result<u16, &'static str> {
    let url = trim(url);
    if !available() {
        return Err("mmap");
    }
    if url.is_empty() {
        return Err("url");
    }
    if url.len() >= 512 {
        return Err("url");
    }
    if let Some(id) = lookup(url) {
        return Ok(id);
    }
    // Do not even fetch once the bounded cache is full.
    unsafe {
        if ENTRY_N >= MAX_IMAGES || ARENA_USED >= ARENA_BYTES {
            return Err("cache");
        }
    }
    let n = fetch(url)?;
    let data = unsafe { core::slice::from_raw_parts(FETCH as *const u8, n) };
    decode_url(url, data)
}

/// Look up a URL without loading it (used for diagnostics).
pub fn cached(url: &[u8]) -> bool {
    lookup(trim(url)).is_some()
}
