//! Global Descriptor Table, per-CPU TSS, and user/kernel segments.
//!
//! Every CPU gets its own GDT and 64-bit TSS.  The selector values are
//! identical on all CPUs; only descriptor 0x28 (the TSS) differs, so one
//! shared IDT can be loaded everywhere.  `rsp0` is the kernel stack used for
//! ring-3 -> ring-0 transitions (interrupts and `int 0x80`) on that CPU.

use crate::cpu;
use crate::smp;
use core::arch::asm;

pub const KERNEL_CS: u16 = 0x08;
pub const KERNEL_DS: u16 = 0x10;
pub const USER_DS: u16 = 0x18;
pub const USER_CS: u16 = 0x20;
pub const TSS_SEL: u16 = 0x28;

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
            iomap_base: core::mem::size_of::<Tss>() as u16,
        }
    }
}

#[repr(C, packed)]
struct GdtPointer {
    limit: u16,
    base: u64,
}

static mut GDT: [[u64; 8]; MAX_CPUS] = [[0; 8]; MAX_CPUS];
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
    tss.iomap_base = core::mem::size_of::<Tss>() as u16;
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
    gdtr.limit = (8 * 8 - 1) as u16;
    gdtr.base = gdt.as_ptr() as u64;
    gdt_load(gdtr as *const GdtPointer);

    // TSS selector
    asm!("ltr ax", in("ax") TSS_SEL, options(nomem, nostack));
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
