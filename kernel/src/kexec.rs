//! Real in-guest kexec handover for FerrumOS kernels.
//!
//! Linux splits the operation in two: `kexec_load`/`kexec_file_load` validate
//! an image and keep it resident, then `reboot(LINUX_REBOOT_CMD_KEXEC)`
//! quiesces the machine and transfers control.  This module mirrors that
//! split.  A successful load stages a complete kernel image in the reserved
//! 48..80 MiB kernel window (the PMM never hands those pages out); the reboot
//! arm stops the APs and PCI bus mastering, installs a private identity map,
//! GDT and IDT in that window, copies the image down to its linked physical
//! address at 16 MiB and jumps to it with a staged `BootInfo`.
//!
//! Supported image shape is deliberately narrow and validated, because a
//! wrong guess would execute arbitrary bytes as ring 0:
//!
//! * ELF64 `ET_EXEC`, `EM_X86_64`, entry exactly `0x0100_0000`;
//! * only `PT_LOAD` segments, 4 KiB aligned addresses and file offsets, no
//!   overlaps, the first at `0x0100_0000`, total span at most 31 MiB so the
//!   destination and its 512 KiB stack cannot reach the staging area;
//! * the FerrumOS kexec signature must be present in the staged image.
//!
//! `kexec_load` accepts that ELF as a single `kexec_segment` whose `mem` is
//! `0x0100_0000` and whose `memsz` equals `bufsz`; the raw multi-segment Linux
//! form is refused with `ENOEXEC` rather than copied blindly.  `kexec_file_load`
//! reads the same ELF from a regular file descriptor.  bzImage, initrds, a
//! command line and crash kernels are not supported and fail hard.
//!
//! This is a real handover, not a simulated reboot: the new kernel performs
//! its own PMM/VMM/device/scheduler initialization from the copied bytes.

use crate::bootinfo::{self, BootInfo, MemMapEntry, MEM_USABLE};
use crate::linux_abi::elf;
use crate::sync::IrqLock;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

core::arch::global_asm!(include_str!("kexec_trampoline.s"));

extern "C" {
    fn __kexec_blob_start();
    fn __kexec_blob_end();
    fn __kexec_fault();
}

const ENOEXEC: i64 = -8;
const ENOMEM: i64 = -12;
const EFAULT: i64 = -14;
const EBUSY: i64 = -16;
const EINVAL: i64 = -22;

/// Physical base of the staging window.  Both the linked kernel image
/// (`__kernel_start..__stack_top`, at most 16..80 MiB by the linker assertion)
/// and the loader's 64 MiB `kernel_size` reservation cover this range, and
/// `pmm::init` excludes it, so staging cannot collide with an allocation.
pub const STAGE_PHYS: u64 = 0x0300_0000; // 48 MiB
const STAGE_LIMIT: u64 = 0x0500_0000; // 80 MiB
const IMAGE_OFF: u64 = 0x1_0000;
const PML4_OFF: u64 = 0x1000;
const PDPT_OFF: u64 = 0x2000;
const PD_OFF: u64 = 0x3000;
const PARAMS_OFF: u64 = 0x4000;
const GDT_OFF: u64 = 0x5000;
const IDT_OFF: u64 = 0x6000;
const BOOTINFO_OFF: u64 = 0x7000;
const MEMMAP_OFF: u64 = 0x8000;
const STACK_TOP_OFF: u64 = 0xF000;
const BLOB_RESERVE: u64 = 0x1000;
const MEMMAP_RESERVE: u64 = 0x2000;

/// 31 MiB: the destination ends at 47 MiB, leaving a full MiB before the
/// 48 MiB staging window for the linked 512 KiB boot stack.  The staged image
/// then ends at 79 MiB, below the 80 MiB kernel reservation boundary.
const MAX_IMAGE: u64 = 0x01F0_0000;

const SIG: &[u8] = b"FerrumOS-kexec-image-v1";

/// The signature is searched in the staged image.  Keeping the static
/// referenced prevents a future link from dropping the only marker that makes
/// an arbitrary ELF distinguishable from a FerrumOS kernel.
#[used]
#[no_mangle]
pub static FERRUM_KEXEC_SIGNATURE: [u8; 24] = *b"FerrumOS-kexec-image-v1\0";

fn signature() -> &'static [u8] {
    &FERRUM_KEXEC_SIGNATURE[..SIG.len()]
}

#[repr(C)]
struct KexecParams {
    cr3: u64,
    stack_top: u64,
    gdt: [u8; 16],
    idt: [u8; 16],
    src: u64,
    dst: u64,
    len: u64,
    bootinfo: u64,
    entry: u64,
}

static BOOT: IrqLock<Option<BootInfo>> = IrqLock::new(None);
static LOADED: IrqLock<Option<u64>> = IrqLock::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);

/// Snapshot the loader handoff so a later kexec can synthesize a fresh
/// `BootInfo` without reaching through the old kernel's soon-to-be-overwritten
/// memory.  The memory-map pointer itself still names loader memory below
/// 16 MiB; it is copied into the staging area at handover time.
pub fn capture_bootinfo(bi: &BootInfo) {
    *BOOT.lock() = Some(*bi);
}

pub fn armed() -> bool {
    LOADED.lock().is_some()
}

fn acquire_busy() -> Option<BusyGuard> {
    BUSY.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .ok()
        .map(|_| BusyGuard)
}

struct BusyGuard;

impl Drop for BusyGuard {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

fn rd16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn rd64(b: &[u8], o: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(v)
}

#[derive(Clone, Copy)]
struct LoadSeg {
    paddr: u64,
    offset: u64,
    filesz: u64,
    memsz: u64,
}

const EMPTY_SEG: LoadSeg = LoadSeg {
    paddr: 0,
    offset: 0,
    filesz: 0,
    memsz: 0,
};

fn read_exact<S>(read: &mut S, off: u64, buf: &mut [u8]) -> Result<(), i64>
where
    S: FnMut(u64, &mut [u8]) -> Result<(), i64>,
{
    let mut done = 0usize;
    while done < buf.len() {
        let n = (buf.len() - done).min(64 * 1024);
        read(off + done as u64, &mut buf[done..done + n])?;
        done += n;
    }
    Ok(())
}

/// True when every byte of `[start, end)` is covered by `MEM_USABLE` entries.
/// Entries are allowed to be split and unsorted; the scan repeats until it can
/// extend no further.
fn range_usable(bi: &BootInfo, start: u64, end: u64) -> bool {
    if end <= start {
        return true;
    }
    let map = unsafe { bi.memmap() };
    let mut cur = start;
    loop {
        let mut next = cur;
        for e in map {
            if e.kind != MEM_USABLE {
                continue;
            }
            let a = e.base;
            let b = e.base.saturating_add(e.len);
            if a <= cur && b > next {
                next = b.min(end);
            }
        }
        if next == cur {
            return false;
        }
        cur = next;
        if cur >= end {
            return true;
        }
    }
}

fn signature_present(image: &[u8]) -> bool {
    let sig = signature();
    image.windows(sig.len()).any(|w| w == sig)
}

/// Validate and stage an image read by `read(offset, slice)`.  The closure must
/// fill the whole slice or return a negative errno.  No allocation happens
/// here: every byte lands in the reserved staging window.
pub fn load_from<S>(file_size: u64, mut read: S) -> Result<(), i64>
where
    S: FnMut(u64, &mut [u8]) -> Result<(), i64>,
{
    let Some(_busy) = acquire_busy() else {
        return Err(EBUSY);
    };
    // A failed attempt invalidates the previous image: the staging bytes may
    // already be partially overwritten.
    *LOADED.lock() = None;

    if file_size < elf::EHDR_SIZE as u64 || file_size > 64 * 1024 * 1024 {
        return Err(ENOEXEC);
    }
    let mut ehdr = [0u8; 64];
    read_exact(&mut read, 0, &mut ehdr)?;
    let h = elf::parse_header(&ehdr).map_err(|_| ENOEXEC)?;
    if h.e_type != elf::ET_EXEC
        || h.e_machine != elf::EM_X86_64
        || h.e_version != 1
        || h.e_ehsize as usize != elf::EHDR_SIZE
        || h.e_phentsize as usize != elf::PHDR_SIZE
        || h.e_phnum == 0
        || h.e_phnum > 32
    {
        return Err(ENOEXEC);
    }
    if h.e_entry != bootinfo::KERNEL_PHYS_BASE {
        return Err(ENOEXEC);
    }
    let ph_bytes = h.e_phnum as usize * elf::PHDR_SIZE;
    let ph_end = h
        .e_phoff
        .checked_add(ph_bytes as u64)
        .ok_or(ENOEXEC)?;
    if ph_end > file_size {
        return Err(ENOEXEC);
    }
    let mut phdrs = [0u8; elf::PHDR_SIZE * 32];
    read_exact(&mut read, h.e_phoff, &mut phdrs[..ph_bytes])?;

    let mut segs = [EMPTY_SEG; 32];
    let mut n = 0usize;
    let mut min_pa = u64::MAX;
    let mut max_end = 0u64;
    for i in 0..h.e_phnum as usize {
        let o = i * elf::PHDR_SIZE;
        let p_type = rd32(&phdrs, o);
        let p_offset = rd64(&phdrs, o + 8);
        let p_vaddr = rd64(&phdrs, o + 16);
        let p_paddr = rd64(&phdrs, o + 24);
        let p_filesz = rd64(&phdrs, o + 32);
        let p_memsz = rd64(&phdrs, o + 40);
        if p_type != elf::PT_LOAD || p_memsz == 0 {
            continue;
        }
        if p_filesz > p_memsz {
            return Err(ENOEXEC);
        }
        let pa = if p_paddr != 0 { p_paddr } else { p_vaddr };
        if pa < bootinfo::KERNEL_PHYS_BASE || pa & 0xfff != 0 || p_offset & 0xfff != 0 {
            return Err(ENOEXEC);
        }
        let file_end = p_offset.checked_add(p_filesz).ok_or(ENOEXEC)?;
        if file_end > file_size {
            return Err(ENOEXEC);
        }
        let end = pa.checked_add(p_memsz).ok_or(ENOEXEC)?;
        let span = end - bootinfo::KERNEL_PHYS_BASE;
        if span > MAX_IMAGE {
            return Err(ENOMEM);
        }
        // Reject overlapping load ranges.  Shared boundary pages are not
        // needed by the FerrumOS linker script and would make the copy order
        // observable in the final image.
        for s in segs.iter().take(n) {
            let a_end = s.paddr.saturating_add(s.memsz);
            if pa < a_end && s.paddr < end {
                return Err(ENOEXEC);
            }
        }
        segs[n] = LoadSeg {
            paddr: pa,
            offset: p_offset,
            filesz: p_filesz,
            memsz: p_memsz,
        };
        n += 1;
        min_pa = min_pa.min(pa);
        max_end = max_end.max(end);
    }
    if n == 0 || min_pa != bootinfo::KERNEL_PHYS_BASE {
        return Err(ENOEXEC);
    }
    let image_size = max_end - bootinfo::KERNEL_PHYS_BASE;
    if image_size == 0
        || image_size > MAX_IMAGE
        || STAGE_PHYS + IMAGE_OFF + image_size > STAGE_LIMIT
        || bootinfo::KERNEL_PHYS_BASE + image_size > STAGE_PHYS
    {
        return Err(ENOMEM);
    }

    let bi = *BOOT.lock();
    let Some(bi) = bi else {
        return Err(EINVAL);
    };
    // The current PMM must already exclude the staging window.  Both loaders
    // set the 64 MiB reservation, but a different loader contract must fail
    // here rather than let staging overwrite a live allocation.
    if bi
        .kernel_phys
        .saturating_add(bi.kernel_size)
        < STAGE_PHYS + IMAGE_OFF + image_size
    {
        return Err(ENOMEM);
    }
    if !range_usable(&bi, STAGE_PHYS, STAGE_PHYS + IMAGE_OFF + image_size) {
        return Err(ENOMEM);
    }

    unsafe {
        let image = (STAGE_PHYS + IMAGE_OFF) as *mut u8;
        ptr::write_bytes(image, 0, image_size as usize);
        for s in segs.iter().take(n) {
            let dst = image.add((s.paddr - bootinfo::KERNEL_PHYS_BASE) as usize);
            let mut done = 0u64;
            while done < s.filesz {
                let chunk = (s.filesz - done).min(64 * 1024);
                let slice = core::slice::from_raw_parts_mut(
                    dst.add(done as usize),
                    chunk as usize,
                );
                read_exact(&mut read, s.offset + done, slice)?;
                done += chunk;
            }
        }
        let staged = core::slice::from_raw_parts(image, image_size as usize);
        if !signature_present(staged) {
            return Err(ENOEXEC);
        }
        build_stage(image_size, &bi)?;
    }

    *LOADED.lock() = Some(image_size);
    Ok(())
}

/// Materialize the trampoline, private page tables, GDT/IDT, parameter block
/// and a copied `BootInfo` + memory map.  All of it lives in the staging
/// window so the final copy can overwrite the running image safely.
unsafe fn build_stage(image_size: u64, bi: &BootInfo) -> Result<(), i64> {
    let blob_src = __kexec_blob_start as *const () as u64;
    let blob_end = __kexec_blob_end as *const () as u64;
    let fault = __kexec_fault as *const () as u64;
    if blob_end <= blob_src
        || blob_end - blob_src > BLOB_RESERVE
        || fault < blob_src
        || fault >= blob_end
    {
        return Err(ENOMEM);
    }
    let blob_len = (blob_end - blob_src) as usize;
    ptr::copy_nonoverlapping(blob_src as *const u8, STAGE_PHYS as *mut u8, blob_len);

    // Identity map 0..1 GiB with 2 MiB pages.  Everything the trampoline and
    // the new kernel touch before vmm::init switch to the kernel's own PML4
    // (staged image, BootInfo, memory map and stack) is in this range.
    let pml4 = (STAGE_PHYS + PML4_OFF) as *mut u64;
    let pdpt = (STAGE_PHYS + PDPT_OFF) as *mut u64;
    let pd = (STAGE_PHYS + PD_OFF) as *mut u64;
    ptr::write_bytes(pml4 as *mut u8, 0, 3 * 4096);
    pml4.write_volatile((STAGE_PHYS + PDPT_OFF) | 0x3);
    pdpt.write_volatile((STAGE_PHYS + PD_OFF) | 0x3);
    for i in 0..512u64 {
        pd.add(i as usize)
            .write_volatile((i * 0x20_0000) | 0x83);
    }

    // Ring-0 code/data descriptors identical to gdt::init's first entries.
    let gdt = (STAGE_PHYS + GDT_OFF) as *mut u64;
    gdt.write_volatile(0);
    gdt.add(1).write_volatile(0x00af_9a00_0000_ffff);
    gdt.add(2).write_volatile(0x00cf_9200_0000_ffff);

    // Every vector points at a halt loop until the new kernel installs its
    // own IDT.  A fault is a hard stop, never a return through stale state.
    let fault_pa = STAGE_PHYS + (fault - blob_src);
    let idt = core::slice::from_raw_parts_mut(
        (STAGE_PHYS + IDT_OFF) as *mut u8,
        256 * 16,
    );
    for i in 0..256usize {
        let o = i * 16;
        idt[o..o + 2].copy_from_slice(&((fault_pa & 0xffff) as u16).to_le_bytes());
        idt[o + 2..o + 4].copy_from_slice(&0x08u16.to_le_bytes());
        idt[o + 4] = 0;
        idt[o + 5] = 0x8e;
        idt[o + 6..o + 8]
            .copy_from_slice(&(((fault_pa >> 16) & 0xffff) as u16).to_le_bytes());
        idt[o + 8..o + 12].copy_from_slice(&((fault_pa >> 32) as u32).to_le_bytes());
        idt[o + 12..o + 16].fill(0);
    }

    // BootInfo and its memory map must survive the image copy.  Keep the
    // loader's 64 MiB kernel reservation: the new PMM must not hand out the
    // staging window or the boot stack's growth bound.
    let map = bi.memmap();
    let map_bytes = map.len() * core::mem::size_of::<MemMapEntry>();
    if map_bytes > MEMMAP_RESERVE as usize {
        return Err(EINVAL);
    }
    ptr::copy_nonoverlapping(
        map.as_ptr() as *const u8,
        (STAGE_PHYS + MEMMAP_OFF) as *mut u8,
        map_bytes,
    );
    let mut out = *bi;
    out.memmap_ptr = STAGE_PHYS + MEMMAP_OFF;
    out.memmap_stride = core::mem::size_of::<MemMapEntry>() as u32;
    out.kernel_phys = bootinfo::KERNEL_PHYS_BASE;
    out.kernel_size = bi.kernel_size.max(bootinfo::KERNEL_RESERVE);
    out.reserved = [0; 3];
    ptr::write((STAGE_PHYS + BOOTINFO_OFF) as *mut BootInfo, out);

    let p = &mut *((STAGE_PHYS + PARAMS_OFF) as *mut KexecParams);
    *p = KexecParams {
        cr3: STAGE_PHYS + PML4_OFF,
        stack_top: STAGE_PHYS + STACK_TOP_OFF,
        gdt: [0; 16],
        idt: [0; 16],
        src: STAGE_PHYS + IMAGE_OFF,
        dst: bootinfo::KERNEL_PHYS_BASE,
        len: image_size,
        bootinfo: STAGE_PHYS + BOOTINFO_OFF,
        entry: bootinfo::KERNEL_PHYS_BASE,
    };
    p.gdt[0..2].copy_from_slice(&23u16.to_le_bytes());
    p.gdt[2..10].copy_from_slice(&(STAGE_PHYS + GDT_OFF).to_le_bytes());
    p.idt[0..2].copy_from_slice(&((256 * 16 - 1) as u16).to_le_bytes());
    p.idt[2..10].copy_from_slice(&(STAGE_PHYS + IDT_OFF).to_le_bytes());
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
    Ok(())
}

fn delay_ms(ms: u64) {
    use crate::cpu;
    let hz = crate::pit::tsc_hz();
    if hz != 0 {
        let start = unsafe { cpu::read_tsc() };
        let limit = hz.saturating_mul(ms) / 1000;
        while unsafe { cpu::read_tsc() }.wrapping_sub(start) < limit {
            unsafe { cpu::pause() };
        }
    } else {
        for _ in 0..ms.saturating_mul(100_000) {
            unsafe { cpu::pause() };
        }
    }
}

const PTE_ADDR: u64 = 0x000F_FFFF_FFFF_F000;
const PTE_NX: u64 = 1 << 63;
const PTE_HUGE: u64 = 1 << 7;
const PTE_PRESENT: u64 = 1;

/// The current Linux task's PML4 marks the supervisor identity window NX so
/// no kernel data page is executable.  The trampoline is copied into that
/// window, so clear NX on the leaf that maps its first byte and invalidate the
/// translation before the call.  The trampoline switches to its own page table
/// before the image copy; this only makes the copied code reachable.
unsafe fn unseal_stage_exec() {
    let pml4_pa = crate::cpu::read_cr3_base();
    let pml4 = &mut *(crate::vmm::phys_to_virt(pml4_pa) as *mut crate::vmm::PageTable);
    let i4 = ((STAGE_PHYS >> 39) & 0x1ff) as usize;
    let e4 = pml4.entries[i4];
    if e4 & PTE_PRESENT == 0 || e4 & PTE_HUGE != 0 {
        return;
    }
    let pdpt = &mut *(crate::vmm::phys_to_virt(e4 & PTE_ADDR)
        as *mut crate::vmm::PageTable);
    let i3 = ((STAGE_PHYS >> 30) & 0x1ff) as usize;
    let e3 = pdpt.entries[i3];
    if e3 & PTE_PRESENT == 0 {
        return;
    }
    if e3 & PTE_HUGE != 0 {
        pdpt.entries[i3] = e3 & !PTE_NX;
    } else {
        let pd = &mut *(crate::vmm::phys_to_virt(e3 & PTE_ADDR)
            as *mut crate::vmm::PageTable);
        let i2 = ((STAGE_PHYS >> 21) & 0x1ff) as usize;
        let e2 = pd.entries[i2];
        if e2 & PTE_PRESENT == 0 {
            return;
        }
        if e2 & PTE_HUGE != 0 {
            pd.entries[i2] = e2 & !PTE_NX;
        } else {
            let pt = &mut *(crate::vmm::phys_to_virt(e2 & PTE_ADDR)
                as *mut crate::vmm::PageTable);
            let i1 = ((STAGE_PHYS >> 12) & 0x1ff) as usize;
            let e1 = pt.entries[i1];
            if e1 & PTE_PRESENT != 0 {
                pt.entries[i1] = e1 & !PTE_NX;
            }
        }
    }
    crate::cpu::invlpg(STAGE_PHYS);
}

/// Transfer control to the armed image.  Returns an errno only on the paths
/// that never start the trampoline; a successful handover does not return.
pub unsafe fn execute() -> i64 {
    let Some(image_size) = *LOADED.lock() else {
        return EINVAL;
    };
    if image_size == 0 {
        return EINVAL;
    }
    let Some(_busy) = acquire_busy() else {
        return EBUSY;
    };
    if BOOT.lock().is_none() {
        return EINVAL;
    }

    crate::sprintln!(
        "kexec: handing off {} KiB image; quiescing {} AP(s)",
        image_size / 1024,
        crate::smp::online_count().saturating_sub(1)
    );
    crate::cpu::cli();
    crate::apic::stop_timer();

    // INIT puts every AP into wait-for-SIPI.  The new kernel's smp::init
    // starts them again with its own INIT-SIPI-SIPI sequence.
    for cpu in 1..crate::smp::MAX_CPUS {
        if crate::smp::is_online(cpu) {
            let _ = crate::apic::send_init(crate::smp::apic_id_of(cpu));
        }
    }
    if crate::smp::online_count() > 1 {
        delay_ms(50);
    }

    // No device may issue a DMA write while the old image is being replaced.
    // Only bus mastering is cleared; memory/IO decode stays as firmware and
    // the drivers left it, and every FerrumOS driver re-enables bus mastering
    // during its own init (ATA does it explicitly; virtio/AHCI/xHCI/HDA/DRM
    // use pci::enable_device).
    for bus in 0..=255u8 {
        for dev in 0..32u8 {
            for func in 0..8u8 {
                let vendor = crate::pci::read32(bus, dev, func, 0);
                if vendor == 0xffff_ffff {
                    continue;
                }
                let cmd = crate::pci::read16(bus, dev, func, 0x04);
                if cmd & crate::pci::COMMAND_BUS_MASTER != 0 {
                    crate::pci::write16(
                        bus,
                        dev,
                        func,
                        0x04,
                        cmd & !crate::pci::COMMAND_BUS_MASTER,
                    );
                }
            }
        }
    }
    delay_ms(20);

    unseal_stage_exec();
    let entry: extern "C" fn(*const KexecParams) -> ! =
        core::mem::transmute(STAGE_PHYS as usize);
    entry((STAGE_PHYS + PARAMS_OFF) as *const KexecParams)
}

/// `kexec_file_load` flag: invalidate the armed image without executing it.
pub const KEXEC_FILE_UNLOAD: u32 = 0x1;
/// `kexec_file_load` flag: no initramfs is attached.
pub const KEXEC_FILE_NO_INITRAMFS: u32 = 0x4;

/// Handle the unload-only `kexec_file_load` form.
pub fn unload() -> i64 {
    let Some(_busy) = acquire_busy() else {
        return EBUSY;
    };
    *LOADED.lock() = None;
    0
}

/// True for the flag combination the file loader accepts.  `ON_CRASH` is a
/// crash-kernel reservation this kernel does not implement, so it is refused.
pub fn file_flags_supported(flags: u32) -> bool {
    flags & !(KEXEC_FILE_UNLOAD | KEXEC_FILE_NO_INITRAMFS) == 0
}
