//! Interrupt descriptor table and vector dispatch.

use crate::cpu;
use crate::gdt;
use crate::sync::IrqSpinLock;
use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering};

/// Bounds the raw fatal-exception COM1 dump.  Only kernel-mode fatal vectors
/// (>= #GP) are dumped, and at most eight times per boot, so a user #PF/#NM
/// storm cannot spam the console or distort timing.
static FATAL_EXC_DUMPS: AtomicU32 = AtomicU32::new(0);

#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

impl IdtEntry {
    const fn empty() -> Self {
        IdtEntry {
            offset_low: 0,
            selector: 0,
            ist: 0,
            type_attr: 0,
            offset_mid: 0,
            offset_high: 0,
            reserved: 0,
        }
    }

    fn set(&mut self, handler: u64, selector: u16, dpl: u8, ist: u8, interrupt_gate: bool) {
        self.offset_low = handler as u16;
        self.offset_mid = (handler >> 16) as u16;
        self.offset_high = (handler >> 32) as u32;
        self.selector = selector;
        self.ist = ist & 7;
        let gate = if interrupt_gate { 0x8e } else { 0x8f };
        self.type_attr = gate | (dpl << 5);
        self.reserved = 0;
    }
}

#[repr(C, packed)]
struct IdtPointer {
    limit: u16,
    base: u64,
}

static mut IDT: [IdtEntry; 256] = [IdtEntry::empty(); 256];
static mut IDTR: IdtPointer = IdtPointer { limit: 0, base: 0 };
static IRQ_LOCK: IrqSpinLock = IrqSpinLock::new();

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TrapFrame {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub vector: u64,
    pub error: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl TrapFrame {
    pub fn is_user(&self) -> bool {
        self.cs & 3 == 3
    }
}

extern "C" {
    static isr_table: [u64; 48];
    fn isr_default();
    fn isr128();
    fn isr_apic_timer();
    fn isr_apic_resched();
    fn isr_tlb();
    fn isr_lapic_spurious();
}

core::arch::global_asm!(include_str!("isr.s"));

// Dedicated APIC entry points.  They use the same TrapFrame layout as isr.s,
// but live here so isr.s keeps exactly 48 legacy vectors.
core::arch::global_asm!(
    r#"
.intel_syntax noprefix
.section .text, "ax"

.global isr_apic_timer
.type isr_apic_timer, @function
isr_apic_timer:
    push 0
    push 0x41
    jmp apic_common

.global isr_apic_resched
.type isr_apic_resched, @function
isr_apic_resched:
    push 0
    push 0xf1
    jmp apic_common

.global isr_tlb
.type isr_tlb, @function
isr_tlb:
    push 0
    push 0xf2
    jmp apic_common

.global isr_lapic_spurious
.type isr_lapic_spurious, @function
isr_lapic_spurious:
    iretq

apic_common:
    test byte ptr [rsp + 24], 3
    jz 6f
    swapgs
6:
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rdi
    push rsi
    push rdx
    push rcx
    push rbx
    push rax

    mov rdi, rsp
    mov r15, rsp
    and rsp, -16
    call interrupt_dispatch
    mov rsp, r15

    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15
    add rsp, 16
    test byte ptr [rsp + 8], 3
    jz 7f
    swapgs
7:
    iretq
"#
);

pub unsafe fn init() {
    let idt = &mut *core::ptr::addr_of_mut!(IDT);
    for e in idt.iter_mut() {
        *e = IdtEntry::empty();
    }
    let table = &*core::ptr::addr_of!(isr_table);
    for i in 0..48 {
        let dpl = if i == 3 { 3 } else { 0 };
        idt[i].set(table[i], gdt::KERNEL_CS, dpl, 0, true);
    }
    idt[0x80].set(isr128 as u64, gdt::KERNEL_CS, 3, 0, true);
    idt[crate::apic::VEC_TIMER as usize].set(
        isr_apic_timer as u64,
        gdt::KERNEL_CS,
        0,
        0,
        true,
    );
    idt[crate::apic::VEC_RESCHED as usize].set(
        isr_apic_resched as u64,
        gdt::KERNEL_CS,
        0,
        0,
        true,
    );
    idt[crate::apic::VEC_TLB as usize].set(
        isr_tlb as u64,
        gdt::KERNEL_CS,
        0,
        0,
        true,
    );
    idt[crate::apic::VEC_SPURIOUS as usize].set(
        isr_lapic_spurious as u64,
        gdt::KERNEL_CS,
        0,
        0,
        true,
    );
    // Dedicated MSI/MSI-X vectors 0x60..0x7f.  The stubs share the TrapFrame
    // layout with isr.s; the vector is encoded in each stub.
    for i in 0..crate::msi::VECTOR_COUNT {
        let stub = crate::msi::stub_at(i);
        if stub != 0 {
            idt[crate::msi::VECTOR_BASE as usize + i].set(stub, gdt::KERNEL_CS, 0, 0, true);
        }
    }

    let idtr = &mut *core::ptr::addr_of_mut!(IDTR);
    idtr.limit = (core::mem::size_of::<[IdtEntry; 256]>() - 1) as u16;
    idtr.base = idt.as_ptr() as u64;
    load();
}

/// Load the shared IDT on the calling CPU (the entries are identical; only
/// the per-CPU TSS that its interrupt gates reference differs).
pub unsafe fn load() {
    let idtr = &*core::ptr::addr_of!(IDTR);
    asm!("lidt [{}]", in(reg) idtr as *const IdtPointer, options(nomem, nostack));
}

#[no_mangle]
pub extern "C" fn interrupt_dispatch(frame: *mut TrapFrame) {
    let f = unsafe { &mut *frame };
    let vector = f.vector;
    if vector < 32 {
        exception(vector, f);
    } else if (32..48).contains(&vector) {
        irq(vector as u8 - 32, f);
    } else if vector == 0x80 {
        crate::syscall::dispatch(f);
    } else if vector == crate::apic::VEC_TIMER as u64 {
        crate::apic::eoi();
        // Native ring-3 tasks get signal delivery at timer preemption as well
        // as at syscall return.  Linux keeps its syscall-return-only path.
        crate::native_sig::deliver_trap(f);
        crate::sched::on_tick(f);
    } else if vector == crate::apic::VEC_RESCHED as u64 {
        crate::apic::eoi();
    } else if vector == crate::apic::VEC_TLB as u64 {
        crate::apic::eoi();
        crate::smp::on_tlb_ipi();
    } else if vector == crate::apic::VEC_SPURIOUS as u64 {
        // No EOI for a spurious interrupt.
    } else if crate::msi::owns(vector) {
        // Device/MSI vector: count, run the registered handler, EOI exactly
        // once.  An unclaimed vector is counted and acknowledged rather than
        // panicking, so a stray device write cannot take the machine down.
        crate::irq::note(vector);
        crate::msi::dispatch(vector);
        crate::apic::eoi();
        crate::irq::note_eoi();
    } else {
        kernel_panic(f, "unexpected interrupt vector");
    }
}

fn raw_exc_hex(v: u64) {
    crate::serial::write_str("0x");
    for i in (0..16).rev() {
        let d = ((v >> (i * 4)) & 0xf) as u8;
        let c = if d < 10 { b'0' + d } else { b'a' + d - 10 };
        crate::serial::write_byte(c);
    }
}

fn exception(vector: u64, f: &mut TrapFrame) {
    // Raw COM1 dump for kernel-mode fatal exceptions only (vector >= #GP),
    // bounded to eight per boot.  A user page fault or lazy-FPU #NM is
    // handled by the normal paths below and must not print here; a triple
    // fault in the syscall/exec path otherwise leaves no serial evidence.
    if vector >= 13 && f.cs & 3 == 0
        && FATAL_EXC_DUMPS.fetch_add(1, Ordering::Relaxed) < 8
    {
        crate::serial::write_str("\n[EXC] vec=");
        raw_exc_hex(vector);
        crate::serial::write_str(" err=");
        raw_exc_hex(f.error);
        crate::serial::write_str(" rip=");
        raw_exc_hex(f.rip);
        crate::serial::write_str(" rsp=");
        raw_exc_hex(f.rsp);
        crate::serial::write_str(" cs=");
        raw_exc_hex(f.cs);
        crate::serial::write_str("\n");
    }
    // #NM is the lazy-FPU handoff, not a fault: load the current task's state
    // and return so the x87/SSE instruction retries.  Valid in ring 0 too.
    if vector == 7 {
        crate::sched::handle_nm();
        return;
    }
    let name = match vector {
        0 => "#DE divide error",
        1 => "#DB debug",
        2 => "#NMI",
        3 => "#BP breakpoint",
        4 => "#OF overflow",
        5 => "#BR bound",
        6 => "#UD invalid opcode",
        7 => "#NM device not available",
        8 => "#DF double fault",
        10 => "#TS invalid TSS",
        11 => "#NP segment not present",
        12 => "#SS stack fault",
        13 => "#GP general protection",
        14 => "#PF page fault",
        16 => "#MF x87 FPU",
        17 => "#AC alignment check",
        18 => "#MC machine check",
        19 => "#XM SIMD exception",
        20 => "#VE virtualization",
        21 => "#CP control protection",
        _ => "exception",
    };
    let cr2 = if vector == 14 {
        unsafe { cpu::read_cr2() }
    } else {
        0
    };
    if f.is_user() {
        if vector == 14 && crate::vmm::handle_native_cow_fault(cr2, f.error) {
            return;
        }
        if vector == 14 && crate::linux::handle_user_page_fault(cr2, f.error, f) {
            return;
        }
        // Map every exception that has a Linux signal identity.  #PF was
        // missing, so a user page fault (a MOZ_CRASH null store, a bad
        // pointer) fell through to the synthetic thread exit below instead of
        // becoming SIGSEGV: `wait4` saw a plain exit, no signal was reported,
        // and only the faulting thread died.  That is precisely how a
        // multi-threaded content renderer can vanish while its process stays
        // "runnable" forever.  #DF/#TS/#SS/#MF/#VE have no portable Linux
        // signal identity of their own here, so they keep the diagnostic exit.
        let sig = match vector {
            0 => 8,   // #DE -> SIGFPE
            4 => 4,   // #OF -> SIGILL
            6 => 4,   // #UD -> SIGILL
            8 => 8,   // #DF -> SIGFPE (not recoverable, kept for completeness)
            11 => 11, // #NP -> SIGSEGV
            13 => 11, // #GP -> SIGSEGV
            14 => 11, // #PF -> SIGSEGV
            16 => 8,  // #MF -> SIGFPE
            19 => 4,  // #XM -> SIGILL
            _ => 0,
        };
        if sig != 0 && crate::linux::deliver_user_fault(f, sig) {
            return;
        }
        unsafe { crate::linux::dump_fault_context(cr2, f.rip); }
        crate::console::_print(format_args!(
            "\n[user fault] {} error={:#x} rip={:#x} cr2={:#x} cr3={:#x} cr4={:#x} efer={:#x} cs={:#x}\n",
            name, f.error, f.rip, cr2,
            unsafe { crate::cpu::read_cr3() },
            unsafe { crate::cpu::read_cr4() },
            unsafe { crate::cpu::rdmsr(0xC000_0080) },
            f.cs
        ));
        crate::console::_print(format_args!(
            "  rsi={:#x} rdi={:#x} rbp={:#x} rsp={:#x} rbx={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x}\n",
            f.rsi, f.rdi, f.rbp, f.rsp, f.rbx, f.r12, f.r13, f.r14, f.r15
        ));
        // `kill_current` schedules away and never returns; taking IRQ_LOCK
        // here would leak the guard (its task is a zombie and never resumed),
        // deadlocking the next user fault on the same CPU.  The trap gate has
        // already cleared IF, and kill_current's own SCHED_LOCK serialises the
        // state change, so no extra IRQ lock is needed.
        crate::sched::kill_current(0x80 | vector as i32);
        return;
    }
    crate::console::_print(format_args!(
        "\n[kernel {}] vector={} error={:#x} rip={:#x} cr2={:#x} rsp={:#x}\n",
        name, vector, f.error, f.rip, cr2, f.rsp
    ));
    kernel_panic(f, name);
}

fn kernel_panic(f: &TrapFrame, msg: &str) -> ! {
    unsafe { cpu::cli() };
    crate::serial::write_str("\n*** KERNEL EXCEPTION ***\n");
    crate::sprintln!("{} vector={} err={:#x} rip={:#x} rsp={:#x}", msg, f.vector, f.error, f.rip, f.rsp);
    crate::sprintln!("rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x}", f.rax, f.rbx, f.rcx, f.rdx);
    crate::sprintln!("rdi={:#x} rsi={:#x} rbp={:#x}", f.rdi, f.rsi, f.rbp);
    crate::sprintln!("cs={:#x} rflags={:#x} ss={:#x}", f.cs, f.rflags, f.ss);
    loop {
        unsafe { cpu::halt() };
    }
}

fn irq(irq: u8, f: &mut TrapFrame) {
    crate::irq::note((crate::irq::LEGACY_VECTOR_BASE + irq) as u64);
    match crate::irq::legacy_source(irq) {
        crate::irq::Source::Ioapic => {
            // IOAPIC delivery: no 8259 spurious mechanism and no PIC EOI.
            // Service first, then EOI the LAPIC once, so a level-triggered
            // override (e.g. a level COM1 route) cannot immediately re-enter.
            run_legacy_handler(irq, f);
            crate::apic::eoi();
            crate::irq::note_eoi();
        }
        _ => {
            if irq == 7 || irq == 15 {
                if crate::pic::spurious(irq) {
                    return;
                }
            }
            crate::pic::eoi(irq);
            run_legacy_handler(irq, f);
        }
    }
}

fn run_legacy_handler(irq: u8, f: &mut TrapFrame) {
    match irq {
        0 => crate::pit::on_irq(f),
        1 => crate::keyboard::on_irq(),
        4 => crate::serial_input::on_irq(),
        12 => crate::mouse::on_irq(),
        _ => {}
    }
}

pub fn enable_irq(irq: u8) {
    let _g = IRQ_LOCK.lock();
    crate::irq::enable_irq(irq);
}

pub fn disable_irq(irq: u8) {
    let _g = IRQ_LOCK.lock();
    crate::irq::disable_irq(irq);
}
