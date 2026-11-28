//! Host test harness for `kernel/src/linux_abi/`.
//!
//! Build/run with `compat/run-hosttest.sh`.  This is an ordinary `std` binary:
//! it compiles the no_std kernel module by path, so every test exercises the
//! exact source the kernel will compile.
//!
//! No QEMU, no VM, no emulation.  The mock address space below is only a
//! `Vec<u8>`-backed stand-in for the page-table walk a real kernel will use.

#![allow(dead_code)]

#[path = "../kernel/src/linux_abi/mod.rs"]
mod linux_abi;

use linux_abi::abi;
use linux_abi::auxv;
use linux_abi::dispatcher::{self, Access, ArgType, RecordingHandler, UserMemory};
use linux_abi::elf::{self, ElfError, LoadPolicy};
use linux_abi::errno::{self, Errno};
use linux_abi::fd::{self, FdEntry, FdTable};
use linux_abi::layout;
use linux_abi::numbers;
use linux_abi::proc;
use linux_abi::signal;
use std::path::Path;

// ---------------------------------------------------------------------------
// Mock user memory
// ---------------------------------------------------------------------------

struct Region {
    start: u64,
    data: Vec<u8>,
    read: bool,
    write: bool,
}

struct MockMem {
    regions: Vec<Region>,
}

impl MockMem {
    fn new() -> Self {
        MockMem {
            regions: Vec::new(),
        }
    }

    fn add(&mut self, start: u64, len: u64, read: bool, write: bool) {
        self.regions.push(Region {
            start,
            data: vec![0u8; len as usize],
            read,
            write,
        });
    }

    fn find(&self, addr: u64, len: u64) -> Option<usize> {
        if len == 0 {
            return None;
        }
        let end = addr.checked_add(len)?;
        for (i, r) in self.regions.iter().enumerate() {
            let rend = r.start + r.data.len() as u64;
            if addr >= r.start && end <= rend {
                return Some(i);
            }
        }
        None
    }

    fn region_bytes(&self, addr: u64, len: u64) -> Option<&[u8]> {
        let i = self.find(addr, len)?;
        let off = (addr - self.regions[i].start) as usize;
        Some(&self.regions[i].data[off..off + len as usize])
    }
}

impl UserMemory for MockMem {
    fn validate_range(&self, addr: u64, len: u64, access: Access) -> Result<(), Errno> {
        if len == 0 {
            return Ok(());
        }
        let i = self.find(addr, len).ok_or(Errno::EFAULT)?;
        let r = &self.regions[i];
        match access {
            Access::Read if !r.read => return Err(Errno::EFAULT),
            Access::Write if !r.write => return Err(Errno::EFAULT),
            Access::ReadWrite if !(r.read && r.write) => return Err(Errno::EFAULT),
            _ => {}
        }
        Ok(())
    }

    fn read(&self, addr: u64, out: &mut [u8]) -> Result<(), Errno> {
        self.validate_range(addr, out.len() as u64, Access::Read)?;
        let i = self.find(addr, out.len() as u64).ok_or(Errno::EFAULT)?;
        let off = (addr - self.regions[i].start) as usize;
        out.copy_from_slice(&self.regions[i].data[off..off + out.len()]);
        Ok(())
    }

    fn write(&self, addr: u64, data: &[u8]) -> Result<(), Errno> {
        // Interior mutability is not needed: StackSink is implemented via
        // `&mut MockMem` below, and dispatcher tests only need reads.
        self.validate_range(addr, data.len() as u64, Access::Write)?;
        Err(Errno::EACCES)
    }
}

impl MockMem {
    fn write_mut(&mut self, addr: u64, data: &[u8]) -> Result<(), Errno> {
        self.validate_range(addr, data.len() as u64, Access::Write)?;
        let i = self.find(addr, data.len() as u64).ok_or(Errno::EFAULT)?;
        let off = (addr - self.regions[i].start) as usize;
        self.regions[i].data[off..off + data.len()].copy_from_slice(data);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ELF fixture builder
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Seg {
    kind: u32,
    flags: u32,
    vaddr: u64,
    data: &'static [u8],
    memsz: u64,
    align: u64,
}

fn make_elf(et: u16, base: u64, entry: u64, segs: &[Seg], with_phdr: bool) -> Vec<u8> {
    let mut phnum = segs.len();
    if with_phdr {
        phnum += 1;
    }
    let phoff = 64usize;
    let mut body: Vec<u8> = Vec::new();
    let mut phdrs: Vec<[u8; 56]> = Vec::new();

    let mut add_phdr = |kind: u32,
                        flags: u32,
                        off: u64,
                        vaddr: u64,
                        filesz: u64,
                        memsz: u64,
                        align: u64| {
        let mut p = [0u8; 56];
        p[0..4].copy_from_slice(&kind.to_le_bytes());
        p[4..8].copy_from_slice(&flags.to_le_bytes());
        p[8..16].copy_from_slice(&off.to_le_bytes());
        p[16..24].copy_from_slice(&vaddr.to_le_bytes());
        p[24..32].copy_from_slice(&vaddr.to_le_bytes());
        p[32..40].copy_from_slice(&filesz.to_le_bytes());
        p[40..48].copy_from_slice(&memsz.to_le_bytes());
        p[48..56].copy_from_slice(&align.to_le_bytes());
        phdrs.push(p);
    };

    if with_phdr {
        add_phdr(
            elf::PT_PHDR,
            elf::PF_R,
            phoff as u64,
            base + phoff as u64,
            (phnum as u64) * 56,
            (phnum as u64) * 56,
            8,
        );
    }
    for s in segs {
        if s.kind == elf::PT_INTERP {
            let off = 0x1000 + body.len();
            add_phdr(
                s.kind,
                s.flags,
                off as u64,
                0,
                s.data.len() as u64,
                s.data.len() as u64,
                1,
            );
            body.extend_from_slice(s.data);
            continue;
        }
        while body.len() % 0x1000 != 0 {
            body.push(0);
        }
        let off = 0x1000 + body.len();
        add_phdr(
            s.kind,
            s.flags,
            off as u64,
            s.vaddr,
            s.data.len() as u64,
            s.memsz,
            s.align,
        );
        body.extend_from_slice(s.data);
    }
    let total = 0x1000 + body.len();
    let mut out = vec![0u8; total];
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2;
    out[5] = 1;
    out[6] = 1;
    out[7] = 3; // ELFOSABI_GNU
    out[16..18].copy_from_slice(&et.to_le_bytes());
    out[18..20].copy_from_slice(&62u16.to_le_bytes());
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[24..32].copy_from_slice(&entry.to_le_bytes());
    out[32..40].copy_from_slice(&(phoff as u64).to_le_bytes());
    out[48..52].copy_from_slice(&0u32.to_le_bytes());
    out[52..54].copy_from_slice(&64u16.to_le_bytes());
    out[54..56].copy_from_slice(&56u16.to_le_bytes());
    out[56..58].copy_from_slice(&(phnum as u16).to_le_bytes());
    for (i, p) in phdrs.iter().enumerate() {
        let off = phoff + i * 56;
        out[off..off + 56].copy_from_slice(p);
    }
    out[0x1000..0x1000 + body.len()].copy_from_slice(&body);
    out
}

fn low_fixture_elf() -> Vec<u8> {
    let code: &'static [u8] = &[0xb8, 0x01, 0x00, 0x00, 0x00, 0x0f, 0x05];
    make_elf(
        elf::ET_EXEC,
        0x400000,
        0x400000,
        &[Seg {
            kind: elf::PT_LOAD,
            flags: elf::PF_R | elf::PF_X,
            vaddr: 0x400000,
            data: code,
            memsz: 0x1000,
            align: 0x1000,
        }],
        true,
    )
}

// ---------------------------------------------------------------------------
// Tests: errno and syscall table
// ---------------------------------------------------------------------------

#[test]
fn errno_negates_exactly_once() {
    assert_eq!(Errno::EPERM.code(), 1);
    assert_eq!(Errno::EPERM.as_i64(), -1);
    assert_eq!(Errno::ENOENT.as_i64(), -2);
    assert_eq!(Errno::EFAULT.as_i64(), -14);
    assert_eq!(Errno::ENOSYS.as_i64(), -38);
    assert_eq!(Errno::EHWPOISON.as_i64(), -133);
    assert_eq!(Errno::from_i32(-22), Some(Errno::EINVAL));
    assert_eq!(Errno::from_i32(22), Some(Errno::EINVAL));
    assert_eq!(Errno::from_i32(0), None);
    assert_eq!(Errno::from_i32(41), None);
    assert_eq!(Errno::from_i32(58), None);
    assert_eq!(Errno::from_i32(i32::MIN), None);
    assert_eq!(Errno::from_i32(9999), None);
    assert!(errno::is_linux_error(-4095));
    assert!(!errno::is_linux_error(-4096));
    assert!(!errno::is_linux_error(1));
    assert_eq!(errno::to_rax(Ok(7)), 7);
    assert_eq!(errno::to_rax(Err(Errno::EAGAIN)), -11);
}

#[test]
fn syscall_table_is_sorted_unique_and_covers_core_numbers() {
    let mut prev = 0u16;
    for (i, s) in numbers::SYSCALLS.iter().enumerate() {
        if i > 0 {
            assert!(s.nr > prev, "table not strictly increasing at {}", s.nr);
        }
        prev = s.nr;
        assert!(!s.name.is_empty());
        assert!(s.nargs <= 6);
    }
    assert_eq!(numbers::lookup(0).unwrap().name, "read");
    assert_eq!(numbers::lookup(1).unwrap().name, "write");
    assert_eq!(numbers::lookup(9).unwrap().name, "mmap");
    assert_eq!(numbers::lookup(56).unwrap().name, "clone");
    assert_eq!(numbers::lookup(59).unwrap().name, "execve");
    assert_eq!(numbers::lookup(202).unwrap().name, "futex");
    assert_eq!(numbers::lookup(231).unwrap().name, "exit_group");
    assert_eq!(numbers::lookup(257).unwrap().name, "openat");
    assert_eq!(numbers::lookup(318).unwrap().name, "getrandom");
    assert_eq!(numbers::lookup(334).unwrap().name, "rseq");
    assert_eq!(numbers::lookup(435).unwrap().name, "clone3");
    assert_eq!(numbers::lookup(466).unwrap().name, "removexattrat");
    assert_eq!(numbers::lookup(335).unwrap().name, "uretprobe");
    assert_eq!(numbers::lookup(336).unwrap().name, "uprobe");
    assert_eq!(numbers::lookup(467).unwrap().name, "open_tree_attr");
    assert_eq!(numbers::lookup(472).unwrap().name, "fchroot");
    assert!(numbers::lookup(423).is_none());
    assert!(numbers::lookup(100000).is_none());
    assert_eq!(numbers::nargs(59), Some(3));
    assert_eq!(numbers::nargs(56), Some(5));
    // The table is a complete snapshot of the assigned x86_64 ranges; the
    // unassigned gap 337..=423 must stay empty.
    for nr in 0..=336u64 {
        assert!(numbers::lookup(nr).is_some(), "missing syscall {}", nr);
    }
    for nr in 424..=472u64 {
        assert!(numbers::lookup(nr).is_some(), "missing syscall {}", nr);
    }
    for nr in 337..=423u64 {
        assert!(numbers::lookup(nr).is_none(), "unexpected syscall {}", nr);
    }
}

#[test]
fn syscall_table_matches_linux_7_3_names() {
    let reference = include_str!("syscall_names_reference.txt");
    let mut n = 0usize;
    for line in reference.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (nr, name) = line.split_once(' ').unwrap();
        let nr: u64 = nr.parse().unwrap();
        let row = numbers::lookup(nr)
            .unwrap_or_else(|| panic!("reference nr {} missing from table", nr));
        assert_eq!(row.name, name, "name mismatch for nr {}", nr);
        n += 1;
    }
    assert_eq!(n, numbers::SYSCALLS.len());
    assert_eq!(n, 386);
}

#[test]
fn syscall_specs_are_sorted_and_reference_real_numbers() {
    let mut prev = 0u16;
    for (i, s) in dispatcher::SPECS.iter().enumerate() {
        if i > 0 {
            assert!(s.nr > prev, "spec table not increasing at {}", s.nr);
        }
        prev = s.nr;
        assert!(
            numbers::lookup(s.nr as u64).is_some(),
            "spec {} has no number-table row",
            s.name
        );
        assert_eq!(
            numbers::lookup(s.nr as u64).unwrap().name,
            s.name,
            "name mismatch for {}",
            s.nr
        );
    }
    assert!(dispatcher::spec(0).is_some());
    assert!(dispatcher::spec(9).is_some());
    assert!(dispatcher::spec(59).is_some());
    assert!(dispatcher::spec(318).is_some());
    assert!(dispatcher::spec(999).is_none());
    // A number can be known but deliberately unimplemented; that must produce
    // ENOSYS rather than a guessed signature.
    assert!(dispatcher::spec(155).is_none());
}

// ---------------------------------------------------------------------------
// Tests: dispatcher and validation
// ---------------------------------------------------------------------------

#[test]
fn dispatcher_unknown_syscall_returns_enosys() {
    let mut h = RecordingHandler::default();
    let mem = MockMem::new();
    assert_eq!(dispatcher::dispatch(&mut h, &mem, 335, [0; 6]), -38);
    assert_eq!(dispatcher::dispatch(&mut h, &mem, 9999, [0; 6]), -38);
}

#[test]
fn dispatcher_rejects_bad_pointers_before_handler() {
    let mut h = RecordingHandler::default();
    let mut mem = MockMem::new();
    mem.add(0x1000, 0x1000, true, true);
    // write(fd=1, ptr=0, len=1) -> EFAULT, handler never runs.
    assert_eq!(dispatcher::dispatch(&mut h, &mem, 1, [1, 0, 1, 0, 0, 0]), -14);
    assert_eq!(h.last_nr, 0);
    // read(fd=0, ptr=0x1000, len=0x2000) crosses the end of the region.
    assert_eq!(
        dispatcher::dispatch(&mut h, &mem, 0, [0, 0x1000, 0x2000, 0, 0, 0]),
        -14
    );
    // A valid write reaches the handler.
    let mut h2 = RecordingHandler::default();
    h2.result = 5;
    assert_eq!(
        dispatcher::dispatch(&mut h2, &mem, 1, [1, 0x1000, 1, 0, 0, 0]),
        5
    );
    assert_eq!(h2.last_nr, 1);
}

#[test]
fn dispatcher_rejects_width_invalid_fd_and_zero_len_null() {
    let mut h = RecordingHandler::default();
    let mem = MockMem::new();
    // fd width check: 1<<32 is neither a zero- nor sign-extended i32.
    assert_eq!(
        dispatcher::dispatch(&mut h, &mem, 3, [0x1_0000_0000, 0, 0, 0, 0, 0]),
        -22
    );
    // read(fd=0, NULL, 0) is legal at the ABI layer (handler decides).
    assert_eq!(dispatcher::dispatch(&mut h, &mem, 0, [0, 0, 0, 0, 0, 0]), 0);
}

#[test]
fn user_range_and_canonical_checks() {
    assert!(dispatcher::is_user_range(0, 1));
    assert!(dispatcher::is_user_range(abi::TASK_SIZE_MAX - 1, 1));
    assert!(!dispatcher::is_user_range(abi::TASK_SIZE_MAX, 1));
    assert!(!dispatcher::is_user_range(u64::MAX, 2));
    assert!(dispatcher::is_canonical(0x0000_7fff_ffff_f000));
    assert!(dispatcher::is_canonical(0xffff_8000_0000_0000));
    assert!(!dispatcher::is_canonical(0x0000_8000_0000_0000));
    assert!(!dispatcher::is_canonical(0x0001_0000_0000_0000));
}

#[test]
fn dispatcher_argument_kinds_cover_mmap_and_clone3() {
    let s = dispatcher::spec(9).unwrap();
    assert_eq!(s.args[0], ArgType::AddrHint);
    assert_eq!(s.args[4], ArgType::Fd);
    let s = dispatcher::spec(10).unwrap();
    assert_eq!(s.args[0], ArgType::UserRange { len_arg: 1 });
    let s = dispatcher::spec(435).unwrap();
    assert_eq!(s.args[0], ArgType::PtrRead);
    assert_eq!(s.args[1], ArgType::Integer);
}

#[test]
fn dispatcher_does_not_require_mmap_hints_or_mprotect_ranges_to_be_mapped() {
    let mut h = RecordingHandler::default();
    h.result = 0x7000_0000;
    let mem = MockMem::new(); // no mappings at all
    // mmap(addr=0x7000_0000 hint, len=0x1000, ...) must reach the handler.
    assert_eq!(
        dispatcher::dispatch(
            &mut h,
            &mem,
            9,
            [0x7000_0000, 0x1000, 0, 0x22, u64::MAX, 0] // PROT_NONE, MAP_PRIVATE|ANON, fd=-1
        ),
        0x7000_0000
    );
    // mprotect on an unmapped range is the handler's `-ENOMEM`, not EFAULT.
    let mut h2 = RecordingHandler::default();
    h2.result = -12;
    assert_eq!(
        dispatcher::dispatch(&mut h2, &mem, 10, [0x7000_0000, 0x1000, 1, 0, 0, 0]),
        -12
    );
    assert_eq!(h2.last_nr, 10);
}

// ---------------------------------------------------------------------------
// Tests: ELF validation
// ---------------------------------------------------------------------------

#[test]
fn elf_accepts_low_static_fixture_and_derives_at_phdr() {
    let f = low_fixture_elf();
    let img = elf::validate(&f, &LoadPolicy::FERRUM_LOW_WINDOW).unwrap();
    assert_eq!(img.e_type, elf::ET_EXEC);
    assert_eq!(img.entry, 0x400000);
    assert_eq!(img.load_min, 0x400000);
    assert_eq!(img.load_max, 0x401000);
    assert_eq!(img.load_count, 1);
    assert_eq!(img.phnum, 2);
    assert_eq!(img.image_size(), 0x1000);
    assert!(img.interp.is_none());
    assert!(!img.is_pie());
    // No PT_PHDR: derive from the PT_LOAD covering e_phoff.
    assert_eq!(img.phdr_addr(0).unwrap(), 0x400040);
    assert_eq!(img.phdr_offset, Some(64));
}

#[test]
fn elf_accepts_et_dyn_and_pt_interp() {
    let f = make_elf(
        elf::ET_DYN,
        0,
        0x1000,
        &[
            Seg {
                kind: elf::PT_LOAD,
                flags: elf::PF_R | elf::PF_X,
                vaddr: 0,
                data: &[0x90; 8],
                memsz: 0x2000,
                align: 0x1000,
            },
            Seg {
                kind: elf::PT_INTERP,
                flags: elf::PF_R,
                vaddr: 0,
                data: b"/lib64/ld-linux-x86-64.so.2\0",
                memsz: 0,
                align: 1,
            },
        ],
        true,
    );
    let img = elf::validate(&f, &LoadPolicy::LINUX_USER).unwrap();
    assert!(img.is_pie());
    assert!(img.has_dynamic == false);
    assert!(img.interp.is_some());
    let interp = img.interp_bytes(&f).unwrap();
    assert_eq!(interp, b"/lib64/ld-linux-x86-64.so.2\0");
    assert_eq!(img.phdr_addr(0x55_0000_0000).unwrap(), 0x55_0000_0040);
}

#[test]
fn elf_rejects_malformed_headers() {
    let mut f = low_fixture_elf();
    f[0] = 0;
    assert_eq!(
        elf::validate(&f, &LoadPolicy::FERRUM_LOW_WINDOW).unwrap_err(),
        ElfError::BadMagic
    );

    let mut f = low_fixture_elf();
    f[4] = 1; // ELFCLASS32
    assert_eq!(
        elf::validate(&f, &LoadPolicy::FERRUM_LOW_WINDOW).unwrap_err(),
        ElfError::NotElf64
    );

    let mut f = low_fixture_elf();
    f[18] = 3; // EM_386
    assert_eq!(
        elf::validate(&f, &LoadPolicy::FERRUM_LOW_WINDOW).unwrap_err(),
        ElfError::BadMachine
    );

    let mut f = low_fixture_elf();
    f[54] = 40; // e_phentsize
    assert_eq!(
        elf::validate(&f, &LoadPolicy::FERRUM_LOW_WINDOW).unwrap_err(),
        ElfError::BadPhentsize
    );
}

#[test]
fn elf_rejects_bad_segment_alignment_and_range() {
    let f = make_elf(
        elf::ET_EXEC,
        0x400000,
        0x400000,
        &[Seg {
            kind: elf::PT_LOAD,
            flags: elf::PF_R | elf::PF_X,
            vaddr: 0x400100,
            data: &[0x90; 8],
            memsz: 0x100,
            align: 0x1000,
        }],
        false,
    );
    // p_vaddr % 0x1000 = 0x100, p_offset % 0x1000 = 0: not congruent.
    assert_eq!(
        elf::validate(&f, &LoadPolicy::FERRUM_LOW_WINDOW).unwrap_err(),
        ElfError::BadLoadAlignment
    );

    let f = make_elf(
        elf::ET_EXEC,
        0x200000,
        0x200000,
        &[Seg {
            kind: elf::PT_LOAD,
            flags: elf::PF_R | elf::PF_X,
            vaddr: 0x200000,
            data: &[0x90; 8],
            memsz: 0x100,
            align: 0x1000,
        }],
        false,
    );
    assert_eq!(
        elf::validate(&f, &LoadPolicy::FERRUM_LOW_WINDOW).unwrap_err(),
        ElfError::OutsideUserRange
    );

    let f = make_elf(
        elf::ET_EXEC,
        0x400000,
        0x400000,
        &[Seg {
            kind: elf::PT_LOAD,
            flags: elf::PF_R | elf::PF_W,
            vaddr: 0x400000,
            data: &[0x90; 8],
            memsz: 0x100,
            align: 0x1000,
        }],
        false,
    );
    assert_eq!(
        elf::validate(&f, &LoadPolicy::FERRUM_LOW_WINDOW).unwrap_err(),
        ElfError::NoExecutableSegment
    );
}

#[test]
fn elf_validator_accepts_real_firefox_binaries_if_available() {
    let bundle = std::env::var("FIREFOX_BUNDLE")
        .unwrap_or_else(|_| "/tmp/opencode/firefox/firefox".to_string());
    let exe = Path::new(&bundle).join("firefox-bin");
    let xul = Path::new(&bundle).join("libxul.so");
    if !exe.exists() || !xul.exists() {
        eprintln!("skip: Firefox bundle not present at {}", bundle);
        return;
    }
    let exe_bytes = std::fs::read(&exe).unwrap();
    let img = elf::validate(&exe_bytes, &LoadPolicy::LINUX_USER).unwrap();
    assert!(img.is_pie());
    assert!(img.interp.is_some());
    assert!(img.load_count >= 2);
    assert!(img.phdr_addr(0x5555_5555_5000).unwrap() > 0x5555_5555_5000);
    assert_eq!(
        img.interp_bytes(&exe_bytes).unwrap(),
        b"/lib64/ld-linux-x86-64.so.2\0"
    );
    let xul_bytes = std::fs::read(&xul).unwrap();
    let xul_img = elf::validate(&xul_bytes, &LoadPolicy::LINUX_USER).unwrap();
    assert!(xul_img.is_pie());
    assert!(xul_img.interp.is_none());
    assert!(xul_img.image_size() > 180 * 1024 * 1024);
    println!(
        "real Firefox: firefox-bin {} bytes, {} loads; libxul {} bytes, span {:.1} MiB",
        exe_bytes.len(),
        img.load_count,
        xul_bytes.len(),
        xul_img.image_size() as f64 / (1024.0 * 1024.0)
    );
}

#[test]
fn elf_load_segments_helper_counts_loads() {
    let f = low_fixture_elf();
    let mut segs = [elf::LoadSegment {
        file_offset: 0,
        vaddr: 0,
        filesz: 0,
        memsz: 0,
        flags: 0,
        align: 0,
    }; 8];
    let (img, n) = elf::load_segments(&f, &LoadPolicy::FERRUM_LOW_WINDOW, &mut segs).unwrap();
    assert_eq!(n, 1);
    assert_eq!(img.entry, 0x400000);
    assert_eq!(segs[0].vaddr, 0x400000);
    assert_eq!(segs[0].filesz, 7);
    assert_eq!(segs[0].memsz, 0x1000);
}

#[test]
fn elf_parses_real_linked_fixture_if_present() {
    let path = Path::new(file!()).parent().unwrap().join("artifacts/linux-hello");
    if !path.exists() {
        eprintln!("skip: {} not built yet (run compat/build-fixture.sh)", path.display());
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let img = elf::validate(&bytes, &LoadPolicy::FERRUM_LOW_WINDOW).unwrap();
    assert!(img.entry >= 0x400000 && img.entry < 0x401000);
    assert_eq!(img.load_count, 1); // the empty RW PT_LOAD is skipped
    assert_eq!(img.load_min, 0x400000);
    assert!(img.load_max > 0x400000);
    // FILEHDR PHDRS put the table inside the first LOAD.
    assert_eq!(img.phdr_addr(0).unwrap(), 0x400040);
    assert_eq!(img.phdr_offset, Some(64));
    assert_eq!(bytes[4], 2);
    assert_eq!(bytes[5], 1);
    assert_eq!(bytes[18..20], 62u16.to_le_bytes());
    println!(
        "real fixture: {} bytes, entry={:#x}, load=[{:#x},{:#x}), phdr={:#x}",
        bytes.len(),
        img.entry,
        img.load_min,
        img.load_max,
        img.phdr_addr(0).unwrap()
    );
}

// ---------------------------------------------------------------------------
// Tests: auxv and initial stack
// ---------------------------------------------------------------------------

#[test]
fn auxv_builder_has_required_keys_and_null_terminator() {
    let mut i = auxv::AuxvInputs::standard();
    i.phdr = 0x400040;
    i.phnum = 3;
    i.entry = 0x400000;
    i.random = 0x7fff_fffe_fff0;
    i.execfn = 0x7fff_fffe_ffe0;
    i.platform = 0x7fff_fffe_ffd0;
    i.sysinfo_ehdr = 0x7fff_fffe_0000;
    i.hwcap = 0x1;
    let a = auxv::build(&i).unwrap();
    let pairs = a.as_slice();
    assert_eq!(pairs.last().unwrap(), &(auxv::AT_NULL, 0));
    assert!(pairs.contains(&(auxv::AT_PHDR, 0x400040)));
    assert!(pairs.contains(&(auxv::AT_PHENT, 56)));
    assert!(pairs.contains(&(auxv::AT_PHNUM, 3)));
    assert!(pairs.contains(&(auxv::AT_PAGESZ, 4096)));
    assert!(pairs.contains(&(auxv::AT_ENTRY, 0x400000)));
    assert!(pairs.contains(&(auxv::AT_RANDOM, 0x7fff_fffe_fff0)));
    assert!(pairs.contains(&(auxv::AT_EXECFN, 0x7fff_fffe_ffe0)));
    assert!(pairs.contains(&(auxv::AT_PLATFORM, 0x7fff_fffe_ffd0)));
    assert!(pairs.contains(&(auxv::AT_SYSINFO_EHDR, 0x7fff_fffe_0000)));
    assert!(pairs.contains(&(auxv::AT_RSEQ_FEATURE_SIZE, 28)));
    assert!(pairs.contains(&(auxv::AT_RSEQ_ALIGN, 32)));
    assert!(pairs.contains(&(auxv::AT_MINSIGSTKSZ, 2048)));
    let mut buf = [0u8; 1024];
    let n = a.write_to(&mut buf).unwrap();
    assert_eq!(n, pairs.len() * 16);
    assert_eq!(&buf[0..8], &auxv::AT_PHDR.to_le_bytes());
    assert_eq!(&buf[8..16], &0x400040u64.to_le_bytes());
}

#[test]
fn initial_stack_has_argc_argv_envp_auxv_and_alignment() {
    let top = 0x0000_7fff_fffe_0000u64;
    let low = top - 0x2_0000;
    let mut mem = MockMem::new();
    mem.add(low, 0x2_0000, true, true);
    let mut aux = auxv::AuxvInputs::standard();
    aux.phdr = 0x400040;
    aux.phnum = 1;
    aux.entry = 0x400000;
    aux.sysinfo_ehdr = layout::LINUX_VDSO_BASE;
    let random = [
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        0xff, 0x00,
    ];
    struct Sink<'a>(&'a mut MockMem);
    impl<'a> auxv::StackSink for Sink<'a> {
        fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<(), Errno> {
            self.0.write_mut(addr, bytes)
        }
    }
    let out = {
        let mut sink = Sink(&mut mem);
        auxv::build_initial_stack(
            &mut sink,
            top,
            low,
            &[b"hello", b"world"],
            &[b"A=B"],
            &aux,
            &random,
            b"x86_64",
            b"hello",
        )
        .unwrap()
    };
    assert_eq!(out.sp % 16, 0);
    assert!(out.sp >= low);
    assert!(out.sp < top);
    assert_eq!(out.argc, 2);
    assert_eq!(out.sp + 8, out.argv);
    assert!(out.argv < out.envp);
    assert!(out.envp < out.auxv);
    assert!(out.auxv < top);

    let argc = u64::from_le_bytes(mem.region_bytes(out.sp, 8).unwrap().try_into().unwrap());
    assert_eq!(argc, 2);
    let a0 = u64::from_le_bytes(mem.region_bytes(out.argv, 8).unwrap().try_into().unwrap());
    let a1 = u64::from_le_bytes(mem.region_bytes(out.argv + 8, 8).unwrap().try_into().unwrap());
    let a2 = u64::from_le_bytes(mem.region_bytes(out.argv + 16, 8).unwrap().try_into().unwrap());
    assert_eq!(a2, 0);
    assert_eq!(mem.region_bytes(a0, 6).unwrap(), b"hello\0");
    assert_eq!(mem.region_bytes(a1, 6).unwrap(), b"world\0");
    let e0 = u64::from_le_bytes(mem.region_bytes(out.envp, 8).unwrap().try_into().unwrap());
    assert_eq!(mem.region_bytes(e0, 4).unwrap(), b"A=B\0");
    let e1 = u64::from_le_bytes(mem.region_bytes(out.envp + 8, 8).unwrap().try_into().unwrap());
    assert_eq!(e1, 0);

    // Scan auxv for AT_RANDOM, AT_EXECFN, AT_PLATFORM and verify the strings.
    let mut found_random = false;
    let mut found_execfn = false;
    let mut found_platform = false;
    for i in 0..out.auxv_pairs {
        let off = out.auxv + (i as u64) * 16;
        let k = u64::from_le_bytes(mem.region_bytes(off, 8).unwrap().try_into().unwrap());
        let v = u64::from_le_bytes(mem.region_bytes(off + 8, 8).unwrap().try_into().unwrap());
        match k {
            auxv::AT_RANDOM => {
                assert_eq!(mem.region_bytes(v, 16).unwrap(), &random);
                found_random = true;
            }
            auxv::AT_EXECFN => {
                assert_eq!(mem.region_bytes(v, 6).unwrap(), b"hello\0");
                found_execfn = true;
            }
            auxv::AT_PLATFORM => {
                assert_eq!(mem.region_bytes(v, 7).unwrap(), b"x86_64\0");
                found_platform = true;
            }
            _ => {}
        }
    }
    assert!(found_random && found_execfn && found_platform);
}

// ---------------------------------------------------------------------------
// Tests: layout and syscall entry
// ---------------------------------------------------------------------------

#[test]
fn pmm_bitmap_shrink_makes_the_low_window_feasible() {
    assert_eq!(layout::bitmap_bytes(64 * 1024 * 1024 * 1024), 2 * 1024 * 1024);
    assert_eq!(layout::bitmap_bytes(16 * 1024 * 1024 * 1024), 512 * 1024);
    assert_eq!(layout::bitmap_bytes(8 * 1024 * 1024 * 1024), 256 * 1024);
    assert_eq!(
        layout::bitmap_savings(64 * 1024 * 1024 * 1024, 16 * 1024 * 1024 * 1024),
        1536 * 1024
    );
    assert_eq!(
        layout::bitmap_savings(64 * 1024 * 1024 * 1024, 8 * 1024 * 1024 * 1024),
        1792 * 1024
    );
    // The identity-map PD array is 64 * 4 KiB for 64 GiB and 16 * 4 KiB for
    // 16 GiB: another 192 KiB if vmm::PDS is shrunk with the cap.
    assert_eq!(layout::identity_pd_bytes(64 * 1024 * 1024 * 1024), 256 * 1024);
    assert_eq!(layout::identity_pd_bytes(16 * 1024 * 1024 * 1024), 64 * 1024);
    assert_eq!(
        layout::identity_pd_bytes(64 * 1024 * 1024 * 1024)
            - layout::identity_pd_bytes(16 * 1024 * 1024 * 1024),
        192 * 1024
    );
    // Illustrative 64 GiB-cap values; the authoritative current values are
    // printed by kernel_layout_check.py. The invariant is what matters.
    assert_eq!(
        layout::validate_kernel_layout(0x0050_4000, 0x0058_4000),
        Err(layout::LayoutError::KernelAboveFourMiB)
    );
    // A hypothetical 8 GiB-bitmap/PDS projection with headroom.
    assert!(layout::validate_kernel_layout(0x0038_4000, 0x003c_4000).is_ok());
    assert_eq!(layout::pmm_hole(), (0x0040_0000, 0x0100_0000));
    assert!(layout::validate_pmm_hole(0x0040_0000, 0x0100_0000).is_ok());
}

#[test]
fn low_pml4_plan_and_user_vm_plan_are_consistent() {
    assert!(layout::LOW_PML4_PLAN.is_consistent());
    assert_eq!(layout::pml4_index(0x0040_0000), 0);
    assert_eq!(layout::pd_index(0x0040_0000), 2);
    assert_eq!(layout::pd_index(0x00ff_ffff), 7);
    assert_eq!(layout::pd_index(0x0100_0000), 8);
    assert_eq!(layout::pml4_index(layout::LINUX_MMAP_BASE), 254);
    assert_eq!(layout::pml4_index(layout::LINUX_STACK_TOP), 255);
    assert!(layout::is_high_user_slot(layout::LINUX_STACK_TOP));
    assert!(!layout::is_high_user_slot(0x400000));
    let plan = layout::LOW_STATIC_PLAN;
    assert!(plan.validate().is_ok());
    assert_eq!(plan.stack_bottom(), layout::LINUX_STACK_TOP - layout::LINUX_STACK_SIZE);
    assert!(layout::validate_user_range(0x400000, 0x1000).is_ok());
    assert!(layout::validate_user_range(0x0000_8000_0000_0000, 1).is_err());
}

#[test]
fn syscall_entry_contract_is_correct_for_ferrum_gdt() {
    // user DS 0x18, user CS 0x20 (gdt.rs); STAR high = 0x10 so SYSRET yields
    // 0x18|3 and 0x20|3.
    assert_eq!(layout::FERRUM_STAR, (0x10u64 << 48) | (0x08u64 << 32));
    assert_eq!(layout::SYSCALL_FMASK, 0x4_0700);
    assert_eq!(layout::EFER_SCE, 1);
    assert!(layout::valid_fs_base(0x0000_7f00_0000_1000));
    assert!(!layout::valid_fs_base(0x0000_8000_0000_0000));
}

// ---------------------------------------------------------------------------
// Tests: signals
// ---------------------------------------------------------------------------

#[test]
fn signal_validation_matches_linux_rules() {
    assert!(signal::validate_rt_sigaction(1, 8).is_ok());
    assert!(signal::validate_rt_sigaction(34, 8).is_ok());
    assert_eq!(
        signal::validate_rt_sigaction(0, 8),
        Err(signal::SignalError::BadSignal)
    );
    assert_eq!(
        signal::validate_rt_sigaction(9, 8),
        Err(signal::SignalError::Uncatchable)
    );
    assert_eq!(
        signal::validate_rt_sigaction(10, 4),
        Err(signal::SignalError::BadSetSize)
    );
    assert!(signal::validate_rt_sigprocmask(0, 8).is_ok());
    assert!(signal::validate_rt_sigprocmask(2, 8).is_ok());
    assert_eq!(
        signal::validate_rt_sigprocmask(3, 8),
        Err(signal::SignalError::BadHow)
    );
    assert_eq!(core::mem::size_of::<signal::KernelSigAction>(), 32);
    assert_eq!(signal::GLIBC_SIGACTION_SIZE, 152);
    assert_eq!(core::mem::size_of::<signal::StackT>(), 24);
    let mut s = signal::SigSet::empty();
    s.add(2);
    s.add(64);
    assert!(s.contains(2) && s.contains(64) && !s.contains(3));
    s.remove(2);
    assert!(!s.contains(2));
    assert_eq!(signal::glibc_signum(32), 0);
    assert_eq!(signal::glibc_signum(34), 34);
}

// ---------------------------------------------------------------------------
// Tests: fd table and proc classification
// ---------------------------------------------------------------------------

#[test]
fn fd_table_lowest_free_dup_and_cloexec() {
    let mut t = FdTable::new();
    assert_eq!(t.install(FdEntry::new(fd::KIND_FILE, 7, 0)).unwrap(), 0);
    assert_eq!(t.install(FdEntry::new(fd::KIND_FILE, 8, 0)).unwrap(), 1);
    assert_eq!(t.install(FdEntry::new(fd::KIND_FILE, 9, 0)).unwrap(), 2);
    assert_eq!(t.lowest_free().unwrap(), 3);
    assert!(t.close(1).is_ok());
    assert_eq!(t.lowest_free().unwrap(), 1);
    assert_eq!(t.dup_from(0, 0, true).unwrap(), 1);
    assert!(t.get(1).unwrap().close_on_exec());
    assert_eq!(t.dup2(0, 2, false).unwrap().unwrap().object, 9);
    assert_eq!(t.dup2(0, 0, false).unwrap(), None);
    assert_eq!(t.dup2(0, 0, true), Err(Errno::EINVAL));
    assert_eq!(t.dup_from(99, 0, false), Err(Errno::EBADF));
    assert_eq!(t.close(99), Err(Errno::EBADF));
    assert!(t.get(2).unwrap().kind == fd::KIND_FILE);
    let closed = t.exec_close();
    assert!(closed[1].1.close_on_exec());
    assert!(!closed[0].1.used);
    t.set_cloexec(2, true).unwrap();
    assert!(t.get_cloexec(2).unwrap());
}

#[test]
fn fd_table_close_range_and_standard_streams() {
    let mut t = fd::standard_table();
    assert_eq!(t.count_used(), 3);
    assert!(t.get(0).unwrap().kind == fd::KIND_CONSOLE_IN);
    assert!(t.get(1).unwrap().kind == fd::KIND_CONSOLE_OUT);
    assert_eq!(t.install(FdEntry::new(fd::KIND_EVENTFD, 4, 0)).unwrap(), 3);
    t.close_range(3, 3, 0).unwrap();
    assert!(t.get(3).is_err());
    assert_eq!(t.install(FdEntry::new(fd::KIND_EVENTFD, 5, 0)).unwrap(), 3);
    t.close_range(0, 3, 4).unwrap();
    assert!(t.get(0).unwrap().close_on_exec());
    assert!(t.get(3).unwrap().close_on_exec());
    assert_eq!(fd::open_access(abi::O_RDONLY).unwrap(), (true, false));
    assert_eq!(fd::open_access(abi::O_RDWR).unwrap(), (true, true));
}

#[test]
fn proc_sys_dev_classification_uses_components() {
    assert_eq!(proc::classify(b"/proc/self/maps"), proc::FsClass::Proc);
    assert_eq!(proc::classify(b"/proc"), proc::FsClass::Proc);
    assert_eq!(proc::classify(b"/process"), proc::FsClass::Root);
    assert_eq!(proc::classify(b"/sys/class/net"), proc::FsClass::Sys);
    assert_eq!(proc::classify(b"/system"), proc::FsClass::Root);
    assert_eq!(proc::classify(b"/dev/urandom"), proc::FsClass::Dev);
    assert_eq!(proc::classify(b"/devices"), proc::FsClass::Root);
    assert_eq!(proc::classify(b"/usr/lib/firefox/firefox"), proc::FsClass::Root);
    assert!(proc::REQUIRED_PROC.contains(&b"/proc/self/auxv".as_slice()));
    assert!(proc::REQUIRED_DEV.iter().any(|d| d.0 == b"/dev/urandom"));
    assert_eq!(
        proc::fd_link_target(1, None),
        Some(b"/dev/console".as_slice())
    );
    assert_eq!(
        proc::fd_link_target(7, Some(b"/tmp/x".as_slice())),
        Some(b"/tmp/x".as_slice())
    );
}

// ---------------------------------------------------------------------------
// Tests: ABI wire sizes
// ---------------------------------------------------------------------------

#[test]
fn abi_wire_sizes_match_x86_64_linux() {
    use core::mem::size_of;
    assert_eq!(size_of::<abi::Stat>(), 144);
    assert_eq!(size_of::<abi::Statx>(), 256);
    assert_eq!(size_of::<abi::EpollEvent>(), 12);
    assert_eq!(size_of::<abi::Dirent64>(), 19);
    assert_eq!(size_of::<abi::UtsName>(), 390);
    assert_eq!(size_of::<abi::SysInfo>(), 112);
    assert_eq!(size_of::<abi::CloneArgs>(), 88);
    assert_eq!(size_of::<abi::Rseq>(), 32);
    assert_eq!(size_of::<abi::Msghdr>(), 56);
    assert_eq!(size_of::<abi::SockaddrUn>(), 110);
    assert!(abi::LAYOUTS_CHECKED);
    assert_eq!(abi::SYSINFO_LOAD_SCALE, 65536);
}

#[test]
fn cli_summary() {
    // A single line the run script can grep, so the report can quote the
    // exact number of tests without parsing the whole log.
    println!(
        "linux_abi host tests: {} syscall numbers, {} validated specs, {} proc paths, {} dev nodes",
        numbers::SYSCALLS.len(),
        dispatcher::SPECS.len(),
        proc::REQUIRED_PROC.len(),
        proc::REQUIRED_DEV.len()
    );
}
