//! Linux x86_64 ABI compatibility layer for FerrumOS.
//!
//! **Status: host-side ABI models plus the live ELF validator.**  The live
//! Linux `syscall` dispatch is in `kernel/src/linux.rs`; only
//! [`elf`] validation is called by the loader.  The other modules document and
//! test wire formats and are not a second dispatch path.
//!
//! The module is `no_std`, allocation-free and has no architecture
//! instructions.  It is compiled directly by `compat/hosttest.rs` as an
//! ordinary std test binary, and it is written so the same files compile as a
//! kernel module (`core` only, no `std`, no `alloc`).
//!
//! What is here:
//!
//! * [`numbers`] — the x86_64 syscall number table and common constants;
//! * [`errno`] — Linux errno values and the one-way `Result` -> `rax` rule;
//! * [`dispatcher`] — `LinuxSyscall`, `UserMemory`, per-syscall signatures
//!   and pre-handler pointer/length validation;
//! * [`abi`] — wire-format structures and constants (stat, statx,
//!   epoll_event, clone_args, sockets, mmap, futex, rseq, ...);
//! * [`admin`] — administrative wire formats (itimers, `struct timex`,
//!   quota commands, reboot magic, ioprio, `syslog` actions and the
//!   `statmount`/`listmount` request/response layout);
//! * [`elf`] — Linux ELF64 header/program-header validation, including
//!   `ET_DYN`, `PT_INTERP` and `AT_PHDR` derivation;
//! * [`auxv`] — `AT_*` keys, vector builder and the initial `argc/argv/envp/
//!   auxv` stack layout;
//! * [`layout`] — the concrete 4..16 MiB low-window PML4 plan, the
//!   `syscall`-entry MSR contract, TLS/FS base rules and the stack/vDSO
//!   addresses;
//! * [`namespace`] — mount/UTS/PID/IPC namespace flags, nsfs path grammar
//!   and descriptor encoding (the kernel implementation is in `linux.rs`);
//! * [`signal`] — signal numbers, `rt_sigaction`, `rt_sigprocmask`,
//!   `sigaltstack` and the x86_64 signal-frame layout;
//! * [`fd`] — a process-wide fd table model with `dup`, `dup3`, `CLOEXEC`
//!   and lowest-free allocation;
//! * [`proc`] — synthetic `/proc`, `/sys`, `/dev` policy and the minimum
//!   paths glibc/GTK/Firefox probe;
//! * [`caps`] — Linux capability numbers, `__user_cap_data_struct` layout and
//!   the `capset`/exec transition rules (the live per-thread table and the
//!   `capget`/`capset` syscalls are in `kernel/src/linux.rs`);
//! * [`keys`] — keyring permission bits, `KEYCTL_*` commands and `KEY_SPEC_*`
//!   ids (the live key table and `add_key`/`request_key`/`keyctl` are in
//!   `kernel/src/linux.rs`).
//!
//! See `compat/docs/LINUX_ABI_DESIGN.md` for the full design and
//! `compat/docs/FIREFOX_FEASIBILITY.md` for the dependency/blocker report.

#![allow(dead_code)]
#![allow(non_snake_case)]
#![allow(unused_imports)]

pub mod abi;
pub mod admin;
pub mod auxv;
pub mod caps;
pub mod dispatcher;
pub mod elf;
pub mod errno;
pub mod fd;
pub mod keys;
pub mod layout;
pub mod namespace;
pub mod numbers;
pub mod proc;
pub mod signal;

pub use dispatcher::{
    dispatch, is_canonical, is_user_range, spec, validate_args, ArgType, LinuxRegs, LinuxSyscall,
    SyscallSpec, UserMemory,
};
pub use elf::{validate as validate_elf, ElfError, ElfImage, LoadPolicy};
pub use errno::{Errno, Result};
