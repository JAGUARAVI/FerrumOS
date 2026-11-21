//! User address spaces, argv construction, and ELF program spawning.

use crate::elf;
use crate::pmm;
use crate::sched;
use crate::vfs;
use crate::vmm;
use core::ptr;

pub const USER_BASE: u64 = 0x0000_0100_0000_0000; // 1 TiB, PML4 index 2
pub const USER_LIMIT: u64 = USER_BASE + 64 * 1024 * 1024;
pub const USER_STACK_TOP: u64 = USER_BASE + 0x01E0_0000; // 30 MiB
pub const USER_STACK_SIZE: u64 = 0x20_0000; // 2 MiB (Boa parser/VM recursion)
pub const USER_HEAP_LIMIT: u64 = USER_STACK_TOP - USER_STACK_SIZE - 0x1000;
pub const USER_MMAP_BASE: u64 = USER_BASE + 0x0200_0000; // 32 MiB
pub const USER_MMAP_LIMIT: u64 = USER_LIMIT; // up to 64 MiB
pub const USER_FB_BASE: u64 = 0x0000_0200_0000_0000; // 2 TiB, PML4 index 4

pub const EFAULT: i32 = -5;
pub const ENOENT: i32 = -3;
pub const ENOMEM: i32 = -2;
pub const EINVAL: i32 = -1;
pub const EIO: i32 = -74;
pub const ENOEXEC: i32 = -8;

fn page_mask() -> u64 {
    0x000F_FFFF_FFFF_F000
}

pub unsafe fn new_address_space() -> Option<u64> {
    let pml4 = pmm::alloc_zeroed_page()?;
    let src = &*(vmm::phys_to_virt(vmm::kernel_pml4_phys()) as *const vmm::PageTable);
    let dst = &mut *(vmm::phys_to_virt(pml4) as *mut vmm::PageTable);
    for i in 0..512 {
        dst.entries[i] = src.entries[i];
    }
    Some(pml4)
}

pub unsafe fn map_range(
    pml4: u64,
    va: u64,
    size: u64,
    writable: bool,
    exec: bool,
) -> Result<(), i32> {
    if va < USER_BASE || va.checked_add(size).map_or(true, |e| e > USER_LIMIT) {
        return Err(EINVAL);
    }
    let start = va & !0xfff;
    let end = (va + size + 0xfff) & !0xfff;
    let mut p = start;
    while p < end {
        let pa = pmm::alloc_zeroed_page().ok_or(ENOMEM)?;
        let mut flags = vmm::PRESENT | vmm::USER | vmm::NX;
        if writable {
            flags |= vmm::WRITE;
        }
        if exec {
            flags &= !vmm::NX;
        }
        if !vmm::map_page(pml4, p, pa, flags, || pmm::alloc_zeroed_page()) {
            pmm::free_page(pa);
            return Err(ENOMEM);
        }
        p += 4096;
    }
    Ok(())
}

pub unsafe fn copy_to_user(pml4: u64, va: u64, data: &[u8]) -> Result<(), i32> {
    let mut done = 0usize;
    while done < data.len() {
        let cur = va.checked_add(done as u64).ok_or(EFAULT)?;
        if cur < USER_BASE || cur >= USER_LIMIT {
            return Err(EFAULT);
        }
        let e = vmm::walk(pml4, cur).ok_or(EFAULT)?;
        if e & vmm::PRESENT == 0 || e & vmm::USER == 0 || e & vmm::WRITE == 0 {
            return Err(EFAULT);
        }
        let page = cur & !0xfff;
        let in_page = (cur & 0xfff) as usize;
        let n = (4096 - in_page).min(data.len() - done);
        let pa = (e & page_mask()) | in_page as u64;
        ptr::copy_nonoverlapping(data.as_ptr().add(done), pa as *mut u8, n);
        done += n;
    }
    Ok(())
}

pub unsafe fn read_user(pml4: u64, va: u64, out: &mut [u8]) -> Result<(), i32> {
    let mut done = 0usize;
    while done < out.len() {
        let cur = va.checked_add(done as u64).ok_or(EFAULT)?;
        if cur < USER_BASE || cur >= USER_LIMIT {
            return Err(EFAULT);
        }
        let e = vmm::walk(pml4, cur).ok_or(EFAULT)?;
        if e & vmm::PRESENT == 0 || e & vmm::USER == 0 {
            return Err(EFAULT);
        }
        let in_page = (cur & 0xfff) as usize;
        let n = (4096 - in_page).min(out.len() - done);
        let pa = (e & page_mask()) | in_page as u64;
        ptr::copy_nonoverlapping(pa as *const u8, out.as_mut_ptr().add(done), n);
        done += n;
    }
    Ok(())
}

pub unsafe fn read_user_path(pml4: u64, va: u64, len: usize) -> Result<[u8; 128], i32> {
    if len == 0 || len >= 128 {
        return Err(EINVAL);
    }
    let mut buf = [0u8; 128];
    read_user(pml4, va, &mut buf[..len])?;
    if buf[..len].contains(&0) {
        return Err(EINVAL);
    }
    Ok(buf)
}

unsafe fn free_user_tree(pml4: u64, idx: usize, free_leaves: bool) {
    let mask = page_mask();
    let pml4_ptr = vmm::phys_to_virt(pml4) as *mut vmm::PageTable;
    let pml4e = (*pml4_ptr).entries[idx];
    if pml4e & vmm::PRESENT == 0 {
        return;
    }
    let pdpt = vmm::phys_to_virt(pml4e & mask) as *mut vmm::PageTable;
    for i in 0..512 {
        let pdpte = (*pdpt).entries[i];
        if pdpte & vmm::PRESENT == 0 {
            continue;
        }
        let pd = vmm::phys_to_virt(pdpte & mask) as *mut vmm::PageTable;
        for j in 0..512 {
            let pde = (*pd).entries[j];
            if pde & vmm::PRESENT == 0 {
                continue;
            }
            let pt = vmm::phys_to_virt(pde & mask) as *mut vmm::PageTable;
            for k in 0..512 {
                let pte = (*pt).entries[k];
                if pte & vmm::PRESENT != 0 {
                    if free_leaves {
                        pmm::free_page(pte & mask);
                    }
                    (*pt).entries[k] = 0;
                }
            }
            pmm::free_page(pde & mask);
        }
        pmm::free_page(pdpte & mask);
    }
    pmm::free_page(pml4e & mask);
    (*pml4_ptr).entries[idx] = 0;
}

pub unsafe fn destroy_address_space(pml4: u64) {
    let base_idx = ((USER_BASE >> 39) & 0x1ff) as usize;
    let fb_idx = ((USER_FB_BASE >> 39) & 0x1ff) as usize;
    free_user_tree(pml4, base_idx, true);
    // Framebuffer mappings are device memory and must not return to the PMM.
    free_user_tree(pml4, fb_idx, false);
    pmm::free_page(pml4);
}

/// Map physical device memory into a user address space. Leaf pages are not
/// owned by the process and are never freed by destroy_address_space.
pub unsafe fn map_phys_range(pml4: u64, va: u64, pa: u64, size: u64) -> Result<(), i32> {
    let start = va & !0xfff;
    let end = (va + size + 0xfff) & !0xfff;
    let mut off = 0;
    while start + off < end {
        if !vmm::map_page(
            pml4,
            start + off,
            (pa & !0xfff) + off,
            vmm::PRESENT | vmm::USER | vmm::WRITE | vmm::NX,
            || pmm::alloc_zeroed_page(),
        ) {
            return Err(ENOMEM);
        }
        off += 4096;
    }
    Ok(())
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Spawn an ELF from the VFS. Returns the pid or a negative errno.
pub unsafe fn spawn(path: &str, args: &[&str], parent: u32) -> Result<u32, i32> {
    let idx = vfs::lookup(path).ok_or(ENOENT)?;
    if vfs::is_dir(idx) {
        return Err(EINVAL);
    }
    // Files may live in the initrd (contiguous slice) or on FerrumFS
    // (block-backed); copy either kind into a heap buffer for the loader.
    let mut file: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    let size = vfs::size(idx);
    if size == 0 || size > 16 * 1024 * 1024 {
        return Err(ENOEXEC);
    }
    file.resize(size, 0);
    let mut got = 0usize;
    while got < size {
        match vfs::read_at(idx, got as u32, &mut file[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return Err(EIO),
        }
    }
    if got != size {
        return Err(EIO);
    }
    let pml4 = new_address_space().ok_or(ENOMEM)?;
    let loaded = match elf::load(pml4, &file) {
        Ok(l) => l,
        Err(e) => {
            destroy_address_space(pml4);
            return Err(e);
        }
    };
    let stack_bottom = USER_STACK_TOP - USER_STACK_SIZE;
    if let Err(e) = map_range(pml4, stack_bottom, USER_STACK_SIZE, true, false) {
        destroy_address_space(pml4);
        return Err(e);
    }

    let mut sp = USER_STACK_TOP - 0x200;
    let argc = args.len().min(8);
    let mut ptrs = [0u64; 8];
    for i in (0..argc).rev() {
        let bytes = args[i].as_bytes();
        sp -= bytes.len() as u64 + 1;
        if sp < stack_bottom {
            destroy_address_space(pml4);
            return Err(EINVAL);
        }
        if let Err(e) = copy_to_user(pml4, sp, bytes) {
            destroy_address_space(pml4);
            return Err(e);
        }
        let zero = [0u8; 1];
        if let Err(e) = copy_to_user(pml4, sp + bytes.len() as u64, &zero) {
            destroy_address_space(pml4);
            return Err(e);
        }
        ptrs[i] = sp;
    }
    sp &= !7u64;
    let zero8 = [0u8; 8];
    sp -= 8;
    copy_to_user(pml4, sp, &zero8)?; // envp terminator
    let mut argv_base = sp;
    for i in (0..argc).rev() {
        sp -= 8;
        copy_to_user(pml4, sp, &ptrs[i].to_le_bytes())?;
        argv_base = sp;
    }
    sp -= 8;
    copy_to_user(pml4, sp, &(argc as u64).to_le_bytes())?;

    let name = basename(path);
    let pid = match sched::create_user(
        name,
        pml4,
        loaded.entry,
        sp,
        loaded.brk,
        10,
        10,
        parent,
        argc as u64,
        argv_base,
    ) {
        Some(p) => p,
        None => {
            destroy_address_space(pml4);
            return Err(ENOMEM);
        }
    };
    Ok(pid)
}

pub fn image_info(pid: u32) -> (u64, u64) {
    let _ = pid;
    (0, 0)
}
