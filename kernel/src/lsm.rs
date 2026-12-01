//! Linux LSM syscall surface: `lsm_list_modules`, `lsm_get_self_attr` and
//! `lsm_set_self_attr`.
//!
//! FerrumOS has no stacked-LSM framework and no security modules registered
//! with the LSM id list.  This module implements the *ABI* of those three
//! calls truthfully around that state: the module list is empty, and no
//! attribute provider exists.  The validation, size-pointer and buffer
//! semantics follow Linux so a caller can distinguish "no module provides this
//! attribute" from a malformed request:
//!
//! * `lsm_list_modules(ids, &size, flags)`: flags must be zero; `size` is a
//!   pointer to the buffer size.  The call writes the required size back and
//!   returns the number of modules (zero).  A buffer smaller than the required
//!   size is `E2BIG`; since the active count is zero, any `size` is enough and
//!   no bytes are written.
//! * `lsm_get_self_attr(attr, ctx, &size, flags)`: validates the attribute id,
//!   the size pointer and the optional `LSM_FLAG_SINGLE` form, then reports
//!   `ENODATA` because the registry has no provider for the attribute.
//! * `lsm_set_self_attr(attr, ctx, size, flags)`: validates flags, size and
//!   the `struct lsm_ctx` header, then reports `EOPNOTSUPP` because no active
//!   module accepts attributes.
//!
//! Linux's default `security_getselfattr` result with no LSM hook is
//! `EOPNOTSUPP`; the registry here reports the missing attribute as `ENODATA`
//! instead, which is the no-data answer the registry model implies and what
//! this kernel documents in `docs/LINUX_ABI.md`.

use crate::linux::{copy_from_user, write_user};
use crate::sched;

pub const LSM_ATTR_UNDEF: u32 = 0;
pub const LSM_ATTR_CURRENT: u32 = 1;
pub const LSM_ATTR_EXEC: u32 = 2;
pub const LSM_ATTR_FSCREATE: u32 = 3;
pub const LSM_ATTR_KEYCREATE: u32 = 4;
pub const LSM_ATTR_PREV: u32 = 5;
pub const LSM_ATTR_SOCKCREATE: u32 = 6;
pub const LSM_ATTR_LAST: u32 = 7;

pub const LSM_FLAG_SINGLE: u32 = 1;

/// Number of active security modules.  The capability checks in this kernel
/// are part of the credential model, not a registered LSM, so the list is
/// empty exactly as on a Linux built with only the capability fallback.
pub const ACTIVE_MODULES: u32 = 0;

const EINVAL: i64 = -22;
const EFAULT: i64 = -14;
const E2BIG: i64 = -7;
const EOPNOTSUPP: i64 = -95;
const ENODATA: i64 = -61;

fn attr_valid(attr: u32) -> bool {
    attr > LSM_ATTR_UNDEF && attr < LSM_ATTR_LAST
}

/// `lsm_list_modules(2)`.  `size_ptr` is a user pointer to a `u32`.
pub fn list_modules(ids: u64, size_ptr: u64, flags: u32) -> i64 {
    if flags != 0 {
        return EINVAL;
    }
    if size_ptr == 0 {
        return EFAULT;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [0u8; 4];
    if unsafe { copy_from_user(pml4, size_ptr, &mut raw) }.is_err() {
        return EFAULT;
    }
    let offered = u32::from_le_bytes(raw);
    let total = ACTIVE_MODULES * 8;
    if offered < total {
        // Still publish the required size, matching Linux.
        if unsafe { write_user(pml4, size_ptr, &total.to_le_bytes()) }.is_err() {
            return EFAULT;
        }
        return E2BIG;
    }
    if unsafe { write_user(pml4, size_ptr, &total.to_le_bytes()) }.is_err() {
        return EFAULT;
    }
    // No modules: `ids` is never dereferenced, exactly like Linux's loop over
    // an empty `lsm_idlist`.
    let _ = ids;
    ACTIVE_MODULES as i64
}

/// `lsm_get_self_attr(2)`.  `size_ptr` is a user pointer to a `u32`.
pub fn get_self_attr(attr: u32, ctx: u64, size_ptr: u64, flags: u32) -> i64 {
    if !attr_valid(attr) {
        return EINVAL;
    }
    if size_ptr == 0 {
        return EINVAL;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [0u8; 4];
    if unsafe { copy_from_user(pml4, size_ptr, &mut raw) }.is_err() {
        return EFAULT;
    }
    let offered = u32::from_le_bytes(raw);
    if flags != 0 {
        if flags != LSM_FLAG_SINGLE || ctx == 0 {
            return EINVAL;
        }
        // `struct lsm_ctx` starts with `u64 id`; an undefined id is invalid.
        let mut idraw = [0u8; 8];
        if unsafe { copy_from_user(pml4, ctx, &mut idraw) }.is_err() {
            return EFAULT;
        }
        if u64::from_le_bytes(idraw) == 0 {
            return EINVAL;
        }
    }
    // No provider exists, so the required size is zero.  Publish that before
    // reporting the missing data so the caller can size a retry.
    if unsafe { write_user(pml4, size_ptr, &0u32.to_le_bytes()) }.is_err() {
        return EFAULT;
    }
    let _ = offered;
    ENODATA
}

const LSM_CTX_SIZE: usize = 40;

/// `lsm_set_self_attr(2)`: validates the record, then reports that no module
/// can accept an attribute.
pub fn set_self_attr(attr: u32, ctx: u64, size: u32, flags: u32) -> i64 {
    if !attr_valid(attr) || flags != 0 {
        return EINVAL;
    }
    if (size as usize) < LSM_CTX_SIZE {
        return EINVAL;
    }
    if size as usize > 4096 {
        return E2BIG;
    }
    let pml4 = unsafe { (*sched::current()).pml4 };
    let mut raw = [0u8; LSM_CTX_SIZE];
    if unsafe { copy_from_user(pml4, ctx, &mut raw) }.is_err() {
        return EFAULT;
    }
    // `struct lsm_ctx { u64 id; u64 flags; u64 len; u64 ctx_size; u64 ctx[]; }`
    // `len` covers the whole record; `ctx_size` must fit inside it.
    let len = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let ctx_size = u64::from_le_bytes(raw[24..32].try_into().unwrap());
    if len < LSM_CTX_SIZE as u64
        || len > size as u64
        || ctx_size.checked_add(LSM_CTX_SIZE as u64).map_or(true, |n| n > len)
    {
        return EINVAL;
    }
    EOPNOTSUPP
}
