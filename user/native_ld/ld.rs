// ld-ferrum: FerrumOS native dynamic loader.
//
// This is a plain static native program (ET_EXEC at USER_BASE + 4 MiB, only
// the native ABI, no Linux table, no libc).  The kernel maps it as the
// PT_INTERP of a dynamic native executable, maps the executable itself at
// USER_DYN_BASE, builds the initial stack and writes a `NativeStartup`
// handoff record at STARTUP_BASE.  This loader then:
//
//   1. reads the handoff record (no parsing of the stack);
//   2. walks the executable's PT_DYNAMIC / DT_NEEDED and maps each native
//      shared object with SYS_OPEN + SYS_MMAP_FD (text MAP_SHARED through the
//      page cache, data MAP_PRIVATE) at the mmap arena;
//   3. applies R_X86_64_RELATIVE, R_X86_64_64, R_X86_64_GLOB_DAT and
//      R_X86_64_JUMP_SLOT relocations (eager by default, JUMP_SLOT lazy when
//      the executable's argv[1] is "lazy");
//   4. jumps to the executable's entry with RDI=argc, RSI=argv and the
//      original RSP.
//
// The loader is never linked into an executable; it is a normal /bin program
// that the kernel only runs as an interpreter.  Restriction for this
// milestone: shared objects must be linked with a SysV DT_HASH and no TLS
// (the kernel owns the executable's static TLS block).
#![no_std]
#![no_main]

include!("../userlib.rs");

// ---------------------------------------------------------------------------
// Kernel handoff layout (mirrors kernel/src/user.rs::NativeStartup)
// ---------------------------------------------------------------------------

const STARTUP_BASE: usize = 0x0000_0100_03FF_E000; // USER_BASE + 64 MiB - 8 KiB
const USER_INTERP_BASE: u64 = 0x0000_0100_0040_0000; // USER_BASE + 4 MiB
const AT_BASE: u64 = 7;
const START_MAGIC: u64 = u64::from_le_bytes(*b"FERRUMDL");
const START_VERSION: u64 = 1;

#[repr(C)]
struct Startup {
    magic: u64,
    version: u64,
    flags: u64,
    load_tsc: u64,
    tsc_hz: u64,
    main_bias: u64,
    main_base: u64,
    main_end: u64,
    main_entry: u64,
    main_phdr: u64,
    main_phnum: u64,
    main_phentsize: u64,
    main_dynamic: u64,
    main_argc: u64,
    main_argv: u64,
    main_rsp: u64,
    main_brk: u64,
    interp_base: u64,
    interp_entry: u64,
    stack_top: u64,
    stack_size: u64,
    vdso: u64,
    tls_tp: u64,
    tls_size: u64,
    _reserved: [u64; 4],
}

const _: () = assert!(core::mem::size_of::<Startup>() == 224);

// ---------------------------------------------------------------------------
// Constants shared with the kernel and with the native ELF producer
// ---------------------------------------------------------------------------

const USER_MMAP_BASE: u64 = 0x0000_0100_01FF_F000; // 32 MiB
const USER_MMAP_LIMIT: u64 = 0x0000_0100_03FF_E000; // startup page
const PAGE: u64 = 4096;

const MAX_OBJS: usize = 32;
const MAX_NEEDED: usize = 24;
const MAX_LOAD: usize = 8;
const MAX_RELOCS: usize = 65_536;

const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;
const DT_PLTRELSZ: u64 = 2;
const DT_PLTGOT: u64 = 3;
const DT_HASH: u64 = 4;
const DT_STRTAB: u64 = 5;
const DT_SYMTAB: u64 = 6;
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
const DT_RELAENT: u64 = 9;
const DT_STRSZ: u64 = 10;
const DT_SYMENT: u64 = 11;
const DT_SONAME: u64 = 14;
const DT_REL: u64 = 17;
const DT_RELSZ: u64 = 18;
const DT_PLTREL: u64 = 20;
const DT_JMPREL: u64 = 23;
const DT_TEXTREL: u64 = 22;

const R_X86_64_NONE: u32 = 0;
const R_X86_64_64: u32 = 1;
const R_X86_64_GLOB_DAT: u32 = 6;
const R_X86_64_JUMP_SLOT: u32 = 7;
const R_X86_64_RELATIVE: u32 = 8;
const R_X86_64_DTPMOD64: u32 = 16;
const R_X86_64_DTPOFF64: u32 = 17;
const R_X86_64_TPOFF64: u32 = 18;
const R_X86_64_TLSDESC: u32 = 36;

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_TLS: u32 = 7;
const PF_X: u32 = 1;
const PF_W: u32 = 2;

// user/userlib.rs exposes PROT_WRITE=1, PROT_EXEC=2 for SYS_MMAP and the
// MAP_SHARED/MAP_PRIVATE values for SYS_MMAP_FD.
const PROT_W: u32 = PROT_WRITE;
const PROT_X: u32 = PROT_EXEC;

// ---------------------------------------------------------------------------
// Serial output / failure
// ---------------------------------------------------------------------------

fn fail(step: &[u8], code: i64) -> ! {
    write_all(2, b"NATIVEDYN-FAIL ");
    write_all(2, step);
    write_all(2, b" code=");
    eprintln!("{}", Dec(code));
    exit(127)
}

fn fail_step(step: &[u8]) -> ! {
    fail(step, 0)
}

/// Walk the entry stack's auxv.  The loader only needs AT_BASE: the kernel
/// sets it to the interpreter base for a dynamic executable and to 0 for a
/// normal static run, so `/bin/ld-ferrum` can refuse a direct invocation
/// instead of faulting on the unmapped handoff page.
unsafe fn auxv_find(argc: usize, argv: *const *const u8, tag: u64) -> Option<u64> {
    let envp = argv.add(argc + 1);
    let mut p = envp;
    let mut n = 0usize;
    while n < 64 {
        if core::ptr::read_volatile(p).is_null() {
            break;
        }
        p = p.add(1);
        n += 1;
    }
    if n == 64 || !core::ptr::read_volatile(p).is_null() {
        return None;
    }
    let a = p.add(1) as *const u64;
    for i in 0..32 {
        let t = core::ptr::read_volatile(a.add(i * 2));
        if t == 0 {
            return None;
        }
        if t == tag {
            return Some(core::ptr::read_volatile(a.add(i * 2 + 1)));
        }
    }
    None
}

#[inline(always)]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        asm!("rdtsc", out("eax") lo, out("edx") hi, options(nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

#[inline(always)]
unsafe fn rd_u16(p: usize) -> u16 {
    core::ptr::read_unaligned(p as *const u16)
}
#[inline(always)]
unsafe fn rd_u32(p: usize) -> u32 {
    core::ptr::read_unaligned(p as *const u32)
}
#[inline(always)]
unsafe fn rd_u64(p: usize) -> u64 {
    core::ptr::read_unaligned(p as *const u64)
}
#[inline(always)]
unsafe fn wr_u64(p: usize, v: u64) {
    core::ptr::write_unaligned(p as *mut u64, v)
}

// ---------------------------------------------------------------------------
// Loaded object record
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Obj {
    used: bool,
    is_main: bool,
    name: [u8; 32],
    name_len: usize,
    /// Absolute address of the lowest mapped page.
    base: u64,
    /// base - (lowest link-time page address).
    bias: u64,
    min: u64,
    max: u64,
    dynamic: u64,
    symtab: u64,
    strtab: u64,
    strsz: u64,
    syment: u64,
    nsyms: u64,
    hash: u64,
    nbucket: u64,
    nchain: u64,
    rela: u64,
    relasz: u64,
    relaent: u64,
    jmprel: u64,
    pltrelsz: u64,
    pltgot: u64,
    soname_off: u64,
    needed: [u64; MAX_NEEDED],
    nneeded: usize,
    /// Mapped writable ranges (absolute), for relocation target checks.
    wrange: [(u64, u64); 4],
    nw: usize,
}

impl Obj {
    const ZERO: Obj = Obj {
        used: false,
        is_main: false,
        name: [0; 32],
        name_len: 0,
        base: 0,
        bias: 0,
        min: 0,
        max: 0,
        dynamic: 0,
        symtab: 0,
        strtab: 0,
        strsz: 0,
        syment: 24,
        nsyms: 0,
        hash: 0,
        nbucket: 0,
        nchain: 0,
        rela: 0,
        relasz: 0,
        relaent: 24,
        jmprel: 0,
        pltrelsz: 0,
        pltgot: 0,
        soname_off: 0,
        needed: [0; MAX_NEEDED],
        nneeded: 0,
        wrange: [(0, 0); 4],
        nw: 0,
    };
}

static mut OBJS: [Obj; MAX_OBJS] = [Obj::ZERO; MAX_OBJS];
static mut NOBJ: usize = 0;
static mut CURSOR: u64 = USER_MMAP_BASE;
static mut STAT_FILE_MAPS: u32 = 0;
static mut STAT_MAP_BYTES: u64 = 0;

fn obj_mut(i: usize) -> &'static mut Obj {
    unsafe { &mut OBJS[i] }
}
fn obj_ref(i: usize) -> &'static Obj {
    unsafe { &OBJS[i] }
}
fn nobj() -> usize {
    unsafe { NOBJ }
}

fn set_name(o: &mut Obj, s: &[u8]) {
    let n = s.len().min(o.name.len() - 1);
    o.name = [0; 32];
    o.name[..n].copy_from_slice(&s[..n]);
    o.name_len = n;
}

fn name_is(o: &Obj, s: &[u8]) -> bool {
    o.name_len == s.len() && &o.name[..o.name_len] == s
}

fn in_obj(o: &Obj, va: u64, len: u64) -> bool {
    va >= o.min && va.checked_add(len).map_or(false, |e| e <= o.max)
}

fn writable_contains(o: &Obj, va: u64) -> bool {
    let mut i = 0;
    while i < o.nw {
        let (s, e) = o.wrange[i];
        if va >= s && va + 8 <= e {
            return true;
        }
        i += 1;
    }
    false
}

fn add_writable(o: &mut Obj, s: u64, e: u64) {
    if o.nw < o.wrange.len() {
        o.wrange[o.nw] = (s, e);
        o.nw += 1;
    }
}

// ---------------------------------------------------------------------------
// String tables and SysV hash
// ---------------------------------------------------------------------------

fn cstr_eq(o: &Obj, off: u64, want: &[u8]) -> bool {
    if off >= o.strsz {
        return false;
    }
    let p = (o.strtab + off) as usize;
    let max = (o.strsz - off) as usize;
    if max <= want.len() {
        return false;
    }
    let mut i = 0;
    while i < want.len() {
        if unsafe { *(p as *const u8).add(i) } != want[i] {
            return false;
        }
        i += 1;
    }
    unsafe { *(p as *const u8).add(want.len()) == 0 }
}

fn cstr_bytes(o: &Obj, off: u64, out: &mut [u8]) -> Option<usize> {
    if off >= o.strsz {
        return None;
    }
    let p = (o.strtab + off) as *const u8;
    let max = (o.strsz - off) as usize;
    let mut n = 0usize;
    while n < max && n < out.len() {
        let b = unsafe { *p.add(n) };
        if b == 0 {
            return Some(n);
        }
        out[n] = b;
        n += 1;
    }
    None
}

fn elf_hash(name: &[u8]) -> u32 {
    let mut h = 0u32;
    for &b in name {
        h = (h << 4).wrapping_add(b as u32);
        let g = h & 0xf000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

/// One dynamic symbol (only the fields the loader needs).
struct Symbol {
    name_off: u32,
    info: u8,
    shndx: u16,
    value: u64,
}

fn symbol_at(o: &Obj, idx: u64) -> Option<Symbol> {
    if idx >= o.nsyms {
        return None;
    }
    let p = o.symtab + idx * o.syment;
    if !in_obj(o, p, 24) {
        return None;
    }
    unsafe {
        Some(Symbol {
            name_off: rd_u32(p as usize),
            info: *(p as *const u8).add(4),
            shndx: rd_u16(p as usize + 6),
            value: rd_u64(p as usize + 8),
        })
    }
}

/// Search one object's exported symbols through its SysV hash table.
fn obj_lookup(o: &Obj, name: &[u8]) -> Option<u64> {
    if o.hash == 0 || o.nbucket == 0 || o.nchain == 0 {
        return None;
    }
    let h = elf_hash(name) % o.nbucket as u32;
    let bucket = unsafe { rd_u32((o.hash + 8 + (h as u64) * 4) as usize) } as u64;
    let chain_base = o.hash + 8 + o.nbucket * 4;
    let mut idx = bucket;
    let mut guard = 0u64;
    while idx != 0 && idx < o.nchain && guard < o.nchain {
        if let Some(sym) = symbol_at(o, idx) {
            let bind = sym.info >> 4;
            let ty = sym.info & 0xf;
            let exported = (bind == 1 || bind == 2 || bind == 10)
                && sym.shndx != 0
                && (ty == 0 || ty == 1 || ty == 2 || ty == 10);
            if exported && cstr_eq(o, sym.name_off as u64, name) {
                return Some(o.bias + sym.value);
            }
        }
        idx = unsafe { rd_u32((chain_base + idx * 4) as usize) } as u64;
        guard += 1;
    }
    None
}

fn global_lookup(name: &[u8]) -> Option<u64> {
    let n = nobj();
    let mut i = 0;
    while i < n {
        if let Some(v) = obj_lookup(obj_ref(i), name) {
            return Some(v);
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// Relocations
// ---------------------------------------------------------------------------


fn reloc_target(o: &Obj, symidx: u64, _type: u32) -> Result<u64, i64> {
    if symidx == 0 {
        return Err(1);
    }
    let s = symbol_at(o, symidx).ok_or(2)?;
    let bind = s.info >> 4;
    if s.shndx == 0 {
        let mut name = [0u8; 96];
        let n = cstr_bytes(o, s.name_off as u64, &mut name).ok_or(3)?;
        match global_lookup(&name[..n]) {
            Some(v) => Ok(v),
            None if bind == 2 => Ok(0), // weak undefined -> 0
            None => {
                write_all(2, b"NATIVEDYN-LD unresolved ");
                write_all(2, &name[..n]);
                write_all(2, b" in ");
                write_all(2, &o.name[..o.name_len]);
                write_all(2, b"\n");
                Err(4)
            }
        }
    } else if bind == 0 {
        // Local symbol: its value is relative to this object's load bias.
        Ok(o.bias + s.value)
    } else {
        let mut name = [0u8; 96];
        if let Some(n) = cstr_bytes(o, s.name_off as u64, &mut name) {
            if let Some(v) = global_lookup(&name[..n]) {
                return Ok(v);
            }
        }
        Ok(o.bias + s.value)
    }
}

fn apply_one(o: &mut Obj, r_offset: u64, r_info: u64, r_addend: i64) -> Result<(), i64> {
    let ty = r_info as u32;
    let symidx = r_info >> 32;
    match ty {
        R_X86_64_NONE => Ok(()),
        R_X86_64_RELATIVE => {
            let target = o.bias.wrapping_add(r_offset);
            if !in_obj(o, target, 8) || !writable_contains(o, target) {
                return Err(10);
            }
            let value = (o.bias as i64).wrapping_add(r_addend) as u64;
            unsafe { wr_u64(target as usize, value) };
            Ok(())
        }
        R_X86_64_GLOB_DAT | R_X86_64_JUMP_SLOT => {
            let addr = reloc_target(o, symidx, ty)?;
            let target = o.bias.wrapping_add(r_offset);
            if !in_obj(o, target, 8) || !writable_contains(o, target) {
                return Err(11);
            }
            unsafe { wr_u64(target as usize, addr) };
            Ok(())
        }
        R_X86_64_64 => {
            let addr = reloc_target(o, symidx, ty)?;
            let target = o.bias.wrapping_add(r_offset);
            if !in_obj(o, target, 8) || !writable_contains(o, target) {
                return Err(12);
            }
            let value = addr.wrapping_add(r_addend as u64);
            unsafe { wr_u64(target as usize, value) };
            Ok(())
        }
        R_X86_64_DTPMOD64 | R_X86_64_DTPOFF64 | R_X86_64_TPOFF64 | R_X86_64_TLSDESC => {
            Err(13)
        }
        _ => Err(14),
    }
}

fn in_plt_range(o: &Obj, off: u64) -> bool {
    o.jmprel != 0 && off >= (o.jmprel - o.bias) && off < (o.jmprel - o.bias) + o.pltrelsz
}

fn apply_rela_table(o: &mut Obj, addr: u64, size: u64, skip_plt: bool) -> Result<u32, i64> {
    if size == 0 {
        return Ok(0);
    }
    if o.relaent != 24 || size % 24 != 0 || (size / 24) as usize > MAX_RELOCS {
        return Err(20);
    }
    if addr == 0 || !in_obj(o, addr, size) {
        return Err(21);
    }
    let count = size / 24;
    let mut n = 0u32;
    let mut i = 0u64;
    while i < count {
        let e = (addr + i * 24) as usize;
        let r_offset = unsafe { rd_u64(e) };
        let r_info = unsafe { rd_u64(e + 8) };
        let r_addend = unsafe { rd_u64(e + 16) } as i64;
        if !(skip_plt && in_plt_range(o, r_offset)) {
            // Lazy JUMP_SLOT entries live in DT_JMPREL and are skipped here.
            apply_one(o, r_offset, r_info, r_addend)?;
            n += 1;
        }
        i += 1;
    }
    Ok(n)
}

// The lazy resolver needs the objects to stay at a stable address; they are
// the static OBJS array.  The PLT0 stub pushes GOT[1] (our Obj pointer) and
// PLT[n] pushes the .rela.plt index, so this is the classic two-word frame.

core::arch::global_asm!(
    r#"
.intel_syntax noprefix
.section .text, "ax"
.global native_lazy_resolver
.type native_lazy_resolver, @function
native_lazy_resolver:
    /* rsp -> [Obj*][reloc_index][return address] */
    mov r10, [rsp]
    mov r11, [rsp + 8]
    sub rsp, 200
    mov [rsp + 0], rdi
    mov [rsp + 8], rsi
    mov [rsp + 16], rdx
    mov [rsp + 24], rcx
    mov [rsp + 32], r8
    mov [rsp + 40], r9
    mov [rsp + 48], rax
    movdqu [rsp + 64], xmm0
    movdqu [rsp + 80], xmm1
    movdqu [rsp + 96], xmm2
    movdqu [rsp + 112], xmm3
    movdqu [rsp + 128], xmm4
    movdqu [rsp + 144], xmm5
    movdqu [rsp + 160], xmm6
    movdqu [rsp + 176], xmm7
    mov rdi, r10
    mov rsi, r11
    call native_lazy_resolve_rust
    mov r11, rax
    mov rdi, [rsp + 0]
    mov rsi, [rsp + 8]
    mov rdx, [rsp + 16]
    mov rcx, [rsp + 24]
    mov r8,  [rsp + 32]
    mov r9,  [rsp + 40]
    mov rax, [rsp + 48]
    movdqu xmm0, [rsp + 64]
    movdqu xmm1, [rsp + 80]
    movdqu xmm2, [rsp + 96]
    movdqu xmm3, [rsp + 112]
    movdqu xmm4, [rsp + 128]
    movdqu xmm5, [rsp + 144]
    movdqu xmm6, [rsp + 160]
    movdqu xmm7, [rsp + 176]
    add rsp, 200
    add rsp, 16
    jmp r11
.size native_lazy_resolver, . - native_lazy_resolver
.att_syntax prefix
"#
);

extern "C" {
    fn native_lazy_resolver();
}

/// Resolve one lazy JUMP_SLOT: `obj` is the PLT's GOT[1] and `idx` is the
/// .rela.plt entry index pushed by the PLT stub.  Patch the slot and return
/// the target so the assembly trampoline can tail-jump to it.
#[no_mangle]
unsafe extern "C" fn native_lazy_resolve_rust(obj: *mut Obj, idx: u64) -> u64 {
    let o = &mut *obj;
    if o.jmprel == 0 || (idx + 1) * 24 > o.pltrelsz || !in_obj(o, o.jmprel, o.pltrelsz) {
        fail_step(b"LAZY-RANGE");
    }
    let e = (o.jmprel + idx * 24) as usize;
    let r_offset = rd_u64(e);
    let r_info = rd_u64(e + 8);
    let r_addend = rd_u64(e + 16) as i64;
    if (r_info as u32) != R_X86_64_JUMP_SLOT {
        fail_step(b"LAZY-TYPE");
    }
    if (apply_one(o, r_offset, r_info, r_addend)).is_err() {
        fail_step(b"LAZY-RESOLVE");
    }
    let target = o.bias + r_offset;
    rd_u64(target as usize)
}

fn setup_lazy(o: &mut Obj) -> Result<(), i64> {
    if o.jmprel == 0 || o.pltrelsz == 0 {
        return Ok(());
    }
    if o.pltgot == 0 || !in_obj(o, o.pltgot, 24) || !writable_contains(o, o.pltgot + 8) {
        return Err(30);
    }
    let resolver = native_lazy_resolver as *const () as u64;
    let pltgot = o.pltgot;
    let self_ptr = o as *mut Obj as u64;
    unsafe {
        wr_u64((pltgot + 8) as usize, self_ptr);
        wr_u64((pltgot + 16) as usize, resolver);
    }
    // A lazy GOT slot starts with the link-time address of its PLT fallback
    // (`push index; jmp PLT0`).  That address has no load bias, and there is
    // deliberately no R_X86_64_RELATIVE for it (the slot will be overwritten
    // by the resolver).  Add the bias here, exactly once.
    let count = o.pltrelsz / 24;
    let mut i = 0u64;
    while i < count {
        let e = (o.jmprel + i * 24) as usize;
        let r_offset = unsafe { rd_u64(e) };
        let r_info = unsafe { rd_u64(e + 8) };
        if (r_info as u32) == R_X86_64_JUMP_SLOT {
            let slot = o.bias + r_offset;
            if !in_obj(o, slot, 8) || !writable_contains(o, slot) {
                return Err(31);
            }
            let v = unsafe { rd_u64(slot as usize) };
            if v < o.bias {
                unsafe { wr_u64(slot as usize, v.wrapping_add(o.bias)) };
            }
        }
        i += 1;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// File mapping
// ---------------------------------------------------------------------------

fn pad_to(want: u64) -> Result<(), i64> {
    let cursor = unsafe { CURSOR };
    if want < cursor {
        return Err(40);
    }
    if want == cursor {
        return Ok(());
    }
    let len = want - cursor;
    if len > 32 * 1024 * 1024 || want > USER_MMAP_LIMIT {
        return Err(41);
    }
    let r = unsafe { syscall2(SYS_MMAP, len as usize, 0) };
    if r != cursor as isize {
        return Err(42);
    }
    unsafe { CURSOR = want };
    Ok(())
}

fn map_range_fd(fd: usize, want: u64, len: u64, prot: u32, flags: u32, off: u64) -> Result<u64, i64> {
    pad_to(want)?;
    if len == 0 || want + len > USER_MMAP_LIMIT {
        return Err(43);
    }
    let r = mmap_fd(fd, len as usize, prot, flags, off);
    if r != want as isize {
        return Err(44);
    }
    unsafe {
        CURSOR = want + len;
        STAT_FILE_MAPS += 1;
        STAT_MAP_BYTES += len;
    }
    Ok(want)
}

#[derive(Clone, Copy)]
struct LibSeg {
    off: u64,
    va: u64,
    filesz: u64,
    memsz: u64,
    flags: u32,
}

struct LibHeader {
    segs: [LibSeg; MAX_LOAD],
    nsegs: usize,
    dynamic: u64,
    has_tls: bool,
}

/// Read up to `buf.len()` bytes; a shared object may be smaller than one
/// page, so a short read is success as long as the header/phdrs fit.
fn read_some(fd: usize, buf: &mut [u8]) -> usize {
    let mut got = 0usize;
    while got < buf.len() {
        let n = read(fd, &mut buf[got..]);
        if n <= 0 {
            break;
        }
        got += n as usize;
    }
    got
}

fn parse_lib_header(buf: &[u8], file_size: u64) -> Result<LibHeader, i64> {
    if buf.len() < 64 || &buf[0..4] != b"\x7fELF" {
        return Err(50);
    }
    if buf[4] != 2 || buf[5] != 1 || buf[6] != 1 {
        return Err(51);
    }
    if u16::from_le_bytes([buf[16], buf[17]]) != 3 {
        return Err(52); // ET_DYN
    }
    if u16::from_le_bytes([buf[18], buf[19]]) != 62 {
        return Err(53);
    }
    let phoff = u64::from_le_bytes([
        buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38], buf[39],
    ]) as usize;
    let phentsize = u16::from_le_bytes([buf[54], buf[55]]) as usize;
    let phnum = u16::from_le_bytes([buf[56], buf[57]]) as usize;
    if phentsize < 56 || phnum == 0 || phnum > MAX_LOAD + 4 {
        return Err(54);
    }
    if phoff > buf.len() || phnum * phentsize > buf.len() - phoff {
        return Err(55);
    }
    let mut h = LibHeader {
        segs: [LibSeg { off: 0, va: 0, filesz: 0, memsz: 0, flags: 0 }; MAX_LOAD],
        nsegs: 0,
        dynamic: 0,
        has_tls: false,
    };
    for i in 0..phnum {
        let o = phoff + i * phentsize;
        let ty = u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
        let flags = u32::from_le_bytes([buf[o + 4], buf[o + 5], buf[o + 6], buf[o + 7]]);
        let p_off = u64::from_le_bytes([
            buf[o + 8], buf[o + 9], buf[o + 10], buf[o + 11], buf[o + 12], buf[o + 13],
            buf[o + 14], buf[o + 15],
        ]);
        let p_va = u64::from_le_bytes([
            buf[o + 16], buf[o + 17], buf[o + 18], buf[o + 19], buf[o + 20], buf[o + 21],
            buf[o + 22], buf[o + 23],
        ]);
        let p_filesz = u64::from_le_bytes([
            buf[o + 32], buf[o + 33], buf[o + 34], buf[o + 35], buf[o + 36], buf[o + 37],
            buf[o + 38], buf[o + 39],
        ]);
        let p_memsz = u64::from_le_bytes([
            buf[o + 40], buf[o + 41], buf[o + 42], buf[o + 43], buf[o + 44], buf[o + 45],
            buf[o + 46], buf[o + 47],
        ]);
        if ty == PT_TLS && p_memsz != 0 {
            h.has_tls = true;
        }
        if ty != PT_LOAD {
            if ty == PT_DYNAMIC {
                h.dynamic = p_va;
            }
            continue;
        }
        if p_memsz < p_filesz
            || p_off > file_size
            || p_filesz > file_size - p_off
            || p_va & (PAGE - 1) != 0
            || p_off & (PAGE - 1) != 0
            || p_memsz == 0
            || p_va.checked_add(p_memsz).is_none()
        {
            return Err(56);
        }
        if (flags & PF_W) != 0 && (flags & PF_X) != 0 {
            return Err(57);
        }
        if h.nsegs == MAX_LOAD || h.nsegs > 0 && p_va <= h.segs[h.nsegs - 1].va {
            return Err(58);
        }
        h.segs[h.nsegs] = LibSeg {
            off: p_off,
            va: p_va,
            filesz: p_filesz,
            memsz: p_memsz,
            flags,
        };
        h.nsegs += 1;
    }
    if h.nsegs == 0 || h.dynamic == 0 {
        return Err(59);
    }
    Ok(h)
}

fn open_library(name: &[u8]) -> Result<(usize, usize), i64> {
    if name.is_empty() || name.len() > 96 || name.contains(&b'/') {
        return Err(60);
    }
    let prefixes: [&[u8]; 4] = [b"/lib/", b"/disk/lib/", b"/bin/", b"/disk/bin/"];
    for pre in prefixes.iter() {
        let mut path = [0u8; 128];
        let total = pre.len() + name.len();
        if total >= path.len() {
            continue;
        }
        path[..pre.len()].copy_from_slice(pre);
        path[pre.len()..total].copy_from_slice(name);
        let fd = open(&path[..total], O_RDONLY);
        if fd >= 0 {
            return Ok((fd as usize, total));
        }
    }
    Err(61)
}

fn map_library(name: &[u8]) -> Result<usize, i64> {
    let (fd, _plen) = open_library(name)?;
    let size = lseek(fd, 0, SEEK_END);
    if size <= 0 || size > 16 * 1024 * 1024 {
        close(fd);
        return Err(62);
    }
    let _ = lseek(fd, 0, SEEK_SET);
    let mut hdr = [0u8; 4096];
    let got = read_some(fd, &mut hdr);
    if got < 64 {
        close(fd);
        return Err(63);
    }
    let h = match parse_lib_header(&hdr[..got], size as u64) {
        Ok(h) => h,
        Err(e) => {
            close(fd);
            return Err(e);
        }
    };
    if h.has_tls {
        close(fd);
        return Err(64); // shared-object TLS is not supported yet
    }

    // The DSO was linked with its first segment at vaddr 0 (or any page
    // boundary); choose the bias so its first page lands at the current
    // mmap cursor.  Subsequent segments are placed at bias + p_vaddr, with
    // anonymous padding if the producer left a gap.
    let first_va = h.segs[0].va;
    let bias = unsafe { CURSOR } - first_va;
    let mut min = u64::MAX;
    let mut max = 0u64;
    let mut wrange: [(u64, u64); 4] = [(0, 0); 4];
    let mut nw = 0usize;
    let mut i = 0usize;
    while i < h.nsegs {
        let s = h.segs[i];
        let want = bias + s.va;
        let end_used = if s.flags & PF_W != 0 { s.memsz } else { s.filesz };
        let len = (end_used + PAGE - 1) & !(PAGE - 1);
        if len == 0 || want.checked_add(len).map_or(true, |e| e > USER_MMAP_LIMIT) {
            close(fd);
            return Err(65);
        }
        let (prot, flags) = if s.flags & PF_W != 0 {
            (PROT_W, MAP_PRIVATE)
        } else {
            // Read-only segment: must be executable text, and any bss tail
            // must stay inside the page-rounded mapped length.
            if (s.flags & PF_X) == 0 || s.memsz > ((s.filesz + PAGE - 1) & !(PAGE - 1)) {
                close(fd);
                return Err(66);
            }
            (PROT_X, MAP_SHARED)
        };
        match map_range_fd(fd, want, len, prot, flags, s.off) {
            Ok(_) => {}
            Err(e) => {
                close(fd);
                return Err(e);
            }
        }
        if want < min {
            min = want;
        }
        if want + len > max {
            max = want + len;
        }
        if s.flags & PF_W != 0 && nw < wrange.len() {
            wrange[nw] = (want, want + len);
            nw += 1;
        }
        i += 1;
    }
    close(fd);

    let slot = nobj();
    if slot >= MAX_OBJS {
        return Err(67);
    }
    let o = obj_mut(slot);
    *o = Obj::ZERO;
    o.used = true;
    set_name(o, name);
    o.base = bias + first_va;
    o.bias = bias;
    o.min = min;
    o.max = max;
    o.wrange = wrange;
    o.nw = nw;
    o.dynamic = bias + h.dynamic;
    if !in_obj(o, o.dynamic, 16) {
        return Err(68);
    }
    if let Err(e) = fill_dynamic(o) {
        return Err(e);
    }
    unsafe { NOBJ = slot + 1 };
    Ok(slot)
}

// ---------------------------------------------------------------------------
// Dynamic section parsing
// ---------------------------------------------------------------------------

fn fill_dynamic(o: &mut Obj) -> Result<(), i64> {
    let mut p = o.dynamic;
    let mut guard = 0;
    o.needed = [0; MAX_NEEDED];
    o.nneeded = 0;
    let mut rel_unsupported = false;
    loop {
        if !in_obj(o, p, 16) {
            return Err(70);
        }
        let tag = unsafe { rd_u64(p as usize) };
        let val = unsafe { rd_u64(p as usize + 8) };
        if tag == DT_NULL {
            break;
        }
        match tag {
            DT_NEEDED => {
                if o.nneeded < MAX_NEEDED {
                    o.needed[o.nneeded] = val;
                    o.nneeded += 1;
                }
            }
            DT_SONAME => o.soname_off = val,
            DT_HASH => o.hash = val,
            DT_STRTAB => o.strtab = val,
            DT_STRSZ => o.strsz = val,
            DT_SYMTAB => o.symtab = val,
            DT_SYMENT => o.syment = val,
            DT_RELA => o.rela = val,
            DT_RELASZ => o.relasz = val,
            DT_RELAENT => o.relaent = val,
            DT_JMPREL => o.jmprel = val,
            DT_PLTRELSZ => o.pltrelsz = val,
            DT_PLTGOT => o.pltgot = val,
            DT_PLTREL => {
                if val != DT_RELA {
                    return Err(71);
                }
            }
            DT_REL | DT_RELSZ => rel_unsupported = true,
            DT_TEXTREL => return Err(72),
            _ => {}
        }
        p += 16;
        guard += 1;
        if guard == 128 {
            return Err(73);
        }
    }
    if rel_unsupported {
        return Err(74);
    }
    if o.syment != 24 || o.hash == 0 || o.symtab == 0 || o.strtab == 0 || o.strsz == 0 {
        return Err(75);
    }
    // Dynamic pointers are link-time vaddrs except for the ones the kernel
    // already resolved (main dynamic is absolute).  Callers set `bias` and
    // link-time values; normalise here by adding the bias.
    if o.bias != 0 {
        o.hash = o.hash.wrapping_add(o.bias);
        o.strtab = o.strtab.wrapping_add(o.bias);
        o.symtab = o.symtab.wrapping_add(o.bias);
        o.rela = o.rela.wrapping_add(o.bias);
        o.jmprel = o.jmprel.wrapping_add(o.bias);
        o.pltgot = o.pltgot.wrapping_add(o.bias);
    }
    if !in_obj(o, o.hash, 8) || !in_obj(o, o.strtab, 1) || !in_obj(o, o.symtab, 24) {
        return Err(76);
    }
    if o.relasz != 0 && !in_obj(o, o.rela, o.relasz) {
        return Err(77);
    }
    if o.pltrelsz != 0 && !in_obj(o, o.jmprel, o.pltrelsz) {
        return Err(78);
    }
    let nbucket = unsafe { rd_u32(o.hash as usize) } as u64;
    let nchain = unsafe { rd_u32(o.hash as usize + 4) } as u64;
    if nbucket == 0 || nchain == 0 || nchain > 1_000_000 {
        return Err(79);
    }
    let hash_size = 8 + (nbucket + nchain) * 4;
    if !in_obj(o, o.hash, hash_size) {
        return Err(80);
    }
    if !in_obj(o, o.symtab, nchain * 24) || !in_obj(o, o.strtab, o.strsz) {
        return Err(81);
    }
    o.nbucket = nbucket;
    o.nchain = nchain;
    o.nsyms = nchain;
    Ok(())
}

/// Build the main executable's Object record from the kernel handoff.  The
/// kernel already mapped the image, so this only fills the dynamic fields.
fn main_object(h: &Startup) -> Result<(), i64> {
    let o = obj_mut(0);
    *o = Obj::ZERO;
    o.used = true;
    o.is_main = true;
    set_name(o, b"<executable>");
    o.base = h.main_base;
    o.bias = h.main_bias;
    o.min = h.main_base;
    o.max = h.main_end;
    if h.main_dynamic == 0 || !in_obj(o, h.main_dynamic, 16) {
        return Err(90);
    }
    o.dynamic = h.main_dynamic;
    // Reconstruct exact writable PT_LOAD ranges from the mapped program
    // headers.  Falling back to the whole [base, brk) window would let a
    // relocation target text; the loader rejects that instead of faulting.
    let mut have_w = false;
    if h.main_phdr != 0 && h.main_phentsize >= 56 {
        let n = h.main_phnum.min(32);
        let mut i = 0;
        while i < n {
            let p = h.main_phdr + i * h.main_phentsize;
            if in_obj(o, p, 56) {
                let ty = unsafe { rd_u32(p as usize) };
                let flags = unsafe { rd_u32(p as usize + 4) };
                let va = unsafe { rd_u64(p as usize + 16) };
                let memsz = unsafe { rd_u64(p as usize + 40) };
                if ty == PT_LOAD && flags & PF_W != 0 && memsz != 0 {
                    let s = o.bias.wrapping_add(va);
                    add_writable(o, s, s.wrapping_add(memsz));
                    have_w = true;
                }
            }
            i += 1;
        }
    }
    if !have_w {
        add_writable(o, h.main_base, h.main_brk);
    }
    fill_dynamic(o)?;
    unsafe { NOBJ = 1 };
    Ok(())
}

// ---------------------------------------------------------------------------
// Dependency loading
// ---------------------------------------------------------------------------


fn already_loaded(name: &[u8]) -> Option<usize> {
    let n = nobj();
    let mut i = 0;
    while i < n {
        if name_is(obj_ref(i), name) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn load_dependencies() -> Result<usize, i64> {
    let mut loaded = 0usize;
    let mut i = 0usize;
    while i < nobj() {
        let mut k = 0usize;
        loop {
            let noff = {
                let o = obj_ref(i);
                if k >= o.nneeded {
                    break;
                }
                o.needed[k]
            };
            k += 1;
            let mut name = [0u8; 96];
            let n = match cstr_bytes(obj_ref(i), noff, &mut name) {
                Some(n) => n,
                None => return Err(100),
            };
            let nm = &name[..n];
            if already_loaded(nm).is_some() {
                continue;
            }
            let slot = map_library(nm)?;
            loaded += 1;
            if slot != nobj() - 1 {
                return Err(102);
            }
        }
        i += 1;
        if nobj() > MAX_OBJS {
            return Err(103);
        }
    }
    Ok(loaded)
}

// ---------------------------------------------------------------------------
// Entry transfer
// ---------------------------------------------------------------------------

#[unsafe(naked)]
unsafe extern "C" fn jump_to_main(entry: u64, argc: u64, argv: u64, rsp: u64) -> ! {
    core::arch::naked_asm!(
        "mov rax, rdi",
        "mov rdi, rsi",
        "mov rsi, rdx",
        "mov rsp, rcx",
        "xor ebx, ebx",
        "xor ecx, ecx",
        "xor edx, edx",
        "xor ebp, ebp",
        "xor r8d, r8d",
        "xor r9d, r9d",
        "xor r10d, r10d",
        "xor r11d, r11d",
        "xor r12d, r12d",
        "xor r13d, r13d",
        "xor r14d, r14d",
        "xor r15d, r15d",
        "jmp rax",
    )
}

// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let base = unsafe { auxv_find(argc, argv, AT_BASE) }.unwrap_or(0);
    if base != USER_INTERP_BASE {
        eprintln!("ld-ferrum: not an interpreter");
        exit(126);
    }
    let h = unsafe { &*(STARTUP_BASE as *const Startup) };
    if h.magic != START_MAGIC || h.version != START_VERSION {
        fail(b"HANDOFF", h.version as i64);
    }
    let lazy = argc > 1
        && unsafe { argv_get(argc, argv, 1) }
            .map(|a| a == b"lazy")
            .unwrap_or(false);
    let t0 = rdtsc();

    if let Err(e) = main_object(h) {
        fail(b"MAIN", e);
    }
    let libs = match load_dependencies() {
        Ok(n) => n,
        Err(e) => fail(b"LOAD", e),
    };
    // Apply relocations for every object.  Relative relocations go first so
    // a symbol that points into a relocated slot is never read before its
    // bias is applied; symbol lookups themselves only use DT_SYMTAB values.
    let mut applied = 0u32;
    let n = nobj();
    let mut i = 0usize;
    while i < n {
        let o = obj_mut(i);
        let (rela, relasz) = (o.rela, o.relasz);
        if relasz != 0 {
            match apply_rela_table(o, rela, relasz, true) {
                Ok(k) => applied += k,
                Err(e) => fail(b"RELOC", e),
            }
        }
        i += 1;
    }
    i = 0;
    while i < n {
        let o = obj_mut(i);
        if lazy {
            if let Err(e) = setup_lazy(o) {
                fail(b"LAZY-SETUP", e);
            }
        } else {
            let (jmprel, pltrelsz) = (o.jmprel, o.pltrelsz);
            if jmprel != 0 && pltrelsz != 0 {
                if let Err(e) = apply_rela_table(o, jmprel, pltrelsz, false) {
                    fail(b"PLT", e);
                }
                applied += 1;
            }
        }
        i += 1;
    }

    let t1 = rdtsc();
    eprintln!(
        "NATIVEDYN-LD ok objs={} libs={} relocs={} maps={} map_bytes={} binding={} loader_cycles={} tsc_hz={}",
        Dec(n as i64),
        Dec(libs as i64),
        Dec(applied as i64),
        Dec(unsafe { STAT_FILE_MAPS } as i64),
        Dec(unsafe { STAT_MAP_BYTES } as i64),
        if lazy { "lazy" } else { "eager" },
        Dec(t1.wrapping_sub(t0) as i64),
        Dec(tsc_hz() as i64),
    );

    unsafe { jump_to_main(h.main_entry, h.main_argc, h.main_argv, h.main_rsp) }
}
