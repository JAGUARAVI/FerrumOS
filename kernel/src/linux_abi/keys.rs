//! Keyring wire format, permission bits and command numbers.
//!
//! Pure data, like [`super::caps`]: the live key table and the
//! `add_key`/`request_key`/`keyctl` syscalls are in `kernel/src/linux.rs`.
//!
//! FerrumOS models two key types, `user` and `keyring`.  A key has an owner
//! (uid/gid), a 32-bit permission word, a bounded description, an optional
//! heap payload, a reference count and a state (`live`/`revoked`/
//! `invalidated`).  Keys are only reachable through the thread, process and
//! session keyrings attached to tasks; when the last reference disappears the
//! key and its payload are freed.  There is no kernel upcall helper
//! (`/sbin/request-key`), no `logon`/`big_key`/asymmetric types, no
//! persistent/user keyrings and no key timeouts.

/// `KEY_SPEC_*` pseudo serials (`linux/keyctl.h`).
pub const KEY_SPEC_THREAD_KEYRING: i64 = -1;
pub const KEY_SPEC_PROCESS_KEYRING: i64 = -2;
pub const KEY_SPEC_SESSION_KEYRING: i64 = -3;
pub const KEY_SPEC_USER_KEYRING: i64 = -4;
pub const KEY_SPEC_USER_SESSION_KEYRING: i64 = -5;
pub const KEY_SPEC_GROUP_KEYRING: i64 = -6;
pub const KEY_SPEC_REQKEY_AUTH_KEY: i64 = -7;
pub const KEY_SPEC_REQUESTOR_KEYRING: i64 = -8;

/// `keyctl(2)` commands (`linux/keyctl.h`).
pub const KEYCTL_GET_KEYRING_ID: u64 = 0;
pub const KEYCTL_JOIN_SESSION_KEYRING: u64 = 1;
pub const KEYCTL_UPDATE: u64 = 2;
pub const KEYCTL_REVOKE: u64 = 3;
pub const KEYCTL_CHOWN: u64 = 4;
pub const KEYCTL_SETPERM: u64 = 5;
pub const KEYCTL_DESCRIBE: u64 = 6;
pub const KEYCTL_CLEAR: u64 = 7;
pub const KEYCTL_LINK: u64 = 8;
pub const KEYCTL_UNLINK: u64 = 9;
pub const KEYCTL_SEARCH: u64 = 10;
pub const KEYCTL_READ: u64 = 11;
pub const KEYCTL_INSTANTIATE: u64 = 12;
pub const KEYCTL_NEGATE: u64 = 13;
pub const KEYCTL_SET_REQKEY_KEYRING: u64 = 14;
pub const KEYCTL_SET_TIMEOUT: u64 = 15;
pub const KEYCTL_ASSUME_AUTHORITY: u64 = 16;
pub const KEYCTL_GET_SECURITY: u64 = 17;
pub const KEYCTL_SESSION_TO_PARENT: u64 = 18;
pub const KEYCTL_REPLACE_SESSION_KEYRING: u64 = 19;
pub const KEYCTL_INVALIDATE: u64 = 21;
pub const KEYCTL_GET_PERSISTENT: u64 = 22;
pub const KEYCTL_DH_COMPUTE: u64 = 23;
pub const KEYCTL_RESTRICT_KEYRING: u64 = 27;
pub const KEYCTL_MOVE: u64 = 28;
pub const KEYCTL_CAPABILITIES: u64 = 29;

/// Permission bits: six bits per class, shifted by class.
pub const KEY_POS_VIEW: u32 = 0x0100_0000;
pub const KEY_POS_READ: u32 = 0x0200_0000;
pub const KEY_POS_WRITE: u32 = 0x0400_0000;
pub const KEY_POS_SEARCH: u32 = 0x0800_0000;
pub const KEY_POS_LINK: u32 = 0x1000_0000;
pub const KEY_POS_SETATTR: u32 = 0x2000_0000;
pub const KEY_POS_ALL: u32 = 0x3f00_0000;
pub const KEY_USR_VIEW: u32 = 0x0001_0000;
pub const KEY_USR_READ: u32 = 0x0002_0000;
pub const KEY_USR_WRITE: u32 = 0x0004_0000;
pub const KEY_USR_SEARCH: u32 = 0x0008_0000;
pub const KEY_USR_LINK: u32 = 0x0010_0000;
pub const KEY_USR_SETATTR: u32 = 0x0020_0000;
pub const KEY_USR_ALL: u32 = 0x003f_0000;
pub const KEY_GRP_VIEW: u32 = 0x0000_0100;
pub const KEY_GRP_READ: u32 = 0x0000_0200;
pub const KEY_GRP_WRITE: u32 = 0x0000_0400;
pub const KEY_GRP_SEARCH: u32 = 0x0000_0800;
pub const KEY_GRP_LINK: u32 = 0x0000_1000;
pub const KEY_GRP_SETATTR: u32 = 0x0000_2000;
pub const KEY_GRP_ALL: u32 = 0x0000_3f00;
pub const KEY_OTH_VIEW: u32 = 0x0000_0001;
pub const KEY_OTH_READ: u32 = 0x0000_0002;
pub const KEY_OTH_WRITE: u32 = 0x0000_0004;
pub const KEY_OTH_SEARCH: u32 = 0x0000_0008;
pub const KEY_OTH_LINK: u32 = 0x0000_0010;
pub const KEY_OTH_SETATTR: u32 = 0x0000_0020;
pub const KEY_OTH_ALL: u32 = 0x0000_003f;

/// Every defined permission bit; `KEYCTL_SETPERM` rejects anything else.
pub const KEY_PERM_ALL: u32 = KEY_POS_ALL | KEY_USR_ALL | KEY_GRP_ALL | KEY_OTH_ALL;

/// Default permission words: `user` keys are owner-viewable, keyrings are
/// owner-visible plus group/other read+link (`key_create_or_update`).
pub const KEY_PERM_USER_DEFAULT: u32 =
    KEY_POS_ALL | KEY_USR_VIEW;
pub const KEY_PERM_KEYRING_DEFAULT: u32 =
    KEY_POS_ALL | KEY_USR_VIEW | KEY_USR_READ | KEY_USR_LINK;

/// Key states.  `Revoked` and `Invalidated` both answer `EKEYREVOKED`; a dead
/// key is gone and answers `ENOKEY`.
pub const KEY_LIVE: u8 = 0;
pub const KEY_REVOKED: u8 = 1;
pub const KEY_INVALIDATED: u8 = 2;

/// Key types.
pub const KEY_TYPE_USER: u8 = 0;
pub const KEY_TYPE_KEYRING: u8 = 1;

/// Linux `struct key_preparsed_payload` policy: the description is a NUL
/// terminated string of at most 4095 bytes.  The kernel budget here is
/// smaller and the table is static, so both are hard bounds.
pub const KEY_DESC_MAX: usize = 64;
pub const KEY_PAYLOAD_MAX: u32 = 32_767;

/// Global table size and per-uid quotas.  The Linux defaults are 200 keys and
/// 20000 bytes per user; this kernel keeps 32/16 KiB so four times the Linux
/// key count cannot pin its heap.
pub const KEY_MAX_KEYS: usize = 64;
pub const KEY_QUOTA_MAXKEYS: u32 = 32;
pub const KEY_QUOTA_MAXBYTES: u32 = 16_384;
/// Maximum keys linked into one keyring.  The per-uid key quota (32) binds
/// first; this bound keeps a nested keyring's read buffer static.
pub const KEYRING_MAX_LINKS: usize = 32;
/// Deepest keyring nesting `KEYCTL_SEARCH` will descend.
pub const KEYRING_MAX_DEPTH: usize = 8;

/// Permission classes the syscalls ask for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyPerm {
    View,
    Read,
    Write,
    Search,
    Link,
    SetAttr,
}

impl KeyPerm {
    fn bits(self) -> u32 {
        match self {
            KeyPerm::View => KEY_POS_VIEW,
            KeyPerm::Read => KEY_POS_READ,
            KeyPerm::Write => KEY_POS_WRITE,
            KeyPerm::Search => KEY_POS_SEARCH,
            KeyPerm::Link => KEY_POS_LINK,
            KeyPerm::SetAttr => KEY_POS_SETATTR,
        }
    }

}

/// True when a permission word only uses defined bits.
pub fn perm_valid(perm: u32) -> bool {
    perm & !KEY_PERM_ALL == 0
}

/// Select the permission bits that apply to a caller.
///
/// Linux `key_task_permission`: possession wins with the possessor bits;
/// otherwise an owner-uid match selects the user bits, a group match the
/// group bits, and everyone else the other bits.
pub fn perm_for(perm: u32, possessed: bool, uid_match: bool, gid_match: bool) -> u32 {
    if possessed {
        perm & KEY_POS_ALL
    } else if uid_match {
        (perm & KEY_USR_ALL) << 8
    } else if gid_match {
        (perm & KEY_GRP_ALL) << 16
    } else {
        (perm & KEY_OTH_ALL) << 24
    }
}

/// Check one permission request.
pub fn perm_allows(perm: u32, possessed: bool, uid_match: bool, gid_match: bool, want: KeyPerm) -> bool {
    perm_for(perm, possessed, uid_match, gid_match) & want.bits() != 0
}

/// True for the negative pseudo serials `keyctl`/`add_key` accept.
pub fn is_special_id(id: i64) -> bool {
    (KEY_SPEC_REQUESTOR_KEYRING..=KEY_SPEC_THREAD_KEYRING).contains(&id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_user_key_is_owner_viewable_only() {
        assert!(perm_allows(KEY_PERM_USER_DEFAULT, true, false, false, KeyPerm::Read));
        assert!(!perm_allows(KEY_PERM_USER_DEFAULT, true, false, false, KeyPerm::Write));
        assert!(perm_allows(KEY_PERM_USER_DEFAULT, false, true, false, KeyPerm::View));
        assert!(!perm_allows(KEY_PERM_USER_DEFAULT, false, true, false, KeyPerm::Read));
        assert!(!perm_allows(KEY_PERM_USER_DEFAULT, false, false, false, KeyPerm::View));
    }

    #[test]
    fn default_keyring_grants_read_and_link() {
        assert!(perm_allows(KEY_PERM_KEYRING_DEFAULT, true, false, false, KeyPerm::Search));
        assert!(perm_allows(KEY_PERM_KEYRING_DEFAULT, true, false, false, KeyPerm::Link));
        assert!(perm_allows(KEY_PERM_KEYRING_DEFAULT, false, true, false, KeyPerm::Read));
    }

    #[test]
    fn perm_word_validation() {
        assert!(perm_valid(KEY_PERM_ALL));
        assert!(!perm_valid(0xffff_ffff));
        assert!(!perm_valid(0x4000_0000));
    }

    #[test]
    fn special_ids_cover_the_linux_range() {
        assert!(is_special_id(-1));
        assert!(is_special_id(-8));
        assert!(!is_special_id(-9));
        assert!(!is_special_id(0));
        assert!(!is_special_id(3));
    }
}
