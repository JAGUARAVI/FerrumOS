// secprobe: native ABI gate probe for the security regression suite.
//
// A native task may use the `syscall` instruction (ABI v2), but it must be
// dispatched through the *native* table.  Before the fix, the shared entry
// path could fall through to the Linux dispatcher, so Linux `pread64`
// (nr 17) was reachable from a native binary and could overwrite the kernel.
#![no_std]
#![no_main]

include!("../userlib.rs");

unsafe fn linux_nr318() -> isize {
    let ret: isize;
    core::arch::asm!(
        "syscall",
        inlateout("rax") 318usize => ret,
        out("rcx") _,
        out("r11") _,
        options(nostack)
    );
    ret
}

unsafe fn linux_nr17_as_pread() -> isize {
    // rax=17 (Linux pread64), fd=3, buf=0x100000, len=17, off=0.
    // On the fixed kernel this is native SYS_STAT(3, 0x100000, 17) and must
    // fail without touching kernel memory.
    let ret: isize;
    core::arch::asm!(
        "syscall",
        inlateout("rax") 17usize => ret,
        in("rdi") 3usize,
        in("rsi") 0x10_0000usize,
        in("rdx") 17usize,
        in("r10") 0usize,
        out("rcx") _,
        out("r11") _,
        options(nostack)
    );
    ret
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let a = unsafe { linux_nr318() };
    let b = unsafe { linux_nr17_as_pread() };
    println!(
        "secprobe: syscall318={} syscall17={}",
        Dec(a as i64),
        Dec(b as i64)
    );
    // -8 is native ENOSYS; nr 17 must not return 17 (which would mean the
    // Linux pread64 path copied a file over kernel address 0x100000).
    if a == -8 && b != 17 {
        0
    } else {
        1
    }
}
