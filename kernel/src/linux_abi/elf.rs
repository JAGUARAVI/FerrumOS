//! Linux x86_64 ELF validation, independent of the existing FerrumOS
//! `kernel/src/elf.rs` (which intentionally accepts only static `ET_EXEC`
//! images linked inside the 1 TiB FerrumOS user window).
//!
//! The Linux loader has different requirements:
//!
//! * `ET_EXEC` and `ET_DYN` (PIE) are both legal;
//! * `PT_INTERP` (the dynamic loader) is legal;
//! * the image may live at 0x400000, at a randomized high address, or at a
//!   `load_bias` chosen for a PIE;
//! * `p_align`/`p_offset` congruence matters because the loader maps file
//!   ranges with `mmap`, and a misaligned segment cannot be mapped correctly;
//! * `AT_PHDR` must be computable both when a `PT_PHDR` exists and when it
//!   does not.
//!
//! This module validates bytes; it does not allocate or touch page tables.
//! The loader retains responsibility for mapping pages, handling `MAP_FIXED`
//! collisions and deciding the final `load_bias`.

use crate::linux_abi::errno::Errno;

pub const EI_NIDENT: usize = 16;
pub const EI_CLASS: usize = 4;
pub const EI_DATA: usize = 5;
pub const EI_VERSION: usize = 6;
pub const EI_OSABI: usize = 7;
pub const EI_ABIVERSION: usize = 8;

pub const ELFCLASS64: u8 = 2;
pub const ELFDATA2LSB: u8 = 1;
pub const EV_CURRENT: u8 = 1;
pub const ELFOSABI_NONE: u8 = 0;
pub const ELFOSABI_GNU: u8 = 3;

pub const ET_EXEC: u16 = 2;
pub const ET_DYN: u16 = 3;
pub const EM_X86_64: u16 = 62;

pub const PT_NULL: u32 = 0;
pub const PT_LOAD: u32 = 1;
pub const PT_DYNAMIC: u32 = 2;
pub const PT_INTERP: u32 = 3;
pub const PT_NOTE: u32 = 4;
pub const PT_PHDR: u32 = 6;
pub const PT_TLS: u32 = 7;
pub const PT_GNU_EH_FRAME: u32 = 0x6474_e550;
pub const PT_GNU_STACK: u32 = 0x6474_e551;
pub const PT_GNU_RELRO: u32 = 0x6474_e552;
pub const PT_GNU_PROPERTY: u32 = 0x6474_e553;

pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

pub const EHDR_SIZE: usize = 64;
pub const PHDR_SIZE: usize = 56;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElfError {
    TooSmall,
    BadMagic,
    NotElf64,
    NotLittleEndian,
    BadIdentVersion,
    BadOsAbi,
    BadElfType,
    BadMachine,
    BadElfVersion,
    BadElfHeaderSize,
    BadPhentsize,
    BadPhnum,
    PhdrTableOutOfFile,
    BadProgramHeader,
    BadLoadAlignment,
    SegmentOutOfFile,
    BadMemSize,
    AddressOverflow,
    NotCanonical,
    OutsideUserRange,
    ImageTooLarge,
    NoLoadableSegment,
    NoExecutableSegment,
    EntryOutOfRange,
    BadInterp,
    BadPhdr,
    TooManySegments,
    WritableExecutableSegment,
    StackExecutable,
}

impl ElfError {
    pub const fn to_errno(self) -> Errno {
        match self {
            ElfError::TooSmall
            | ElfError::BadMagic
            | ElfError::NotElf64
            | ElfError::NotLittleEndian
            | ElfError::BadIdentVersion
            | ElfError::BadOsAbi
            | ElfError::BadElfType
            | ElfError::BadMachine
            | ElfError::BadElfVersion
            | ElfError::BadElfHeaderSize
            | ElfError::BadPhentsize
            | ElfError::BadPhnum
            | ElfError::PhdrTableOutOfFile
            | ElfError::BadProgramHeader
            | ElfError::BadLoadAlignment
            | ElfError::SegmentOutOfFile
            | ElfError::BadMemSize
            | ElfError::AddressOverflow
            | ElfError::NotCanonical
            | ElfError::OutsideUserRange
            | ElfError::NoLoadableSegment
            | ElfError::NoExecutableSegment
            | ElfError::EntryOutOfRange
            | ElfError::BadInterp
            | ElfError::BadPhdr
            | ElfError::TooManySegments
            | ElfError::WritableExecutableSegment
            | ElfError::StackExecutable => Errno::ENOEXEC,
            ElfError::ImageTooLarge => Errno::ENOMEM,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ElfHeader {
    pub e_type: u16,
    pub e_machine: u16,
    pub e_version: u32,
    pub e_entry: u64,
    pub e_phoff: u64,
    pub e_shoff: u64,
    pub e_flags: u32,
    pub e_ehsize: u16,
    pub e_phentsize: u16,
    pub e_phnum: u16,
    pub e_shentsize: u16,
    pub e_shnum: u16,
    pub e_shstrndx: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct ProgramHeader {
    pub p_type: u32,
    pub p_flags: u32,
    pub p_offset: u64,
    pub p_vaddr: u64,
    pub p_paddr: u64,
    pub p_filesz: u64,
    pub p_memsz: u64,
    pub p_align: u64,
}

impl ProgramHeader {
    #[inline]
    pub const fn is_load(&self) -> bool {
        self.p_type == PT_LOAD
    }

    #[inline]
    pub const fn executable(&self) -> bool {
        self.p_flags & PF_X != 0
    }

    #[inline]
    pub const fn writable(&self) -> bool {
        self.p_flags & PF_W != 0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LoadPolicy {
    pub allow_exec: bool,
    pub allow_dyn: bool,
    pub max_phnum: u16,
    /// Largest accepted `p_align`.  Linux accepts very large alignments, but
    /// allowing 2 GiB alignment in this kernel would let a 32-bit-length
    /// arithmetic bug in the loader exhaust the PMM.
    pub max_align: u64,
    /// Lowest user virtual address a PT_LOAD may occupy.
    pub min_user: u64,
    /// One past the highest user virtual address a PT_LOAD may occupy.
    pub max_user: u64,
    /// Largest total image span (max_end - min_begin).
    pub max_image_size: u64,
    /// Reject a segment with both PF_W and PF_X.
    pub reject_wx: bool,
    /// Reject an explicit executable stack (`PT_GNU_STACK` with PF_X).
    pub reject_exec_stack: bool,
    /// Require no overlapping PT_LOAD *page* ranges.  Off by default: real
    /// linkers sometimes share a boundary page between segments.
    pub reject_overlap: bool,
}

impl LoadPolicy {
    /// A static low-address image such as the task's 0x400000 fixture.  The
    /// window is deliberately the 4..16 MiB hole reserved in the Linux-task
    /// PML4 plan.
    pub const FERRUM_LOW_WINDOW: LoadPolicy = LoadPolicy {
        allow_exec: true,
        allow_dyn: false,
        max_phnum: 32,
        max_align: 2 * 1024 * 1024,
        min_user: 0x0040_0000,
        max_user: 0x0100_0000,
        max_image_size: 12 * 1024 * 1024,
        reject_wx: false,
        reject_exec_stack: false,
        reject_overlap: false,
    };

    /// General Linux user space: static or PIE, anywhere below TASK_SIZE_MAX.
    /// This is the policy a future general loader would use once user VM is
    /// no longer confined to the low window.
    pub const LINUX_USER: LoadPolicy = LoadPolicy {
        allow_exec: true,
        allow_dyn: true,
        max_phnum: 128,
        max_align: 1024 * 1024 * 1024,
        min_user: 0x0001_0000,
        max_user: crate::linux_abi::abi::TASK_SIZE_MAX,
        max_image_size: 4 * 1024 * 1024 * 1024,
        reject_wx: false,
        reject_exec_stack: false,
        reject_overlap: false,
    };
}

#[derive(Clone, Copy, Debug)]
pub struct ElfImage {
    pub e_type: u16,
    pub entry: u64,
    pub phoff: u64,
    pub phentsize: u16,
    pub phnum: u16,
    /// `p_vaddr` of `PT_PHDR`, if present.
    pub phdr_vaddr: Option<u64>,
    /// File offset of `PT_PHDR`, if present.
    pub phdr_offset: Option<u64>,
    /// (file offset, file size) of `PT_INTERP`.
    pub interp: Option<(u64, u64)>,
    pub load_min: u64,
    pub load_max: u64,
    pub load_count: u16,
    pub has_dynamic: bool,
    pub has_gnu_stack: bool,
    pub stack_exec: bool,
    pub has_gnu_relro: bool,
    pub overlapping_loads: bool,
}

impl ElfImage {
    #[inline]
    pub const fn is_pie(&self) -> bool {
        self.e_type == ET_DYN
    }

    /// Span after `p_vaddr` rounding; the loader maps `[load_min, load_max)`.
    #[inline]
    pub const fn image_size(&self) -> u64 {
        self.load_max.saturating_sub(self.load_min)
    }

    /// Compute `AT_PHDR` for a given load bias.
    ///
    /// * If `PT_PHDR` exists, its `p_vaddr + bias` is authoritative.
    /// * Otherwise the program header table is inside a `PT_LOAD`; its
    ///   virtual address follows from that segment's file offset.
    /// * If no segment covers the table, fail rather than invent a pointer.
    pub fn phdr_addr(&self, load_bias: u64) -> Result<u64, ElfError> {
        if let Some(vaddr) = self.phdr_vaddr {
            return vaddr
                .checked_add(load_bias)
                .ok_or(ElfError::AddressOverflow);
        }
        Err(ElfError::BadPhdr)
    }

    /// `PT_INTERP` bytes, including the trailing NUL.  The caller passes the
    /// same file image that was validated.
    pub fn interp_bytes<'a>(&self, file: &'a [u8]) -> Option<&'a [u8]> {
        let (off, len) = self.interp?;
        let start = off as usize;
        let end = start.checked_add(len as usize)?;
        file.get(start..end)
    }

}

#[inline]
fn rd16(b: &[u8], off: usize) -> Option<u16> {
    b.get(off..off + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
fn rd32(b: &[u8], off: usize) -> Option<u32> {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
fn rd64(b: &[u8], off: usize) -> Option<u64> {
    b.get(off..off + 8).map(|s| {
        u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    })
}

/// Parse and validate the 64-byte ELF header.  Magic, class, byte order and
/// version are checked here; type/machine/range policy is checked by
/// `validate`.
pub fn parse_header(file: &[u8]) -> Result<ElfHeader, ElfError> {
    if file.len() < EHDR_SIZE {
        return Err(ElfError::TooSmall);
    }
    if &file[0..4] != b"\x7fELF" {
        return Err(ElfError::BadMagic);
    }
    if file[EI_CLASS] != ELFCLASS64 {
        return Err(ElfError::NotElf64);
    }
    if file[EI_DATA] != ELFDATA2LSB {
        return Err(ElfError::NotLittleEndian);
    }
    if file[EI_VERSION] != EV_CURRENT {
        return Err(ElfError::BadIdentVersion);
    }
    let osabi = file[EI_OSABI];
    if osabi != ELFOSABI_NONE && osabi != ELFOSABI_GNU {
        return Err(ElfError::BadOsAbi);
    }
    let e_type = rd16(file, 16).ok_or(ElfError::TooSmall)?;
    let e_machine = rd16(file, 18).ok_or(ElfError::TooSmall)?;
    let e_version = rd32(file, 20).ok_or(ElfError::TooSmall)?;
    let e_entry = rd64(file, 24).ok_or(ElfError::TooSmall)?;
    let e_phoff = rd64(file, 32).ok_or(ElfError::TooSmall)?;
    let e_shoff = rd64(file, 40).ok_or(ElfError::TooSmall)?;
    let e_flags = rd32(file, 48).ok_or(ElfError::TooSmall)?;
    let e_ehsize = rd16(file, 52).ok_or(ElfError::TooSmall)?;
    let e_phentsize = rd16(file, 54).ok_or(ElfError::TooSmall)?;
    let e_phnum = rd16(file, 56).ok_or(ElfError::TooSmall)?;
    let e_shentsize = rd16(file, 58).ok_or(ElfError::TooSmall)?;
    let e_shnum = rd16(file, 60).ok_or(ElfError::TooSmall)?;
    let e_shstrndx = rd16(file, 62).ok_or(ElfError::TooSmall)?;
    Ok(ElfHeader {
        e_type,
        e_machine,
        e_version,
        e_entry,
        e_phoff,
        e_shoff,
        e_flags,
        e_ehsize,
        e_phentsize,
        e_phnum,
        e_shentsize,
        e_shnum,
        e_shstrndx,
    })
}

/// Parse program header `index`.
pub fn program_header(
    file: &[u8],
    header: &ElfHeader,
    index: u16,
) -> Result<ProgramHeader, ElfError> {
    if index >= header.e_phnum {
        return Err(ElfError::BadPhnum);
    }
    if header.e_phentsize as usize != PHDR_SIZE {
        return Err(ElfError::BadPhentsize);
    }
    let off = header
        .e_phoff
        .checked_add(index as u64 * PHDR_SIZE as u64)
        .ok_or(ElfError::AddressOverflow)? as usize;
    if off.checked_add(PHDR_SIZE).map_or(true, |end| end > file.len()) {
        return Err(ElfError::PhdrTableOutOfFile);
    }
    let p_type = rd32(file, off).ok_or(ElfError::BadProgramHeader)?;
    let p_flags = rd32(file, off + 4).ok_or(ElfError::BadProgramHeader)?;
    let p_offset = rd64(file, off + 8).ok_or(ElfError::BadProgramHeader)?;
    let p_vaddr = rd64(file, off + 16).ok_or(ElfError::BadProgramHeader)?;
    let p_paddr = rd64(file, off + 24).ok_or(ElfError::BadProgramHeader)?;
    let p_filesz = rd64(file, off + 32).ok_or(ElfError::BadProgramHeader)?;
    let p_memsz = rd64(file, off + 40).ok_or(ElfError::BadProgramHeader)?;
    let p_align = rd64(file, off + 48).ok_or(ElfError::BadProgramHeader)?;
    Ok(ProgramHeader {
        p_type,
        p_flags,
        p_offset,
        p_vaddr,
        p_paddr,
        p_filesz,
        p_memsz,
        p_align,
    })
}

#[inline]
fn is_power_of_two(v: u64) -> bool {
    v != 0 && (v & (v - 1)) == 0
}

#[inline]
fn canonical(addr: u64) -> bool {
    let sign = (addr >> 47) & 1;
    let high = addr >> 48;
    (sign == 0 && high == 0) || (sign == 1 && high == 0xffff)
}

/// Validate an ELF image for a given policy and return the loader metadata.
pub fn validate(file: &[u8], policy: &LoadPolicy) -> Result<ElfImage, ElfError> {
    let h = parse_header(file)?;
    if h.e_type != ET_EXEC && h.e_type != ET_DYN {
        return Err(ElfError::BadElfType);
    }
    if h.e_type == ET_EXEC && !policy.allow_exec {
        return Err(ElfError::BadElfType);
    }
    if h.e_type == ET_DYN && !policy.allow_dyn {
        return Err(ElfError::BadElfType);
    }
    if h.e_machine != EM_X86_64 {
        return Err(ElfError::BadMachine);
    }
    if h.e_version != EV_CURRENT as u32 {
        return Err(ElfError::BadElfVersion);
    }
    if h.e_ehsize as usize != EHDR_SIZE {
        return Err(ElfError::BadElfHeaderSize);
    }
    if h.e_phentsize as usize != PHDR_SIZE {
        return Err(ElfError::BadPhentsize);
    }
    if h.e_phnum == 0 || h.e_phnum > policy.max_phnum {
        // `e_phnum == 0xffff` means PN_XNUM; the section header carries the
        // real count.  A Linux loader may support it; FerrumOS does not need
        // it yet, and rejecting it is safer than reading a section table.
        return Err(ElfError::BadPhnum);
    }
    let table_size = (h.e_phnum as u64)
        .checked_mul(PHDR_SIZE as u64)
        .ok_or(ElfError::AddressOverflow)?;
    let table_end = h
        .e_phoff
        .checked_add(table_size)
        .ok_or(ElfError::AddressOverflow)?;
    if table_end > file.len() as u64 {
        return Err(ElfError::PhdrTableOutOfFile);
    }

    let mut load_min = u64::MAX;
    let mut load_max = 0u64;
    let mut load_count = 0u16;
    let mut phdr_vaddr = None;
    let mut phdr_offset = None;
    let mut interp = None;
    let mut has_dynamic = false;
    let mut has_gnu_stack = false;
    let mut stack_exec = false;
    let mut has_gnu_relro = false;
    let mut exec_entry_ok = false;
    let mut any_exec_segment = false;
    // `LINUX_USER` allows 128 program headers; keep one range per PT_LOAD.
    let mut ranges: [(u64, u64); 128] = [(0, 0); 128];
    let mut n_ranges = 0usize;

    for i in 0..h.e_phnum {
        let ph = program_header(file, &h, i)?;
        match ph.p_type {
            PT_LOAD => {
                if ph.p_memsz == 0 {
                    continue;
                }
                if ph.p_filesz > ph.p_memsz {
                    return Err(ElfError::BadMemSize);
                }
                let file_end = ph
                    .p_offset
                    .checked_add(ph.p_filesz)
                    .ok_or(ElfError::AddressOverflow)?;
                if file_end > file.len() as u64 {
                    return Err(ElfError::SegmentOutOfFile);
                }
                let vaddr_end = ph
                    .p_vaddr
                    .checked_add(ph.p_memsz)
                    .ok_or(ElfError::AddressOverflow)?;
                if !canonical(ph.p_vaddr) || !canonical(vaddr_end.wrapping_sub(1)) {
                    return Err(ElfError::NotCanonical);
                }
                if ph.p_align != 0 && ph.p_align != 1 {
                    if !is_power_of_two(ph.p_align) || ph.p_align > policy.max_align {
                        return Err(ElfError::BadLoadAlignment);
                    }
                    // mmap requires p_vaddr ≡ p_offset (mod p_align).
                    if (ph.p_vaddr % ph.p_align) != (ph.p_offset % ph.p_align) {
                        return Err(ElfError::BadLoadAlignment);
                    }
                }
                if policy.reject_wx && ph.executable() && ph.writable() {
                    return Err(ElfError::WritableExecutableSegment);
                }
                if ph.executable() {
                    any_exec_segment = true;
                    if h.e_entry >= ph.p_vaddr && h.e_entry < vaddr_end {
                        exec_entry_ok = true;
                    }
                }
                if h.e_type == ET_EXEC {
                    let page_start = ph.p_vaddr & !0xfff;
                    let page_end = (vaddr_end + 0xfff) & !0xfff;
                    if page_start < policy.min_user || page_end > policy.max_user {
                        return Err(ElfError::OutsideUserRange);
                    }
                } else {
                    // PIE: p_vaddr is an offset from the chosen load bias.
                    if vaddr_end > policy.max_user.saturating_sub(policy.min_user) {
                        return Err(ElfError::OutsideUserRange);
                    }
                }
                load_min = load_min.min(ph.p_vaddr);
                load_max = load_max.max(vaddr_end);
                load_count += 1;
                if n_ranges < ranges.len() {
                    ranges[n_ranges] = (ph.p_vaddr, vaddr_end);
                    n_ranges += 1;
                }
            }
            PT_PHDR => {
                phdr_vaddr = Some(ph.p_vaddr);
                phdr_offset = Some(ph.p_offset);
            }
            PT_INTERP => {
                if ph.p_filesz < 2 || ph.p_filesz > 4096 {
                    return Err(ElfError::BadInterp);
                }
                let end = ph
                    .p_offset
                    .checked_add(ph.p_filesz)
                    .ok_or(ElfError::AddressOverflow)?;
                if end > file.len() as u64 {
                    return Err(ElfError::BadInterp);
                }
                let bytes = &file[ph.p_offset as usize..end as usize];
                if bytes[bytes.len() - 1] != 0 || bytes[..bytes.len() - 1].contains(&0) {
                    return Err(ElfError::BadInterp);
                }
                if bytes[0] != b'/' {
                    return Err(ElfError::BadInterp);
                }
                interp = Some((ph.p_offset, ph.p_filesz));
            }
            PT_DYNAMIC => has_dynamic = true,
            PT_GNU_STACK => {
                has_gnu_stack = true;
                stack_exec = ph.executable();
            }
            PT_GNU_RELRO => has_gnu_relro = true,
            _ => {}
        }
    }

    if load_count == 0 || load_min == u64::MAX {
        return Err(ElfError::NoLoadableSegment);
    }
    if !any_exec_segment {
        return Err(ElfError::NoExecutableSegment);
    }
    let span = load_max - load_min;
    if span > policy.max_image_size {
        return Err(ElfError::ImageTooLarge);
    }
    if h.e_type == ET_EXEC {
        if h.e_entry < load_min || h.e_entry >= load_max || !exec_entry_ok {
            return Err(ElfError::EntryOutOfRange);
        }
    } else {
        // For ET_DYN the entry is an offset from the load bias; require it to
        // be inside an executable PT_LOAD relative to p_vaddr.
        if !exec_entry_ok && h.e_entry != 0 {
            return Err(ElfError::EntryOutOfRange);
        }
    }
    if policy.reject_exec_stack && has_gnu_stack && stack_exec {
        return Err(ElfError::StackExecutable);
    }

    // Detect overlapping byte ranges.  This is informational by default;
    // `reject_overlap` turns it into an error for hardened configurations.
    let mut overlapping = false;
    for i in 0..n_ranges {
        for j in (i + 1)..n_ranges {
            let (a0, a1) = ranges[i];
            let (b0, b1) = ranges[j];
            if a0 < b1 && b0 < a1 {
                overlapping = true;
            }
        }
    }
    if overlapping && policy.reject_overlap {
        return Err(ElfError::BadProgramHeader);
    }

    // If there is no PT_PHDR, derive AT_PHDR from the segment that contains
    // the program header table.  This is the case for a plain `ld`-linked
    // static executable.
    if phdr_vaddr.is_none() {
        for i in 0..h.e_phnum {
            let ph = program_header(file, &h, i)?;
            if ph.p_type != PT_LOAD || ph.p_filesz == 0 {
                continue;
            }
            let file_end = ph
                .p_offset
                .checked_add(ph.p_filesz)
                .ok_or(ElfError::AddressOverflow)?;
            if h.e_phoff >= ph.p_offset && h.e_phoff < file_end {
                phdr_vaddr = Some(
                    ph.p_vaddr
                        .checked_add(h.e_phoff - ph.p_offset)
                        .ok_or(ElfError::AddressOverflow)?,
                );
                phdr_offset = Some(h.e_phoff);
                break;
            }
        }
    }

    // AT_PHDR must point into a loaded segment.  A binary that maps its
    // headers outside every PT_LOAD can still run if it never reads the auxv,
    // but glibc will dereference AT_PHDR and crash; reject it here.
    let phdr_va = phdr_vaddr.ok_or(ElfError::BadPhdr)?;
    let phdr_covered = ranges[..n_ranges]
        .iter()
        .any(|&(lo, hi)| phdr_va >= lo && phdr_va < hi);
    if !phdr_covered {
        return Err(ElfError::BadPhdr);
    }

    Ok(ElfImage {
        e_type: h.e_type,
        entry: h.e_entry,
        phoff: h.e_phoff,
        phentsize: h.e_phentsize,
        phnum: h.e_phnum,
        phdr_vaddr,
        phdr_offset,
        interp,
        load_min,
        load_max,
        load_count,
        has_dynamic,
        has_gnu_stack,
        stack_exec,
        has_gnu_relro,
        overlapping_loads: overlapping,
    })
}

/// A compact description of one `PT_LOAD` for the mapper.  The kernel loader
/// iterates program headers itself; this helper exists for host-side tests and
/// for a future `map_image` implementation.
#[derive(Clone, Copy, Debug)]
pub struct LoadSegment {
    pub file_offset: u64,
    pub vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub flags: u32,
    pub align: u64,
}

pub fn load_segments(
    file: &[u8],
    policy: &LoadPolicy,
    out: &mut [LoadSegment],
) -> Result<(ElfImage, usize), ElfError> {
    let image = validate(file, policy)?;
    let h = parse_header(file)?;
    let mut n = 0usize;
    for i in 0..h.e_phnum {
        let ph = program_header(file, &h, i)?;
        if ph.p_type == PT_LOAD && ph.p_memsz != 0 {
            if n >= out.len() {
                return Err(ElfError::TooManySegments);
            }
            out[n] = LoadSegment {
                file_offset: ph.p_offset,
                vaddr: ph.p_vaddr,
                filesz: ph.p_filesz,
                memsz: ph.p_memsz,
                flags: ph.p_flags,
                align: ph.p_align,
            };
            n += 1;
        }
    }
    Ok((image, n))
}
