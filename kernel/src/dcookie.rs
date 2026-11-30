//! Bounded dentry-cookie registry for `lookup_dcookie(2)`.
//!
//! Linux 2.5.43..6.6 kept a `path` for every cookie an in-kernel profiler
//! registered (`get_dcookie`), and resolved it with `d_path` at lookup time so
//! a rename produced the new name.  Linux 6.7 removed the facility and the
//! x86_64 number now falls through to `sys_ni_syscall`; this kernel keeps the
//! documented pre-6.7 ABI for its `6.1.0-ferrum` release line.
//!
//! FerrumOS has no OProfile driver, so the producer is the kernel shell's
//! `dcookie add <path>` diagnostic (and the public [`register_path`] used by
//! that command).  A cookie is an opaque monotonic id, never a kernel pointer
//! or a recycled VFS node address.  The registry stores the VFS node index and
//! its generation, and resolves the current path through `vfs::path_string`;
//! a deleted/reused node fails with `EINVAL` instead of returning another
//! file's path.
#![deny(unsafe_code)]

use crate::sync::IrqLock;
use crate::vfs;
use core::sync::atomic::{AtomicU32, Ordering};

const ENOENT: i64 = -2;
const ENOMEM: i64 = -12;
const EINVAL: i64 = -22;
const ERANGE: i64 = -34;

/// Fixed registry bound.  Linux's dcookie hash table was also bounded by
/// memory pressure; 64 entries is enough for the profiler/`get_dcookie`
/// workload this kernel can produce and keeps the table allocation-free.
pub const MAX_COOKIES: usize = 64;
/// Bounded path buffer.  Linux used one page; the VFS caps a path at 16
/// components of at most 255 bytes, so a full path can exceed a page.  A path
/// that does not fit reports `ERANGE` rather than a truncated string.
pub const PATH_MAX: usize = 4096;

#[derive(Clone, Copy)]
struct Entry {
    used: bool,
    cookie: u64,
    node: u32,
    gen: u32,
}

const EMPTY: Entry = Entry {
    used: false,
    cookie: 0,
    node: 0,
    gen: 0,
};

static REGISTRY: IrqLock<[Entry; MAX_COOKIES]> = IrqLock::new([EMPTY; MAX_COOKIES]);
static NEXT_COOKIE: AtomicU32 = AtomicU32::new(1);

/// Register the current VFS node for `path` and return its opaque cookie.
/// Registering the same node+generation again returns the existing cookie,
/// matching Linux's `DCACHE_COOKIE` reuse rule.
pub fn register_path(path: &str) -> Result<u64, i64> {
    let node = vfs::lookup_result(path).map_err(|_| ENOENT)?;
    let gen = vfs::node_generation(node).ok_or(EINVAL)?;
    let mut registry = REGISTRY.lock();
    for e in registry.iter() {
        if e.used && e.node == node && e.gen == gen {
            return Ok(e.cookie);
        }
    }
    let Some(slot) = registry.iter().position(|e| !e.used) else {
        return Err(ENOMEM);
    };
    loop {
        let c = NEXT_COOKIE.fetch_add(1, Ordering::Relaxed);
        if c == 0 {
            continue;
        }
        if registry.iter().any(|e| e.used && e.cookie == c as u64) {
            continue;
        }
        registry[slot] = Entry {
            used: true,
            cookie: c as u64,
            node,
            gen,
        };
        return Ok(c as u64);
    }
}

/// Resolve `cookie` into `out` as a NUL-terminated path.  Returns the byte
/// count including the trailing NUL, as `lookup_dcookie(2)` does.
pub fn lookup(cookie: u64, out: &mut [u8]) -> Result<usize, i64> {
    let mut registry = REGISTRY.lock();
    let Some(i) = registry
        .iter()
        .position(|e| e.used && e.cookie == cookie)
    else {
        return Err(EINVAL);
    };
    let e = registry[i];
    if vfs::node_generation(e.node) != Some(e.gen) {
        // The node was removed or its slot was reused.  Returning EINVAL is
        // safer than a stale path or another file's current name.
        registry[i].used = false;
        return Err(EINVAL);
    }
    let n = vfs::path_string(e.node, out);
    if n == 0 {
        registry[i].used = false;
        return Err(EINVAL);
    }
    if n + 1 > out.len() {
        return Err(ERANGE);
    }
    out[n] = 0;
    Ok(n + 1)
}

/// Remove every registration.  Used by the shell diagnostic and after a
/// failed producer so a reused VFS slot cannot be observed through an old id.
pub fn clear() {
    let mut registry = REGISTRY.lock();
    for e in registry.iter_mut() {
        *e = EMPTY;
    }
}

/// Shell diagnostic: print every live cookie and its *current* path.  No
/// pointer, node index or generation is exposed.
pub fn dump() {
    let mut registry = REGISTRY.lock();
    let mut printed = 0usize;
    for i in 0..registry.len() {
        let e = registry[i];
        if !e.used {
            continue;
        }
        if vfs::node_generation(e.node) != Some(e.gen) {
            registry[i] = EMPTY;
            continue;
        }
        let mut buf = [0u8; PATH_MAX];
        let n = vfs::path_string(e.node, &mut buf);
        if n == 0 {
            continue;
        }
        if let Ok(s) = core::str::from_utf8(&buf[..n]) {
            crate::kprintln!("dcookie: {} {}", e.cookie, s);
            printed += 1;
        }
    }
    if printed == 0 {
        crate::kprintln!("dcookie: no registrations");
    }
}
