//! Compile-only check that `kernel/src/linux_abi/` is a valid `no_std` module
//! for the kernel target.  Run with `compat/check-no-std.sh`.
//!
//! This deliberately does not reference any FerrumOS kernel module: the point
//! is to prove the new files use only `core` (no `std`, no `alloc`) before the
//! lead adds `mod linux_abi;` to `kernel/src/main.rs`.

#![no_std]
#![allow(dead_code)]

#[path = "../kernel/src/linux_abi/mod.rs"]
pub mod linux_abi;

/// Force monomorphization of the public API so the compiler type-checks it.
pub fn force_api() -> (usize, usize, usize, bool) {
    use linux_abi::auxv::AuxvInputs;
    use linux_abi::elf::LoadPolicy;
    use linux_abi::errno::Errno;
    (
        linux_abi::numbers::SYSCALLS.len(),
        linux_abi::dispatcher::SPECS.len(),
        core::mem::size_of::<linux_abi::abi::Stat>(),
        AuxvInputs::standard().pagesz == 4096 && LoadPolicy::LINUX_USER.max_user > 0
            && Errno::EFAULT.as_i64() == -14,
    )
}
