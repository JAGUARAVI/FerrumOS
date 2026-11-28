//! Global Descriptor Table, per-CPU TSS, and user/kernel segments.
//!
//! Every CPU gets its own GDT and 64-bit TSS.  The selector values are
//! identical on all CPUs; only descriptor 0x28 (the TSS) differs, so one
//! shared IDT can be loaded everywhere.  `rsp0` is the kernel stack used for
//! ring-3 -> ring-0 transitions (interrupts and `int 0x80`) on that CPU.

use crate::cpu;
use crate::smp;
use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering};

pub const KERNEL_CS: u16 = 0x08;
pub const KERNEL_DS: u16 = 0x10;
pub const USER_DS: u16 = 0x18;
pub const USER_CS: u16 = 0x20;
pub const TSS_SEL: u16 = 0x28;
/// GDT slot 7 is reserved for the per-task LDT descriptor.  In 64-bit mode a
/// system-segment descriptor is 16 bytes, so slot 8 holds the upper half of
/// the LDT base and the table is sized to keep that read inside the limit.
/// Loading a null selector clears the LDT, which is what a task without
/// `modify_ldt` state gets.
pub const LDT_SEL: u16 = 0x38;

/// One I/O permission bitmap covers all 65536 port numbers plus the required
/// trailing 0xFF byte.  `Tss::iomap_base` points at the first byte and the TSS
/// descriptor limit covers the whole array.
pub const IO_BITMAP_BITS: usize = 65536;
pub const IO_BITMAP_BYTES: usize = IO_BITMAP_BITS / 8 + 1;
const TSS_IOMAP_OFFSET: u16 = 104;

const MAX_CPUS: usize = smp::MAX_CPUS;

#[repr(C, packed)]
pub struct Tss {
    reserved0: u32,
    pub rsp0: u64,
    pub rsp1: u64,
    pub rsp2: u64,
    reserved1: u64,
    pub ist: [u64; 7],
    reserved2: u64,
    reserved3: u16,
    pub iomap_base: u16,
    /// 0 = permitted, 1 = denied for the matching port.  A task without an
    /// `ioperm` bitmap leaves this all-ones, which denies every port at CPL3.
    iomap: [u8; IO_BITMAP_BYTES],
}

impl Tss {
    const fn new() -> Self {
        Tss {
            reserved0: 0,
            rsp0: 0,
            rsp1: 0,
            rsp2: 0,
            reserved1: 0,
            ist: [0; 7],
            reserved2: 0,
            reserved3: 0,
            iomap_base: TSS_IOMAP_OFFSET,
            iomap: [0xFF; IO_BITMAP_BYTES],
        }
    }
}

#[repr(C, packed)]
struct GdtPointer {
    limit: u16,
    base: u64,
}

static mut GDT: [[u64; 16]; MAX_CPUS] = [[0; 16]; MAX_CPUS];
static mut TSS: [Tss; MAX_CPUS] = [const { Tss::new() }; MAX_CPUS];
static mut GDTR: [GdtPointer; MAX_CPUS] = [const { GdtPointer { limit: 0, base: 0 } }; MAX_CPUS];

extern "C" {
    fn gdt_load(ptr: *const GdtPointer);
}

core::arch::global_asm!(
    include_str!("gdt_load.s")
);

/// Build and load the BSP's GDT/TSS.  APs call `init_cpu` with their slot.
pub unsafe fn init() {
    init_cpu(0, 0);
}

pub unsafe fn init_cpu(cpu: usize, rsp0: u64) {
    let idx = cpu.min(MAX_CPUS - 1);
    let gdt = &mut (*core::ptr::addr_of_mut!(GDT))[idx];
    gdt[0] = 0;
    // base 0, limit 4 GiB, 64-bit code, DPL 0
    gdt[1] = 0x00af_9a00_0000_ffff;
    // 64-bit data, DPL 0
    gdt[2] = 0x00cf_9200_0000_ffff;
    // user data, DPL 3
    gdt[3] = 0x00cf_f200_0000_ffff;
    // user code, DPL 3, L=1
    gdt[4] = 0x00af_fa00_0000_ffff;

    let tss = &mut (*core::ptr::addr_of_mut!(TSS))[idx];
    tss.rsp0 = rsp0;
    tss.iomap_base = TSS_IOMAP_OFFSET;
    tss.iomap = [0xFF; IO_BITMAP_BYTES];
    let base = tss as *mut Tss as u64;
    let limit = (core::mem::size_of::<Tss>() - 1) as u64;
    let low = (limit & 0xffff)
        | ((base & 0xff_ffff) << 16)
        | (0x89u64 << 40)
        | (((limit >> 16) & 0xf) << 48)
        | (((base >> 24) & 0xff) << 56);
    let high = (base >> 32) & 0xffff_ffff;
    gdt[5] = low;
    gdt[6] = high;

    let gdtr = &mut (*core::ptr::addr_of_mut!(GDTR))[idx];
    gdtr.limit = (16 * 8 - 1) as u16;
    gdtr.base = gdt.as_ptr() as u64;
    gdt_load(gdtr as *const GdtPointer);

    // TSS selector
    asm!("ltr ax", in("ax") TSS_SEL, options(nostack));
}

/// Set `rsp0` for the calling CPU.  The scheduler updates this together with
/// the Linux syscall stack on every context switch.  The Linux entry path has
/// a single global stack top, so only the BSP (the only CPU that runs Linux
/// tasks) may update it; AP switches must not clobber it.
pub unsafe fn set_kernel_stack(rsp0: u64) {
    let idx = smp::cpu_index().min(MAX_CPUS - 1);
    (*core::ptr::addr_of_mut!(TSS))[idx].rsp0 = rsp0;
    if idx == 0 {
        crate::linux::set_kernel_stack(rsp0);
    }
}

/// Install `base`/`limit_bytes` as this CPU's LDT descriptor and load it.
/// `base == 0` clears the LDT (selector 0).  The descriptor is system type
/// 0x82 (present, DPL 0, LDT), which is the only type `lldt` accepts.
pub unsafe fn set_ldt(base: u64, limit_bytes: u32) {
    let idx = smp::cpu_index().min(MAX_CPUS - 1);
    let gdt = &mut (*core::ptr::addr_of_mut!(GDT))[idx];
    if base == 0 || limit_bytes == 0 {
        gdt[7] = 0;
        gdt[8] = 0;
        // `lldt` reads the descriptor from the GDT, so this asm must not be
        // marked `nomem`: the compiler has to order the gdt[7]/gdt[8] stores
        // before it.
        asm!("lldt ax", in("ax") 0u16, options(nostack));
        return;
    }
    let limit = (limit_bytes - 1) as u64;
    let low = (limit & 0xffff)
        | ((base & 0xff_ffff) << 16)
        | (0x82u64 << 40)
        | (((limit >> 16) & 0xf) << 48)
        | (((base >> 24) & 0xff) << 56);
    let high = (base >> 32) & 0xffff_ffff;
    gdt[7] = low;
    // 64-bit system descriptors are 16 bytes: the upper half of the base
    // lives in the following GDT slot.  QEMU's `lldt` helper only reads the
    // first 8 bytes, but real hardware reads both, so write the full form.
    gdt[8] = high;
    asm!("lldt ax", in("ax") LDT_SEL, options(nostack));
}

/// TSS I/O bitmap owner per CPU: `task id + 1`, 0 when the current bitmap is
/// the all-ones deny-all default.  This lets a switch to a task without
/// `ioperm` state skip an 8 KiB memset unless the outgoing task had one.
static IO_BITMAP_OWNER: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

/// Install `bitmap` (8193 bytes, 0 = permit) into this CPU's TSS, or restore
/// the deny-all default when it is null.  `owner` is `task id + 1`.
pub unsafe fn set_io_bitmap(bitmap: *const u8, owner: u32) {
    let idx = smp::cpu_index().min(MAX_CPUS - 1);
    let tss = &mut (*core::ptr::addr_of_mut!(TSS))[idx];
    let prev = IO_BITMAP_OWNER[idx].swap(owner, Ordering::Relaxed);
    if !bitmap.is_null() {
        let src = core::slice::from_raw_parts(bitmap, IO_BITMAP_BYTES);
        tss.iomap.copy_from_slice(src);
        tss.iomap_base = TSS_IOMAP_OFFSET;
    } else if prev != 0 {
        // The previous task had a bitmap; clear the permission bits so this
        // task cannot inherit them.  Keeping iomap_base at the offset means
        // the all-ones table is authoritative and no descriptor reload is
        // needed.
        tss.iomap = [0xFF; IO_BITMAP_BYTES];
        tss.iomap_base = TSS_IOMAP_OFFSET;
    }
}

pub fn kernel_stack() -> u64 {
    let idx = smp::cpu_index().min(MAX_CPUS - 1);
    unsafe { (*core::ptr::addr_of!(TSS))[idx].rsp0 }
}

/// Read the current CS register.
pub fn current_cs() -> u16 {
    let cs: u16;
    unsafe { asm!("mov {:x}, cs", out(reg) cs, options(nomem, nostack, preserves_flags)) };
    cs
}

pub fn user_mode() -> bool {
    current_cs() & 3 == 3
}

pub fn tss_ptr() -> *mut Tss {
    let idx = smp::cpu_index().min(MAX_CPUS - 1);
    unsafe { &mut (*core::ptr::addr_of_mut!(TSS))[idx] as *mut Tss }
}

pub fn init_cpu_features() {
    unsafe {
        let _ = cpu::read_cr4();
    }
}
