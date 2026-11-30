//! Loadable kernel modules: a bounded ELF64 `ET_REL` loader with a documented
//! kernel export table, executable-memory protections and unload support.
//!
//! The ABI is deliberately smaller than Linux's:
//!
//! * the image is a relocatable ELF64 object (`ET_REL`, `EM_X86_64`) whose
//!   allocated sections are `SHF_ALLOC` `PROGBITS`/`NOBITS`; TLS, constructors
//!   and writable+executable sections are rejected;
//! * relocations are limited to `R_X86_64_NONE/64/PC32/PLT32/32/32S/PC64`;
//! * undefined symbols resolve against [`kernel_export`], never against
//!   arbitrary kernel addresses;
//! * `.modinfo` must carry `name=` and `vermagic=6.1.0-ferrum` (the live
//!   `uname -r`), and may carry `version=`, `license=`, `author=`,
//!   `description=` and `parm=` lines;
//! * the module must define `fmod_init` (called on load) and `fmod_exit`
//!   (called on unload) as global functions in executable text;
//! * parameter strings are parsed into bounded `key=value` slots and exposed
//!   to the module through `fmod_param_get`; there is no typed parameter
//!   descriptor system.
//!
//! Memory comes from a boot-allocated 16 MiB arena below 1 GiB.  The arena's
//! 2 MiB identity leaves are split once at boot and shared with every Linux
//! PML4, so per-section permissions are real in the active address space:
//! module text is supervisor RX, rodata is R+NX, data/BSS is RW+NX.  This is
//! W^X for the module mapping; the rest of the kernel identity map keeps its
//! existing permissions.
//!
//! There is no signature verification, no GPL-only export list, no symbol
//! versioning, no `.modversions` CRC, no compressed module support, no
//! per-module allocator and no forced (`O_TRUNC`) unload.  Module code runs
//! with full kernel privilege, exactly like a Linux module; root
//! (`CAP_SYS_MODULE`) is required to load or unload, and a buggy module can
//! still panic the kernel.

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

use crate::heap;
use crate::pmm;
use crate::sync::IrqSpinLock;
use crate::vmm;

pub const MAX_MODULES: usize = 8;
pub const MAX_IMAGE: usize = 1024 * 1024;
const MAX_SECTIONS: usize = 64;
const MAX_PARAMS: usize = 8;
const MODULE_NAME_MAX: usize = 56;
const ARENA_BYTES: u64 = 16 * 1024 * 1024;
const ARENA_PAGES: usize = (ARENA_BYTES / 4096) as usize;
const ARENA_BITS: usize = 256;

const PAGE: u64 = 4096;

const EPERM: i64 = -1;
const ENOENT: i64 = -2;
const EIO: i64 = -5;
const ENOEXEC: i64 = -8;
const EFAULT: i64 = -14;
const EBUSY: i64 = -16;
const EEXIST: i64 = -17;
const ENODEV: i64 = -19;
const EINVAL: i64 = -22;
const EWOULDBLOCK: i64 = -11;
const ENOMEM: i64 = -12;
const ENOSPC: i64 = -28;

pub const STATE_EMPTY: u8 = 0;
pub const STATE_LOADING: u8 = 1;
pub const STATE_LIVE: u8 = 2;
pub const STATE_UNLOADING: u8 = 3;

// ---------------------------------------------------------------------------
// C ABI exported to modules
// ---------------------------------------------------------------------------

pub type FmodOpen = unsafe extern "C" fn(dev: u64) -> i64;
pub type FmodRelease = unsafe extern "C" fn(dev: u64);
pub type FmodRead = unsafe extern "C" fn(
    dev: u64,
    buf: *mut u8,
    len: usize,
    offset: u64,
) -> i64;
pub type FmodWrite = unsafe extern "C" fn(
    dev: u64,
    buf: *const u8,
    len: usize,
    offset: u64,
) -> i64;

/// One module-owned character-device operation table.  Null callbacks are
/// optional except `read`/`write`, which the module supplies as needed.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FmodFops {
    pub open: Option<FmodOpen>,
    pub release: Option<FmodRelease>,
    pub read: Option<FmodRead>,
    pub write: Option<FmodWrite>,
}

#[derive(Clone, Copy)]
struct Param {
    key: [u8; 32],
    key_len: u8,
    val: [u8; 128],
    val_len: u8,
}

impl Param {
    const EMPTY: Param = Param {
        key: [0; 32],
        key_len: 0,
        val: [0; 128],
        val_len: 0,
    };
}

#[derive(Clone, Copy)]
struct Module {
    state: u8,
    refs: u32,
    generation: u32,
    name: [u8; MODULE_NAME_MAX],
    name_len: u8,
    version: [u8; 32],
    version_len: u8,
    base: u64,
    total: u64,
    text_end: u64,
    ro_end: u64,
    data_end: u64,
    init: u64,
    exit: u64,
    param_count: u8,
    params: [Param; MAX_PARAMS],
}

impl Module {
    const EMPTY: Module = Module {
        state: STATE_EMPTY,
        refs: 0,
        generation: 0,
        name: [0; MODULE_NAME_MAX],
        name_len: 0,
        version: [0; 32],
        version_len: 0,
        base: 0,
        total: 0,
        text_end: 0,
        ro_end: 0,
        data_end: 0,
        init: 0,
        exit: 0,
        param_count: 0,
        params: [Param::EMPTY; MAX_PARAMS],
    };
}

static REG_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut MODULES: [Module; MAX_MODULES] = [Module::EMPTY; MAX_MODULES];
static NEXT_GEN: AtomicU64 = AtomicU64::new(1);
static CURRENT_SLOT: AtomicI32 = AtomicI32::new(-1);

static ARENA_READY: AtomicBool = AtomicBool::new(false);
static mut ARENA_START: u64 = 0;
static ARENA_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut ARENA_USED: [u64; ARENA_BITS] = [0; ARENA_BITS];

/// A copy of one registry row for `/proc/modules`, `/sys/module` and error
/// reporting.  `name` is NUL-padded but `name_len` is authoritative.
#[derive(Clone, Copy)]
pub struct Snapshot {
    pub slot: usize,
    pub name: [u8; MODULE_NAME_MAX],
    pub name_len: usize,
    pub version: [u8; 32],
    pub version_len: usize,
    pub total: u64,
    pub refs: u32,
    pub state: u8,
    pub base: u64,
    pub generation: u32,
    pub param_count: usize,
}

pub fn snapshot(slot: usize) -> Option<Snapshot> {
    if slot >= MAX_MODULES {
        return None;
    }
    let _g = REG_LOCK.lock();
    let m = unsafe { &MODULES[slot] };
    if m.state == STATE_EMPTY {
        return None;
    }
    let mut name = [0u8; MODULE_NAME_MAX];
    name[..m.name_len as usize].copy_from_slice(&m.name[..m.name_len as usize]);
    let mut version = [0u8; 32];
    version[..m.version_len as usize]
        .copy_from_slice(&m.version[..m.version_len as usize]);
    Some(Snapshot {
        slot,
        name,
        name_len: m.name_len as usize,
        version,
        version_len: m.version_len as usize,
        total: m.total,
        refs: m.refs,
        state: m.state,
        base: m.base,
        generation: m.generation,
        param_count: m.param_count as usize,
    })
}

pub fn slot_by_name(name: &[u8]) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    let _g = REG_LOCK.lock();
    for (i, m) in unsafe { MODULES.iter().enumerate() } {
        if m.state != STATE_EMPTY
            && m.name_len as usize == name.len()
            && &m.name[..name.len()] == name
        {
            return Some(i);
        }
    }
    None
}

pub fn param_count(slot: usize) -> usize {
    if slot >= MAX_MODULES {
        return 0;
    }
    let _g = REG_LOCK.lock();
    unsafe { MODULES[slot].param_count as usize }
}

/// Copy parameter `index`'s key into `out`; returns the number of bytes.
pub fn param_key(slot: usize, index: usize, out: &mut [u8]) -> Option<usize> {
    if slot >= MAX_MODULES {
        return None;
    }
    let _g = REG_LOCK.lock();
    let m = unsafe { &MODULES[slot] };
    if m.state == STATE_EMPTY || index >= m.param_count as usize {
        return None;
    }
    let p = &m.params[index];
    let n = p.key_len as usize;
    if n > out.len() {
        return None;
    }
    out[..n].copy_from_slice(&p.key[..n]);
    Some(n)
}

pub fn param_value(slot: usize, index: usize, out: &mut [u8]) -> Option<usize> {
    if slot >= MAX_MODULES {
        return None;
    }
    let _g = REG_LOCK.lock();
    let m = unsafe { &MODULES[slot] };
    if m.state == STATE_EMPTY || index >= m.param_count as usize {
        return None;
    }
    let p = &m.params[index];
    let n = p.val_len as usize;
    if n > out.len() {
        return None;
    }
    out[..n].copy_from_slice(&p.val[..n]);
    Some(n)
}

pub fn param_index(slot: usize, key: &[u8]) -> Option<usize> {
    if slot >= MAX_MODULES || key.is_empty() {
        return None;
    }
    let _g = REG_LOCK.lock();
    let m = unsafe { &MODULES[slot] };
    if m.state == STATE_EMPTY {
        return None;
    }
    for i in 0..m.param_count as usize {
        let p = &m.params[i];
        if p.key_len as usize == key.len() && &p.key[..key.len()] == key {
            return Some(i);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Arena and page protections
// ---------------------------------------------------------------------------

/// Allocate and reserve the module arena.  Runs once after `pmm`/`vmm` are
/// ready and before the scheduler starts; failure only disables module loading.
pub fn init() {
    if ARENA_READY.load(Ordering::Acquire) {
        return;
    }
    let Some(pa) = pmm::alloc_contig_below(ARENA_PAGES, 1024 * 1024 * 1024) else {
        crate::sprintln!("  modules: no contiguous 16 MiB arena below 1 GiB; loader disabled");
        return;
    };
    if !unsafe { vmm::split_identity_2m_range(pa, ARENA_BYTES) } {
        pmm::free_pages(pa, ARENA_PAGES);
        crate::sprintln!("  modules: identity-map split failed; loader disabled");
        return;
    }
    unsafe {
        ARENA_START = pa;
        for word in ARENA_USED.iter_mut() {
            *word = 0;
        }
    }
    ARENA_READY.store(true, Ordering::Release);
    crate::sprintln!(
        "  modules: 16 MiB arena at {:#012x} (text RX, data RW+NX)",
        pa
    );
}

pub fn ready() -> bool {
    ARENA_READY.load(Ordering::Acquire)
}

pub fn arena_start() -> u64 {
    unsafe { ARENA_START }
}

/// Page-table physical address shared with Linux PML4 construction for the
/// 2 MiB block containing `pa`, when that block is part of the module arena.
pub fn arena_shared_pt(pa: u64) -> Option<u64> {
    if !ARENA_READY.load(Ordering::Acquire) {
        return None;
    }
    let start = unsafe { ARENA_START };
    if pa < start || pa >= start + ARENA_BYTES {
        return None;
    }
    unsafe { vmm::identity_pt_if_split(pa) }
}

fn arena_alloc(pages: usize) -> Option<u64> {
    if pages == 0 || pages > ARENA_PAGES {
        return None;
    }
    let _g = ARENA_LOCK.lock();
    unsafe {
        let mut run = 0usize;
        for i in 0..ARENA_PAGES {
            let used = ARENA_USED[i / 64] & (1u64 << (i % 64)) != 0;
            if used {
                run = 0;
                continue;
            }
            run += 1;
            if run == pages {
                let start = i + 1 - pages;
                for j in start..start + pages {
                    ARENA_USED[j / 64] |= 1u64 << (j % 64);
                }
                return Some(ARENA_START + start as u64 * PAGE);
            }
        }
    }
    None
}

fn arena_free(base: u64, pages: usize) {
    let start = unsafe { ARENA_START };
    if base < start || (base - start) % PAGE != 0 {
        return;
    }
    let first = ((base - start) / PAGE) as usize;
    if first.checked_add(pages).map_or(true, |e| e > ARENA_PAGES) {
        return;
    }
    let _g = ARENA_LOCK.lock();
    unsafe {
        for j in first..first + pages {
            ARENA_USED[j / 64] &= !(1u64 << (j % 64));
        }
    }
}

fn flush_module_tlb() {
    unsafe {
        vmm::flush_tlb();
    }
    if crate::smp::online_count() > 1 {
        let _ = crate::smp::tlb_shootdown();
    }
}

fn protect_module(p: &Parsed, base: u64) {
    unsafe {
        let mut off = 0u64;
        while off < p.text_len {
            vmm::set_identity_4k(base + off, vmm::GLOBAL);
            off += PAGE;
        }
        while off < p.ro_end {
            vmm::set_identity_4k(base + off, vmm::GLOBAL | vmm::NX);
            off += PAGE;
        }
        while off < p.total {
            vmm::set_identity_4k(
                base + off,
                vmm::GLOBAL | vmm::WRITE | vmm::NX,
            );
            off += PAGE;
        }
    }
    flush_module_tlb();
}

fn release_module_memory(base: u64, total: u64) {
    let pages = (total / PAGE) as usize;
    unsafe {
        for off in (0..total).step_by(PAGE as usize) {
            vmm::set_identity_4k(
                base + off,
                vmm::GLOBAL | vmm::WRITE | vmm::NX,
            );
        }
        core::ptr::write_bytes(base as *mut u8, 0, total as usize);
    }
    flush_module_tlb();
    arena_free(base, pages);
}

// ---------------------------------------------------------------------------
// ELF image parsing
// ---------------------------------------------------------------------------

const SHT_PROGBITS: u32 = 1;
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHT_RELA: u32 = 4;
const SHT_NOBITS: u32 = 8;
const SHF_WRITE: u64 = 1;
const SHF_ALLOC: u64 = 2;
const SHF_EXECINSTR: u64 = 4;
const SHF_TLS: u64 = 0x400;
const SHN_ABS: u16 = 0xfff1;
const SHN_COMMON: u16 = 0xfff2;

const SEC_NONE: u8 = 0;
const SEC_TEXT: u8 = 1;
const SEC_RODATA: u8 = 2;
const SEC_DATA: u8 = 3;
const SEC_BSS: u8 = 4;

#[derive(Clone, Copy)]
struct Sec {
    kind: u8,
    off: u32,
    size: u32,
    align: u32,
    dst: u64,
}

impl Sec {
    const EMPTY: Sec = Sec {
        kind: SEC_NONE,
        off: 0,
        size: 0,
        align: 1,
        dst: 0,
    };
}

struct Parsed {
    nsec: usize,
    shoff: usize,
    symtab_idx: usize,
    symtab_off: usize,
    symtab_size: usize,
    strtab_off: usize,
    strtab_size: usize,
    modinfo_off: usize,
    modinfo_size: usize,
    secs: [Sec; MAX_SECTIONS],
    name: [u8; MODULE_NAME_MAX],
    name_len: usize,
    version: [u8; 32],
    version_len: usize,
    vermagic: [u8; 32],
    vermagic_len: usize,
    total: u64,
    text_len: u64,
    ro_end: u64,
    data_end: u64,
}

fn rd16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn rd32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn rd64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}
fn align_up(v: u64, a: u64) -> u64 {
    if a <= 1 {
        v
    } else {
        (v + a - 1) & !(a - 1)
    }
}
fn is_pow2(v: u64) -> bool {
    v != 0 && v & (v - 1) == 0
}

fn module_range_ok(base: u64, total: u64, ptr: u64, len: usize) -> bool {
    let end = match base.checked_add(total) {
        Some(e) => e,
        None => return false,
    };
    match ptr.checked_add(len as u64) {
        Some(e) => ptr >= base && e <= end,
        None => false,
    }
}

fn text_range_ok(m: &Module, ptr: u64, len: usize) -> bool {
    match ptr.checked_add(len as u64) {
        Some(e) => ptr >= m.base && e <= m.base + m.text_end,
        None => false,
    }
}

fn writable_range_ok(m: &Module, ptr: u64, len: usize) -> bool {
    match ptr.checked_add(len as u64) {
        Some(e) => ptr >= m.base + m.text_end && e <= m.base + m.total,
        None => false,
    }
}

fn name_at(image: &[u8], tab_off: usize, tab_size: usize, off: u32) -> Option<&[u8]> {
    let off = off as usize;
    if off >= tab_size {
        return None;
    }
    let start = tab_off.checked_add(off)?;
    let end = tab_off.checked_add(tab_size)?;
    if end > image.len() {
        return None;
    }
    let bytes = &image[start..end];
    let n = bytes.iter().position(|&b| b == 0)?;
    Some(&bytes[..n])
}

fn parse_modinfo(
    image: &[u8],
    off: usize,
    size: usize,
    p: &mut Parsed,
) -> Result<(), i64> {
    if off.checked_add(size).map_or(true, |e| e > image.len()) {
        return Err(ENOEXEC);
    }
    let data = &image[off..off + size];
    let mut pos = 0usize;
    while pos < data.len() {
        let end = data[pos..]
            .iter()
            .position(|&b| b == 0)
            .map(|n| pos + n)
            .unwrap_or(data.len());
        let line = &data[pos..end];
        if !line.is_empty() {
            if let Some(v) = line.strip_prefix(b"name=") {
                if v.is_empty() || v.len() >= MODULE_NAME_MAX {
                    return Err(ENOEXEC);
                }
                for &b in v {
                    if !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                        return Err(ENOEXEC);
                    }
                }
                p.name[..v.len()].copy_from_slice(v);
                p.name_len = v.len();
            } else if let Some(v) = line.strip_prefix(b"vermagic=") {
                if v.len() >= p.vermagic.len() {
                    return Err(ENOEXEC);
                }
                p.vermagic[..v.len()].copy_from_slice(v);
                p.vermagic_len = v.len();
            } else if let Some(v) = line.strip_prefix(b"version=") {
                if v.len() >= p.version.len() {
                    return Err(ENOEXEC);
                }
                p.version[..v.len()].copy_from_slice(v);
                p.version_len = v.len();
            }
            // license/author/description/parm/alias are accepted and not
            // stored; this ABI has no GPL-only symbols and no typed params.
        }
        pos = end + 1;
    }
    Ok(())
}

fn analyze(image: &[u8]) -> Result<Parsed, i64> {
    if image.len() < 64 {
        return Err(ENOEXEC);
    }
    if &image[0..4] != b"\x7fELF"
        || image[4] != 2
        || image[5] != 1
        || image[6] != 1
    {
        return Err(ENOEXEC);
    }
    if rd16(image, 16) != 1 || rd16(image, 18) != 62 || rd32(image, 20) != 1 {
        return Err(ENOEXEC);
    }
    if rd16(image, 52) != 64 || rd16(image, 54) != 0 || rd16(image, 56) != 0 {
        return Err(ENOEXEC);
    }
    let shoff = rd64(image, 40) as usize;
    let shentsize = rd16(image, 58) as usize;
    let shnum = rd16(image, 60) as usize;
    if shoff == 0 || shnum == 0 || shnum > MAX_SECTIONS || shentsize != 64 {
        return Err(ENOEXEC);
    }
    if shoff
        .checked_add(shnum * 64)
        .map_or(true, |e| e > image.len())
    {
        return Err(ENOEXEC);
    }

    let mut p = Parsed {
        nsec: shnum,
        shoff,
        symtab_idx: usize::MAX,
        symtab_off: 0,
        symtab_size: 0,
        strtab_off: 0,
        strtab_size: 0,
        modinfo_off: 0,
        modinfo_size: 0,
        secs: [Sec::EMPTY; MAX_SECTIONS],
        name: [0; MODULE_NAME_MAX],
        name_len: 0,
        version: [0; 32],
        version_len: 0,
        vermagic: [0; 32],
        vermagic_len: 0,
        total: 0,
        text_len: 0,
        ro_end: 0,
        data_end: 0,
    };

    // Pass 1: section headers, metadata sections and alloc-section sanity.
    let shstr_idx = rd16(image, 62) as usize;
    let shstr_off = if shstr_idx < shnum && shstr_idx != 0 {
        let base = shoff + shstr_idx * 64;
        let off = rd64(image, base + 24) as usize;
        let size = rd64(image, base + 32) as usize;
        if off.checked_add(size).map_or(true, |e| e > image.len()) {
            return Err(ENOEXEC);
        }
        Some((off, size))
    } else {
        None
    };

    for i in 0..shnum {
        let b = shoff + i * 64;
        let sh_name = rd32(image, b);
        let sh_type = rd32(image, b + 4);
        let sh_flags = rd64(image, b + 8);
        let sh_off = rd64(image, b + 24) as usize;
        let sh_size = rd64(image, b + 32) as usize;
        let sh_link = rd32(image, b + 40) as usize;
        let sh_entsize = rd64(image, b + 56) as usize;

        if sh_type == SHT_SYMTAB {
            if p.symtab_idx != usize::MAX {
                return Err(ENOEXEC);
            }
            p.symtab_idx = i;
            p.symtab_off = sh_off;
            p.symtab_size = sh_size;
            if sh_entsize != 24 || sh_size % 24 != 0 {
                return Err(ENOEXEC);
            }
            if sh_off.checked_add(sh_size).map_or(true, |e| e > image.len()) {
                return Err(ENOEXEC);
            }
            if sh_link >= shnum {
                return Err(ENOEXEC);
            }
            let lb = shoff + sh_link * 64;
            if rd32(image, lb + 4) != SHT_STRTAB {
                return Err(ENOEXEC);
            }
            p.strtab_off = rd64(image, lb + 24) as usize;
            p.strtab_size = rd64(image, lb + 32) as usize;
            if p.strtab_off
                .checked_add(p.strtab_size)
                .map_or(true, |e| e > image.len())
            {
                return Err(ENOEXEC);
            }
        }
        if let Some((soff, ssize)) = shstr_off {
            if let Some(name) = name_at(image, soff, ssize, sh_name) {
                if name == b".modinfo" {
                    p.modinfo_off = sh_off;
                    p.modinfo_size = sh_size;
                }
            }
        }

        if sh_flags & SHF_ALLOC != 0 {
            if sh_type != SHT_PROGBITS && sh_type != SHT_NOBITS {
                return Err(ENOEXEC);
            }
            if sh_flags & SHF_TLS != 0 {
                return Err(ENOEXEC);
            }
            if sh_flags & SHF_EXECINSTR != 0 && sh_flags & SHF_WRITE != 0 {
                return Err(ENOEXEC);
            }
            if sh_type == SHT_NOBITS && sh_flags & SHF_EXECINSTR != 0 {
                return Err(ENOEXEC);
            }
            if sh_size > MAX_IMAGE as usize {
                return Err(ENOEXEC);
            }
            if sh_type == SHT_PROGBITS
                && sh_off.checked_add(sh_size).map_or(true, |e| e > image.len())
            {
                return Err(ENOEXEC);
            }
        }
        let sh_addralign = rd64(image, b + 48);
        if sh_flags & SHF_ALLOC != 0
            && (!is_pow2(sh_addralign.max(1)) || sh_addralign > PAGE)
        {
            return Err(ENOEXEC);
        }
        if sh_type == SHT_PROGBITS || sh_type == SHT_NOBITS {
            p.secs[i].off = sh_off as u32;
            p.secs[i].size = sh_size as u32;
            p.secs[i].align = sh_addralign.max(1) as u32;
        }
    }
    if p.symtab_idx == usize::MAX {
        return Err(ENOEXEC);
    }
    if p.modinfo_size == 0 || p.modinfo_off == 0 {
        return Err(ENOEXEC);
    }
    parse_modinfo(image, p.modinfo_off, p.modinfo_size, &mut p)?;
    if p.name_len == 0 || p.vermagic_len == 0 {
        return Err(ENOEXEC);
    }

    // Pass 2: place alloc sections into four page-aligned regions.
    let mut text_use = 0u64;
    let mut ro_use = 0u64;
    let mut data_use = 0u64;
    let mut bss_use = 0u64;
    for i in 0..shnum {
        let b = shoff + i * 64;
        let sh_type = rd32(image, b + 4);
        let sh_flags = rd64(image, b + 8);
        if sh_flags & SHF_ALLOC == 0 {
            continue;
        }
        if sh_type != SHT_PROGBITS && sh_type != SHT_NOBITS {
            return Err(ENOEXEC);
        }
        let sh_size = rd64(image, b + 32);
        let align = rd64(image, b + 48).max(1);
        let kind = if sh_flags & SHF_EXECINSTR != 0 {
            SEC_TEXT
        } else if sh_type == SHT_NOBITS {
            SEC_BSS
        } else if sh_flags & SHF_WRITE != 0 {
            SEC_DATA
        } else {
            SEC_RODATA
        };
        let cursor = match kind {
            SEC_TEXT => &mut text_use,
            SEC_RODATA => &mut ro_use,
            SEC_DATA => &mut data_use,
            _ => &mut bss_use,
        };
        *cursor = align_up(*cursor, align);
        p.secs[i].kind = kind;
        p.secs[i].dst = *cursor;
        *cursor += sh_size;
    }
    p.text_len = align_up(text_use, PAGE);
    p.ro_end = p.text_len + align_up(ro_use, PAGE);
    p.data_end = p.ro_end + align_up(data_use, PAGE);
    p.total = p.data_end + align_up(bss_use, PAGE);
    if p.total == 0 || p.total > MAX_IMAGE as u64 {
        return Err(ENOEXEC);
    }
    for i in 0..shnum {
        let kind = p.secs[i].kind;
        let base = match kind {
            SEC_TEXT => 0,
            SEC_RODATA => p.text_len,
            SEC_DATA => p.ro_end,
            SEC_BSS => p.data_end,
            _ => continue,
        };
        p.secs[i].dst += base;
    }
    Ok(p)
}

fn resolve_symbol(
    image: &[u8],
    p: &Parsed,
    base: u64,
    idx: usize,
) -> Result<u64, i64> {
    let nsyms = p.symtab_size / 24;
    if idx >= nsyms {
        return Err(ENOEXEC);
    }
    let b = p.symtab_off + idx * 24;
    let st_name = rd32(image, b);
    let st_info = image[b + 4];
    let st_shndx = rd16(image, b + 6);
    let st_value = rd64(image, b + 8);
    let _ = st_info;
    if st_shndx == 0 {
        let name = name_at(image, p.strtab_off, p.strtab_size, st_name).ok_or(ENOEXEC)?;
        match kernel_export(name) {
            Some(a) => Ok(a),
            None => {
                crate::sprintln!(
                    "modules: unresolved symbol '{}'",
                    core::str::from_utf8(name).unwrap_or("?")
                );
                Err(ENOENT)
            }
        }
    } else if st_shndx == SHN_ABS {
        Ok(st_value)
    } else if st_shndx == SHN_COMMON || st_shndx >= 0xff00 {
        Err(ENOEXEC)
    } else {
        let si = st_shndx as usize;
        if si >= p.nsec {
            return Err(ENOEXEC);
        }
        let s = &p.secs[si];
        if s.kind == SEC_NONE || st_value > s.size as u64 {
            return Err(ENOEXEC);
        }
        Ok(base + s.dst + st_value)
    }
}

fn find_entry(image: &[u8], p: &Parsed, base: u64, want: &[u8]) -> Result<u64, i64> {
    let nsyms = p.symtab_size / 24;
    for i in 0..nsyms {
        let b = p.symtab_off + i * 24;
        let st_name = rd32(image, b);
        let st_shndx = rd16(image, b + 6);
        if st_shndx == 0 || st_shndx >= 0xff00 {
            continue;
        }
        let Some(name) = name_at(image, p.strtab_off, p.strtab_size, st_name) else {
            continue;
        };
        if name != want {
            continue;
        }
        let si = st_shndx as usize;
        if si >= p.nsec || p.secs[si].kind != SEC_TEXT {
            return Err(ENOEXEC);
        }
        return resolve_symbol(image, p, base, i);
    }
    Err(ENOEXEC)
}

fn apply_relocations(image: &[u8], p: &Parsed, base: u64) -> Result<(), i64> {
    for i in 0..p.nsec {
        let b = p.shoff + i * 64;
        if rd32(image, b + 4) != SHT_RELA {
            continue;
        }
        let target = rd32(image, b + 44) as usize;
        if target == 0 || target >= p.nsec || p.secs[target].kind == SEC_NONE {
            continue; // relocation section for debug/non-alloc metadata
        }
        let sh_off = rd64(image, b + 24) as usize;
        let sh_size = rd64(image, b + 32) as usize;
        let sh_entsize = rd64(image, b + 56) as usize;
        if sh_entsize != 24 || sh_size % 24 != 0 {
            return Err(ENOEXEC);
        }
        if sh_off.checked_add(sh_size).map_or(true, |e| e > image.len()) {
            return Err(ENOEXEC);
        }
        let sec = p.secs[target];
        let count = sh_size / 24;
        for k in 0..count {
            let rb = sh_off + k * 24;
            let r_offset = rd64(image, rb) as u64;
            let r_info = rd64(image, rb + 8);
            let sym = (r_info >> 32) as usize;
            let typ = (r_info & 0xffff_ffff) as u32;
            let addend = i64::from_le_bytes(
                image[rb + 16..rb + 24].try_into().unwrap(),
            );
            let width: u64 = match typ {
                0 => 0,
                1 | 24 => 8,
                2 | 4 | 10 | 11 => 4,
                _ => {
                    crate::sprintln!(
                        "modules: unsupported relocation type {} in section {}",
                        typ,
                        i
                    );
                    return Err(ENOEXEC);
                }
            };
            if width != 0 && r_offset.checked_add(width).map_or(true, |e| e > sec.size as u64)
            {
                return Err(ENOEXEC);
            }
            let paddr = base + sec.dst + r_offset;
            if typ == 0 {
                continue;
            }
            let s = resolve_symbol(image, p, base, sym)?;
            match typ {
                1 => {
                    let v = s.wrapping_add(addend as u64);
                    unsafe { (paddr as *mut u64).write_unaligned(v) };
                }
                2 | 4 => {
                    let v = (s as i64)
                        .wrapping_add(addend)
                        .wrapping_sub(paddr as i64);
                    if v < i32::MIN as i64 || v > i32::MAX as i64 {
                        return Err(ENOEXEC);
                    }
                    unsafe { (paddr as *mut i32).write_unaligned(v as i32) };
                }
                10 => {
                    let v = s.wrapping_add(addend as u64);
                    if v > u32::MAX as u64 {
                        return Err(ENOEXEC);
                    }
                    unsafe { (paddr as *mut u32).write_unaligned(v as u32) };
                }
                11 => {
                    let v = s.wrapping_add(addend as u64);
                    if v > i32::MAX as u64 {
                        return Err(ENOEXEC);
                    }
                    unsafe { (paddr as *mut i32).write_unaligned(v as i32) };
                }
                24 => {
                    let v = s
                        .wrapping_add(addend as u64)
                        .wrapping_sub(paddr);
                    unsafe { (paddr as *mut u64).write_unaligned(v) };
                }
                _ => return Err(ENOEXEC),
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Kernel export table
// ---------------------------------------------------------------------------

/// Resolve one undefined module symbol.  This list is the entire kernel ABI a
/// module may use; adding an entry is a deliberate ABI decision.
fn kernel_export(name: &[u8]) -> Option<u64> {
    match name {
        b"fmod_log" => Some(fmod_log as usize as u64),
        b"fmod_alloc" => Some(fmod_alloc as usize as u64),
        b"fmod_free" => Some(fmod_free as usize as u64),
        b"fmod_uptime_ms" => Some(fmod_uptime_ms as usize as u64),
        b"fmod_param_get" => Some(fmod_param_get as usize as u64),
        b"fmod_chardev_register" => Some(fmod_chardev_register as usize as u64),
        b"fmod_chardev_unregister" => Some(fmod_chardev_unregister as usize as u64),
        // Compiler-generated helpers.  The kernel's freestanding mem* routines
        // are the same implementations rustc's codegen uses.
        b"memcpy" => Some(crate::libc::memcpy as usize as u64),
        b"memmove" => Some(crate::libc::memmove as usize as u64),
        b"memset" => Some(crate::libc::memset as usize as u64),
        b"memcmp" => Some(crate::libc::memcmp as usize as u64),
        b"bcmp" => Some(crate::libc::bcmp as usize as u64),
        b"strlen" => Some(crate::libc::strlen as usize as u64),
        _ => None,
    }
}

/// `fmod_log(msg, len)`: write a bounded byte string to the serial console.
unsafe extern "C" fn fmod_log(msg: *const u8, len: usize) {
    if msg.is_null() || len == 0 {
        return;
    }
    let n = len.min(4096);
    let bytes = core::slice::from_raw_parts(msg, n);
    crate::serial::write_str("module: ");
    crate::serial::write_bytes(bytes);
    if bytes.last() != Some(&b'\n') {
        crate::serial::write_str("\n");
    }
}

/// `fmod_alloc(size, align)`: kernel heap allocation.  The heap guarantees
/// 16-byte alignment; a larger alignment request is refused rather than
/// silently ignored.
unsafe extern "C" fn fmod_alloc(size: usize, align: usize) -> *mut u8 {
    if size == 0 || size > 1024 * 1024 || (align > 16 && align != 0) {
        return core::ptr::null_mut();
    }
    heap::kmalloc(size)
}

unsafe extern "C" fn fmod_free(ptr: *mut u8) {
    if !ptr.is_null() {
        heap::kfree(ptr);
    }
}

extern "C" fn fmod_uptime_ms() -> u64 {
    crate::pit::uptime_ms()
}

unsafe fn current_slot() -> Option<usize> {
    let s = CURRENT_SLOT.load(Ordering::Acquire);
    if s < 0 {
        None
    } else {
        Some(s as usize)
    }
}

unsafe fn module_ptr_ok(slot: usize, ptr: u64, len: usize, text_only: bool) -> bool {
    if slot >= MAX_MODULES {
        return false;
    }
    let m = &MODULES[slot];
    if m.state == STATE_EMPTY {
        return false;
    }
    if text_only {
        text_range_ok(m, ptr, len)
    } else {
        module_range_ok(m.base, m.total, ptr, len)
    }
}

/// `fmod_param_get(name, len)`: return a NUL-terminated value pointer for a
/// parameter supplied at load time, or null.  The pointer lives in the module
/// registry until the module is unloaded.
unsafe extern "C" fn fmod_param_get(name: *const u8, len: usize) -> *const u8 {
    let Some(slot) = current_slot() else {
        return core::ptr::null();
    };
    if name.is_null() || len == 0 || len > 31 || !module_ptr_ok(slot, name as u64, len, false)
    {
        return core::ptr::null();
    }
    let key = core::slice::from_raw_parts(name, len);
    let m = &MODULES[slot];
    for i in 0..m.param_count as usize {
        let p = &m.params[i];
        if p.key_len as usize == key.len() && &p.key[..key.len()] == key {
            return p.val.as_ptr();
        }
    }
    core::ptr::null()
}

unsafe extern "C" fn fmod_chardev_register(
    name: *const u8,
    name_len: usize,
    fops: *const FmodFops,
) -> i64 {
    let Some(slot) = current_slot() else {
        return EPERM;
    };
    if name.is_null()
        || name_len == 0
        || name_len >= 32
        || !module_ptr_ok(slot, name as u64, name_len, false)
        || fops.is_null()
        || !module_ptr_ok(slot, fops as u64, core::mem::size_of::<FmodFops>(), false)
    {
        return EFAULT;
    }
    let f = &*fops;
    for cb in [
        f.open.map(|x| x as usize as u64),
        f.release.map(|x| x as usize as u64),
        f.read.map(|x| x as usize as u64),
        f.write.map(|x| x as usize as u64),
    ] {
        if let Some(addr) = cb {
            if !module_ptr_ok(slot, addr, 1, true) {
                return EFAULT;
            }
        }
    }
    let name = core::slice::from_raw_parts(name, name_len);
    match crate::devfs::register_dynamic(
        name,
        10,
        220 + slot as u16,
        0o020666,
        fops,
        slot as u8,
    ) {
        Ok(id) => id as i64,
        Err(e) => e,
    }
}

unsafe extern "C" fn fmod_chardev_unregister(id: i64) -> i64 {
    let Some(slot) = current_slot() else {
        return EPERM;
    };
    if id < 0 || id > u16::MAX as i64 {
        return EINVAL;
    }
    crate::devfs::unregister_dynamic(id as u16, slot as u8)
}

// ---------------------------------------------------------------------------
// Device callback dispatch (called by devfs while a descriptor is open)
// ---------------------------------------------------------------------------

pub fn dev_open(id: u16) -> Result<u64, i64> {
    let Some(fops) = crate::devfs::dynamic_fops(id) else {
        return Err(ENODEV);
    };
    let Some(owner) = crate::devfs::dynamic_owner(id) else {
        return Err(ENODEV);
    };
    let f = unsafe { &*fops };
    if let Some(open) = f.open {
        let r = unsafe { open(id as u64) };
        if r < 0 {
            return Err(r);
        }
    }
    let _g = REG_LOCK.lock();
    if owner as usize >= MAX_MODULES {
        return Err(ENODEV);
    }
    let m = unsafe { &mut MODULES[owner as usize] };
    if m.state == STATE_EMPTY {
        return Err(ENODEV);
    }
    m.refs = m.refs.saturating_add(1);
    Ok(0)
}

pub fn dev_release(id: u16) {
    let Some(owner) = crate::devfs::dynamic_owner(id) else {
        return;
    };
    if let Some(fops) = crate::devfs::dynamic_fops(id) {
        if let Some(release) = unsafe { &*fops }.release {
            unsafe { release(id as u64) };
        }
    }
    let _g = REG_LOCK.lock();
    if (owner as usize) < MAX_MODULES {
        let m = unsafe { &mut MODULES[owner as usize] };
        m.refs = m.refs.saturating_sub(1);
    }
}

pub fn dev_read(
    id: u16,
    offset: &mut u64,
    _nonblock: bool,
    pml4: u64,
    ptr: u64,
    len: usize,
) -> i64 {
    let Some(fops) = crate::devfs::dynamic_fops(id) else {
        return ENODEV;
    };
    let f = unsafe { &*fops };
    let Some(read) = f.read else {
        return EINVAL;
    };
    if len == 0 {
        return 0;
    }
    let want = len.min(4096);
    let mut buf = [0u8; 4096];
    let r = unsafe { read(id as u64, buf.as_mut_ptr(), want, *offset) };
    if r < 0 {
        return r;
    }
    if r as usize > want {
        return EIO;
    }
    if r > 0 {
        if unsafe { crate::linux::write_user(pml4, ptr, &buf[..r as usize]) }.is_err() {
            return EFAULT;
        }
        *offset = offset.wrapping_add(r as u64);
    }
    r
}

pub fn dev_write(id: u16, pml4: u64, ptr: u64, len: usize) -> i64 {
    let Some(fops) = crate::devfs::dynamic_fops(id) else {
        return ENODEV;
    };
    let f = unsafe { &*fops };
    let Some(write) = f.write else {
        return EINVAL;
    };
    if len == 0 {
        return 0;
    }
    let want = len.min(4096);
    let mut buf = [0u8; 4096];
    if unsafe { crate::linux::copy_from_user(pml4, ptr, &mut buf[..want]) }.is_err() {
        return EFAULT;
    }
    let r = unsafe { write(id as u64, buf.as_ptr(), want, 0) };
    if r < 0 {
        return r;
    }
    if r as usize > want {
        return EIO;
    }
    r
}

// ---------------------------------------------------------------------------
// Load / unload
// ---------------------------------------------------------------------------

fn parse_params(params: &[u8], out: &mut [Param; MAX_PARAMS]) -> Result<u8, i64> {
    let mut count = 0usize;
    let mut pos = 0usize;
    while pos < params.len() {
        while pos < params.len()
            && (params[pos] == b' ' || params[pos] == b',' || params[pos] == b'\n')
        {
            pos += 1;
        }
        if pos >= params.len() {
            break;
        }
        let start = pos;
        while pos < params.len()
            && params[pos] != b' '
            && params[pos] != b','
            && params[pos] != b'\n'
        {
            pos += 1;
        }
        let tok = &params[start..pos];
        if tok.is_empty() {
            continue;
        }
        let Some(eq) = tok.iter().position(|&b| b == b'=') else {
            return Err(EINVAL);
        };
        let key = &tok[..eq];
        let val = &tok[eq + 1..];
        if key.is_empty() || key.len() > 31 || val.len() > 127 {
            return Err(EINVAL);
        }
        for &b in key {
            if !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return Err(EINVAL);
            }
        }
        if count == MAX_PARAMS {
            return Err(ENOSPC);
        }
        out[count].key[..key.len()].copy_from_slice(key);
        out[count].key_len = key.len() as u8;
        out[count].val[..val.len()].copy_from_slice(val);
        out[count].val_len = val.len() as u8;
        out[count].val[val.len()] = 0;
        count += 1;
    }
    Ok(count as u8)
}

pub fn load(image: &[u8], params: &[u8], ignore_vermagic: bool) -> i64 {
    if !ready() {
        return ENODEV;
    }
    if image.len() == 0 || image.len() > MAX_IMAGE {
        return ENOEXEC;
    }
    let p = match analyze(image) {
        Ok(p) => p,
        Err(e) => {
            crate::sprintln!("modules: rejected image (err {})", e);
            return e;
        }
    };
    if !ignore_vermagic
        && (p.vermagic_len != crate::KERNEL_RELEASE.len()
            || &p.vermagic[..p.vermagic_len] != crate::KERNEL_RELEASE.as_bytes())
    {
        crate::sprintln!(
            "modules: vermagic mismatch (module '{}', kernel '{}')",
            core::str::from_utf8(&p.vermagic[..p.vermagic_len]).unwrap_or("?"),
            crate::KERNEL_RELEASE
        );
        return ENOEXEC;
    }
    if slot_by_name(&p.name[..p.name_len]).is_some() {
        return EEXIST;
    }
    let pages = (p.total / PAGE) as usize;
    let Some(base) = arena_alloc(pages) else {
        return ENOMEM;
    };
    unsafe {
        core::ptr::write_bytes(base as *mut u8, 0, p.total as usize);
    }
    // Copy allocated PROGBITS payloads.
    for i in 0..p.nsec {
        let b = p.shoff + i * 64;
        let sh_type = rd32(image, b + 4);
        let sh_flags = rd64(image, b + 8);
        if sh_flags & SHF_ALLOC == 0 || sh_type != SHT_PROGBITS || p.secs[i].kind == SEC_NONE
        {
            continue;
        }
        let src = p.secs[i].off as usize;
        let n = p.secs[i].size as usize;
        unsafe {
            core::ptr::copy_nonoverlapping(
                image.as_ptr().add(src),
                (base + p.secs[i].dst) as *mut u8,
                n,
            );
        }
    }
    if let Err(e) = apply_relocations(image, &p, base) {
        release_module_memory(base, p.total);
        return e;
    }
    let init = match find_entry(image, &p, base, b"fmod_init") {
        Ok(a) => a,
        Err(e) => {
            crate::sprintln!("modules: missing fmod_init");
            release_module_memory(base, p.total);
            return e;
        }
    };
    let exit = match find_entry(image, &p, base, b"fmod_exit") {
        Ok(a) => a,
        Err(e) => {
            crate::sprintln!("modules: missing fmod_exit");
            release_module_memory(base, p.total);
            return e;
        }
    };
    protect_module(&p, base);

    let mut slot = usize::MAX;
    {
        let _g = REG_LOCK.lock();
        for i in 0..MAX_MODULES {
            let m = unsafe { &mut MODULES[i] };
            if m.state == STATE_EMPTY {
                *m = Module::EMPTY;
                m.state = STATE_LOADING;
                m.refs = 0;
                m.generation = NEXT_GEN.fetch_add(1, Ordering::Relaxed) as u32;
                m.name[..p.name_len].copy_from_slice(&p.name[..p.name_len]);
                m.name_len = p.name_len as u8;
                m.version[..p.version_len].copy_from_slice(&p.version[..p.version_len]);
                m.version_len = p.version_len as u8;
                m.base = base;
                m.total = p.total;
                m.text_end = p.text_len;
                m.ro_end = p.ro_end;
                m.data_end = p.data_end;
                m.init = init;
                m.exit = exit;
                m.param_count = 0;
                slot = i;
                break;
            }
        }
    }
    if slot == usize::MAX {
        release_module_memory(base, p.total);
        return ENOSPC;
    }
    let mut parsed_params = [Param::EMPTY; MAX_PARAMS];
    let pcount = match parse_params(params, &mut parsed_params) {
        Ok(n) => n,
        Err(e) => {
            {
                let _g = REG_LOCK.lock();
                unsafe { MODULES[slot] = Module::EMPTY };
            }
            release_module_memory(base, p.total);
            return e;
        }
    };
    {
        let _g = REG_LOCK.lock();
        let m = unsafe { &mut MODULES[slot] };
        m.param_count = pcount;
        for i in 0..pcount as usize {
            m.params[i] = parsed_params[i];
        }
    }

    CURRENT_SLOT.store(slot as i32, Ordering::Release);
    let entry: unsafe extern "C" fn() -> i32 = unsafe { core::mem::transmute(init) };
    let r = unsafe { entry() };
    CURRENT_SLOT.store(-1, Ordering::Release);
    if r < 0 {
        crate::sprintln!(
            "modules: '{}' init returned {}",
            core::str::from_utf8(&p.name[..p.name_len]).unwrap_or("?"),
            r
        );
        crate::devfs::force_unregister_owned(slot as u8);
        let _g = REG_LOCK.lock();
        unsafe { MODULES[slot] = Module::EMPTY };
        drop(_g);
        release_module_memory(base, p.total);
        return r as i64;
    }
    let _g = REG_LOCK.lock();
    unsafe {
        MODULES[slot].state = STATE_LIVE;
    }
    crate::sprintln!(
        "modules: loaded '{}' {} ({} bytes, refs 0)",
        core::str::from_utf8(&p.name[..p.name_len]).unwrap_or("?"),
        core::str::from_utf8(&p.version[..p.version_len]).unwrap_or("?"),
        p.total
    );
    0
}

pub fn unload(name: &[u8], nonblock: bool) -> i64 {
    if name.is_empty() {
        return ENOENT;
    }
    let slot = {
        let _g = REG_LOCK.lock();
        let mut found = usize::MAX;
        for (i, m) in unsafe { MODULES.iter().enumerate() } {
            if m.state != STATE_EMPTY
                && m.name_len as usize == name.len()
                && &m.name[..name.len()] == name
            {
                found = i;
                break;
            }
        }
        if found == usize::MAX {
            return ENOENT;
        }
        let m = unsafe { &MODULES[found] };
        if m.state != STATE_LIVE {
            return EBUSY;
        }
        if m.refs != 0 {
            return if nonblock { EWOULDBLOCK } else { EBUSY };
        }
        unsafe {
            MODULES[found].state = STATE_UNLOADING;
        }
        found
    };
    let (exit, base, total) = {
        let _g = REG_LOCK.lock();
        let m = unsafe { &MODULES[slot] };
        (m.exit, m.base, m.total)
    };
    CURRENT_SLOT.store(slot as i32, Ordering::Release);
    if exit != 0 {
        let f: unsafe extern "C" fn() = unsafe { core::mem::transmute(exit) };
        unsafe { f() };
    }
    CURRENT_SLOT.store(-1, Ordering::Release);
    let leftovers = crate::devfs::dynamic_owned_count(slot as u8);
    let leftovers = if leftovers != 0 {
        crate::devfs::force_unregister_owned(slot as u8)
    } else {
        0
    };
    let _g = REG_LOCK.lock();
    let refs = unsafe { MODULES[slot].refs };
    if refs != 0 || leftovers != 0 {
        unsafe {
            MODULES[slot].state = STATE_LIVE;
        }
        return EBUSY;
    }
    unsafe {
        MODULES[slot] = Module::EMPTY;
    }
    drop(_g);
    release_module_memory(base, total);
    crate::sprintln!("modules: unloaded '{}'", core::str::from_utf8(name).unwrap_or("?"));
    0
}

/// `/proc/modules` state name.
pub fn state_name(state: u8) -> &'static str {
    match state {
        STATE_LOADING => "Loading",
        STATE_LIVE => "Live",
        STATE_UNLOADING => "Unloading",
        _ => "Unknown",
    }
}
