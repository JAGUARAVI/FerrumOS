//! Native ABI numbers, structures and raw call helpers.
//!
//! Everything here is a direct mirror of `kernel/src/syscall.rs` and
//! `user/userlib.rs`.  Keeping one module for it means a number can only be
//! wrong in one place, and `tests/sdk` cross-checks the table against the
//! kernel source.


// ---------------------------------------------------------------------------
// Syscall numbers (native table; NOT Linux numbers)
// ---------------------------------------------------------------------------

pub const SYS_EXIT: usize = 0;
pub const SYS_WRITE: usize = 1;
pub const SYS_READ: usize = 2;
pub const SYS_GETPID: usize = 3;
pub const SYS_YIELD: usize = 4;
pub const SYS_SLEEP: usize = 5;
pub const SYS_UPTIME: usize = 6;
pub const SYS_BRK: usize = 7;
pub const SYS_OPEN: usize = 8;
pub const SYS_CLOSE: usize = 9;
pub const SYS_TICKS: usize = 10;
pub const SYS_GETPPID: usize = 11;
pub const SYS_UNAME: usize = 12;
pub const SYS_KILL: usize = 13;
pub const SYS_WAIT: usize = 14;
pub const SYS_SPAWN: usize = 15;
pub const SYS_READDIR: usize = 16;
pub const SYS_STAT: usize = 17;
pub const SYS_TIME: usize = 18;
pub const SYS_INFO: usize = 19;
pub const SYS_MMAP: usize = 23;
pub const SYS_MUNMAP: usize = 24;
pub const SYS_PIPE: usize = 25;
pub const SYS_RANDOM: usize = 26;
pub const SYS_MKDIR: usize = 29;
pub const SYS_UNLINK: usize = 30;
pub const SYS_RENAME: usize = 42;
pub const SYS_LSEEK: usize = 45;
pub const SYS_FSTAT: usize = 46;
pub const SYS_FTRUNCATE: usize = 47;
pub const SYS_RMDIR: usize = 48;
pub const SYS_CHMOD: usize = 49;
pub const SYS_DUP2: usize = 54;
pub const SYS_SPAWN_EX: usize = 55;
pub const SYS_EXEC: usize = 56;
pub const SYS_CLOCK_GETTIME: usize = 77;
pub const SYS_STAT_META: usize = 105;

// Errno values (negative returns).
//
// NOTE: the shared VFS reports `Error::NotFound` as -2, which collides with
// `ENOMEM`; `stat` maps it to `ENOENT` (-3) but `open`/`unlink`/`mkdir`/
// `rename` return -2.  Use `is_missing()` rather than comparing to `ENOENT`
// alone.  See docs/SYSCALL_ABI.md "Known collision".
pub const EINVAL: isize = -1;
pub const ENOMEM: isize = -2;
pub const ENOENT: isize = -3;
pub const EBADF: isize = -4;
pub const EFAULT: isize = -5;
pub const EAGAIN: isize = -6;
pub const EINTR: isize = -7;
pub const ENOSYS: isize = -8;
pub const EEXIST: isize = -9;
pub const EACCES: isize = -13;

/// True for both spellings of "path does not exist" in this ABI.
pub const fn is_missing(e: isize) -> bool {
    e == ENOENT || e == ENOMEM
}

// open flags.
pub const O_RDONLY: usize = 0;
pub const O_WRONLY: usize = 0o1;
pub const O_RDWR: usize = 0o2;
pub const O_CREAT: usize = 0x40;
pub const O_TRUNC: usize = 0x200;
pub const O_APPEND: usize = 0x400;
pub const O_DIRECTORY: usize = 0x10000;

pub const SEEK_SET: usize = 0;
pub const SEEK_CUR: usize = 1;
pub const SEEK_END: usize = 2;

/// Native SYS_MMAP protection bits: bit 0 writable, bit 1 executable.
pub const MMAP_WRITE: u32 = 0x1;
pub const MMAP_EXEC: u32 = 0x2;

pub const CLOCK_REALTIME: usize = 0;
pub const CLOCK_MONOTONIC: usize = 1;

// ---------------------------------------------------------------------------
// Wire structures
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FsStat {
    pub size: u64,
    pub kind: u32,
    pub _pad: u32,
}

impl FsStat {
    pub const fn zeroed() -> Self {
        FsStat { size: 0, kind: 0, _pad: 0 }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct FsMeta {
    pub version: u32,
    pub total_size: u32,
    pub ino: u64,
    pub size: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub blocks: u32,
    pub kind: u32,
    pub flags: u32,
}

impl FsMeta {
    pub const fn zeroed() -> Self {
        FsMeta {
            version: 1,
            total_size: core::mem::size_of::<FsMeta>() as u32,
            ino: 0,
            size: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            mode: 0,
            uid: 0,
            gid: 0,
            nlink: 0,
            blocks: 0,
            kind: 0,
            flags: 0,
        }
    }
}

const _: () = assert!(core::mem::size_of::<FsMeta>() == 80);
const _: () = assert!(core::mem::size_of::<FsStat>() == 16);

/// One `SYS_READDIR` entry at the v2 stride (272 bytes).
///
/// v0/v1 were 80 bytes with a 64-byte name, which made every FFS2 name over 63
/// bytes list as a truncated prefix.  v2 carries the full 255-byte name and
/// selects its stride through the `READDIR_V2` bit in `SYS_READDIR`'s `max`
/// argument; a plain count gets the legacy 80-byte records back.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Dirent {
    pub name: [u8; 256],
    pub kind: u8,
    /// `DIRENT_VERSION` (`2`) at this stride.
    pub version: u8,
    pub _pad: [u8; 2],
    pub node: u32,
    pub size: u64,
}

/// `SYS_READDIR` `max` flag selecting 272-byte v2 records.
pub const READDIR_V2: usize = 1 << 31;

impl Dirent {
    pub const fn zeroed() -> Self {
        Dirent {
            name: [0; 256],
            kind: 0,
            version: 2,
            _pad: [0; 2],
            node: 0,
            size: 0,
        }
    }
    pub fn name_bytes(&self) -> &[u8] {
        let n = self.name.iter().position(|&b| b == 0).unwrap_or(256);
        &self.name[..n]
    }
    pub fn is_dir(&self) -> bool {
        self.kind == 1
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Timespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExecString {
    pub ptr: usize,
    pub len: usize,
}

#[repr(C)]
pub struct ExecReq {
    pub path_ptr: usize,
    pub path_len: usize,
    pub argv_ptr: usize,
    pub argc: usize,
    pub envp_ptr: usize,
    pub envc: usize,
    pub flags: u32,
    pub _pad: u32,
}

pub const EXEC_MAX_STRINGS: usize = 64;
pub const EXEC_MAX_STRING_LEN: usize = 4096;

// ---------------------------------------------------------------------------
// Raw entry
// ---------------------------------------------------------------------------
//
// The Rust crate calls the *same* assembly stubs as the C library
// (`ferrum_syscall0..6` in lib/src/syscall.S) instead of inlining `syscall`
// itself.  Two reasons:
//
//   1. one ABI implementation, so a fix to the register mapping cannot drift
//      between languages;
//   2. the ELF guard can require every `syscall` instruction in the image to
//      live inside those stubs, which is a much stronger check than pattern
//      matching immediates.
extern "C" {
    pub fn ferrum_syscall0(nr: isize) -> isize;
    pub fn ferrum_syscall1(nr: isize, a1: isize) -> isize;
    pub fn ferrum_syscall2(nr: isize, a1: isize, a2: isize) -> isize;
    pub fn ferrum_syscall3(nr: isize, a1: isize, a2: isize, a3: isize) -> isize;
    pub fn ferrum_syscall4(nr: isize, a1: isize, a2: isize, a3: isize, a4: isize) -> isize;
    pub fn ferrum_syscall5(
        nr: isize,
        a1: isize,
        a2: isize,
        a3: isize,
        a4: isize,
        a5: isize,
    ) -> isize;
    pub fn ferrum_syscall6(
        nr: isize,
        a1: isize,
        a2: isize,
        a3: isize,
        a4: isize,
        a5: isize,
        a6: isize,
    ) -> isize;
}

#[inline(always)]
pub unsafe fn syscall0(nr: usize) -> isize {
    ferrum_syscall0(nr as isize)
}

#[inline(always)]
pub unsafe fn syscall1(nr: usize, a1: usize) -> isize {
    ferrum_syscall1(nr as isize, a1 as isize)
}

#[inline(always)]
pub unsafe fn syscall2(nr: usize, a1: usize, a2: usize) -> isize {
    ferrum_syscall2(nr as isize, a1 as isize, a2 as isize)
}

#[inline(always)]
pub unsafe fn syscall3(nr: usize, a1: usize, a2: usize, a3: usize) -> isize {
    ferrum_syscall3(nr as isize, a1 as isize, a2 as isize, a3 as isize)
}

#[inline(always)]
pub unsafe fn syscall4(nr: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    ferrum_syscall4(nr as isize, a1 as isize, a2 as isize, a3 as isize, a4 as isize)
}

/// Exit the current process.  Never returns.
pub fn exit(code: i32) -> ! {
    unsafe {
        syscall1(SYS_EXIT, code as usize);
    }
    loop {
        core::hint::spin_loop();
    }
}
