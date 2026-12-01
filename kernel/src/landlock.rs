//! Landlock-style filesystem access control for the Linux ABI.
//!
//! The implementation is deliberately the bounded but real part of Landlock:
//!
//! * a ruleset object behind an anonymous descriptor, created by
//!   `landlock_create_ruleset(2)`;
//! * `landlock_add_rule(2)` with `LANDLOCK_RULE_PATH_BENEATH` rules that pin a
//!   VFS directory node and grant a subset of the handled access bits to that
//!   directory and its subtree;
//! * `landlock_restrict_self(2)` snapshots the ruleset into an immutable
//!   domain layer on the calling thread, requiring `no_new_privs`;
//! * domains are inherited by `fork`/`clone`, survive `exec` and are enforced
//!   by the VFS on open/exec/create/remove/rename/refer/truncate.
//!
//! A task's domain is a stack of layers.  Every layer handles a set of access
//! bits; for the bits a layer handles, the deepest matching path rule on the
//! accessed node's ancestor chain decides.  If no rule matches, the access is
//! denied.  Multiple `restrict_self` calls AND their layers, like Linux.
//!
//! Not implemented (and rejected rather than silently accepted): network-port
//! rules, namespace/capability scoping, `LANDLOCK_ADD_RULE_QUIET`, device
//! ioctl restrictions, and filesystem objects outside the VFS.  The
//! create-ruleset call advertises ABI version 2, whose filesystem set ends at
//! `TRUNCATE`.

use crate::sched;
use crate::sync::IrqSpinLock;
use crate::vfs;
use alloc::boxed::Box;
use alloc::vec::Vec;

pub const ACCESS_FS_EXECUTE: u64 = 1 << 0;
pub const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
pub const ACCESS_FS_READ_FILE: u64 = 1 << 2;
pub const ACCESS_FS_READ_DIR: u64 = 1 << 3;
pub const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
pub const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
pub const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
pub const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
pub const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
pub const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
pub const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
pub const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
pub const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
pub const ACCESS_FS_REFER: u64 = 1 << 13;
pub const ACCESS_FS_TRUNCATE: u64 = 1 << 14;
pub const ACCESS_FS_ALL: u64 = (1 << 15) - 1;

pub const ABI_VERSION: i64 = 2;
pub const CREATE_RULESET_VERSION: u32 = 1;
pub const RULE_PATH_BENEATH: u32 = 1;

pub const CREATE_RULESET_ATTR_SIZE: usize = 8;
pub const ADD_RULE_ATTR_SIZE: usize = 12;

const MAX_RULESETS: usize = 32;
const MAX_RULES: usize = 64;
const MAX_LAYERS: usize = 16;

struct Rule {
    node: u32,
    generation: u32,
    allowed: u64,
}

struct Ruleset {
    used: bool,
    refs: u32,
    handled: u64,
    rules: Vec<Rule>,
}

static LOCK: IrqSpinLock = IrqSpinLock::new();
static mut RULESETS: [Option<Box<Ruleset>>; MAX_RULESETS] =
    [const { None }; MAX_RULESETS];

pub fn create(handled: u64) -> Option<u16> {
    let _g = LOCK.lock();
    for i in 0..MAX_RULESETS {
        let free = match unsafe { &RULESETS[i] } {
            None => true,
            Some(r) => !r.used,
        };
        if free {
            unsafe {
                RULESETS[i] = Some(Box::new(Ruleset {
                    used: true,
                    refs: 1,
                    handled,
                    rules: Vec::new(),
                }));
            }
            return Some(i as u16);
        }
    }
    None
}

pub fn retain(id: u16) {
    let _g = LOCK.lock();
    if let Some(Some(r)) = unsafe { RULESETS.get_mut(id as usize) } {
        if r.used {
            r.refs = r.refs.saturating_add(1);
        }
    }
}

pub fn release(id: u16) {
    let mut rules: Vec<Rule> = Vec::new();
    let mut clear = false;
    {
        let _g = LOCK.lock();
        if let Some(slot) = unsafe { RULESETS.get_mut(id as usize) } {
            if let Some(r) = slot {
                if r.used {
                    r.refs = r.refs.saturating_sub(1);
                    if r.refs == 0 {
                        rules = core::mem::take(&mut r.rules);
                        clear = true;
                    }
                }
            }
            if clear {
                *slot = None;
            }
        }
    }
    for r in rules.iter() {
        vfs::release_ref(r.node);
    }
}

pub fn handled(id: u16) -> Option<u64> {
    let _g = LOCK.lock();
    match unsafe { RULESETS.get(id as usize) } {
        Some(Some(r)) if r.used => Some(r.handled),
        _ => None,
    }
}

/// Add a path-beneath rule.  `allowed` must be a non-empty subset of the
/// ruleset's handled bits; the node is pinned for the lifetime of the ruleset.
pub fn add_rule(id: u16, node: u32, allowed: u64) -> Result<(), i32> {
    const ENOMSG: i32 = -42;
    const EINVAL: i32 = -22;
    const ENOSPC: i32 = -28;
    if allowed == 0 {
        return Err(ENOMSG);
    }
    let Some(gen) = vfs::node_generation(node) else { return Err(EINVAL) };
    let mut need_pin = false;
    {
        let _g = LOCK.lock();
        let Some(Some(r)) = (unsafe { RULESETS.get_mut(id as usize) }) else {
            return Err(EINVAL);
        };
        if !r.used {
            return Err(EINVAL);
        }
        if allowed & !r.handled != 0 {
            return Err(EINVAL);
        }
        if let Some(existing) = r
            .rules
            .iter_mut()
            .find(|x| x.node == node && x.generation == gen)
        {
            existing.allowed |= allowed;
            return Ok(());
        }
        if r.rules.len() >= MAX_RULES {
            return Err(ENOSPC);
        }
        if r.rules.try_reserve(1).is_err() {
            return Err(ENOSPC);
        }
        need_pin = true;
    }
    if need_pin {
        vfs::open_ref(node);
    }
    let _g = LOCK.lock();
    if let Some(Some(r)) = unsafe { RULESETS.get_mut(id as usize) } {
        if r.used && r.rules.len() < MAX_RULES {
            r.rules.push(Rule { node, generation: gen, allowed });
            return Ok(());
        }
    }
    if need_pin {
        // The ruleset disappeared or filled between the two critical
        // sections; undo the pin instead of leaking it.
        vfs::release_ref(node);
    }
    Err(ENOSPC)
}

// ---------------------------------------------------------------------------
// Domains
// ---------------------------------------------------------------------------

struct Domain {
    refs: u32,
    parent: *mut Domain,
    handled: u64,
    rules: Vec<Rule>,
}

/// Snapshot the ruleset into an immutable domain layer and install it on the
/// calling thread.  Returns a Linux errno.
pub unsafe fn restrict_self(id: u16) -> i64 {
    const EPERM: i64 = -1;
    const EINVAL: i64 = -22;
    const ENOMEM: i64 = -12;
    let cur = sched::current();
    if cur.is_null() {
        return EINVAL;
    }
    if (*cur).nnp == 0 {
        return EPERM; // Landlock requires no_new_privs.
    }
    let handled;
    let mut rules: Vec<Rule> = Vec::new();
    {
        let _g = LOCK.lock();
        let Some(Some(r)) = (unsafe { RULESETS.get(id as usize) }) else {
            return EINVAL;
        };
        if !r.used {
            return EINVAL;
        }
        handled = r.handled;
        if rules.try_reserve(r.rules.len()).is_err() {
            return ENOMEM;
        }
        for x in r.rules.iter() {
            rules.push(Rule { node: x.node, generation: x.generation, allowed: x.allowed });
        }
    }
    // Count the existing layers before allocating anything.
    let mut layers = 1usize;
    let mut p = (*cur).landlock_domain as *mut Domain;
    while !p.is_null() {
        layers += 1;
        if layers > MAX_LAYERS {
            return ENOMEM;
        }
        p = (*p).parent;
    }
    let mut dom = Box::new(Domain {
        refs: 1,
        parent: (*cur).landlock_domain as *mut Domain,
        handled,
        rules,
    });
    for r in dom.rules.iter() {
        vfs::open_ref(r.node);
    }
    if !dom.parent.is_null() {
        (*dom.parent).refs = (*dom.parent).refs.saturating_add(1);
    }
    let raw = Box::into_raw(dom);
    let old = (*cur).landlock_domain as *mut Domain;
    (*cur).landlock_domain = raw as u64;
    if !old.is_null() {
        domain_release(old);
    }
    0
}

/// Drop one reference on a domain; the last reference releases its rule pins
/// and then its parent layer.  Layer depth is bounded by [`MAX_LAYERS`].
pub unsafe fn domain_release(dom: *mut Domain) {
    if dom.is_null() {
        return;
    }
    let d = &mut *dom;
    if d.refs > 1 {
        d.refs -= 1;
        return;
    }
    for r in d.rules.iter() {
        vfs::release_ref(r.node);
    }
    let parent = d.parent;
    drop(Box::from_raw(dom));
    domain_release(parent);
}

/// `fork`/`clone`: share the current thread's domain layer with the child.
pub unsafe fn inherit(dst: *mut sched::Task, src: *mut sched::Task) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let dom = (*src).landlock_domain as *mut Domain;
    if !dom.is_null() {
        (*dom).refs = (*dom).refs.saturating_add(1);
    }
    (*dst).landlock_domain = dom as u64;
}

/// Release the domain owned by a task that is being reaped.
pub unsafe fn release_task(task: *mut sched::Task) {
    if task.is_null() {
        return;
    }
    let dom = (*task).landlock_domain as *mut Domain;
    (*task).landlock_domain = 0;
    domain_release(dom);
}

// ---------------------------------------------------------------------------
// Enforcement
// ---------------------------------------------------------------------------

/// The deepest rule matching `node` or one of its ancestors decides.  A rule
/// is keyed by VFS node identity, so a reused node slot cannot inherit the
/// rule of a deleted directory's replacement.
unsafe fn check_one(d: &Domain, node: u32, access: u64) -> bool {
    let mut cur = node;
    let mut depth = 0u32;
    while depth < 4096 {
        depth += 1;
        if let Some(gen) = vfs::node_generation(cur) {
            if let Some(r) = d
                .rules
                .iter()
                .find(|r| r.node == cur && r.generation == gen)
            {
                return access & !r.allowed == 0;
            }
        }
        let Some(parent) = vfs::node_parent_index(cur) else { break };
        cur = parent;
    }
    false
}

/// True when `access` may be performed on `node` under every installed layer.
pub fn check_node(node: u32, access: u64) -> bool {
    unsafe {
        let cur = sched::current();
        if cur.is_null() || access == 0 {
            return true;
        }
        let mut dom = (*cur).landlock_domain as *mut Domain;
        if dom.is_null() {
            return true;
        }
        let mut layers = 0usize;
        while !dom.is_null() && layers < MAX_LAYERS {
            layers += 1;
            let d = &*dom;
            dom = d.parent;
            if d.handled & access == 0 {
                continue;
            }
            if !check_one(d, node, access) {
                return false;
            }
        }
        true
    }
}

/// `truncate` uses `TRUNCATE` when a layer handles it and falls back to
/// `WRITE_FILE` otherwise, which is Linux's ABI-v1 compatibility rule.
pub fn check_truncate(node: u32) -> bool {
    unsafe {
        let cur = sched::current();
        if cur.is_null() {
            return true;
        }
        let mut dom = (*cur).landlock_domain as *mut Domain;
        if dom.is_null() {
            return true;
        }
        let mut layers = 0usize;
        while !dom.is_null() && layers < MAX_LAYERS {
            layers += 1;
            let d = &*dom;
            dom = d.parent;
            let access = if d.handled & ACCESS_FS_TRUNCATE != 0 {
                ACCESS_FS_TRUNCATE
            } else if d.handled & ACCESS_FS_WRITE_FILE != 0 {
                ACCESS_FS_WRITE_FILE
            } else {
                continue;
            };
            if !check_one(d, node, access) {
                return false;
            }
        }
        true
    }
}

/// Map an `open(2)` access mode and `O_TRUNC` onto Landlock's filesystem
/// access rights.  `O_PATH` opens are metadata-only and unrestricted; the
/// caller handles that case before calling here.
pub fn check_open(node: u32, access_mode: u32, trunc: bool) -> bool {
    let dir = vfs::is_dir(node);
    let mut access = match access_mode & 0o3 {
        0 if dir => ACCESS_FS_READ_DIR,
        0 => ACCESS_FS_READ_FILE,
        1 => ACCESS_FS_WRITE_FILE,
        _ => ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE,
    };
    if trunc && !dir {
        access |= ACCESS_FS_TRUNCATE;
    }
    if !check_node(node, access) {
        return false;
    }
    if trunc && !dir {
        return check_truncate(node);
    }
    true
}
