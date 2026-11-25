//! FerrumOS native authentication primitives.
//!
//! This module is `core`-only (no `std`, no `alloc`, no libc, no third-party
//! crates) so the same source compiles into freestanding native programs and
//! into the host test harness:
//!
//! * [`blake2b`] - clean-room RFC 7693 BLAKE2b.
//! * [`argon2`] - clean-room RFC 9106 Argon2id v1.3 with caller-provided work
//!   memory (no allocation, single-threaded lane fill).
//! * [`phc`] - strict `$argon2id$v=19$m=...,t=...,p=...$salt$tag` encoding,
//!   cost policy and constant-time verification.
//! * [`ct`] - constant-time byte compare and best-effort volatile wipe.
//! * [`shadow`] - strict nine-field `/etc/shadow` parser/writer, lock/expiry
//!   state, mode policy and the atomic tmp+rename contract.
//! * [`pam`] - bounded `/etc/pam.d/{login,su,passwd}`-shaped parser and
//!   Linux-PAM control evaluator for the static module set.
//!
//! Scope honesty: these are primitives.  The integrated image wires them into
//! native `login`, setuid `/disk/bin/su` and `/disk/bin/passwd`, the kernel
//! 98-101 credential/session/audit calls and the writable `/disk/etc` seed.
//! This module does not provide a libpam ABI, dlopen, LSM, TPM/keychain or
//! user namespaces.  The PAM-shaped parser is host-tested data, not a guest
//! PAM execution engine; see [`pam::GUEST_AUTH_BLOCK`].

pub mod argon2;
pub mod blake2b;
pub mod ct;
pub mod pam;
pub mod phc;
pub mod shadow;
