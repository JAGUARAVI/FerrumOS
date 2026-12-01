//! Low-level CPU helpers and feature detection.

use core::arch::{asm, x86_64::__cpuid};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[inline(always)]
pub unsafe fn halt() {
    asm!("hlt", options(nomem, nostack));
}

#[inline(always)]
pub unsafe fn hlt() {
    halt()
}

#[inline(always)]
pub unsafe fn cli() {
    asm!("cli", options(nomem, nostack, preserves_flags));
}

#[inline(always)]
pub unsafe fn sti() {
    asm!("sti", options(nomem, nostack, preserves_flags));
}

#[inline(always)]
pub fn interrupts_enabled() -> bool {
    let flags: u64;
    unsafe { asm!("pushfq; pop {}", out(reg) flags, options(nomem, preserves_flags)) };
    flags & (1 << 9) != 0
}

/// Save RFLAGS and disable interrupts. Pair with `restore_flags`.
#[inline(always)]
pub unsafe fn save_and_disable() -> u64 {
    let flags: u64;
    asm!("pushfq; pop {}; cli", out(reg) flags, options(nomem));
    flags
}

#[inline(always)]
pub unsafe fn restore_flags(flags: u64) {
    if flags & (1 << 9) != 0 {
        asm!("sti", options(nomem, nostack, preserves_flags));
    } else {
        asm!("cli", options(nomem, nostack, preserves_flags));
    }
}

#[inline(always)]
pub unsafe fn read_cr0() -> u64 {
    let v;
    asm!("mov {}, cr0", out(reg) v, options(nomem, nostack, preserves_flags));
    v
}

#[inline(always)]
pub unsafe fn write_cr0(v: u64) {
    asm!("mov cr0, {}", in(reg) v, options(nomem, nostack, preserves_flags));
}

#[inline(always)]
pub unsafe fn read_cr2() -> u64 {
    let v;
    asm!("mov {}, cr2", out(reg) v, options(nomem, nostack, preserves_flags));
    v
}

#[inline(always)]
pub unsafe fn read_cr3() -> u64 {
    let v;
    asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags));
    v
}

#[inline(always)]
pub unsafe fn write_cr3(v: u64) {
    asm!("mov cr3, {}", in(reg) v, options(nomem, nostack, preserves_flags));
}

/// Physical CR3 base without the PCID tag in bits 11:0.
#[inline(always)]
pub unsafe fn read_cr3_base() -> u64 {
    read_cr3() & !0xfff
}

/// Load CR3 with a PCID tag.  `CR4.PCIDE` must be enabled.  This does not
/// flush the TLB: entries for other PCIDs stay valid, entries for this one
/// are reused.
#[inline(always)]
pub unsafe fn write_cr3_pcid(pml4: u64, pcid: u16) {
    let v = (pml4 & !0xfff) | (pcid as u64 & 0xfff);
    asm!("mov cr3, {}", in(reg) v, options(nomem, nostack, preserves_flags));
}

#[repr(C, align(16))]
struct InvpcidDesc([u64; 2]);

/// INVPCID type 1: invalidate all TLB entries tagged with `pcid`.
#[inline(always)]
pub unsafe fn invpcid_single(pcid: u16) {
    let desc = InvpcidDesc([pcid as u64, 0]);
    let kind: u32 = 1;
    asm!(
        "invpcid {kind}, [{desc}]",
        kind = in(reg) kind,
        desc = in(reg) &desc as *const InvpcidDesc,
        options(nostack, preserves_flags)
    );
}

/// INVPCID type 2: invalidate every TLB entry, including global pages.
#[inline(always)]
pub unsafe fn invpcid_all() {
    let desc = InvpcidDesc([0, 0]);
    let kind: u32 = 2;
    asm!(
        "invpcid {kind}, [{desc}]",
        kind = in(reg) kind,
        desc = in(reg) &desc as *const InvpcidDesc,
        options(nostack, preserves_flags)
    );
}

/// Clear CR0.TS (x87/SSE instructions become usable again).
#[inline(always)]
pub unsafe fn clts() {
    asm!("clts", options(nomem, nostack, preserves_flags));
}

/// Set CR0.TS.  The next x87/SSE instruction raises #NM (vector 7).
#[inline(always)]
pub unsafe fn stts() {
    write_cr0(read_cr0() | (1 << 3));
}

#[inline(always)]
pub unsafe fn read_cr4() -> u64 {
    let v;
    asm!("mov {}, cr4", out(reg) v, options(nomem, nostack, preserves_flags));
    v
}

#[inline(always)]
pub unsafe fn write_cr4(v: u64) {
    asm!("mov cr4, {}", in(reg) v, options(nomem, nostack, preserves_flags));
}

#[inline(always)]
pub unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack));
    ((hi as u64) << 32) | lo as u64
}

#[inline(always)]
pub unsafe fn wrmsr(msr: u32, value: u64) {
    asm!(
        "wrmsr",
        in("ecx") msr,
        in("eax") value as u32,
        in("edx") (value >> 32) as u32,
        options(nomem, nostack)
    );
}

#[inline(always)]
pub unsafe fn invlpg(addr: u64) {
    asm!("invlpg [{}]", in(reg) addr, options(nomem, nostack));
}

#[inline(always)]
pub unsafe fn read_tsc() -> u64 {
    core::arch::x86_64::_rdtsc()
}

#[inline(always)]
pub unsafe fn pause() {
    asm!("pause", options(nomem, nostack));
}

/// Local APIC ID.  CPUID.1:EBX[31:24] is the 8-bit xAPIC ID; CPUID.0Bh:EDX
/// carries the full x2APIC ID.  Prefer leaf 0Bh when implemented.
#[inline]
pub fn apic_id() -> u32 {
    let max = unsafe { __cpuid(0) }.eax;
    if max >= 0x0b {
        let r = unsafe { core::arch::x86_64::__cpuid_count(0x0b, 0) };
        return r.edx;
    }
    (unsafe { __cpuid(1) }.ebx >> 24) & 0xff
}

/// Bring an application processor's architectural state in line with the BSP
/// after the real-mode trampoline switched it into long mode.
#[inline]
pub unsafe fn init_ap_features() {
    let cr0 = read_cr0();
    write_cr0((cr0 & !((1 << 2) | (1 << 3))) | (1 << 1) | (1 << 16));

    let f = features();
    let mut cr4 = read_cr4();
    cr4 |= (1 << 7) | (1 << 9) | (1 << 10);
    // CR4 is per-CPU: an AP must enable PCIDE before the scheduler can tag
    // its CR3 writes, or INVPCID would run with PCIDE clear.
    if f.pcid && f.invpcid {
        cr4 |= 1 << 17;
    }
    if f.smep {
        cr4 |= 1 << 20;
    }
    if f.smap {
        cr4 |= 1 << 21;
    }
    if f.pku {
        cr4 |= 1 << 22; // PKE
    }
    write_cr4(cr4);
    enable_xsave();
    crate::pkey::init_cpu();

    asm!("fninit", options(nostack));
    let mxcsr: u32 = 0x1f80;
    asm!("ldmxcsr [{}]", in(reg) &mxcsr, options(nostack, readonly));
}

/// Hardware random word when RDRAND is available.  Returns `None` on CPUs
/// without the feature or on a transient RDRAND failure, so callers can mix
/// in TSC/event entropy instead of assuming success.
pub unsafe fn rdrand64() -> Option<u64> {
    if !features().rdrand {
        return None;
    }
    let mut v: u64;
    let mut ok: u8;
    asm!(
        "rdrand {v}",
        "setc {ok}",
        v = out(reg) v,
        ok = out(reg_byte) ok,
        options(nomem, nostack)
    );
    if ok != 0 { Some(v) } else { None }
}

pub fn cpu_vendor() -> [u8; 12] {
    let r = unsafe { __cpuid(0) };
    let mut out = [0u8; 12];
    out[0..4].copy_from_slice(&r.ebx.to_le_bytes());
    out[4..8].copy_from_slice(&r.edx.to_le_bytes());
    out[8..12].copy_from_slice(&r.ecx.to_le_bytes());
    out
}

pub fn brand_str() -> &'static str {
    // The CPUID brand string is NUL padded; strip it.
    static mut BUF: [u8; 48] = [0; 48];
    unsafe {
        BUF = cpu_brand();
        let s = core::str::from_utf8(&BUF).unwrap_or("?");
        s.split('\0').next().unwrap_or("?").trim()
    }
}

pub fn cpu_brand() -> [u8; 48] {
    let mut out = [0u8; 48];
    unsafe {
        let base = if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
            0x8000_0002
        } else {
            0
        };
        if base == 0 {
            return out;
        }
        for i in 0..3usize {
            let r = __cpuid(base + i as u32);
            out[i * 16..i * 16 + 4].copy_from_slice(&r.eax.to_le_bytes());
            out[i * 16 + 4..i * 16 + 8].copy_from_slice(&r.ebx.to_le_bytes());
            out[i * 16 + 8..i * 16 + 12].copy_from_slice(&r.ecx.to_le_bytes());
            out[i * 16 + 12..i * 16 + 16].copy_from_slice(&r.edx.to_le_bytes());
        }
    }
    out
}

/// Set once CR4.SMAP has been enabled (CPUID-gated).  Assembly entry paths
/// execute `clac` only when this is nonzero, because CLAC is #UD on CPUs
/// without SMAP.
#[no_mangle]
pub static mut SMAP_ACTIVE: u8 = 0;

/// Set after CR4.OSXSAVE and XCR0 have been enabled on this CPU.  XSAVE is
/// per-logical-processor state; the scheduler only uses the 64-byte-aligned
/// XSAVE format when this is true.
static XSAVE_READY: AtomicBool = AtomicBool::new(false);
/// XCR0 mask installed by [`enable_xsave`].  The scheduler's XSAVE/XRSTOR use
/// the same mask, so the state written and restored is exactly the state the
/// CPU was told to manage.
static XCR0_MASK: AtomicU64 = AtomicU64::new(0x7);

/// Enable XSAVE/XRSTOR for every state component this CPU supports up to
/// AVX-512.  Linux's `xstate_enable_boot_cpu` does the same: a userspace
/// binary built for x86-64-v4 may execute EVEX/ZMM instructions
/// unconditionally, and those #UD unless XCR0 has the opmask, ZMM_Hi256 and
/// Hi16_ZMM bits enabled.  Restricting XCR0 to x87/SSE/AVX (the old 0x7 mask)
/// made every modern distro glibc die in `_dl_aux_init` before `main`.
///
/// Bits 0..7 are enabled when CPUID reports them; AMX/MPX/PKRU and the other
/// permission-gated or very large states stay off, so the per-task area has a
/// bounded 4 KiB size.  Returns true when the scheduler may use
/// `xsave`/`xrstor`; otherwise the FXSAVE fallback remains in use.
pub unsafe fn enable_xsave() -> bool {
    let r1 = __cpuid(1);
    if r1.ecx & (1 << 26) == 0 || r1.ecx & (1 << 28) == 0 {
        XSAVE_READY.store(false, Ordering::Relaxed);
        return false;
    }
    if __cpuid(0).eax < 0x0d {
        XSAVE_READY.store(false, Ordering::Relaxed);
        return false;
    }
    let d = core::arch::x86_64::__cpuid_count(0x0d, 0);
    // XCR0 bits 0..2 are x87, SSE and AVX.  The CPUID allowed mask must
    // contain all three or XSETBV would #GP.  AVX-512 needs bits 5..7; only
    // enable the group when the CPU reports the whole set.
    let supported = d.eax as u64;
    if supported & 0x7 != 0x7 {
        XSAVE_READY.store(false, Ordering::Relaxed);
        return false;
    }
    let mask = 0x7 | (supported & 0xe0);
    let mut cr4 = read_cr4();
    cr4 |= 1 << 18; // CR4.OSXSAVE
    write_cr4(cr4);
    asm!(
        "xsetbv",
        in("ecx") 0u32,
        in("eax") mask as u32,
        in("edx") (mask >> 32) as u32,
        options(nostack, nomem)
    );
    XCR0_MASK.store(mask, Ordering::Release);
    XSAVE_READY.store(true, Ordering::Release);
    true
}

#[inline(always)]
pub fn xcr0_mask() -> u64 {
    XCR0_MASK.load(Ordering::Relaxed)
}

#[inline(always)]
pub fn xsave_enabled() -> bool {
    XSAVE_READY.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Default)]
pub struct Features {
    pub nx: bool,
    pub smep: bool,
    pub smap: bool,
    /// CPUID.7.0:ECX.PKU: memory protection keys for user pages.
    pub pku: bool,
    /// CPUID.7.0:ECX.OSPKE: CR4.PKE is enabled and PKRU is live.
    pub ospke: bool,
    pub pcid: bool,
    pub invpcid: bool,
    pub x2apic: bool,
    pub tsc_deadline: bool,
    pub invariant_tsc: bool,
    pub apic: bool,
    pub fxsr: bool,
    pub sse: bool,
    pub sse2: bool,
    /// Hardware AVX support (CPUID.1:ECX.AVX).  User code may only use it
    /// after `enable_xsave` has set CR4.OSXSAVE and XCR0.
    pub avx: bool,
    /// XSAVE/XRSTOR are available (CPUID.1:ECX.XSAVE).
    pub xsave: bool,
    pub rdtscp: bool,
    pub rdrand: bool,
}

pub fn features() -> Features {
    let mut f = Features::default();
    let ext = unsafe { __cpuid(0x8000_0000) }.eax;
    if ext >= 0x8000_0001 {
        let r = unsafe { __cpuid(0x8000_0001) };
        f.nx = r.edx & (1 << 20) != 0;
        f.rdtscp = r.edx & (1 << 27) != 0;
    }
    if ext >= 0x8000_0007 {
        f.invariant_tsc = unsafe { __cpuid(0x8000_0007) }.edx & (1 << 8) != 0;
    }
    let r1 = unsafe { __cpuid(1) };
    f.apic = r1.edx & (1 << 9) != 0;
    f.fxsr = r1.edx & (1 << 24) != 0;
    f.sse = r1.edx & (1 << 25) != 0;
    f.sse2 = r1.edx & (1 << 26) != 0;
    f.pcid = r1.ecx & (1 << 17) != 0;
    f.x2apic = r1.ecx & (1 << 21) != 0;
    f.xsave = r1.ecx & (1 << 26) != 0;
    f.avx = r1.ecx & (1 << 28) != 0;
    f.rdrand = r1.ecx & (1 << 30) != 0;
    let r7 = unsafe { __cpuid(7) };
    f.pku = r7.ecx & (1 << 3) != 0;
    f.ospke = r7.ecx & (1 << 4) != 0;
    f.smep = r7.ebx & (1 << 7) != 0;
    f.invpcid = r7.ebx & (1 << 10) != 0;
    f.smap = r7.ebx & (1 << 20) != 0;
    f.tsc_deadline = r7.ecx & (1 << 24) != 0;
    f
}
