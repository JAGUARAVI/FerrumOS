//! ELF64 static executable loader for ring-3 programs.

use crate::pmm;
use crate::user::{USER_BASE, USER_LIMIT};
use crate::vmm;
use core::ptr;

const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 62;
const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;

pub struct Loaded {
    pub entry: u64,
    pub brk: u64,
    pub image_base: u64,
    pub image_end: u64,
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

pub unsafe fn load(pml4: u64, file: &[u8]) -> Result<Loaded, i32> {
    if file.len() < 64 || &file[0..4] != b"\x7fELF" {
        return Err(-1);
    }
    if file[4] != 2 || file[5] != 1 || file[6] != 1 {
        return Err(-1); // 64-bit, little endian, version 1
    }
    if rd16(file, 16).ok_or(-1)? != ET_EXEC || rd16(file, 18).ok_or(-1)? != EM_X86_64 {
        return Err(-1);
    }
    let entry = rd64(file, 24).ok_or(-1)?;
    let phoff = rd64(file, 32).ok_or(-1)? as usize;
    let phentsize = rd16(file, 54).ok_or(-1)? as usize;
    let phnum = rd16(file, 56).ok_or(-1)? as usize;
    if phentsize < 56 || phnum == 0 || phnum > 32 {
        return Err(-1);
    }
    if phoff > file.len() || phnum * phentsize > file.len() - phoff {
        return Err(-1);
    }

    let mut min_page = u64::MAX;
    let mut max_page = 0u64;
    let mut seen = false;
    for i in 0..phnum {
        let off = phoff + i * phentsize;
        if rd32(file, off).ok_or(-1)? != PT_LOAD {
            continue;
        }
        let p_offset = rd64(file, off + 8).ok_or(-1)? as usize;
        let p_vaddr = rd64(file, off + 16).ok_or(-1)?;
        let p_filesz = rd64(file, off + 32).ok_or(-1)? as usize;
        let p_memsz = rd64(file, off + 40).ok_or(-1)? as usize;
        if p_memsz < p_filesz || p_offset > file.len() || p_filesz > file.len() - p_offset {
            return Err(-1);
        }
        if p_memsz == 0 {
            continue;
        }
        let end = p_vaddr.checked_add(p_memsz as u64).ok_or(-1)?;
        if p_vaddr < USER_BASE + 0x1000 || end > USER_LIMIT {
            return Err(-1);
        }
        min_page = min_page.min(p_vaddr & !0xfff);
        max_page = max_page.max((end + 0xfff) & !0xfff);
        seen = true;
    }
    if !seen || min_page == u64::MAX || max_page <= min_page {
        return Err(-1);
    }
    if max_page - min_page > 16 * 1024 * 1024 || max_page > USER_LIMIT {
        return Err(-1);
    }
    let n_pages = ((max_page - min_page) / 4096) as usize;
    if n_pages == 0 || n_pages > 4096 {
        return Err(-1);
    }
    let mut mapped = [0u64; 64];
    let mut writable = [0u64; 64];
    let mut exec = [0u64; 64];

    for i in 0..phnum {
        let off = phoff + i * phentsize;
        if rd32(file, off).ok_or(-1)? != PT_LOAD {
            continue;
        }
        let flags = rd32(file, off + 4).ok_or(-1)?;
        let p_vaddr = rd64(file, off + 16).ok_or(-1)?;
        let p_memsz = rd64(file, off + 40).ok_or(-1)? as usize;
        if p_memsz == 0 {
            continue;
        }
        let start = ((p_vaddr & !0xfff) - min_page) / 4096;
        let end = (((p_vaddr + p_memsz as u64 + 0xfff) & !0xfff) - min_page) / 4096;
        for pg in start..end {
            let idx = pg as usize;
            if idx >= n_pages || idx >= 4096 {
                break;
            }
            mapped[idx / 64] |= 1u64 << (idx % 64);
            if flags & PF_W != 0 {
                writable[idx / 64] |= 1u64 << (idx % 64);
            }
            if flags & PF_X != 0 {
                exec[idx / 64] |= 1u64 << (idx % 64);
            }
        }
    }

    // Allocate and map every image page.
    for idx in 0..n_pages {
        if mapped[idx / 64] & (1u64 << (idx % 64)) == 0 {
            continue;
        }
        let va = min_page + idx as u64 * 4096;
        let pa = match pmm::alloc_zeroed_page() {
            Some(p) => p,
            None => return Err(-2),
        };
        let w = writable[idx / 64] & (1u64 << (idx % 64)) != 0;
        let x = exec[idx / 64] & (1u64 << (idx % 64)) != 0;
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
    // makes this a plain memcpy).
    for i in 0..phnum {
        let off = phoff + i * phentsize;
        if rd32(file, off).ok_or(-1)? != PT_LOAD {
            continue;
        }
        let p_offset = rd64(file, off + 8).ok_or(-1)? as usize;
        let p_vaddr = rd64(file, off + 16).ok_or(-1)?;
        let p_filesz = rd64(file, off + 32).ok_or(-1)? as usize;
        let p_memsz = rd64(file, off + 40).ok_or(-1)? as usize;
        let mut done = 0usize;
        while done < p_filesz {
            let va = p_vaddr + done as u64;
            let page = va & !0xfff;
            let in_page = (va & 0xfff) as usize;
            let n = (4096 - in_page).min(p_filesz - done);
            let pa = vmm::translate(pml4, page).ok_or(-1)?;
            ptr::copy_nonoverlapping(
                file.as_ptr().add(p_offset + done),
                (pa as usize + in_page) as *mut u8,
                n,
            );
            done += n;
        }
        let mut done = p_filesz;
        while done < p_memsz {
            let va = p_vaddr + done as u64;
            let page = va & !0xfff;
            let in_page = (va & 0xfff) as usize;
            let n = (4096 - in_page).min(p_memsz - done);
            let pa = vmm::translate(pml4, page).ok_or(-1)?;
            ptr::write_bytes((pa as usize + in_page) as *mut u8, 0, n);
            done += n;
        }
    }

    if entry < min_page || entry >= max_page {
        return Err(-1);
    }
    Ok(Loaded {
        entry,
        brk: max_page,
        image_base: min_page,
        image_end: max_page,
    })
}
