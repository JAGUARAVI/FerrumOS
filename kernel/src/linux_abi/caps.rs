//! Linux capability sets: numbers, wire format and transition rules.
//!
//! This module is pure data and pure functions so it compiles both in the
//! kernel and in `compat/hosttest.rs`.  The live per-thread capability table
//! and the `capget`/`capset` syscalls are in `kernel/src/linux.rs`; the rules
//! here are the ones that table applies.
//!
//! FerrumOS keeps five sets per Linux thread: effective, permitted,
//! inheritable, bounding and ambient.  There are no file capabilities and no
//! user namespaces, so an exec by `euid == 0` grants the full bounding set and
//! an exec by a non-root uid leaves the empty set (ambient cleared).  The
//! classic DAC checks in `kernel/src/cred.rs` still use `euid == 0`; the
//! capability sets below gate `capset`, the bounding set and the syscalls that
//! explicitly ask for a capability (`setfsuid`/`setfsgid`, seccomp filter
//! installs).

pub const CAP_CHOWN: u32 = 0;
pub const CAP_DAC_OVERRIDE: u32 = 1;
pub const CAP_DAC_READ_SEARCH: u32 = 2;
pub const CAP_FOWNER: u32 = 3;
pub const CAP_FSETID: u32 = 4;
pub const CAP_KILL: u32 = 5;
pub const CAP_SETGID: u32 = 6;
pub const CAP_SETUID: u32 = 7;
pub const CAP_SETPCAP: u32 = 8;
pub const CAP_LINUX_IMMUTABLE: u32 = 9;
pub const CAP_NET_BIND_SERVICE: u32 = 10;
pub const CAP_NET_BROADCAST: u32 = 11;
pub const CAP_NET_ADMIN: u32 = 12;
pub const CAP_NET_RAW: u32 = 13;
pub const CAP_IPC_LOCK: u32 = 14;
pub const CAP_IPC_OWNER: u32 = 15;
pub const CAP_SYS_MODULE: u32 = 16;
pub const CAP_SYS_RAWIO: u32 = 17;
pub const CAP_SYS_CHROOT: u32 = 18;
pub const CAP_SYS_PTRACE: u32 = 19;
pub const CAP_SYS_PACCT: u32 = 20;
pub const CAP_SYS_ADMIN: u32 = 21;
pub const CAP_SYS_BOOT: u32 = 22;
pub const CAP_SYS_NICE: u32 = 23;
pub const CAP_SYS_RESOURCE: u32 = 24;
pub const CAP_SYS_TIME: u32 = 25;
pub const CAP_SYS_TTY_CONFIG: u32 = 26;
pub const CAP_MKNOD: u32 = 27;
pub const CAP_LEASE: u32 = 28;
pub const CAP_AUDIT_WRITE: u32 = 29;
pub const CAP_AUDIT_CONTROL: u32 = 30;
pub const CAP_SETFCAP: u32 = 31;
pub const CAP_MAC_OVERRIDE: u32 = 32;
pub const CAP_MAC_ADMIN: u32 = 33;
pub const CAP_SYSLOG: u32 = 34;
pub const CAP_WAKE_ALARM: u32 = 35;
pub const CAP_BLOCK_SUSPEND: u32 = 36;
pub const CAP_AUDIT_READ: u32 = 37;
pub const CAP_PERFMON: u32 = 38;
pub const CAP_BPF: u32 = 39;
pub const CAP_CHECKPOINT_RESTORE: u32 = 40;

/// Highest capability number Linux 6.x defines.
pub const CAP_LAST_CAP: u32 = CAP_CHECKPOINT_RESTORE;
/// Number of capability bits carried in the 64-bit kernel sets.
const CAP_BITS: u32 = CAP_LAST_CAP + 1;
/// `(1 << 41) - 1`: every defined capability.
pub const CAP_FULL_SET: u64 = (1u64 << CAP_BITS) - 1;
pub const CAP_EMPTY_SET: u64 = 0;

// `_LINUX_CAPABILITY_VERSION_*` values.  Version 2 and 3 share a
// `__user_cap_data_struct` layout; version 3 splits 64 bits over two words.
pub const LINUX_CAPABILITY_VERSION_1: u32 = 0x1998_0330;
pub const LINUX_CAPABILITY_VERSION_2: u32 = 0x2007_1026;
pub const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
/// `_LINUX_CAPABILITY_U32S_1` / `_3`; version 2 uses two words as well.
pub const CAP_U32S_V1: usize = 1;
pub const CAP_U32S_V23: usize = 2;

/// `struct __user_cap_header_struct` (8 bytes) and
/// `struct __user_cap_data_struct` (12 bytes).
pub const CAP_HEADER_SIZE: usize = 8;
pub const CAP_DATA_SIZE: usize = 12;

/// Which u32-array layout a header version selects.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CapVersion {
    V1,
    V2,
    V3,
}

impl CapVersion {
    pub fn from_raw(version: u32) -> Option<CapVersion> {
        match version {
            LINUX_CAPABILITY_VERSION_1 => Some(CapVersion::V1),
            LINUX_CAPABILITY_VERSION_2 => Some(CapVersion::V2),
            LINUX_CAPABILITY_VERSION_3 => Some(CapVersion::V3),
            _ => None,
        }
    }

    pub fn words(self) -> usize {
        match self {
            CapVersion::V1 => CAP_U32S_V1,
            CapVersion::V2 | CapVersion::V3 => CAP_U32S_V23,
        }
    }
}

/// One thread's capability sets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CapSets {
    pub effective: u64,
    pub permitted: u64,
    pub inheritable: u64,
    pub bounding: u64,
    pub ambient: u64,
}

impl CapSets {
    pub const EMPTY: CapSets = CapSets {
        effective: 0,
        permitted: 0,
        inheritable: 0,
        bounding: 0,
        ambient: 0,
    };

    /// A fresh root thread: full effective/permitted/bounding, nothing
    /// inheritable or ambient (Linux `cap_bprm_creds_from_file` for uid 0).
    pub const ROOT: CapSets = CapSets {
        effective: CAP_FULL_SET,
        permitted: CAP_FULL_SET,
        inheritable: 0,
        bounding: CAP_FULL_SET,
        ambient: 0,
    };

    /// The state a non-root thread gets from an exec without file
    /// capabilities: only the ambient set survives, and it must be a subset
    /// of permitted, so it collapses to the empty set.
    pub const fn nonroot_exec() -> CapSets {
        CapSets {
            effective: 0,
            permitted: 0,
            inheritable: 0,
            bounding: CAP_FULL_SET,
            ambient: 0,
        }
    }

    pub fn has_effective(&self, cap: u32) -> bool {
        cap <= CAP_LAST_CAP && self.effective & (1u64 << cap) != 0
    }

    pub fn in_bounding(&self, cap: u32) -> bool {
        cap <= CAP_LAST_CAP && self.bounding & (1u64 << cap) != 0
    }

    /// Bits above `CAP_LAST_CAP` are not capabilities; Linux ignores them in
    /// the data words rather than failing the call.
    fn masked(bits: u64) -> u64 {
        bits & CAP_FULL_SET
    }

    /// Encode one data word: `(effective, permitted, inheritable)` low 32 bits
    /// for version 1/2, or word 0/1 for version 3.
    pub fn encode_word(&self, word: usize) -> (u32, u32, u32) {
        let shift = word * 32;
        (
            ((self.effective >> shift) & 0xffff_ffff) as u32,
            ((self.permitted >> shift) & 0xffff_ffff) as u32,
            ((self.inheritable >> shift) & 0xffff_ffff) as u32,
        )
    }

    /// Decode the capability bits a `capget` v2/v3 word conveys.
    pub fn decode_words(words: &[(u32, u32, u32)]) -> (u64, u64, u64) {
        let mut effective = 0u64;
        let mut permitted = 0u64;
        let mut inheritable = 0u64;
        for (i, (e, p, n)) in words.iter().enumerate() {
            let shift = (i * 32) as u32;
            effective |= (*e as u64) << shift;
            permitted |= (*p as u64) << shift;
            inheritable |= (*n as u64) << shift;
        }
        (effective, permitted, inheritable)
    }
}

/// Why a `capset` is refused; maps to the Linux errno in `linux.rs`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CapError {
    /// `P'(effective) & ~P'(permitted)`, or inheritable growth without
    /// `CAP_SETPCAP`: Linux returns `EPERM` for both.
    Perm,
}

/// `cap_capset` transition rules (security/commoncap.c), without the
/// bounding-set clamp (there is no exec here).
///
/// * `P'(effective)` must be a subset of `P'(permitted)`.
/// * `P'(inheritable)` must be a subset of `P(inheritable) | P(permitted)`.
/// * Without `CAP_SETPCAP` in the old effective set, permitted and
///   inheritable may not grow.
/// The returned sets always clamp to the bounding set like `cap_capset`'s
/// caller does on exec.
pub fn capset_transition(old: &CapSets, new_e: u64, new_p: u64, new_i: u64) -> Result<CapSets, CapError> {
    let e = CapSets::masked(new_e);
    let p = CapSets::masked(new_p);
    let i = CapSets::masked(new_i);
    if e & !p != 0 {
        return Err(CapError::Perm);
    }
    if i & !(old.inheritable | old.permitted) != 0 {
        return Err(CapError::Perm);
    }
    if !old.has_effective(CAP_SETPCAP)
        && (p & !old.permitted != 0 || i & !old.inheritable != 0)
    {
        return Err(CapError::Perm);
    }
    Ok(CapSets {
        effective: e,
        permitted: p,
        inheritable: i,
        bounding: old.bounding,
        ambient: old.ambient & p & i,
    })
}

/// Reconcile a stored set with a credential change observed later in time.
///
/// The kernel keeps capabilities beside the credentials instead of inside
/// `cred::Cred` (the classic DAC code owns that struct), so the state is
/// brought up to date lazily: `snapshot_euid` is the euid the sets were last
/// reconciled against, and `exec` says the task installed a new address space
/// since then.
///
/// * A root exec or a transition back to euid 0 restores `P = E = bounding`.
/// * Leaving uid 0 (setuid family or non-root exec) drops `E` and `P` and
///   clears the ambient set.
/// * `PR_SET_KEEPCAPS` is not implemented, matching that last rule.
pub fn reconcile(old: &CapSets, snapshot_euid: u32, euid: u32, exec: bool) -> CapSets {
    if euid == 0 {
        if exec || snapshot_euid != 0 {
            return CapSets {
                effective: old.bounding,
                permitted: old.bounding,
                inheritable: old.inheritable,
                bounding: old.bounding,
                ambient: old.ambient & old.bounding,
            };
        }
        return *old;
    }
    if exec {
        // No file capabilities: after an exec by a non-root uid the permitted
        // and effective sets are exactly the ambient set (which is also the
        // only part of the inheritable set the file can contribute to).
        let amb = old.ambient & old.inheritable;
        return CapSets {
            effective: amb,
            permitted: amb,
            inheritable: old.inheritable,
            bounding: old.bounding,
            ambient: amb,
        };
    }
    if snapshot_euid == 0 {
        return CapSets {
            effective: 0,
            permitted: 0,
            inheritable: old.inheritable,
            bounding: old.bounding,
            ambient: 0,
        };
    }
    *old
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_and_nonroot_initial_sets() {
        assert_eq!(CapSets::ROOT.effective, CAP_FULL_SET);
        assert!(CapSets::ROOT.has_effective(CAP_SYS_ADMIN));
        assert_eq!(CapSets::nonroot_exec().effective, 0);
        assert!(CapSets::nonroot_exec().in_bounding(CAP_SETUID));
    }

    #[test]
    fn capset_cannot_raise_without_setpcap() {
        let mut old = CapSets::ROOT;
        old.effective = 0; // CAP_SETPCAP not effective
        assert_eq!(
            capset_transition(&old, 0, CAP_FULL_SET, 0),
            Err(CapError::Perm)
        );
        // Raising effective within permitted is allowed.
        let st = capset_transition(&old, 1 << CAP_CHOWN, CAP_FULL_SET, 0).unwrap();
        assert!(st.has_effective(CAP_CHOWN));
        // Effective outside permitted is EPERM.
        assert_eq!(
            capset_transition(&old, 1 << CAP_CHOWN, 0, 0),
            Err(CapError::Perm)
        );
        // Inheritable growth is refused without CAP_SETPCAP.
        assert_eq!(
            capset_transition(&old, 0, CAP_FULL_SET, 1 << CAP_KILL),
            Err(CapError::Perm)
        );
    }

    #[test]
    fn dropping_caps_is_always_allowed() {
        let old = CapSets::ROOT;
        let st = capset_transition(&old, 0, 0, 0).unwrap();
        assert_eq!(st, CapSets { effective: 0, permitted: 0, inheritable: 0, bounding: CAP_FULL_SET, ambient: 0 });
    }

    #[test]
    fn reconcile_uid_transitions() {
        let root = CapSets::ROOT;
        let dropped = reconcile(&root, 0, 1000, false);
        assert_eq!(dropped.effective, 0);
        assert_eq!(dropped.permitted, 0);
        let regained = reconcile(&dropped, 1000, 0, false);
        assert_eq!(regained.effective, CAP_FULL_SET);
        let exec = reconcile(&root, 0, 0, true);
        assert_eq!(exec.effective, CAP_FULL_SET);
        assert_eq!(exec.inheritable, 0);
    }

    #[test]
    fn wire_round_trip() {
        let sets = CapSets {
            effective: 0x1_0000_0001,
            permitted: CAP_FULL_SET,
            inheritable: 0x8000_0000,
            bounding: CAP_FULL_SET,
            ambient: 1,
        };
        let words = [(sets.encode_word(0)), (sets.encode_word(1))];
        let (e, p, i) = CapSets::decode_words(&words);
        assert_eq!(e, sets.effective);
        assert_eq!(p, sets.permitted);
        assert_eq!(i, sets.inheritable);
    }
}
