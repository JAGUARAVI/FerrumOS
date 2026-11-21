//! ELF auxiliary vector and initial process stack for Linux x86_64.
//!
//! This is the part of the ABI glibc notices immediately.  A wrong `AT_PHDR`,
//! a missing `AT_RANDOM`, or an unaligned `%rsp` produces a crash before
//! `main` runs, often with no useful diagnostic.  The builder below mirrors
//! Linux's `create_elf_tables` ordering closely enough for glibc and musl:
//!
//! ```text
//! high addresses
//!   [ 16 random bytes ]              AT_RANDOM
//!   [ platform string ]              AT_PLATFORM
//!   [ execfn string ]                AT_EXECFN
//!   [ auxv pairs, AT_NULL ]          16 bytes each
//!   [ envp pointers, NULL ]
//!   [ argv pointers, NULL ]
//!   [ argc ]            <- initial %rsp (16-byte aligned)
//! low addresses
//! ```
//!
//! The layout is written through `StackSink`, so the kernel can either build
//! directly in the new user stack (after mapping it) or in a scratch buffer.
//! The host test uses a `Vec`-backed sink.

use crate::linux_abi::abi;
use crate::linux_abi::errno::Errno;

// ---------------------------------------------------------------------------
// AT_* keys
// ---------------------------------------------------------------------------

pub const AT_NULL: u64 = 0;
pub const AT_IGNORE: u64 = 1;
pub const AT_EXECFD: u64 = 2;
pub const AT_PHDR: u64 = 3;
pub const AT_PHENT: u64 = 4;
pub const AT_PHNUM: u64 = 5;
pub const AT_PAGESZ: u64 = 6;
pub const AT_BASE: u64 = 7;
pub const AT_FLAGS: u64 = 8;
pub const AT_ENTRY: u64 = 9;
pub const AT_NOTELF: u64 = 10;
pub const AT_UID: u64 = 11;
pub const AT_EUID: u64 = 12;
pub const AT_GID: u64 = 13;
pub const AT_EGID: u64 = 14;
pub const AT_PLATFORM: u64 = 15;
pub const AT_HWCAP: u64 = 16;
pub const AT_CLKTCK: u64 = 17;
pub const AT_FPUCW: u64 = 18;
pub const AT_DCACHEBSIZE: u64 = 19;
pub const AT_ICACHEBSIZE: u64 = 20;
pub const AT_UCACHEBSIZE: u64 = 21;
pub const AT_IGNOREPPC: u64 = 22;
pub const AT_SECURE: u64 = 23;
pub const AT_BASE_PLATFORM: u64 = 24;
pub const AT_RANDOM: u64 = 25;
pub const AT_HWCAP2: u64 = 26;
pub const AT_RSEQ_FEATURE_SIZE: u64 = 27;
pub const AT_RSEQ_ALIGN: u64 = 28;
pub const AT_HWCAP3: u64 = 29;
pub const AT_HWCAP4: u64 = 30;
pub const AT_EXECFN: u64 = 31;
pub const AT_SYSINFO: u64 = 32;
pub const AT_SYSINFO_EHDR: u64 = 33;
pub const AT_MINSIGSTKSZ: u64 = 51;

pub const AT_PAIR_SIZE: usize = 16;
pub const MAX_AUXV_PAIRS: usize = 32;
pub const RANDOM_BYTES: usize = 16;

/// `AT_HWCAP` bits that are meaningful to a shim.  FerrumOS does not yet
/// expose CPUID-derived feature bits to Linux tasks; these constants document
/// the Linux names and let a future implementation return a coherent subset.
pub const HWCAP_FPU: u64 = 1 << 0;
pub const HWCAP_VME: u64 = 1 << 1;
pub const HWCAP_DE: u64 = 1 << 2;
pub const HWCAP_PSE: u64 = 1 << 3;
pub const HWCAP_TSC: u64 = 1 << 4;
pub const HWCAP_MSR: u64 = 1 << 5;
pub const HWCAP_PAE: u64 = 1 << 6;
pub const HWCAP_MCE: u64 = 1 << 7;
pub const HWCAP_CX8: u64 = 1 << 8;
pub const HWCAP_APIC: u64 = 1 << 9;
pub const HWCAP_SEP: u64 = 1 << 11;
pub const HWCAP_MTRR: u64 = 1 << 12;
pub const HWCAP_PGE: u64 = 1 << 13;
pub const HWCAP_MCA: u64 = 1 << 14;
pub const HWCAP_CMOV: u64 = 1 << 15;
pub const HWCAP_PAT: u64 = 1 << 16;
pub const HWCAP_PSE36: u64 = 1 << 17;
pub const HWCAP_CLFLUSH: u64 = 1 << 19;
pub const HWCAP_MMX: u64 = 1 << 23;
pub const HWCAP_FXSR: u64 = 1 << 24;
pub const HWCAP_SSE: u64 = 1 << 25;
pub const HWCAP_SSE2: u64 = 1 << 26;
pub const HWCAP_SS: u64 = 1 << 27;
pub const HWCAP_HT: u64 = 1 << 28;
/// x86 Linux exposes only these two HWCAP2 bits.  AVX/AVX2/AVX-512 are
/// detected by glibc via CPUID/XGETBV, not via AT_HWCAP2; do not invent bits.
pub const HWCAP2_RING3MWAIT: u64 = 1 << 0;
pub const HWCAP2_FSGSBASE: u64 = 1 << 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuxvError {
    Full,
    BufferTooSmall,
    OddBuffer,
}

impl AuxvError {
    pub const fn to_errno(self) -> Errno {
        match self {
            AuxvError::Full => Errno::E2BIG,
            AuxvError::BufferTooSmall | AuxvError::OddBuffer => Errno::EINVAL,
        }
    }
}

/// Fixed-capacity auxiliary vector builder.  No allocation, no `std`.
#[derive(Clone, Copy, Debug)]
pub struct Auxv {
    pairs: [(u64, u64); MAX_AUXV_PAIRS],
    len: usize,
}

impl Auxv {
    pub const fn new() -> Self {
        Auxv {
            pairs: [(0, 0); MAX_AUXV_PAIRS],
            len: 0,
        }
    }

    pub fn push(&mut self, key: u64, value: u64) -> Result<(), AuxvError> {
        if self.len >= MAX_AUXV_PAIRS {
            return Err(AuxvError::Full);
        }
        self.pairs[self.len] = (key, value);
        self.len += 1;
        Ok(())
    }

    pub fn push_bytes(&mut self, key: u64, value: u64) -> Result<(), AuxvError> {
        self.push(key, value)
    }

    /// Add `AT_NULL` and return the number of 16-byte slots including it.
    pub fn finish(&mut self) -> Result<usize, AuxvError> {
        self.push(AT_NULL, 0)?;
        Ok(self.len)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_slice(&self) -> &[(u64, u64)] {
        &self.pairs[..self.len]
    }

    /// Write the pairs into a byte buffer as little-endian u64 pairs.
    pub fn write_to(&self, out: &mut [u8]) -> Result<usize, AuxvError> {
        let needed = self.len * AT_PAIR_SIZE;
        if out.len() < needed {
            return Err(AuxvError::BufferTooSmall);
        }
        for (i, (k, v)) in self.pairs[..self.len].iter().enumerate() {
            let off = i * AT_PAIR_SIZE;
            out[off..off + 8].copy_from_slice(&k.to_le_bytes());
            out[off + 8..off + 16].copy_from_slice(&v.to_le_bytes());
        }
        Ok(needed)
    }
}

/// Inputs to the auxiliary vector.  Pointer-valued fields (`phdr`, `random`,
/// `execfn`, `platform`, `sysinfo_ehdr`) are already user virtual addresses;
/// `build_initial_stack` overwrites the string/random fields with the
/// addresses it actually placed on the stack.
#[derive(Clone, Copy, Debug)]
pub struct AuxvInputs {
    pub phdr: u64,
    pub phent: u64,
    pub phnum: u64,
    pub entry: u64,
    pub base: u64,
    pub pagesz: u64,
    pub random: u64,
    pub execfn: u64,
    pub platform: u64,
    pub secure: u64,
    pub uid: u64,
    pub euid: u64,
    pub gid: u64,
    pub egid: u64,
    pub hwcap: u64,
    pub hwcap2: u64,
    pub clktck: u64,
    pub sysinfo_ehdr: u64,
    pub rseq_feature_size: u64,
    pub rseq_align: u64,
    pub minsigstksz: u64,
    /// `AT_FPUCW`: 0 means "use the default" and the entry may be omitted.
    pub fpucw: u64,
    /// Optional `AT_BASE_PLATFORM` string address; 0 omits the key.
    pub base_platform: u64,
    pub hwcap3: u64,
    pub hwcap4: u64,
    pub flags: u64,
}

impl AuxvInputs {
    pub const fn standard() -> Self {
        AuxvInputs {
            phdr: 0,
            phent: 56,
            phnum: 0,
            entry: 0,
            base: 0,
            pagesz: abi::PAGE_SIZE,
            random: 0,
            execfn: 0,
            platform: 0,
            secure: 0,
            uid: 0,
            euid: 0,
            gid: 0,
            egid: 0,
            hwcap: 0,
            hwcap2: 0,
            clktck: 100,
            sysinfo_ehdr: 0,
            rseq_feature_size: abi::RSEQ_FEATURE_SIZE as u64,
            rseq_align: abi::RSEQ_ALIGN as u64,
            minsigstksz: 2048,
            fpucw: 0,
            base_platform: 0,
            hwcap3: 0,
            hwcap4: 0,
            flags: 0,
        }
    }
}

/// Build the vector in the conventional order.  `AT_NULL` is always last.
pub fn build(inputs: &AuxvInputs) -> Result<Auxv, AuxvError> {
    let mut a = Auxv::new();
    a.push(AT_PHDR, inputs.phdr)?;
    a.push(AT_PHENT, inputs.phent)?;
    a.push(AT_PHNUM, inputs.phnum)?;
    a.push(AT_PAGESZ, inputs.pagesz)?;
    a.push(AT_BASE, inputs.base)?;
    if inputs.flags != 0 {
        a.push(AT_FLAGS, inputs.flags)?;
    }
    a.push(AT_ENTRY, inputs.entry)?;
    a.push(AT_UID, inputs.uid)?;
    a.push(AT_EUID, inputs.euid)?;
    a.push(AT_GID, inputs.gid)?;
    a.push(AT_EGID, inputs.egid)?;
    a.push(AT_SECURE, inputs.secure)?;
    a.push(AT_RANDOM, inputs.random)?;
    a.push(AT_EXECFN, inputs.execfn)?;
    a.push(AT_PLATFORM, inputs.platform)?;
    if inputs.base_platform != 0 {
        a.push(AT_BASE_PLATFORM, inputs.base_platform)?;
    }
    a.push(AT_HWCAP, inputs.hwcap)?;
    a.push(AT_HWCAP2, inputs.hwcap2)?;
    if inputs.hwcap3 != 0 {
        a.push(AT_HWCAP3, inputs.hwcap3)?;
    }
    if inputs.hwcap4 != 0 {
        a.push(AT_HWCAP4, inputs.hwcap4)?;
    }
    a.push(AT_CLKTCK, inputs.clktck)?;
    if inputs.sysinfo_ehdr != 0 {
        a.push(AT_SYSINFO_EHDR, inputs.sysinfo_ehdr)?;
    }
    // Only advertise rseq if the kernel implements it.  A shim that returns
    // -ENOSYS from the rseq syscall should set both fields to 0; glibc then
    // disables rseq instead of seeing a size/alignment pair it cannot use.
    if inputs.rseq_feature_size != 0 {
        a.push(AT_RSEQ_FEATURE_SIZE, inputs.rseq_feature_size)?;
    }
    if inputs.rseq_align != 0 {
        a.push(AT_RSEQ_ALIGN, inputs.rseq_align)?;
    }
    a.push(AT_MINSIGSTKSZ, inputs.minsigstksz)?;
    if inputs.fpucw != 0 {
        a.push(AT_FPUCW, inputs.fpucw)?;
    }
    a.finish()?;
    Ok(a)
}

/// A user-memory writer used by `build_initial_stack`.
pub trait StackSink {
    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<(), Errno>;
}

/// Result of building the initial stack.  All addresses are user virtual
/// addresses; `sp` is the value that must be loaded into `%rsp` before
/// entering the image (and `%rdx` for the dynamic loader).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitialStack {
    pub sp: u64,
    pub lowest: u64,
    pub argc: u64,
    pub argv: u64,
    pub envp: u64,
    pub auxv: u64,
    pub random: u64,
    pub execfn: u64,
    pub platform: u64,
    pub auxv_pairs: usize,
}

#[inline]
fn align_down(v: u64, a: u64) -> u64 {
    v & !(a - 1)
}

/// Place a NUL-terminated string below `cursor`; returns `(new_cursor, addr)`.
fn place_cstr<S: StackSink>(
    sink: &mut S,
    cursor: u64,
    low: u64,
    s: &[u8],
) -> Result<(u64, u64), Errno> {
    let bytes = s.len() as u64 + 1;
    let start = cursor.checked_sub(bytes).ok_or(Errno::EFAULT)?;
    if start < low {
        return Err(Errno::E2BIG);
    }
    sink.write(start, s)?;
    let nul = [0u8; 1];
    sink.write(start + s.len() as u64, &nul)?;
    Ok((start, start))
}

/// Build `argc/argv/envp/auxv` and the `AT_RANDOM`/`AT_EXECFN`/`AT_PLATFORM`
/// strings in one pass.
///
/// `top` is the first address *above* the initial stack (usually a page
/// boundary; the stack grows down).  `low` is the lowest address the builder
/// may touch; crossing it yields `-E2BIG`.  The final `sp` is 16-byte aligned,
/// as required by the x86_64 ABI and glibc's `_start`.
pub fn build_initial_stack<S: StackSink>(
    sink: &mut S,
    top: u64,
    low: u64,
    argv: &[&[u8]],
    envp: &[&[u8]],
    aux: &AuxvInputs,
    random: &[u8; RANDOM_BYTES],
    platform: &[u8],
    execfn: &[u8],
) -> Result<InitialStack, Errno> {
    if top <= low || top < 64 || !crate::linux_abi::dispatcher::is_user_range(low, top - low) {
        return Err(Errno::EFAULT);
    }
    if argv.len() > 65536 || envp.len() > 65536 {
        return Err(Errno::E2BIG);
    }

    // Strings are placed top-down.  The order here is replayed exactly when
    // the pointer arrays are written, so no address array is needed.
    let mut cursor = align_down(top, 16);
    if cursor < low + 16 {
        return Err(Errno::E2BIG);
    }
    cursor -= RANDOM_BYTES as u64;
    let random_addr = cursor;
    sink.write(random_addr, random)?;

    let (c, execfn_addr) = place_cstr(sink, cursor, low, execfn)?;
    cursor = c;
    let (c, platform_addr) = place_cstr(sink, cursor, low, platform)?;
    cursor = c;
    for s in argv.iter() {
        let (c, _) = place_cstr(sink, cursor, low, s)?;
        cursor = c;
    }
    for s in envp.iter() {
        let (c, _) = place_cstr(sink, cursor, low, s)?;
        cursor = c;
    }

    // Auxiliary vector with the addresses we just chose.
    let mut fixed = *aux;
    fixed.random = random_addr;
    fixed.execfn = execfn_addr;
    fixed.platform = platform_addr;
    let av = build(&fixed).map_err(AuxvError::to_errno)?;
    let auxv_bytes = (av.len() * AT_PAIR_SIZE) as u64;

    let fixed_bytes = 8u64
        .checked_add((argv.len() as u64 + 1) * 8)
        .and_then(|v| v.checked_add((envp.len() as u64 + 1) * 8))
        .and_then(|v| v.checked_add(auxv_bytes))
        .ok_or(Errno::E2BIG)?;
    let sp = cursor
        .checked_sub(fixed_bytes)
        .ok_or(Errno::E2BIG)?
        & !0xf;
    if sp < low {
        return Err(Errno::E2BIG);
    }

    // argc, argv[], NULL, envp[], NULL, auxv[]
    sink.write(sp, &(argv.len() as u64).to_le_bytes())?;
    let argv_addr = sp + 8;
    let envp_addr = argv_addr + (argv.len() as u64 + 1) * 8;
    let auxv_addr = envp_addr + (envp.len() as u64 + 1) * 8;

    // Replay the downward string placement to recover the exact addresses.
    let mut walk = align_down(top, 16) - RANDOM_BYTES as u64;
    walk -= execfn.len() as u64 + 1;
    walk -= platform.len() as u64 + 1;
    for (i, s) in argv.iter().enumerate() {
        walk -= s.len() as u64 + 1;
        sink.write(argv_addr + i as u64 * 8, &walk.to_le_bytes())?;
    }
    let nul = 0u64.to_le_bytes();
    sink.write(argv_addr + argv.len() as u64 * 8, &nul)?;
    for (i, s) in envp.iter().enumerate() {
        walk -= s.len() as u64 + 1;
        sink.write(envp_addr + i as u64 * 8, &walk.to_le_bytes())?;
    }
    sink.write(envp_addr + envp.len() as u64 * 8, &nul)?;

    let mut auxbuf = [0u8; MAX_AUXV_PAIRS * AT_PAIR_SIZE];
    let written = av.write_to(&mut auxbuf).map_err(AuxvError::to_errno)?;
    sink.write(auxv_addr, &auxbuf[..written])?;

    Ok(InitialStack {
        sp,
        lowest: sp,
        argc: argv.len() as u64,
        argv: argv_addr,
        envp: envp_addr,
        auxv: auxv_addr,
        random: random_addr,
        execfn: execfn_addr,
        platform: platform_addr,
        auxv_pairs: av.len(),
    })
}
