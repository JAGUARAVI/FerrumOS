//! Native ELF64 image loader (ET_EXEC, static-PIE ET_DYN and ET_DYN+PT_INTERP).
//!
//! Every native image is mapped inside the high user window
//! (`USER_BASE..USER_LIMIT`).  The loader never touches the Linux ABI
//! tables: a native static executable is still an ET_EXEC at
//! `USER_BASE + 4 MiB`, a static-PIE is an ET_DYN mapped at the same base and
//! relocated by the kernel (R_X86_64_RELATIVE only), and a dynamically linked
//! ET_DYN carries a `PT_INTERP` naming a native static loader
//! (`/bin/ld-ferrum`) that is mapped at `USER_INTERP_BASE`.  The kernel does
//! not apply the dynamic executable's relocations in that case; the native
//! loader does, in ring 3, through native `mmap`/file primitives.
//!
//! Differences from the Linux loader in `linux_abi/elf.rs` are deliberate:
//! this is the native ABI loader and only the native ABI's image shapes are
//! accepted.  Bounds and page-permission checks are kept here, next to the
//! mapping code, so a malformed image cannot make the kernel write outside
//! its own image pages.

use crate::pmm;
use crate::user::{ENOEXEC, USER_BASE, USER_LIMIT};
use crate::vmm;
use core::ptr;

const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_TLS: u32 = 7;
const PF_X: u32 = 1;
const PF_W: u32 = 2;

const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_PLTRELSZ: u64 = 2;
const DT_REL: u64 = 17;
const DT_RELSZ: u64 = 18;
const DT_JMPREL: u64 = 23;
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
const DT_RELAENT: u64 = 9;
const DT_RELACOUNT: u64 = 0x6fff_fff9;

const R_X86_64_NONE: u32 = 0;
const R_X86_64_RELATIVE: u32 = 8;

/// Maximum number of program headers accepted from a native image.  Every
/// native producer emits two or three; the bound keeps the parser's stack
/// use fixed.
const MAX_PHDRS: usize = 32;
/// Maximum mapped image span (64 MiB user window, historical 16 MiB image
/// bound).
const MAX_IMAGE_SPAN: u64 = 16 * 1024 * 1024;
/// Maximum number of static-PIE relative relocations the kernel applies.
/// Bounded so a corrupt `.rela.dyn` cannot turn spawn into an unbounded loop.
const MAX_RELOCS: usize = 65_536;
const MAX_RELA_BYTES: usize = MAX_RELOCS * 24;

/// PT_INTERP path (NUL not included).
#[derive(Clone, Copy)]
pub struct Interp {
    pub path: [u8; 128],
    pub len: usize,
}

/// PT_TLS initialisation image.  `offset` is the file offset of the
/// initialisation bytes; the runtime block is placed by `user.rs`.
#[derive(Clone, Copy)]
pub struct TlsInfo {
    pub offset: usize,
    pub filesz: usize,
    pub memsz: usize,
    pub align: u64,
}

#[derive(Clone, Copy)]
struct Seg {
    off: usize,
    va: u64,
    filesz: usize,
    memsz: usize,
    flags: u32,
}

#[derive(Clone, Copy)]
struct Parsed {
    et_dyn: bool,
    entry: u64,
    phoff: usize,
    phentsize: usize,
    phnum: usize,
    min_page: u64,
    max_page: u64,
    segs: [Seg; MAX_PHDRS],
    nsegs: usize,
    dynamic: Option<(u64, usize, usize)>, // vaddr, file offset, filesz
    interp: Option<Interp>,
    tls: Option<TlsInfo>,
}

/// Result of mapping one native image into a fresh address space.
pub struct Loaded {
    /// Absolute entry point (bias already applied).
    pub entry: u64,
    /// First byte after the image; the initial brk.
    pub brk: u64,
    pub image_base: u64,
    pub image_end: u64,
    /// Value added to every link-time virtual address.
    pub bias: u64,
    /// Absolute address of the mapped program headers, or 0 when the ELF
    /// header is not part of a PT_LOAD (historical native ET_EXEC layout).
    pub phdr: u64,
    pub phnum: u16,
    pub phentsize: u16,
    /// Absolute PT_DYNAMIC address (0 when absent).
    pub dynamic: u64,
    pub interp: Option<Interp>,
    pub tls: Option<TlsInfo>,
    pub et_dyn: bool,
    /// Relative relocations applied by the kernel (0 for interpreter images).
    pub relocs: u32,
}

fn rd16(b: &[u8], off: usize) -> Option<u16> {
    b.get(off..off + 2).map(|s| u16::from_le_bytes([s[0], s[1]]))
}
fn rd32(b: &[u8], off: usize) -> Option<u32> {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
fn rd64(b: &[u8], off: usize) -> Option<u64> {
    b.get(off..off + 8).map(|s| {
        u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    })
}

/// Parse and lightly validate the ELF header and program headers.  No page
/// is mapped by this function, so it is safe to call before choosing a load
/// base.
fn parse(file: &[u8]) -> Result<Parsed, i32> {
    if file.len() < 64 || &file[0..4] != b"\x7fELF" {
        return Err(ENOEXEC);
    }
    if file[4] != 2 || file[5] != 1 || file[6] != 1 {
        return Err(ENOEXEC); // 64-bit, little endian, version 1
    }
    let e_type = rd16(file, 16).ok_or(ENOEXEC)?;
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(ENOEXEC);
    }
    if rd16(file, 18).ok_or(ENOEXEC)? != EM_X86_64 {
        return Err(ENOEXEC);
    }
    let et_dyn = e_type == ET_DYN;
    let entry = rd64(file, 24).ok_or(ENOEXEC)?;
    let phoff = rd64(file, 32).ok_or(ENOEXEC)? as usize;
    let phentsize = rd16(file, 54).ok_or(ENOEXEC)? as usize;
    let phnum = rd16(file, 56).ok_or(ENOEXEC)? as usize;
    if phentsize < 56 || phnum == 0 || phnum > MAX_PHDRS {
        return Err(ENOEXEC);
    }
    if phoff > file.len() || phnum * phentsize > file.len() - phoff {
        return Err(ENOEXEC);
    }

    let mut p = Parsed {
        et_dyn,
        entry,
        phoff,
        phentsize,
        phnum,
        min_page: u64::MAX,
        max_page: 0,
        segs: [Seg { off: 0, va: 0, filesz: 0, memsz: 0, flags: 0 }; MAX_PHDRS],
        nsegs: 0,
        dynamic: None,
        interp: None,
        tls: None,
    };

    for i in 0..phnum {
        let off = phoff + i * phentsize;
        let ty = rd32(file, off).ok_or(ENOEXEC)?;
        let flags = rd32(file, off + 4).ok_or(ENOEXEC)?;
        let p_offset = rd64(file, off + 8).ok_or(ENOEXEC)? as usize;
        let p_vaddr = rd64(file, off + 16).ok_or(ENOEXEC)?;
        let p_filesz = rd64(file, off + 32).ok_or(ENOEXEC)? as usize;
        let p_memsz = rd64(file, off + 40).ok_or(ENOEXEC)? as usize;
        let p_align = rd64(file, off + 48).ok_or(ENOEXEC)?;
        match ty {
            PT_LOAD => {
                if p_memsz < p_filesz
                    || p_offset > file.len()
                    || p_filesz > file.len() - p_offset
                {
                    return Err(ENOEXEC);
                }
                if p_align != 0 && p_align != 1 {
                    if !p_align.is_power_of_two() || p_align < 4096 {
                        return Err(ENOEXEC);
                    }
                    if p_vaddr % p_align != (p_offset as u64) % p_align {
                        return Err(ENOEXEC);
                    }
                }
                if p_memsz == 0 {
                    continue;
                }
                let end = p_vaddr.checked_add(p_memsz as u64).ok_or(ENOEXEC)?;
                if p.et_dyn {
                    // ET_DYN link addresses are relative; the absolute
                    // window check happens after the base is chosen.
                    if end > (1u64 << 48) {
                        return Err(ENOEXEC);
                    }
                } else if p_vaddr < USER_BASE + 0x1000 || end > USER_LIMIT {
                    return Err(ENOEXEC);
                }
                if p.nsegs == MAX_PHDRS {
                    return Err(ENOEXEC);
                }
                p.segs[p.nsegs] = Seg {
                    off: p_offset,
                    va: p_vaddr,
                    filesz: p_filesz,
                    memsz: p_memsz,
                    flags,
                };
                p.nsegs += 1;
                p.min_page = p.min_page.min(p_vaddr & !0xfff);
                p.max_page = p.max_page.max((end + 0xfff) & !0xfff);
            }
            PT_DYNAMIC => {
                if p.dynamic.is_some()
                    || p_filesz < 16
                    || p_filesz > 0x1_0000
                    || p_offset > file.len()
                    || p_filesz > file.len() - p_offset
                {
                    return Err(ENOEXEC);
                }
                p.dynamic = Some((p_vaddr, p_offset, p_filesz));
            }
            PT_INTERP => {
                if !p.et_dyn || p.interp.is_some() || p_filesz == 0 || p_filesz > 128 {
                    return Err(ENOEXEC);
                }
                if p_offset > file.len() || p_filesz > file.len() - p_offset {
                    return Err(ENOEXEC);
                }
                let bytes = &file[p_offset..p_offset + p_filesz];
                // PT_INTERP normally includes the trailing NUL in p_filesz;
                // strip exactly the terminator and reject embedded NULs.
                let path_len = match bytes.iter().position(|&b| b == 0) {
                    Some(i) => {
                        if bytes[i..].iter().any(|&b| b != 0) {
                            return Err(ENOEXEC);
                        }
                        i
                    }
                    None => bytes.len(),
                };
                if path_len == 0 || bytes[0] != b'/' {
                    return Err(ENOEXEC);
                }
                let mut path = [0u8; 128];
                path[..path_len].copy_from_slice(&bytes[..path_len]);
                p.interp = Some(Interp { path, len: path_len });
            }
            PT_TLS => {
                if p_memsz == 0 {
                    continue;
                }
                if p.tls.is_some()
                    || p_filesz > p_memsz
                    || p_offset > file.len()
                    || p_filesz > file.len() - p_offset
                {
                    return Err(ENOEXEC);
                }
                let align = if p_align == 0 { 1 } else { p_align };
                if !align.is_power_of_two() || align > 4096 {
                    return Err(ENOEXEC);
                }
                p.tls = Some(TlsInfo {
                    offset: p_offset,
                    filesz: p_filesz,
                    memsz: p_memsz,
                    align,
                });
            }
            _ => {}
        }
    }
    if p.nsegs == 0 || p.min_page == u64::MAX || p.max_page <= p.min_page {
        return Err(ENOEXEC);
    }
    Ok(p)
}

/// Map one native image into `pml4`.
///
/// `exec_base` is the base for an ET_DYN without `PT_INTERP` (static-PIE);
/// `dyn_base` is the base for an ET_DYN **with** `PT_INTERP`.  Splitting the
/// two lets `user.rs` place the interpreter at `USER_INTERP_BASE` while the
/// dynamic executable itself starts at `USER_DYN_BASE`, without a second pass
/// over the header.  ET_EXEC images are mapped at their link address; the
/// bases are ignored for them.
///
/// A `dyn_base` of zero rejects an ET_DYN image with `PT_INTERP`; that is how
/// the interpreter loader itself is required to be static.
pub unsafe fn load_image(
    pml4: u64,
    file: &[u8],
    exec_base: u64,
    dyn_base: u64,
) -> Result<Loaded, i32> {
    let p = parse(file)?;
    let base = if p.et_dyn {
        if p.interp.is_some() {
            dyn_base
        } else {
            exec_base
        }
    } else {
        0
    };
    if p.et_dyn {
        if base == 0 || base < USER_BASE + 0x1000 || base & 0xfff != 0 {
            return Err(ENOEXEC);
        }
    }
    let min_page = p.min_page & !0xfff;
    let bias = if p.et_dyn {
        if min_page > base {
            return Err(ENOEXEC);
        }
        base - min_page
    } else {
        0
    };
    let image_base = min_page.checked_add(bias).ok_or(ENOEXEC)?;
    let image_end = p.max_page.checked_add(bias).ok_or(ENOEXEC)?;
    if image_base < USER_BASE + 0x1000 || image_end > USER_LIMIT {
        return Err(ENOEXEC);
    }
    if image_end - image_base > MAX_IMAGE_SPAN {
        return Err(ENOEXEC);
    }
    let n_pages = ((image_end - image_base) / 4096) as usize;
    if n_pages == 0 || n_pages > 4096 {
        return Err(ENOEXEC);
    }

    // Per-page union of segment permissions.  A page shared by two segments
    // gets the union, so a W^X page is impossible unless the image asked for
    // it; reject that rather than silently weakening one segment.
    let mut mapped = [0u64; 64];
    let mut writable = [0u64; 64];
    let mut executable = [0u64; 64];
    for i in 0..p.nsegs {
        let s = p.segs[i];
        if s.memsz == 0 {
            continue;
        }
        let start = ((s.va & !0xfff) + bias - image_base) / 4096;
        let end = (((s.va + bias + s.memsz as u64 + 0xfff) & !0xfff) - image_base) / 4096;
        for pg in start..end {
            let idx = pg as usize;
            if idx >= n_pages || idx >= 4096 {
                return Err(ENOEXEC);
            }
            mapped[idx / 64] |= 1u64 << (idx % 64);
            if s.flags & PF_W != 0 {
                writable[idx / 64] |= 1u64 << (idx % 64);
            }
            if s.flags & PF_X != 0 {
                executable[idx / 64] |= 1u64 << (idx % 64);
            }
        }
    }
    for idx in 0..n_pages {
        let m = mapped[idx / 64] & (1u64 << (idx % 64)) != 0;
        let w = writable[idx / 64] & (1u64 << (idx % 64)) != 0;
        let x = executable[idx / 64] & (1u64 << (idx % 64)) != 0;
        if w && x {
            return Err(ENOEXEC);
        }
        if !m {
            return Err(ENOEXEC); // no holes inside one native image
        }
    }

    // Allocate and map every image page.
    for idx in 0..n_pages {
        let va = image_base + idx as u64 * 4096;
        let pa = match pmm::alloc_zeroed_page() {
            Some(p) => p,
            None => return Err(-2),
        };
        let w = writable[idx / 64] & (1u64 << (idx % 64)) != 0;
        let x = executable[idx / 64] & (1u64 << (idx % 64)) != 0;
        let mut flags = vmm::PRESENT | vmm::USER | vmm::NX;
        if w {
            flags |= vmm::WRITE;
        }
        if x {
            flags &= !vmm::NX;
        }
        if !vmm::map_page(pml4, va, pa, flags, || pmm::alloc_zeroed_page()) {
            pmm::free_page(pa);
            return Err(-2);
        }
    }

    // Copy segment contents into the physical pages (the kernel identity map
    // makes this a plain memcpy).  p_memsz beyond p_filesz is already zero
    // because every page was allocated zeroed; only the tail of the final
    // partial page can contain stale bytes, so zero [filesz, memsz) too.
    for i in 0..p.nsegs {
        let s = p.segs[i];
        if s.filesz > 0 {
            copy_file_range(pml4, s.va + bias, file, s.off, s.filesz)?;
        }
        let mut done = s.filesz;
        while done < s.memsz {
            let va = s.va + bias + done as u64;
            let page = va & !0xfff;
            let in_page = (va & 0xfff) as usize;
            let n = (4096 - in_page).min(s.memsz - done);
            let pa = vmm::translate(pml4, page).ok_or(ENOEXEC)?;
            ptr::write_bytes((pa as usize + in_page) as *mut u8, 0, n);
            done += n;
        }
        if s.va + bias < image_base || s.va + bias + s.filesz as u64 > image_end {
            return Err(ENOEXEC);
        }
    }

    // A static-PIE is relocated by the kernel before it can run.  An image
    // with a PT_INTERP is relocated by the native loader instead; doing it
    // here as well would double-apply relative relocations.
    let relocs = if p.et_dyn && p.interp.is_none() {
        apply_relative(pml4, &p, bias, image_base, image_end)?
    } else {
        0
    };

    let entry = p.entry.checked_add(bias).ok_or(ENOEXEC)?;
    let mut in_exec = false;
    for i in 0..p.nsegs {
        let s = p.segs[i];
        if s.flags & PF_X != 0
            && entry >= s.va + bias
            && entry < s.va + bias + s.memsz as u64
        {
            in_exec = true;
            break;
        }
    }
    if !in_exec {
        return Err(ENOEXEC);
    }

    // AT_PHDR is only meaningful when the ELF header is part of a mapped
    // PT_LOAD.  The historical native ET_EXEC layout starts the first LOAD
    // after the headers, so `phdr` is zero there and the stack builder omits
    // AT_PHDR.
    let mut phdr = 0u64;
    for i in 0..p.nsegs {
        let s = p.segs[i];
        if s.off == 0 && s.va + bias == image_base {
            let need = p.phoff + p.phnum * p.phentsize;
            if s.filesz >= need {
                phdr = image_base + p.phoff as u64;
            }
            break;
        }
    }

    let dynamic = match p.dynamic {
        Some((va, _, _)) => {
            let abs = va.checked_add(bias).ok_or(ENOEXEC)?;
            if abs < image_base || abs >= image_end {
                return Err(ENOEXEC);
            }
            abs
        }
        None => 0,
    };

    Ok(Loaded {
        entry,
        brk: image_end,
        image_base,
        image_end,
        bias,
        phdr,
        phnum: p.phnum as u16,
        phentsize: p.phentsize as u16,
        dynamic,
        interp: p.interp,
        tls: p.tls,
        et_dyn: p.et_dyn,
        relocs,
    })
}

unsafe fn copy_file_range(
    pml4: u64,
    va: u64,
    file: &[u8],
    off: usize,
    len: usize,
) -> Result<(), i32> {
    let mut done = 0usize;
    while done < len {
        let cur = va + done as u64;
        let page = cur & !0xfff;
        let in_page = (cur & 0xfff) as usize;
        let n = (4096 - in_page).min(len - done);
        let pa = vmm::translate(pml4, page).ok_or(ENOEXEC)?;
        ptr::copy_nonoverlapping(
            file.as_ptr().add(off + done),
            (pa as usize + in_page) as *mut u8,
            n,
        );
        done += n;
    }
    Ok(())
}

/// Read one u64 from a mapped image page.  We are still on the kernel page
/// tables, so image bytes are reached through `vmm::translate`.
unsafe fn read_image_u64(pml4: u64, va: u64, lo: u64, hi: u64) -> Result<u64, i32> {
    if va < lo || va.checked_add(8).map_or(true, |e| e > hi) {
        return Err(ENOEXEC);
    }
    let pa = vmm::translate(pml4, va & !0xfff).ok_or(ENOEXEC)?;
    let p = (pa & !0xfff) as *const u8;
    Ok(ptr::read_unaligned(
        p.add((va & 0xfff) as usize) as *const u64,
    ))
}

unsafe fn read_image_bytes(
    pml4: u64,
    va: u64,
    out: &mut [u8],
    lo: u64,
    hi: u64,
) -> Result<(), i32> {
    let mut done = 0usize;
    while done < out.len() {
        let cur = va + done as u64;
        if cur < lo || cur >= hi {
            return Err(ENOEXEC);
        }
        let page = cur & !0xfff;
        let in_page = (cur & 0xfff) as usize;
        let n = (4096 - in_page).min(out.len() - done);
        let pa = vmm::translate(pml4, page).ok_or(ENOEXEC)?;
        ptr::copy_nonoverlapping(
            ((pa & !0xfff) as usize + in_page) as *const u8,
            out.as_mut_ptr().add(done),
            n,
        );
        done += n;
    }
    Ok(())
}

/// Apply the R_X86_64_RELATIVE entries of a static-PIE.  Every target must be
/// in a writable image page: text relocations are rejected so the W^X policy
/// is never weakened for a static PIE.
unsafe fn apply_relative(
    pml4: u64,
    p: &Parsed,
    bias: u64,
    image_base: u64,
    image_end: u64,
) -> Result<u32, i32> {
    let Some((dyn_va, _, dyn_len)) = p.dynamic else {
        return Ok(0);
    };
    let dyn_base = dyn_va.checked_add(bias).ok_or(ENOEXEC)?;
    if dyn_base < image_base || dyn_base + dyn_len as u64 > image_end {
        return Err(ENOEXEC);
    }
    let mut rela_va = 0u64;
    let mut rela_sz = 0usize;
    let mut rela_ent = 24u64;
    let mut off = 0usize;
    let mut guard = 0;
    while off + 16 <= dyn_len {
        let tag = read_image_u64(pml4, dyn_base + off as u64, image_base, image_end)?;
        let val = read_image_u64(pml4, dyn_base + off as u64 + 8, image_base, image_end)?;
        if tag == DT_NULL {
            break;
        }
        match tag {
            DT_RELA => rela_va = val,
            DT_RELASZ => rela_sz = val as usize,
            DT_RELAENT => rela_ent = val,
            DT_RELACOUNT => {}
            // A static-PIE must be fully self-contained: the kernel applies
            // relative relocations only and never runs an interpreter.  A
            // producer that needs any of these is a dynamic executable and
            // must carry PT_INTERP instead.
            DT_NEEDED => return Err(ENOEXEC),
            DT_JMPREL | DT_PLTRELSZ | DT_REL | DT_RELSZ if val != 0 => {
                return Err(ENOEXEC)
            }
            _ => {}
        }
        off += 16;
        guard += 1;
        if guard == 128 {
            return Err(ENOEXEC);
        }
    }
    if rela_sz == 0 {
        return Ok(0);
    }
    if rela_ent != 24 || rela_sz % 24 != 0 || rela_sz > MAX_RELA_BYTES {
        return Err(ENOEXEC);
    }
    let count = rela_sz / 24;
    let rela_base = rela_va.checked_add(bias).ok_or(ENOEXEC)?;
    if rela_base < image_base || rela_base >= image_end {
        return Err(ENOEXEC);
    }
    let writable = writable_pages(p, bias, image_base);
    let mut applied = 0u32;
    for i in 0..count {
        let e = rela_base + (i * 24) as u64;
        let r_offset = read_image_u64(pml4, e, image_base, image_end)?;
        let r_info = read_image_u64(pml4, e + 8, image_base, image_end)?;
        let r_addend = read_image_u64(pml4, e + 16, image_base, image_end)? as i64;
        let ty = r_info as u32;
        if ty == R_X86_64_NONE {
            continue;
        }
        if ty != R_X86_64_RELATIVE {
            return Err(ENOEXEC);
        }
        if r_offset & 7 != 0 {
            return Err(ENOEXEC);
        }
        let target = r_offset.checked_add(bias).ok_or(ENOEXEC)?;
        if target < image_base || target + 8 > image_end {
            return Err(ENOEXEC);
        }
        let idx = ((target & !0xfff) - image_base) / 4096;
        if idx as usize >= 4096 || writable[idx as usize / 64] & (1u64 << (idx % 64)) == 0 {
            return Err(ENOEXEC);
        }
        let pa = vmm::translate(pml4, target & !0xfff).ok_or(ENOEXEC)?;
        let value = (bias as i64).wrapping_add(r_addend) as u64;
        ptr::write_unaligned(
            ((pa & !0xfff) as usize + (target & 0xfff) as usize) as *mut u64,
            value,
        );
        applied += 1;
    }
    Ok(applied)
}

/// Writable page bitmap of an image (indexed from the absolute image base).
fn writable_pages(p: &Parsed, bias: u64, image_base: u64) -> [u64; 64] {
    let mut w = [0u64; 64];
    for i in 0..p.nsegs {
        let s = p.segs[i];
        if s.flags & PF_W == 0 || s.memsz == 0 {
            continue;
        }
        let abs_va = s.va + bias;
        if abs_va < image_base {
            continue;
        }
        let start = ((abs_va & !0xfff) - image_base) / 4096;
        let end = (((abs_va + s.memsz as u64 + 0xfff) & !0xfff) - image_base) / 4096;
        for pg in start..end {
            if (pg as usize) < 4096 {
                w[pg as usize / 64] |= 1u64 << (pg % 64);
            }
        }
    }
    w
}
