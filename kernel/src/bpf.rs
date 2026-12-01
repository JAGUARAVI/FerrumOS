//! Bounded eBPF subsystem for the Linux ABI.
//!
//! This is deliberately a *subset* of Linux BPF, not a claim of parity:
//!
//! * Maps: `BPF_MAP_TYPE_ARRAY` and `BPF_MAP_TYPE_HASH`, created by
//!   `BPF_MAP_CREATE` and backed by file descriptors.  Maps are reference
//!   counted: an fd, a loaded program and a socket attachment each hold one
//!   reference.  Map-in-map, per-CPU, LPM trie, queue/stack and BTF-backed
//!   maps do not exist here and are rejected with the Linux errno for an
//!   unsupported map type.
//! * Programs: `BPF_PROG_TYPE_SOCKET_FILTER` only, loaded by
//!   `BPF_PROG_LOAD`, inspectable through `BPF_OBJ_GET_INFO_BY_FD`,
//!   executable through `BPF_PROG_TEST_RUN`/`BPF_PROG_RUN`, and attachable to
//!   an AF_INET/AF_INET6 UDP socket with `SO_ATTACH_BPF` (the filter runs on
//!   the received UDP datagram and its return value is the number of bytes to
//!   keep, exactly as a socket-filter verdict works).
//! * Interpreter, no JIT.  The verifier is an acyclic-CFG subset: registers
//!   have types (scalar/constant/context/map/stack/map-value), stack and map
//!   value accesses are bounds checked, stack bytes must be written before
//!   they are read, helper arguments are checked, backward jumps are rejected
//!   (Linux accepts only bounded loops; this implementation is stricter), and
//!   the program is limited to 4096 instructions.
//!
//! Everything a user can reach is bounded: 64 live maps, 64 live programs,
//! 256 KiB of storage per map, 4 MiB total map storage, 512-byte eBPF stack,
//! 64 KiB test packet and 1000 test-run repeats.

use crate::heap;
use crate::sched;
use crate::sched::fdtable;
use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// `OpenFile.kind` for a BPF map descriptor.  `OpenFile.pipe` carries the
/// object-table slot; the u32 object id is reported by `BPF_OBJ_GET_INFO_BY_FD`.
pub const FD_BPF_MAP: u8 = 0x26;
/// `OpenFile.kind` for a loaded BPF program descriptor.
pub const FD_BPF_PROG: u8 = 0x27;

const EPERM: i64 = -1;
const ENOENT: i64 = -2;
const E2BIG: i64 = -7;
const EBADF: i64 = -9;
const ENOMEM: i64 = -12;
const EACCES: i64 = -13;
const EFAULT: i64 = -14;
const EEXIST: i64 = -17;
const EINVAL: i64 = -22;
const ENFILE: i64 = -23;
const ENOSPC: i64 = -28;

const BPF_MAX_OBJECTS: usize = 64;
const BPF_MAX_INSNS: usize = 4096;
const BPF_MAX_KEY: u32 = 64;
const BPF_MAX_VALUE: u32 = 4096;
const BPF_MAX_ENTRIES: u32 = 65536;
const BPF_MAX_MAP_BYTES: usize = 256 * 1024;
const BPF_TOTAL_MAP_BYTES: usize = 4 * 1024 * 1024;
const BPF_MAX_PROG_MAPS: usize = 8;
const BPF_STACK_SIZE: usize = 512;
const BPF_STACK_WORDS: usize = BPF_STACK_SIZE / 8;
const BPF_CTX_SIZE: usize = 84;
const BPF_MAX_TEST_DATA: usize = 64 * 1024;
const BPF_MAX_REPEAT: u32 = 1000;
const BPF_VERIFIER_LOG: usize = 2048;
const BPF_MAX_VERIFIER_STEPS: usize = 200_000;
const BPF_MAX_WORK: usize = 16384;
const BPF_ATTR_MAX: u32 = 144;

const BPF_MAP_TYPE_ARRAY: u32 = 1;
const BPF_MAP_TYPE_HASH: u32 = 2;
const BPF_PROG_TYPE_SOCKET_FILTER: u32 = 1;

const BPF_MAP_UPDATE_ANY: u64 = 0;
const BPF_MAP_UPDATE_NOEXIST: u64 = 1;
const BPF_MAP_UPDATE_EXIST: u64 = 2;

const BPF_OBJ_NAME_LEN: usize = 16;
const BPF_TAG_LEN: usize = 8;

// bpf(2) commands (linux/bpf.h).
const BPF_MAP_CREATE: u32 = 0;
const BPF_MAP_LOOKUP_ELEM: u32 = 1;
const BPF_MAP_UPDATE_ELEM: u32 = 2;
const BPF_MAP_DELETE_ELEM: u32 = 3;
const BPF_MAP_GET_NEXT_KEY: u32 = 4;
const BPF_PROG_LOAD: u32 = 5;
const BPF_PROG_TEST_RUN: u32 = 10;
const BPF_PROG_GET_NEXT_ID: u32 = 11;
const BPF_MAP_GET_NEXT_ID: u32 = 12;
const BPF_PROG_GET_FD_BY_ID: u32 = 13;
const BPF_MAP_GET_FD_BY_ID: u32 = 14;
const BPF_OBJ_GET_INFO_BY_FD: u32 = 15;
const BPF_MAP_FREEZE: u32 = 22;

// eBPF instruction encoding.
const BPF_LD: u8 = 0x00;
const BPF_LDX: u8 = 0x01;
const BPF_ST: u8 = 0x02;
const BPF_STX: u8 = 0x03;
const BPF_ALU: u8 = 0x04;
const BPF_JMP: u8 = 0x05;
const BPF_JMP32: u8 = 0x06;
const BPF_ALU64: u8 = 0x07;

const BPF_W: u8 = 0x00;
const BPF_H: u8 = 0x08;
const BPF_B: u8 = 0x10;
const BPF_DW: u8 = 0x18;

const BPF_IMM: u8 = 0x00;
const BPF_ABS: u8 = 0x20;
const BPF_IND: u8 = 0x40;

const BPF_ADD: u8 = 0x00;
const BPF_SUB: u8 = 0x10;
const BPF_MUL: u8 = 0x20;
const BPF_DIV: u8 = 0x30;
const BPF_OR: u8 = 0x40;
const BPF_AND: u8 = 0x50;
const BPF_LSH: u8 = 0x60;
const BPF_RSH: u8 = 0x70;
const BPF_NEG: u8 = 0x80;
const BPF_MOD: u8 = 0x90;
const BPF_XOR: u8 = 0xa0;
const BPF_MOV: u8 = 0xb0;
const BPF_ARSH: u8 = 0xc0;
const BPF_END: u8 = 0xd0;

const BPF_JA: u8 = 0x00;
const BPF_JEQ: u8 = 0x10;
const BPF_JGT: u8 = 0x20;
const BPF_JGE: u8 = 0x30;
const BPF_JSET: u8 = 0x40;
const BPF_JNE: u8 = 0x50;
const BPF_JSGT: u8 = 0x60;
const BPF_JSGE: u8 = 0x70;
const BPF_CALL: u8 = 0x80;
const BPF_EXIT: u8 = 0x90;
const BPF_JLT: u8 = 0xa0;
const BPF_JLE: u8 = 0xb0;
const BPF_JSLT: u8 = 0xc0;
const BPF_JSLE: u8 = 0xd0;

const BPF_PSEUDO_MAP_FD: u8 = 1;
const BPF_PSEUDO_MAP_VALUE: u8 = 2;

const BPF_FUNC_MAP_LOOKUP_ELEM: i32 = 1;
const BPF_FUNC_MAP_UPDATE_ELEM: i32 = 2;
const BPF_FUNC_MAP_DELETE_ELEM: i32 = 3;
const BPF_FUNC_KTIME_GET_NS: i32 = 5;
const BPF_FUNC_GET_PRANDOM_U32: i32 = 7;
const BPF_FUNC_GET_SMP_PROCESSOR_ID: i32 = 8;
const BPF_FUNC_GET_CURRENT_PID_TGID: i32 = 14;
const BPF_FUNC_GET_CURRENT_UID_GID: i32 = 15;
const BPF_FUNC_SKB_LOAD_BYTES: i32 = 26;

#[repr(C)]
#[derive(Clone, Copy)]
struct BpfInsn {
    code: u8,
    dst_src: u8,
    off: i16,
    imm: i32,
}

impl BpfInsn {
    fn dst(&self) -> usize {
        (self.dst_src & 0x0f) as usize
    }
    fn src(&self) -> usize {
        (self.dst_src >> 4) as usize
    }
    fn size(&self) -> usize {
        match self.code & BPF_DW {
            BPF_W => 4,
            BPF_H => 2,
            BPF_B => 1,
            _ => 8,
        }
    }
}

#[repr(C)]
struct BpfMap {
    refs: AtomicU32,
    /// Monotonic object id reported through `bpf_map_info`.
    id: u32,
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    flags: u32,
    frozen: u32,
    bytes: usize,
    data: *mut u8,
    name: [u8; BPF_OBJ_NAME_LEN],
    lock: IrqSpinLock,
}

#[repr(C)]
struct BpfProg {
    refs: AtomicU32,
    id: u32,
    prog_type: u32,
    len: u32,
    insns: *mut BpfInsn,
    maps: [*mut BpfMap; BPF_MAX_PROG_MAPS],
    nmaps: u32,
    name: [u8; BPF_OBJ_NAME_LEN],
    tag: u64,
    gpl: u32,
    load_time: u64,
    run_cnt: AtomicU64,
    run_time_ns: AtomicU64,
}

static MAP_LOCK: IrqSpinLock = IrqSpinLock::new();
static PROG_LOCK: IrqSpinLock = IrqSpinLock::new();
static FILTER_LOCK: IrqSpinLock = IrqSpinLock::new();

static mut MAP_SLOTS: [*mut BpfMap; BPF_MAX_OBJECTS] =
    [core::ptr::null_mut(); BPF_MAX_OBJECTS];
static mut PROG_SLOTS: [*mut BpfProg; BPF_MAX_OBJECTS] =
    [core::ptr::null_mut(); BPF_MAX_OBJECTS];
static mut SOCKET_FILTERS: [u16; crate::net::MAX_SOCKETS] = [0; crate::net::MAX_SOCKETS];

static mut NEXT_MAP_ID: u32 = 1;
static mut NEXT_PROG_ID: u32 = 1;
static mut MAP_BYTES: usize = 0;

/// One `struct __sk_buff`-shaped context.  Only the fields the verifier
/// accepts are meaningful; `data`/`data_end` stay zero and the verifier
/// rejects accesses to those offsets, so a program cannot obtain a packet
/// pointer that the interpreter has not bounds checked.
#[repr(C)]
#[derive(Clone, Copy)]
struct SkbCtx {
    len: u32,
    pkt_type: u32,
    mark: u32,
    queue_mapping: u32,
    protocol: u32,
    vlan_present: u32,
    vlan_tci: u32,
    vlan_proto: u32,
    priority: u32,
    ingress_ifindex: u32,
    ifindex: u32,
    tc_index: u32,
    cb: [u32; 5],
    hash: u32,
    tc_classid: u32,
    data: u32,
    data_end: u32,
}

impl SkbCtx {
    fn new(len: u32) -> Self {
        SkbCtx {
            len,
            pkt_type: 0,
            mark: 0,
            queue_mapping: 0,
            protocol: 0,
            vlan_present: 0,
            vlan_tci: 0,
            vlan_proto: 0,
            priority: 0,
            ingress_ifindex: 0,
            ifindex: 0,
            tc_index: 0,
            cb: [0; 5],
            hash: 0,
            tc_classid: 0,
            data: 0,
            data_end: 0,
        }
    }
}

const _: () = assert!(core::mem::size_of::<BpfInsn>() == 8);
const _: () = assert!(core::mem::size_of::<SkbCtx>() == BPF_CTX_SIZE);
const _: () = assert!(core::mem::size_of::<BpfMapInfo>() == 88);
const _: () = assert!(core::mem::size_of::<BpfProgInfo>() == 232);
const _: () = assert!(core::mem::size_of::<AttrMapCreate>() == 72);
const _: () = assert!(core::mem::size_of::<AttrProgLoad>() == 144);
const _: () = assert!(core::mem::size_of::<AttrTestRun>() == 80);
const _: () = assert!(core::mem::size_of::<AttrObjInfo>() == 16);

// ---------------------------------------------------------------------------
// Map object lifecycle
// ---------------------------------------------------------------------------

fn align8(n: usize) -> usize {
    (n + 7) & !7
}

unsafe fn map_free_locked(map: *mut BpfMap) {
    let data = (*map).data;
    MAP_BYTES = MAP_BYTES.saturating_sub((*map).bytes);
    (*map).data = core::ptr::null_mut();
    if !data.is_null() {
        heap::kfree(data);
    }
    heap::kfree(map as *mut u8);
}

unsafe fn map_drop_locked(map: *mut BpfMap) {
    if (*map).refs.fetch_sub(1, Ordering::AcqRel) == 1 {
        for i in 0..BPF_MAX_OBJECTS {
            if MAP_SLOTS[i] == map {
                MAP_SLOTS[i] = core::ptr::null_mut();
            }
        }
        map_free_locked(map);
    }
}

/// Drop the reference held by the descriptor slot (map fd close).
pub unsafe fn release_map_slot(slot: u16) {
    let i = slot as usize;
    let _g = MAP_LOCK.lock();
    if i >= BPF_MAX_OBJECTS {
        return;
    }
    let map = MAP_SLOTS[i];
    if !map.is_null() {
        map_drop_locked(map);
    }
}

pub unsafe fn release_prog_slot(slot: u16) {
    let i = slot as usize;
    let mut maps = [core::ptr::null_mut(); BPF_MAX_PROG_MAPS];
    let mut insns: *mut BpfInsn = core::ptr::null_mut();
    let mut p: *mut BpfProg = core::ptr::null_mut();
    let mut free = false;
    {
        let _g = PROG_LOCK.lock();
        if i >= BPF_MAX_OBJECTS {
            return;
        }
        p = PROG_SLOTS[i];
        if p.is_null() {
            return;
        }
        if (*p).refs.fetch_sub(1, Ordering::AcqRel) == 1 {
            PROG_SLOTS[i] = core::ptr::null_mut();
            maps = (*p).maps;
            insns = (*p).insns;
            (*p).maps = [core::ptr::null_mut(); BPF_MAX_PROG_MAPS];
            (*p).insns = core::ptr::null_mut();
            free = true;
        }
    }
    if free {
        for m in maps {
            if !m.is_null() {
                let _g = MAP_LOCK.lock();
                map_drop_locked(m);
            }
        }
        if !insns.is_null() {
            heap::kfree(insns as *mut u8);
        }
        heap::kfree(p as *mut u8);
    }
}

unsafe fn map_slot_get(slot: usize) -> *mut BpfMap {
    let _g = MAP_LOCK.lock();
    if slot >= BPF_MAX_OBJECTS {
        return core::ptr::null_mut();
    }
    let map = MAP_SLOTS[slot];
    if !map.is_null() {
        (*map).refs.fetch_add(1, Ordering::AcqRel);
    }
    map
}

unsafe fn map_put(map: *mut BpfMap) {
    if map.is_null() {
        return;
    }
    let _g = MAP_LOCK.lock();
    map_drop_locked(map);
}

unsafe fn prog_slot_get(slot: usize) -> *mut BpfProg {
    let _g = PROG_LOCK.lock();
    if slot >= BPF_MAX_OBJECTS {
        return core::ptr::null_mut();
    }
    let p = PROG_SLOTS[slot];
    if !p.is_null() {
        (*p).refs.fetch_add(1, Ordering::AcqRel);
    }
    p
}

unsafe fn prog_put(p: *mut BpfProg) {
    if p.is_null() {
        return;
    }
    let mut maps = [core::ptr::null_mut(); BPF_MAX_PROG_MAPS];
    let mut insns: *mut BpfInsn = core::ptr::null_mut();
    let mut free = false;
    {
        let _g = PROG_LOCK.lock();
        if (*p).refs.fetch_sub(1, Ordering::AcqRel) == 1 {
            for i in 0..BPF_MAX_OBJECTS {
                if PROG_SLOTS[i] == p {
                    PROG_SLOTS[i] = core::ptr::null_mut();
                }
            }
            maps = (*p).maps;
            insns = (*p).insns;
            (*p).maps = [core::ptr::null_mut(); BPF_MAX_PROG_MAPS];
            (*p).insns = core::ptr::null_mut();
            free = true;
        }
    }
    if free {
        for m in maps {
            if !m.is_null() {
                let _g = MAP_LOCK.lock();
                map_drop_locked(m);
            }
        }
        if !insns.is_null() {
            heap::kfree(insns as *mut u8);
        }
        heap::kfree(p as *mut u8);
    }
}

/// Drop the reference held by an object slot (a socket attachment or a
/// descriptor close).  This must not take a new reference first.
unsafe fn prog_put_slot(slot: usize) {
    release_prog_slot(slot as u16);
}

unsafe fn map_find_by_id(id: u32) -> *mut BpfMap {
    let _g = MAP_LOCK.lock();
    for i in 0..BPF_MAX_OBJECTS {
        let m = MAP_SLOTS[i];
        if !m.is_null() && (*m).id == id {
            (*m).refs.fetch_add(1, Ordering::AcqRel);
            return m;
        }
    }
    core::ptr::null_mut()
}

unsafe fn prog_find_by_id(id: u32) -> *mut BpfProg {
    let _g = PROG_LOCK.lock();
    for i in 0..BPF_MAX_OBJECTS {
        let p = PROG_SLOTS[i];
        if !p.is_null() && (*p).id == id {
            (*p).refs.fetch_add(1, Ordering::AcqRel);
            return p;
        }
    }
    core::ptr::null_mut()
}

unsafe fn map_next_id(start: u32) -> u32 {
    let _g = MAP_LOCK.lock();
    let mut best = 0u32;
    for i in 0..BPF_MAX_OBJECTS {
        let m = MAP_SLOTS[i];
        if m.is_null() {
            continue;
        }
        let id = (*m).id;
        if id > start && (best == 0 || id < best) {
            best = id;
        }
    }
    best
}

unsafe fn prog_next_id(start: u32) -> u32 {
    let _g = PROG_LOCK.lock();
    let mut best = 0u32;
    for i in 0..BPF_MAX_OBJECTS {
        let p = PROG_SLOTS[i];
        if p.is_null() {
            continue;
        }
        let id = (*p).id;
        if id > start && (best == 0 || id < best) {
            best = id;
        }
    }
    best
}

/// Resolve the map descriptor `fd` to its object-table slot.  Returns
/// `EBADF` for anything that is not a live map descriptor.
unsafe fn map_slot_from_fd(fd: i32) -> Result<usize, i64> {
    let table = sched::peek_fdtable(sched::current());
    let open = fdtable::acquire(table, fd);
    if open.is_null() {
        return Err(EBADF);
    }
    let kind = (*open).kind;
    let slot = (*open).pipe as usize;
    fdtable::open_put(open);
    if kind != FD_BPF_MAP {
        return Err(EBADF);
    }
    Ok(slot)
}

unsafe fn prog_slot_from_fd(fd: i32) -> Result<usize, i64> {
    let table = sched::peek_fdtable(sched::current());
    let open = fdtable::acquire(table, fd);
    if open.is_null() {
        return Err(EBADF);
    }
    let kind = (*open).kind;
    let slot = (*open).pipe as usize;
    fdtable::open_put(open);
    if kind != FD_BPF_PROG {
        return Err(EBADF);
    }
    Ok(slot)
}

// ---------------------------------------------------------------------------
// Map storage
// ---------------------------------------------------------------------------

fn map_hash(key: &[u8]) -> u32 {
    // FNV-1a; a fixed, fast hash is enough for a bounded open-addressed table.
    let mut h: u32 = 0x811c_9dc5;
    for b in key {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn hash_key_off() -> usize {
    8
}

fn hash_value_off(map: *mut BpfMap) -> usize {
    hash_key_off() + align8(unsafe { (*map).key_size } as usize)
}

fn hash_slot_size(map: *mut BpfMap) -> usize {
    align8(hash_value_off(map) + unsafe { (*map).value_size } as usize)
}

unsafe fn hash_slot(map: *mut BpfMap, index: usize) -> *mut u8 {
    (*map).data.add(index * hash_slot_size(map))
}

unsafe fn hash_state(map: *mut BpfMap, index: usize) -> u32 {
    core::ptr::read_volatile(hash_slot(map, index) as *const u32)
}

unsafe fn hash_set_state(map: *mut BpfMap, index: usize, state: u32) {
    core::ptr::write_volatile(hash_slot(map, index) as *mut u32, state)
}

unsafe fn hash_key(map: *mut BpfMap, index: usize) -> *const u8 {
    hash_slot(map, index).add(hash_key_off())
}

unsafe fn hash_value(map: *mut BpfMap, index: usize) -> *mut u8 {
    hash_slot(map, index).add(hash_value_off(map))
}

unsafe fn key_eq(map: *mut BpfMap, index: usize, key: &[u8]) -> bool {
    let n = (*map).key_size as usize;
    if n != key.len() {
        return false;
    }
    core::slice::from_raw_parts(hash_key(map, index), n) == key
}

/// Find a hash entry.  Returns `Ok(index)` for a live entry, `Err(first_free)`
/// when the key is absent (`first_free` is `max_entries` when the table has no
/// free slot).
unsafe fn hash_find(map: *mut BpfMap, key: &[u8]) -> Result<usize, usize> {
    let n = (*map).max_entries as usize;
    let start = map_hash(key) as usize % n;
    let mut first_dead = n;
    for i in 0..n {
        let idx = (start + i) % n;
        match hash_state(map, idx) {
            0 => return Err(first_dead.min(idx)),
            1 => {
                if key_eq(map, idx, key) {
                    return Ok(idx);
                }
            }
            _ => {
                if first_dead == n {
                    first_dead = idx;
                }
            }
        }
    }
    Err(first_dead)
}

unsafe fn hash_next_used(map: *mut BpfMap, after: usize) -> Option<usize> {
    let n = (*map).max_entries as usize;
    let start = if after >= n { 0 } else { after + 1 };
    for idx in start..n {
        if hash_state(map, idx) == 1 {
            return Some(idx);
        }
    }
    None
}

/// Look up a key and return a stable pointer to the value storage.  The map
/// is reference counted by the caller, so the storage cannot disappear; it may
/// be concurrently updated, which is the same unsynchronised-read model Linux
/// gives programs that do not use BPF spin locks.
unsafe fn map_lookup_ptr(map: *mut BpfMap, key: &[u8]) -> *mut u8 {
    let _g = (*map).lock.lock();
    match (*map).map_type {
        BPF_MAP_TYPE_ARRAY => {
            if key.len() < 4 {
                return core::ptr::null_mut();
            }
            let idx = u32::from_ne_bytes(key[0..4].try_into().unwrap()) as usize;
            if idx >= (*map).max_entries as usize {
                return core::ptr::null_mut();
            }
            (*map).data.add(idx * (*map).value_size as usize)
        }
        BPF_MAP_TYPE_HASH => match hash_find(map, key) {
            Ok(idx) => hash_value(map, idx),
            Err(_) => core::ptr::null_mut(),
        },
        _ => core::ptr::null_mut(),
    }
}

unsafe fn map_update_ptr(map: *mut BpfMap, key: &[u8], value: *const u8, flags: u64) -> i64 {
    if flags > BPF_MAP_UPDATE_EXIST {
        return EINVAL;
    }
    if (*map).frozen != 0 {
        return EPERM;
    }
    let _g = (*map).lock.lock();
    match (*map).map_type {
        BPF_MAP_TYPE_ARRAY => {
            if key.len() < 4 {
                return EINVAL;
            }
            let idx = u32::from_ne_bytes(key[0..4].try_into().unwrap()) as usize;
            if idx >= (*map).max_entries as usize {
                return E2BIG;
            }
            if flags == BPF_MAP_UPDATE_NOEXIST {
                return EEXIST;
            }
            let dst = (*map).data.add(idx * (*map).value_size as usize);
            core::ptr::copy(value, dst, (*map).value_size as usize);
            0
        }
        BPF_MAP_TYPE_HASH => {
            let n = (*map).max_entries as usize;
            match hash_find(map, key) {
                Ok(idx) => {
                    if flags == BPF_MAP_UPDATE_NOEXIST {
                        return EEXIST;
                    }
                    core::ptr::copy(
                        value,
                        hash_value(map, idx),
                        (*map).value_size as usize,
                    );
                    0
                }
                Err(free) => {
                    if flags == BPF_MAP_UPDATE_EXIST {
                        return ENOENT;
                    }
                    if free >= n {
                        return E2BIG;
                    }
                    hash_set_state(map, free, 1);
                    core::ptr::copy(
                        key.as_ptr(),
                        hash_key(map, free) as *mut u8,
                        (*map).key_size as usize,
                    );
                    core::ptr::copy(
                        value,
                        hash_value(map, free),
                        (*map).value_size as usize,
                    );
                    0
                }
            }
        }
        _ => EINVAL,
    }
}

unsafe fn map_delete_ptr(map: *mut BpfMap, key: &[u8]) -> i64 {
    if (*map).frozen != 0 {
        return EPERM;
    }
    let _g = (*map).lock.lock();
    match (*map).map_type {
        BPF_MAP_TYPE_ARRAY => EINVAL,
        BPF_MAP_TYPE_HASH => match hash_find(map, key) {
            Ok(idx) => {
                hash_set_state(map, idx, 2);
                0
            }
            Err(_) => ENOENT,
        },
        _ => EINVAL,
    }
}

unsafe fn map_next_key_ptr(map: *mut BpfMap, key: Option<&[u8]>, out: &mut [u8]) -> i64 {
    let _g = (*map).lock.lock();
    match (*map).map_type {
        BPF_MAP_TYPE_ARRAY => {
            let n = (*map).max_entries;
            // NULL starts at key 0; Linux's array implementation maps a NULL
            // key to U32_MAX and reports index 0.
            if key.is_none() {
                out[0..4].copy_from_slice(&0u32.to_ne_bytes());
                return 0;
            }
            let key = key.unwrap();
            if key.len() < 4 {
                return EINVAL;
            }
            let idx = u32::from_ne_bytes(key[0..4].try_into().unwrap());
            if idx >= n {
                return ENOENT;
            }
            if idx + 1 >= n {
                return ENOENT;
            }
            out[0..4].copy_from_slice(&(idx + 1).to_ne_bytes());
            0
        }
        BPF_MAP_TYPE_HASH => {
            let after = match key {
                None => {
                    return match hash_next_used(map, usize::MAX) {
                        Some(idx) => {
                            let k = hash_key(map, idx);
                            out.copy_from_slice(core::slice::from_raw_parts(
                                k,
                                (*map).key_size as usize,
                            ));
                            0
                        }
                        None => ENOENT,
                    }
                }
                Some(key) => match hash_find(map, key) {
                    Ok(idx) => idx,
                    Err(_) => return ENOENT,
                },
            };
            match hash_next_used(map, after) {
                Some(idx) => {
                    let k = hash_key(map, idx);
                    out.copy_from_slice(core::slice::from_raw_parts(
                        k,
                        (*map).key_size as usize,
                    ));
                    0
                }
                None => ENOENT,
            }
        }
        _ => EINVAL,
    }
}

// ---------------------------------------------------------------------------
// Verifier
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegType {
    Uninit,
    Scalar,
    Const(u64),
    Ctx,
    MapPtr(u32),
    Stack(i32),
    MapVal(u32, i32),
    MapValOrNull(u32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct State {
    regs: [RegType; 11],
    /// One bit per stack byte; 1 = initialized.  A 512-byte stack needs 64 bits.
    stack: [u64; BPF_STACK_WORDS],
}

impl State {
    fn initial() -> Self {
        let mut regs = [RegType::Uninit; 11];
        regs[1] = RegType::Ctx;
        regs[10] = RegType::Stack(0);
        State {
            regs,
            stack: [0; BPF_STACK_WORDS],
        }
    }
}

fn join_reg(a: RegType, b: RegType) -> RegType {
    if a == b {
        return a;
    }
    match (a, b) {
        (RegType::Const(_), RegType::Scalar) | (RegType::Scalar, RegType::Const(_)) => {
            RegType::Scalar
        }
        (RegType::Const(_), RegType::Const(_)) => RegType::Scalar,
        (RegType::MapVal(m, _), RegType::MapValOrNull(n))
        | (RegType::MapValOrNull(n), RegType::MapVal(m, _))
            if m == n =>
        {
            RegType::MapValOrNull(m)
        }
        _ => RegType::Uninit,
    }
}

fn join_state(a: &State, b: &State) -> State {
    let mut out = *a;
    for i in 0..11 {
        out.regs[i] = join_reg(a.regs[i], b.regs[i]);
    }
    for i in 0..BPF_STACK_WORDS {
        out.stack[i] = a.stack[i] & b.stack[i];
    }
    out
}

struct VLog {
    buf: *mut u8,
    cap: usize,
    len: usize,
}

impl VLog {
    fn new() -> Self {
        let buf = heap::kzalloc(BPF_VERIFIER_LOG);
        if buf.is_null() {
            return VLog {
                buf,
                cap: 0,
                len: 0,
            };
        }
        VLog {
            buf,
            cap: BPF_VERIFIER_LOG,
            len: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if self.cap == 0 || self.len + 1 >= self.cap {
            return;
        }
        let n = bytes.len().min(self.cap - 1 - self.len);
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.buf.add(self.len), n);
        }
        self.len += n;
    }

    fn terminate(&mut self) {
        if self.cap != 0 {
            let at = self.len.min(self.cap - 1);
            unsafe {
                *self.buf.add(at) = 0;
            }
        }
    }

    unsafe fn copy_out(&self, pml4: u64, uptr: u64, usize_: u32) -> Result<(), i64> {
        if usize_ == 0 || uptr == 0 || self.buf.is_null() {
            return Ok(());
        }
        let n = (self.len + 1).min(usize_ as usize);
        let bytes = core::slice::from_raw_parts(self.buf, n);
        crate::linux::write_user(pml4, uptr, bytes).map_err(|e| e as i64)
    }
}

impl Drop for VLog {
    fn drop(&mut self) {
        if !self.buf.is_null() {
            unsafe {
                heap::kfree(self.buf);
            }
        }
    }
}

impl core::fmt::Write for VLog {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.push(s.as_bytes());
        Ok(())
    }
}

fn verifier_log(vlog: &mut VLog, s: &str) {
    vlog.push(s.as_bytes());
    vlog.push(b"\n");
}

unsafe fn find_vmap(vmaps: &[*mut BpfMap], id: u32) -> Option<*mut BpfMap> {
    for m in vmaps {
        if !m.is_null() && (**m).id == id {
            return Some(*m);
        }
    }
    None
}

fn stack_range(off: i32, size: usize) -> Option<(usize, usize)> {
    if off > 0 || off < -(BPF_STACK_SIZE as i32) {
        return None;
    }
    let start = BPF_STACK_SIZE as i32 + off;
    let end = start + size as i32;
    if end > BPF_STACK_SIZE as i32 || start < 0 {
        return None;
    }
    Some((start as usize, end as usize))
}

fn stack_mark(st: &mut State, off: i32, size: usize) {
    if let Some((start, end)) = stack_range(off, size) {
        for b in start..end {
            st.stack[b / 64] |= 1u64 << (b % 64);
        }
    }
}

fn stack_is_init(st: &State, off: i32, size: usize) -> bool {
    match stack_range(off, size) {
        None => false,
        Some((start, end)) => {
            for b in start..end {
                if st.stack[b / 64] & (1u64 << (b % 64)) == 0 {
                    return false;
                }
            }
            true
        }
    }
}

fn is_scalar(t: RegType) -> bool {
    matches!(t, RegType::Scalar | RegType::Const(_))
}

fn ctx_offset_ok(off: i32, size: usize) -> bool {
    size == 4 && matches!(off, 0 | 4 | 8 | 12 | 16 | 20 | 24 | 28 | 32 | 36 | 40 | 44)
}

/// Check one load/store against a typed pointer.  `base` is the pointer's
/// current offset from R10/a map value; `ins_off` is the instruction's 16-bit
/// displacement.
fn check_mem(
    vmaps: &[*mut BpfMap],
    rt: RegType,
    base: i32,
    ins_off: i16,
    size: usize,
    write: bool,
    st: &mut State,
) -> Result<(), ()> {
    let off = base as i64 + ins_off as i64;
    if off < i32::MIN as i64 || off > i32::MAX as i64 {
        return Err(());
    }
    let off = off as i32;
    match rt {
        RegType::Stack(_) => {
            stack_range(off, size).ok_or(())?;
            if write {
                stack_mark(st, off, size);
            } else if !stack_is_init(st, off, size) {
                return Err(());
            }
            Ok(())
        }
        RegType::MapVal(id, _) => {
            let map = unsafe { find_vmap(vmaps, id) }.ok_or(())?;
            unsafe {
                if off < 0 || off as usize + size > (*map).value_size as usize {
                    return Err(());
                }
                if write && (*map).frozen != 0 {
                    return Err(());
                }
            }
            Ok(())
        }
        RegType::Ctx => {
            if write || !ctx_offset_ok(off, size) {
                return Err(());
            }
            Ok(())
        }
        _ => Err(()),
    }
}

fn arg_stack_or_map(
    vmaps: &[*mut BpfMap],
    t: RegType,
    len: usize,
    require_init: bool,
    st: &State,
) -> Result<(), ()> {
    match t {
        RegType::Stack(off) => {
            let (start, end) = stack_range(off, len).ok_or(())?;
            if require_init {
                for b in start..end {
                    if st.stack[b / 64] & (1u64 << (b % 64)) == 0 {
                        return Err(());
                    }
                }
            }
            Ok(())
        }
        RegType::MapVal(id, off) => {
            let map = unsafe { find_vmap(vmaps, id) }.ok_or(())?;
            unsafe {
                if off < 0
                    || (off as usize)
                        .checked_add(len)
                        .map_or(true, |e| e > (*map).value_size as usize)
                {
                    return Err(());
                }
            }
            Ok(())
        }
        _ => Err(()),
    }
}

fn helper_allowed(id: i32) -> bool {
    matches!(
        id,
        BPF_FUNC_MAP_LOOKUP_ELEM
            | BPF_FUNC_MAP_UPDATE_ELEM
            | BPF_FUNC_MAP_DELETE_ELEM
            | BPF_FUNC_KTIME_GET_NS
            | BPF_FUNC_GET_PRANDOM_U32
            | BPF_FUNC_GET_SMP_PROCESSOR_ID
            | BPF_FUNC_GET_CURRENT_PID_TGID
            | BPF_FUNC_GET_CURRENT_UID_GID
            | BPF_FUNC_SKB_LOAD_BYTES
    )
}

/// Verify and type-check a helper call.  Returns the type left in R0.
fn check_helper(
    vmaps: &[*mut BpfMap],
    ins: BpfInsn,
    st: &mut State,
    vlog: &mut VLog,
) -> Result<RegType, i64> {
    let id = ins.imm;
    if !helper_allowed(id) {
        verifier_log(
            vlog,
            "helper call rejected: not available for BPF_PROG_TYPE_SOCKET_FILTER",
        );
        return Err(EINVAL);
    }
    match id {
        BPF_FUNC_MAP_LOOKUP_ELEM => {
            let map = match st.regs[1] {
                RegType::MapPtr(mid) => match unsafe { find_vmap(vmaps, mid) } {
                    Some(m) => m,
                    None => {
                        verifier_log(vlog, "map lookup: unknown map id");
                        return Err(EACCES);
                    }
                },
                _ => {
                    verifier_log(vlog, "map lookup: R1 is not a map pointer");
                    return Err(EACCES);
                }
            };
            let key_len = unsafe { (*map).key_size } as usize;
            if arg_stack_or_map(vmaps, st.regs[2], key_len, true, st).is_err() {
                verifier_log(vlog, "map lookup: R2 is not an initialized key buffer");
                return Err(EACCES);
            }
            Ok(RegType::MapValOrNull(unsafe { (*map).id }))
        }
        BPF_FUNC_MAP_UPDATE_ELEM => {
            let map = match st.regs[1] {
                RegType::MapPtr(mid) => match unsafe { find_vmap(vmaps, mid) } {
                    Some(m) => m,
                    None => {
                        verifier_log(vlog, "map update: unknown map id");
                        return Err(EACCES);
                    }
                },
                _ => {
                    verifier_log(vlog, "map update: R1 is not a map pointer");
                    return Err(EACCES);
                }
            };
            if unsafe { (*map).frozen != 0 } {
                verifier_log(vlog, "map update: map is frozen");
                return Err(EACCES);
            }
            let key_len = unsafe { (*map).key_size } as usize;
            let val_len = unsafe { (*map).value_size } as usize;
            if arg_stack_or_map(vmaps, st.regs[2], key_len, true, st).is_err() {
                verifier_log(vlog, "map update: R2 is not an initialized key buffer");
                return Err(EACCES);
            }
            if arg_stack_or_map(vmaps, st.regs[3], val_len, true, st).is_err() {
                verifier_log(vlog, "map update: R3 is not an initialized value buffer");
                return Err(EACCES);
            }
            if !is_scalar(st.regs[4]) {
                verifier_log(vlog, "map update: R4 flags is not a scalar");
                return Err(EACCES);
            }
            Ok(RegType::Scalar)
        }
        BPF_FUNC_MAP_DELETE_ELEM => {
            let map = match st.regs[1] {
                RegType::MapPtr(mid) => match unsafe { find_vmap(vmaps, mid) } {
                    Some(m) => m,
                    None => {
                        verifier_log(vlog, "map delete: unknown map id");
                        return Err(EACCES);
                    }
                },
                _ => {
                    verifier_log(vlog, "map delete: R1 is not a map pointer");
                    return Err(EACCES);
                }
            };
            if unsafe { (*map).frozen != 0 } {
                verifier_log(vlog, "map delete: map is frozen");
                return Err(EACCES);
            }
            let key_len = unsafe { (*map).key_size } as usize;
            if arg_stack_or_map(vmaps, st.regs[2], key_len, true, st).is_err() {
                verifier_log(vlog, "map delete: R2 is not an initialized key buffer");
                return Err(EACCES);
            }
            Ok(RegType::Scalar)
        }
        BPF_FUNC_SKB_LOAD_BYTES => {
            if st.regs[1] != RegType::Ctx {
                verifier_log(vlog, "skb_load_bytes: R1 is not the socket context");
                return Err(EACCES);
            }
            let off = match st.regs[2] {
                RegType::Const(v) => v as i64,
                _ => {
                    verifier_log(vlog, "skb_load_bytes: R2 must be a compile-time offset");
                    return Err(EACCES);
                }
            };
            let len = match st.regs[4] {
                RegType::Const(v) => v as i64,
                _ => {
                    verifier_log(vlog, "skb_load_bytes: R4 must be a compile-time length");
                    return Err(EACCES);
                }
            };
            let dst = match st.regs[3] {
                RegType::Stack(base) => base,
                _ => {
                    verifier_log(vlog, "skb_load_bytes: R3 is not a stack buffer");
                    return Err(EACCES);
                }
            };
            if off < 0 || len < 0 || off > 65535 || len > 65535 {
                verifier_log(vlog, "skb_load_bytes: offset/length out of range");
                return Err(EACCES);
            }
            if len > 0 {
                let end = dst as i64 + len;
                if dst > 0 || dst < -(BPF_STACK_SIZE as i32) || end > 0 {
                    verifier_log(vlog, "skb_load_bytes: destination out of range");
                    return Err(EACCES);
                }
                stack_mark(st, dst, len as usize);
            }
            Ok(RegType::Scalar)
        }
        _ => Ok(RegType::Scalar),
    }
}

/// Structural pass: opcode class and register-index validation plus jump
/// target bounds.  Backward jumps are rejected, which makes the dataflow pass
/// finite without bounded-loop analysis.
fn verify_structure(insns: &[BpfInsn], vlog: &mut VLog) -> i64 {
    if insns.is_empty() {
        verifier_log(vlog, "empty program");
        return EINVAL;
    }
    if insns.len() > BPF_MAX_INSNS {
        verifier_log(vlog, "program exceeds 4096 instructions");
        return E2BIG;
    }
    for pc in 0..insns.len() {
        // The second word of a 64-bit immediate is data, not an opcode.
        if pc > 0 && insns[pc - 1].code == (BPF_LD | BPF_DW | BPF_IMM) {
            continue;
        }
        let ins = insns[pc];
        let class = ins.code & 0x07;
        match class {
            BPF_LD => {
                if ins.code == (BPF_LD | BPF_DW | BPF_IMM) {
                    if ins.dst() > 10 || ins.dst() == 10 {
                        verifier_log(vlog, "64-bit load writes R10");
                        return EINVAL;
                    }
                    if pc + 1 >= insns.len() {
                        verifier_log(vlog, "truncated 64-bit immediate");
                        return EINVAL;
                    }
                    if pc + 2 >= insns.len() {
                        verifier_log(vlog, "64-bit immediate at end of program");
                        return EINVAL;
                    }
                    let next = insns[pc + 1];
                    if next.code != 0 || next.dst_src != 0 || next.off != 0 {
                        verifier_log(vlog, "malformed 64-bit immediate");
                        return EINVAL;
                    }
                    if ins.src() == BPF_PSEUDO_MAP_FD as usize {
                        if next.imm != 0 {
                            verifier_log(vlog, "map-fd immediate has non-zero high half");
                            return EINVAL;
                        }
                    } else if ins.src() != 0 {
                        verifier_log(vlog, "unsupported pseudo 64-bit load");
                        return EINVAL;
                    }
                } else if ins.code == (BPF_LD | BPF_ABS | BPF_W)
                    || ins.code == (BPF_LD | BPF_IND | BPF_W)
                {
                    verifier_log(vlog, "legacy packet load is not eBPF");
                    return EINVAL;
                } else {
                    verifier_log(vlog, "unknown load class");
                    return EINVAL;
                }
            }
            BPF_LDX => {
                if !matches!(ins.code, 0x61 | 0x69 | 0x71 | 0x79) {
                    verifier_log(vlog, "malformed LDX");
                    return EINVAL;
                }
                if ins.dst() == 10 || ins.dst() > 10 {
                    verifier_log(vlog, "LDX writes R10");
                    return EINVAL;
                }
                if ins.src() > 10 {
                    verifier_log(vlog, "LDX source register out of range");
                    return EINVAL;
                }
                if pc + 1 >= insns.len() {
                    verifier_log(vlog, "instruction falls off the end");
                    return EINVAL;
                }
            }
            BPF_ST | BPF_STX => {
                if class == BPF_ST {
                    if !matches!(ins.code, 0x62 | 0x6a | 0x72 | 0x7a) {
                        verifier_log(vlog, "malformed ST");
                        return EINVAL;
                    }
                } else if !matches!(ins.code, 0x63 | 0x6b | 0x73 | 0x7b) {
                    verifier_log(vlog, "malformed STX");
                    return EINVAL;
                }
                if ins.dst() > 10 {
                    verifier_log(vlog, "store base register out of range");
                    return EINVAL;
                }
                if class == BPF_ST {
                    if ins.src() != 0 {
                        verifier_log(vlog, "ST has a source register");
                        return EINVAL;
                    }
                } else if ins.src() > 10 {
                    verifier_log(vlog, "STX source register out of range");
                    return EINVAL;
                }
                if pc + 1 >= insns.len() {
                    verifier_log(vlog, "instruction falls off the end");
                    return EINVAL;
                }
            }
            BPF_ALU | BPF_ALU64 => {
                if ins.dst() > 10 || ins.dst() == 10 {
                    verifier_log(vlog, "ALU writes R10");
                    return EINVAL;
                }
                if ins.code & 0x08 != 0 && ins.src() > 10 {
                    verifier_log(vlog, "ALU source register out of range");
                    return EINVAL;
                }
                if pc + 1 >= insns.len() {
                    verifier_log(vlog, "instruction falls off the end");
                    return EINVAL;
                }
            }
            BPF_JMP | BPF_JMP32 => {
                let op = ins.code & 0xf0;
                if op == BPF_EXIT {
                    if ins.code != (BPF_JMP | BPF_EXIT) {
                        verifier_log(vlog, "malformed exit");
                        return EINVAL;
                    }
                    continue;
                }
                if op == BPF_CALL {
                    if ins.code != (BPF_JMP | BPF_CALL) || ins.src() != 0 {
                        verifier_log(vlog, "malformed call");
                        return EINVAL;
                    }
                    if !helper_allowed(ins.imm) {
                        verifier_log(vlog, "unknown or unsupported helper");
                        return EINVAL;
                    }
                    if pc + 1 >= insns.len() {
                        verifier_log(vlog, "call falls off the end");
                        return EINVAL;
                    }
                    continue;
                }
                if ins.dst() > 10 {
                    verifier_log(vlog, "jump destination register out of range");
                    return EINVAL;
                }
                if ins.code & 0x08 != 0 && ins.src() > 10 {
                    verifier_log(vlog, "jump source register out of range");
                    return EINVAL;
                }
                if op == BPF_JA {
                    if class == BPF_JMP32 {
                        verifier_log(vlog, "32-bit JA");
                        return EINVAL;
                    }
                    let target = pc as i64 + 1 + ins.off as i64;
                    if target <= pc as i64 || target >= insns.len() as i64 {
                        verifier_log(vlog, "jump out of range or backward (loops unsupported)");
                        return EINVAL;
                    }
                    continue;
                }
                let known = matches!(
                    op,
                    BPF_JEQ
                        | BPF_JGT
                        | BPF_JGE
                        | BPF_JSET
                        | BPF_JNE
                        | BPF_JSGT
                        | BPF_JSGE
                        | BPF_JLT
                        | BPF_JLE
                        | BPF_JSLT
                        | BPF_JSLE
                );
                if !known {
                    verifier_log(vlog, "unknown jump opcode");
                    return EINVAL;
                }
                let t = pc as i64 + 1 + ins.off as i64;
                if t <= pc as i64 || t >= insns.len() as i64 {
                    verifier_log(vlog, "conditional jump out of range or backward");
                    return EINVAL;
                }
                if pc + 1 >= insns.len() {
                    verifier_log(vlog, "jump falls off the end");
                    return EINVAL;
                }
            }
            _ => {
                verifier_log(vlog, "unknown instruction class");
                return EINVAL;
            }
        }
    }
    0
}

fn ptr_base(t: RegType) -> i32 {
    match t {
        RegType::Stack(o) => o,
        RegType::MapVal(_, o) => o,
        _ => 0,
    }
}

fn insn_imm_u32(ins: BpfInsn) -> u32 {
    ins.imm as u32
}

fn endian_value(v: u64, ins: BpfInsn) -> u64 {
    let be = ins.code & 0x08 != 0;
    match ins.imm {
        16 => {
            if be {
                (v as u16).swap_bytes() as u64
            } else {
                v & 0xffff
            }
        }
        32 => {
            if be {
                (v as u32).swap_bytes() as u64
            } else {
                v & 0xffff_ffff
            }
        }
        _ => {
            if be {
                v.swap_bytes()
            } else {
                v
            }
        }
    }
}

fn scalar_result(dst: RegType, ins: BpfInsn, src: RegType) -> RegType {
    let is64 = ins.code & 0x07 == BPF_ALU64;
    let op = ins.code & 0xf0;
    let use_x = ins.code & 0x08 != 0;
    if let (RegType::Const(a), RegType::Const(b)) = (dst, src) {
        let b = if use_x { b } else { ins.imm as i64 as u64 };
        let r = if is64 {
            match op {
                BPF_ADD => a.wrapping_add(b),
                BPF_SUB => a.wrapping_sub(b),
                BPF_MUL => a.wrapping_mul(b),
                BPF_DIV => {
                    if b == 0 {
                        0
                    } else {
                        a / b
                    }
                }
                BPF_MOD => {
                    if b == 0 {
                        a
                    } else {
                        a % b
                    }
                }
                BPF_OR => a | b,
                BPF_AND => a & b,
                BPF_LSH => a.wrapping_shl((b & 63) as u32),
                BPF_RSH => a.wrapping_shr((b & 63) as u32),
                BPF_ARSH => ((a as i64) >> ((b & 63) as u32)) as u64,
                BPF_XOR => a ^ b,
                BPF_NEG => 0u64.wrapping_sub(a),
                _ => return RegType::Scalar,
            }
        } else {
            let (a32, b32) = (a as u32, b as u32);
            let r32 = match op {
                BPF_ADD => a32.wrapping_add(b32),
                BPF_SUB => a32.wrapping_sub(b32),
                BPF_MUL => a32.wrapping_mul(b32),
                BPF_DIV => {
                    if b32 == 0 {
                        0
                    } else {
                        a32 / b32
                    }
                }
                BPF_MOD => {
                    if b32 == 0 {
                        a32
                    } else {
                        a32 % b32
                    }
                }
                BPF_OR => a32 | b32,
                BPF_AND => a32 & b32,
                BPF_LSH => a32.wrapping_shl(b32 & 31),
                BPF_RSH => a32.wrapping_shr(b32 & 31),
                BPF_ARSH => ((a32 as i32) >> (b32 & 31)) as u32,
                BPF_XOR => a32 ^ b32,
                BPF_NEG => 0u32.wrapping_sub(a32),
                _ => return RegType::Scalar,
            };
            return RegType::Const(r32 as u64);
        };
        return RegType::Const(r);
    }
    RegType::Scalar
}

/// Analyze one program.  The return value is 0 on success and a negative Linux
/// errno on failure; the log has already been extended in either case.
unsafe fn verify(insns: &[BpfInsn], vmaps: &[*mut BpfMap], vlog: &mut VLog) -> i64 {
    let structural = verify_structure(insns, vlog);
    if structural != 0 {
        return structural;
    }

    let mut states: alloc::vec::Vec<Option<State>> = alloc::vec![None; insns.len()];
    let mut work: alloc::vec::Vec<(usize, State)> = alloc::vec![(0usize, State::initial())];
    let mut steps = 0usize;

    while let Some((pc, incoming)) = work.pop() {
        steps += 1;
        if steps > BPF_MAX_VERIFIER_STEPS {
            verifier_log(vlog, "verifier step budget exceeded");
            return E2BIG;
        }
        let mut st = match states[pc] {
            Some(prev) => {
                let joined = join_state(&prev, &incoming);
                if joined == prev {
                    continue;
                }
                joined
            }
            None => incoming,
        };
        states[pc] = Some(st);
        let ins = insns[pc];
        let class = ins.code & 0x07;

        match class {
            BPF_LD => {
                let t = if ins.src() == BPF_PSEUDO_MAP_FD as usize {
                    let id = ins.imm as u32;
                    if find_vmap(vmaps, id).is_none() {
                        verifier_log(vlog, "map fd was not resolved");
                        return EACCES;
                    }
                    RegType::MapPtr(id)
                } else {
                    let lo = insn_imm_u32(ins) as u64;
                    let hi = insn_imm_u32(insns[pc + 1]) as u64;
                    RegType::Const(lo | (hi << 32))
                };
                st.regs[ins.dst()] = t;
                work.push((pc + 2, st));
            }
            BPF_LDX => {
                let dst = ins.dst();
                let size = ins.size();
                let rt = st.regs[ins.src()];
                if check_mem(vmaps, rt, ptr_base(rt), ins.off, size, false, &mut st).is_err() {
                    verifier_log(vlog, "invalid load from register base");
                    return EACCES;
                }
                st.regs[dst] = RegType::Scalar;
                work.push((pc + 1, st));
            }
            BPF_ST | BPF_STX => {
                let size = ins.size();
                let dst = ins.dst();
                let rt = st.regs[dst];
                if class == BPF_STX {
                    let src = st.regs[ins.src()];
                    if !is_scalar(src) {
                        verifier_log(vlog, "store of a pointer to memory");
                        return EACCES;
                    }
                }
                if check_mem(vmaps, rt, ptr_base(rt), ins.off, size, true, &mut st).is_err() {
                    verifier_log(vlog, "invalid store to register base");
                    return EACCES;
                }
                work.push((pc + 1, st));
            }
            BPF_ALU | BPF_ALU64 => {
                let dst = ins.dst();
                let src = ins.src();
                let op = ins.code & 0xf0;
                let is64 = class == BPF_ALU64;
                let dst_t = st.regs[dst];
                if op == BPF_END {
                    if is64 || !is_scalar(dst_t) || !matches!(ins.imm, 16 | 32 | 64) {
                        verifier_log(vlog, "invalid endianness operation");
                        return EACCES;
                    }
                    st.regs[dst] = match dst_t {
                        RegType::Const(v) => RegType::Const(endian_value(v, ins)),
                        _ => RegType::Scalar,
                    };
                    work.push((pc + 1, st));
                    continue;
                }
                if op == BPF_MOV {
                    let t = if ins.code & 0x08 != 0 {
                        let s = st.regs[src];
                        if s == RegType::Uninit {
                            verifier_log(vlog, "read of uninitialized register");
                            return EACCES;
                        }
                        if !is64 && !is_scalar(s) {
                            verifier_log(vlog, "32-bit move truncates a pointer");
                            return EACCES;
                        }
                        s
                    } else {
                        RegType::Const(ins.imm as i64 as u64)
                    };
                    st.regs[dst] = if is64 {
                        t
                    } else {
                        match t {
                            RegType::Const(v) => RegType::Const(v & 0xffff_ffff),
                            RegType::Scalar => RegType::Scalar,
                            _ => {
                                verifier_log(vlog, "invalid 32-bit move");
                                return EACCES;
                            }
                        }
                    };
                    work.push((pc + 1, st));
                    continue;
                }

                if matches!(
                    dst_t,
                    RegType::Stack(_)
                        | RegType::MapVal(_, _)
                        | RegType::MapPtr(_)
                        | RegType::Ctx
                        | RegType::MapValOrNull(_)
                ) {
                    if !is64 || !matches!(op, BPF_ADD | BPF_SUB) {
                        verifier_log(vlog, "invalid pointer arithmetic");
                        return EACCES;
                    }
                    let delta: i64 = if ins.code & 0x08 != 0 {
                        match st.regs[src] {
                            RegType::Const(v) => v as i64,
                            _ => {
                                verifier_log(vlog, "pointer add with non-constant register");
                                return EACCES;
                            }
                        }
                    } else {
                        ins.imm as i64
                    };
                    let adjust = if op == BPF_ADD { delta } else { -delta };
                    let new = match dst_t {
                        RegType::Stack(o) => {
                            let n = o as i64 + adjust;
                            if !(-(BPF_STACK_SIZE as i64)..=0).contains(&n) {
                                verifier_log(vlog, "stack pointer leaves the frame");
                                return EACCES;
                            }
                            RegType::Stack(n as i32)
                        }
                        RegType::MapVal(id, o) => {
                            let n = o as i64 + adjust;
                            if n < -(BPF_MAX_VALUE as i64) || n > BPF_MAX_VALUE as i64 {
                                verifier_log(vlog, "map value pointer leaves the map");
                                return EACCES;
                            }
                            RegType::MapVal(id, n as i32)
                        }
                        RegType::MapValOrNull(_) => {
                            verifier_log(vlog, "arithmetic on a nullable map value");
                            return EACCES;
                        }
                        _ => {
                            verifier_log(vlog, "arithmetic on a map/context pointer");
                            return EACCES;
                        }
                    };
                    st.regs[dst] = new;
                    work.push((pc + 1, st));
                    continue;
                }

                if dst_t == RegType::Uninit {
                    verifier_log(vlog, "read of uninitialized destination register");
                    return EACCES;
                }
                if ins.code & 0x08 != 0 {
                    let s = st.regs[src];
                    if s == RegType::Uninit {
                        verifier_log(vlog, "read of uninitialized source register");
                        return EACCES;
                    }
                    if !is_scalar(s) {
                        verifier_log(vlog, "scalar ALU with pointer source");
                        return EACCES;
                    }
                }
                if op == BPF_NEG {
                    if ins.code & 0x08 != 0 {
                        verifier_log(vlog, "NEG with a source register");
                        return EINVAL;
                    }
                } else if !matches!(
                    op,
                    BPF_ADD
                        | BPF_SUB
                        | BPF_MUL
                        | BPF_DIV
                        | BPF_OR
                        | BPF_AND
                        | BPF_LSH
                        | BPF_RSH
                        | BPF_MOD
                        | BPF_XOR
                        | BPF_ARSH
                ) {
                    verifier_log(vlog, "unknown ALU opcode");
                    return EINVAL;
                }
                st.regs[dst] = scalar_result(dst_t, ins, st.regs[src]);
                work.push((pc + 1, st));
            }
            BPF_JMP | BPF_JMP32 => {
                let op = ins.code & 0xf0;
                let is32 = class == BPF_JMP32;
                if op == BPF_EXIT {
                    let r0 = st.regs[0];
                    if r0 == RegType::Uninit {
                        verifier_log(vlog, "exit with uninitialized R0");
                        return EACCES;
                    }
                    if !is_scalar(r0) {
                        verifier_log(vlog, "exit leaks a pointer in R0");
                        return EACCES;
                    }
                    continue;
                }
                if op == BPF_CALL {
                    let r0 = match check_helper(vmaps, ins, &mut st, vlog) {
                        Ok(t) => t,
                        Err(e) => return e,
                    };
                    st.regs[0] = r0;
                    for i in 1..=5 {
                        st.regs[i] = RegType::Uninit;
                    }
                    work.push((pc + 1, st));
                    continue;
                }
                if op == BPF_JA {
                    let target = pc + 1 + ins.off as usize;
                    work.push((target, st));
                    continue;
                }

                let dst_t = st.regs[ins.dst()];
                let src_t = if ins.code & 0x08 != 0 {
                    st.regs[ins.src()]
                } else {
                    RegType::Const(ins.imm as i64 as u64)
                };
                if ins.code & 0x08 != 0 && src_t == RegType::Uninit {
                    verifier_log(vlog, "jump reads an uninitialized register");
                    return EACCES;
                }
                if is32 {
                    if !is_scalar(dst_t) || !is_scalar(src_t) {
                        verifier_log(vlog, "32-bit jump with a pointer operand");
                        return EACCES;
                    }
                } else if !is_scalar(dst_t) || !is_scalar(src_t) {
                    let null_test = ins.code & 0x08 == 0
                        && ins.imm == 0
                        && matches!(dst_t, RegType::MapValOrNull(_))
                        && matches!(op, BPF_JEQ | BPF_JNE);
                    if !null_test {
                        verifier_log(vlog, "pointer comparison is not a null check");
                        return EACCES;
                    }
                }

                let mut taken = st;
                let mut fall = st;
                if let RegType::MapValOrNull(id) = dst_t {
                    if ins.code & 0x08 == 0 && ins.imm == 0 {
                        let ref_taken = if op == BPF_JEQ {
                            RegType::Scalar
                        } else {
                            RegType::MapVal(id, 0)
                        };
                        let ref_fall = if op == BPF_JEQ {
                            RegType::MapVal(id, 0)
                        } else {
                            RegType::Scalar
                        };
                        taken.regs[ins.dst()] = ref_taken;
                        fall.regs[ins.dst()] = ref_fall;
                    }
                }
                let target = pc + 1 + ins.off as usize;
                work.push((target, taken));
                work.push((pc + 1, fall));
            }
            _ => {
                verifier_log(vlog, "unknown instruction class in dataflow");
                return EINVAL;
            }
        }
        if work.len() > BPF_MAX_WORK {
            verifier_log(vlog, "verifier worklist budget exceeded");
            return E2BIG;
        }
    }
    verifier_log(vlog, "program verified");
    0
}

// ---------------------------------------------------------------------------
// Runtime interpreter
// ---------------------------------------------------------------------------

struct RunEnv<'a> {
    packet: &'a [u8],
}

unsafe fn run_prog(prog: *mut BpfProg, packet: &[u8], ctx: &SkbCtx) -> u64 {
    let insns = core::slice::from_raw_parts((*prog).insns, (*prog).len as usize);
    let mut regs = [0u64; 11];
    let mut stack = [0u8; BPF_STACK_SIZE];
    regs[1] = ctx as *const SkbCtx as u64;
    regs[10] = stack.as_mut_ptr().add(BPF_STACK_SIZE) as u64;
    let env = RunEnv { packet };
    let mut pc = 0usize;
    let mut budget = 1_000_000usize;
    loop {
        if pc >= insns.len() || budget == 0 {
            return 0;
        }
        budget -= 1;
        let ins = insns[pc];
        let class = ins.code & 0x07;
        match class {
            BPF_LD => {
                if ins.code != (BPF_LD | BPF_DW | BPF_IMM) {
                    return 0;
                }
                let lo = insn_imm_u32(ins) as u64;
                let hi = insn_imm_u32(insns[pc + 1]) as u64;
                regs[ins.dst()] = if ins.src() == BPF_PSEUDO_MAP_FD as usize {
                    // The verifier stores the map id here; helpers resolve it
                    // through the program's map reference list.
                    ins.imm as u32 as u64
                } else {
                    lo | (hi << 32)
                };
                pc += 2;
            }
            BPF_LDX => {
                let addr = regs[ins.src()].wrapping_add(ins.off as i64 as u64);
                let v = match ins.size() {
                    1 => core::ptr::read_volatile(addr as *const u8) as u64,
                    2 => core::ptr::read_volatile(addr as *const u16) as u64,
                    4 => core::ptr::read_volatile(addr as *const u32) as u64,
                    _ => core::ptr::read_volatile(addr as *const u64),
                };
                regs[ins.dst()] = v;
                pc += 1;
            }
            BPF_ST | BPF_STX => {
                let addr = regs[ins.dst()].wrapping_add(ins.off as i64 as u64);
                let v = if class == BPF_ST {
                    ins.imm as i64 as u64
                } else {
                    regs[ins.src()]
                };
                match ins.size() {
                    1 => core::ptr::write_volatile(addr as *mut u8, v as u8),
                    2 => core::ptr::write_volatile(addr as *mut u16, v as u16),
                    4 => core::ptr::write_volatile(addr as *mut u32, v as u32),
                    _ => core::ptr::write_volatile(addr as *mut u64, v),
                }
                pc += 1;
            }
            BPF_ALU | BPF_ALU64 => {
                let op = ins.code & 0xf0;
                let is64 = class == BPF_ALU64;
                let dst = ins.dst();
                if op == BPF_MOV {
                    if ins.code & 0x08 != 0 {
                        let v = regs[ins.src()];
                        regs[dst] = if is64 { v } else { v & 0xffff_ffff };
                    } else {
                        regs[dst] = if is64 {
                            ins.imm as i64 as u64
                        } else {
                            ins.imm as u32 as u64
                        };
                    }
                    pc += 1;
                    continue;
                }
                if op == BPF_END {
                    let v = regs[dst];
                    let be = ins.code & 0x08 != 0;
                    regs[dst] = match ins.imm {
                        16 => {
                            if be {
                                (v as u16).swap_bytes() as u64
                            } else {
                                v & 0xffff
                            }
                        }
                        32 => {
                            if be {
                                (v as u32).swap_bytes() as u64
                            } else {
                                v & 0xffff_ffff
                            }
                        }
                        _ => {
                            if be {
                                v.swap_bytes()
                            } else {
                                v
                            }
                        }
                    };
                    pc += 1;
                    continue;
                }
                let src = if ins.code & 0x08 != 0 {
                    regs[ins.src()]
                } else {
                    ins.imm as i64 as u64
                };
                if is64 {
                    let a = regs[dst];
                    regs[dst] = match op {
                        BPF_ADD => a.wrapping_add(src),
                        BPF_SUB => a.wrapping_sub(src),
                        BPF_MUL => a.wrapping_mul(src),
                        BPF_DIV => {
                            if src == 0 {
                                0
                            } else {
                                a / src
                            }
                        }
                        BPF_OR => a | src,
                        BPF_AND => a & src,
                        BPF_LSH => a.wrapping_shl((src & 63) as u32),
                        BPF_RSH => a.wrapping_shr((src & 63) as u32),
                        BPF_ARSH => ((a as i64) >> ((src & 63) as u32)) as u64,
                        BPF_NEG => 0u64.wrapping_sub(a),
                        BPF_MOD => {
                            if src == 0 {
                                a
                            } else {
                                a % src
                            }
                        }
                        BPF_XOR => a ^ src,
                        _ => return 0,
                    };
                } else {
                    let a = regs[dst] as u32;
                    let b = src as u32;
                    let r = match op {
                        BPF_ADD => a.wrapping_add(b),
                        BPF_SUB => a.wrapping_sub(b),
                        BPF_MUL => a.wrapping_mul(b),
                        BPF_DIV => {
                            if b == 0 {
                                0
                            } else {
                                a / b
                            }
                        }
                        BPF_OR => a | b,
                        BPF_AND => a & b,
                        BPF_LSH => a.wrapping_shl(b & 31),
                        BPF_RSH => a.wrapping_shr(b & 31),
                        BPF_ARSH => ((a as i32) >> (b & 31)) as u32,
                        BPF_NEG => 0u32.wrapping_sub(a),
                        BPF_MOD => {
                            if b == 0 {
                                a
                            } else {
                                a % b
                            }
                        }
                        BPF_XOR => a ^ b,
                        _ => return 0,
                    };
                    regs[dst] = r as u64;
                }
                pc += 1;
            }
            BPF_JMP | BPF_JMP32 => {
                let op = ins.code & 0xf0;
                if op == BPF_EXIT {
                    return regs[0];
                }
                if op == BPF_CALL {
                    let r = run_helper(prog, &env, &mut regs, ins.imm);
                    regs[0] = r;
                    pc += 1;
                    continue;
                }
                if op == BPF_JA {
                    pc = (pc as i64 + 1 + ins.off as i64) as usize;
                    continue;
                }
                let is32 = class == BPF_JMP32;
                let a = if is32 {
                    regs[ins.dst()] as u32 as u64
                } else {
                    regs[ins.dst()]
                };
                let b = if ins.code & 0x08 != 0 {
                    if is32 {
                        regs[ins.src()] as u32 as u64
                    } else {
                        regs[ins.src()]
                    }
                } else if is32 {
                    ins.imm as u32 as u64
                } else {
                    ins.imm as i64 as u64
                };
                let cond = match op {
                    BPF_JEQ => a == b,
                    BPF_JGT => a > b,
                    BPF_JGE => a >= b,
                    BPF_JSET => a & b != 0,
                    BPF_JNE => a != b,
                    BPF_JSGT => (a as i64) > (b as i64),
                    BPF_JSGE => (a as i64) >= (b as i64),
                    BPF_JLT => a < b,
                    BPF_JLE => a <= b,
                    BPF_JSLT => (a as i64) < (b as i64),
                    BPF_JSLE => (a as i64) <= (b as i64),
                    _ => return 0,
                };
                if cond {
                    pc = (pc as i64 + 1 + ins.off as i64) as usize;
                } else {
                    pc += 1;
                }
            }
            _ => return 0,
        }
    }
}

unsafe fn prog_map(prog: *mut BpfProg, id: u32) -> *mut BpfMap {
    for m in (*prog).maps {
        if !m.is_null() && (*m).id == id {
            return m;
        }
    }
    core::ptr::null_mut()
}

unsafe fn run_helper(
    prog: *mut BpfProg,
    env: &RunEnv<'_>,
    regs: &mut [u64; 11],
    id: i32,
) -> u64 {
    match id {
        BPF_FUNC_MAP_LOOKUP_ELEM => {
            let map = prog_map(prog, regs[1] as u32);
            if map.is_null() {
                return 0;
            }
            let key = core::slice::from_raw_parts(regs[2] as *const u8, (*map).key_size as usize);
            map_lookup_ptr(map, key) as u64
        }
        BPF_FUNC_MAP_UPDATE_ELEM => {
            let map = prog_map(prog, regs[1] as u32);
            if map.is_null() {
                return EINVAL as u64;
            }
            let key = core::slice::from_raw_parts(regs[2] as *const u8, (*map).key_size as usize);
            map_update_ptr(map, key, regs[3] as *const u8, regs[4]) as u64
        }
        BPF_FUNC_MAP_DELETE_ELEM => {
            let map = prog_map(prog, regs[1] as u32);
            if map.is_null() {
                return EINVAL as u64;
            }
            let key = core::slice::from_raw_parts(regs[2] as *const u8, (*map).key_size as usize);
            map_delete_ptr(map, key) as u64
        }
        BPF_FUNC_KTIME_GET_NS => crate::pit::ticks().saturating_mul(1_000_000),
        BPF_FUNC_GET_PRANDOM_U32 => next_random() as u32 as u64,
        BPF_FUNC_GET_SMP_PROCESSOR_ID => {
            crate::smp::this_cpu().index.load(Ordering::Relaxed) as u64
        }
        BPF_FUNC_GET_CURRENT_PID_TGID => {
            let t = sched::current();
            if t.is_null() {
                0
            } else {
                (((*t).tgid as u64) << 32) | (*t).tid as u64
            }
        }
        BPF_FUNC_GET_CURRENT_UID_GID => {
            let t = sched::current();
            if t.is_null() {
                0
            } else {
                (((*t).cred.egid as u64) << 32) | (*t).cred.euid as u64
            }
        }
        BPF_FUNC_SKB_LOAD_BYTES => {
            let off = regs[2] as usize;
            let len = regs[4] as usize;
            if off.checked_add(len).map_or(true, |e| e > env.packet.len()) {
                return (-14i64) as u64;
            }
            core::ptr::copy_nonoverlapping(
                env.packet.as_ptr().add(off),
                regs[3] as *mut u8,
                len,
            );
            0
        }
        _ => 0,
    }
}

static RANDOM_STATE: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

fn next_random() -> u64 {
    let mut old = RANDOM_STATE.load(Ordering::Relaxed);
    loop {
        let mut x = old;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        match RANDOM_STATE.compare_exchange_weak(old, x, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return x,
            Err(now) => old = now,
        }
    }
}

// ---------------------------------------------------------------------------
// Socket attachment
// ---------------------------------------------------------------------------

pub fn socket_attach_prog(prog_slot: u16, sock_id: u16) -> i64 {
    unsafe {
        if sock_id as usize >= crate::net::MAX_SOCKETS {
            return EINVAL;
        }
        let prog = prog_slot_get(prog_slot as usize);
        if prog.is_null() {
            return EBADF;
        }
        if (*prog).prog_type != BPF_PROG_TYPE_SOCKET_FILTER {
            prog_put(prog);
            return EINVAL;
        }
        let old = {
            let _g = FILTER_LOCK.lock();
            let old = SOCKET_FILTERS[sock_id as usize];
            SOCKET_FILTERS[sock_id as usize] = prog_slot.wrapping_add(1);
            old
        };
        if old != 0 {
            if old == prog_slot.wrapping_add(1) {
                // Re-attaching the same program: drop the extra reference
                // this call took and keep the existing table reference.
                prog_put(prog);
            } else {
                prog_put_slot((old - 1) as usize);
            }
        }
        0
    }
}

pub fn socket_detach(sock_id: u16) -> bool {
    unsafe {
        if sock_id as usize >= crate::net::MAX_SOCKETS {
            return false;
        }
        let old = {
            let _g = FILTER_LOCK.lock();
            let old = SOCKET_FILTERS[sock_id as usize];
            SOCKET_FILTERS[sock_id as usize] = 0;
            old
        };
        if old == 0 {
            return false;
        }
        prog_put_slot((old - 1) as usize);
        true
    }
}

/// Called by the network stack for a matching UDP datagram.  `packet` is the
/// UDP header plus payload (the same view Linux's socket filter gets at the
/// transport layer).  Returns `None` when no filter is attached, otherwise the
/// program's verdict in the low 32 bits.
pub fn socket_filter_run(sock_id: u16, packet: &[u8]) -> Option<u32> {
    unsafe {
        if sock_id as usize >= crate::net::MAX_SOCKETS {
            return None;
        }
        let prog = {
            let _g = FILTER_LOCK.lock();
            let v = SOCKET_FILTERS[sock_id as usize];
            if v == 0 {
                return None;
            }
            prog_slot_get((v - 1) as usize)
        };
        if prog.is_null() {
            return None;
        }
        let ctx = SkbCtx::new(packet.len() as u32);
        let start = crate::pit::ticks();
        let r = run_prog(prog, packet, &ctx);
        let elapsed = crate::pit::ticks().saturating_sub(start);
        (*prog).run_cnt.fetch_add(1, Ordering::Relaxed);
        (*prog)
            .run_time_ns
            .fetch_add(elapsed.saturating_mul(1_000_000), Ordering::Relaxed);
        prog_put(prog);
        Some(r as u32)
    }
}

// ---------------------------------------------------------------------------
// bpf(2) attribute layouts (linux/bpf.h)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct AttrMapCreate {
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    map_flags: u32,
    inner_map_fd: u32,
    numa_node: u32,
    map_name: [u8; BPF_OBJ_NAME_LEN],
    map_ifindex: u32,
    btf_fd: u32,
    btf_key_type_id: u32,
    btf_value_type_id: u32,
    btf_vmlinux_value_type_id: u32,
    map_extra: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AttrMapElem {
    map_fd: u32,
    key: u64,
    value: u64,
    flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AttrProgLoad {
    prog_type: u32,
    insn_cnt: u32,
    insns: u64,
    license: u64,
    log_level: u32,
    log_size: u32,
    log_buf: u64,
    kern_version: u32,
    prog_flags: u32,
    prog_name: [u8; BPF_OBJ_NAME_LEN],
    prog_ifindex: u32,
    expected_attach_type: u32,
    prog_btf_fd: u32,
    func_info_rec_size: u32,
    func_info: u64,
    func_info_cnt: u32,
    line_info_rec_size: u32,
    line_info: u64,
    line_info_cnt: u32,
    attach_btf_id: u32,
    attach_prog_fd: u32,
    core_relo_cnt: u32,
    fd_array: u64,
    core_relos: u64,
    core_relo_rec_size: u32,
    log_true_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AttrTestRun {
    prog_fd: u32,
    retval: u32,
    data_size_in: u32,
    data_size_out: u32,
    data_in: u64,
    data_out: u64,
    repeat: u32,
    duration: u32,
    ctx_size_in: u32,
    ctx_size_out: u32,
    ctx_in: u64,
    ctx_out: u64,
    flags: u32,
    cpu: u32,
    batch_size: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AttrObjInfo {
    bpf_fd: u32,
    info_len: u32,
    info: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AttrGetId {
    id: u32,
    next_id: u32,
    open_flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AttrNextId {
    start_id: u32,
    next_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BpfMapInfo {
    type_: u32,
    id: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    map_flags: u32,
    name: [u8; BPF_OBJ_NAME_LEN],
    ifindex: u32,
    btf_vmlinux_value_type_id: u32,
    netns_dev: u64,
    netns_ino: u64,
    btf_id: u32,
    btf_key_type_id: u32,
    btf_value_type_id: u32,
    _pad: u32,
    map_extra: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BpfProgInfo {
    type_: u32,
    id: u32,
    tag: [u8; BPF_TAG_LEN],
    jited_prog_len: u32,
    xlated_prog_len: u32,
    jited_prog_insns: u64,
    xlated_prog_insns: u64,
    load_time: u64,
    created_by_uid: u32,
    nr_map_ids: u32,
    map_ids: u64,
    name: [u8; BPF_OBJ_NAME_LEN],
    ifindex: u32,
    gpl: u32,
    netns_dev: u64,
    netns_ino: u64,
    nr_jited_ksyms: u32,
    nr_jited_func_lens: u32,
    jited_ksyms: u64,
    jited_func_lens: u64,
    btf_id: u32,
    func_info_rec_size: u32,
    func_info: u64,
    nr_func_info: u32,
    nr_line_info: u32,
    line_info: u64,
    jited_line_info: u64,
    nr_jited_line_info: u32,
    line_info_rec_size: u32,
    jited_line_info_rec_size: u32,
    nr_prog_tags: u32,
    prog_tags: u64,
    run_time_ns: u64,
    run_cnt: u64,
    recursion_misses: u64,
    verified_insns: u32,
    attach_btf_obj_id: u32,
    attach_btf_id: u32,
    _pad: u32,
}

unsafe fn read_attr<T: Copy>(pml4: u64, uattr: u64, size: u32, min: usize) -> Result<T, i64> {
    if (size as usize) < min || size > BPF_ATTR_MAX {
        return Err(EINVAL);
    }
    let n = (size as usize).min(core::mem::size_of::<T>());
    let mut v: T = core::mem::zeroed();
    let bytes = core::slice::from_raw_parts_mut(&mut v as *mut T as *mut u8, n);
    crate::linux::copy_from_user(pml4, uattr, bytes).map_err(|e| e as i64)?;
    Ok(v)
}

unsafe fn read_gpl(pml4: u64, uptr: u64) -> Result<u32, i64> {
    if uptr == 0 {
        return Ok(0);
    }
    let mut buf = [0u8; 64];
    let mut n = 0usize;
    while n < buf.len() {
        let mut b = [0u8; 1];
        crate::linux::copy_from_user(pml4, uptr + n as u64, &mut b).map_err(|e| e as i64)?;
        buf[n] = b[0];
        if b[0] == 0 {
            break;
        }
        n += 1;
    }
    let len = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    Ok(if buf[..len]
        .windows(3)
        .any(|w| w.eq_ignore_ascii_case(b"GPL"))
    {
        1
    } else {
        0
    })
}

fn tag_of(insns: &[BpfInsn]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let bytes = unsafe {
        core::slice::from_raw_parts(
            insns.as_ptr() as *const u8,
            insns.len() * core::mem::size_of::<BpfInsn>(),
        )
    };
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

// ---------------------------------------------------------------------------
// bpf(2) command implementations
// ---------------------------------------------------------------------------

unsafe fn map_create(a: AttrMapCreate) -> i64 {
    let map_type = a.map_type;
    if map_type != BPF_MAP_TYPE_ARRAY && map_type != BPF_MAP_TYPE_HASH {
        return EINVAL;
    }
    if a.key_size == 0 || a.key_size > BPF_MAX_KEY {
        return EINVAL;
    }
    if a.value_size == 0 || a.value_size > BPF_MAX_VALUE {
        return EINVAL;
    }
    if a.max_entries == 0 || a.max_entries > BPF_MAX_ENTRIES {
        return EINVAL;
    }
    if map_type == BPF_MAP_TYPE_ARRAY && a.key_size != 4 {
        return EINVAL;
    }
    if a.map_flags != 0
        || a.inner_map_fd != 0
        || a.numa_node != 0
        || a.map_ifindex != 0
        || a.btf_fd != 0
        || a.btf_key_type_id != 0
        || a.btf_value_type_id != 0
        || a.btf_vmlinux_value_type_id != 0
        || a.map_extra != 0
    {
        return EINVAL;
    }

    let value_size = a.value_size as usize;
    let key_size = a.key_size as usize;
    let bytes = if map_type == BPF_MAP_TYPE_ARRAY {
        (a.max_entries as usize)
            .checked_mul(value_size)
            .unwrap_or(usize::MAX)
    } else {
        let slot = align8(8 + align8(key_size) + value_size);
        (a.max_entries as usize)
            .checked_mul(slot)
            .unwrap_or(usize::MAX)
    };
    if bytes > BPF_MAX_MAP_BYTES {
        return E2BIG;
    }

    let mut slot = usize::MAX;
    {
        let _g = MAP_LOCK.lock();
        if MAP_BYTES + bytes > BPF_TOTAL_MAP_BYTES {
            return ENOMEM;
        }
        for i in 0..BPF_MAX_OBJECTS {
            if MAP_SLOTS[i].is_null() {
                slot = i;
                break;
            }
        }
        if slot == usize::MAX {
            return ENFILE;
        }
    }

    let map = heap::kzalloc(core::mem::size_of::<BpfMap>()) as *mut BpfMap;
    if map.is_null() {
        return ENOMEM;
    }
    let data = heap::kzalloc(bytes) as *mut u8;
    if data.is_null() {
        heap::kfree(map as *mut u8);
        return ENOMEM;
    }
    (*map).refs = AtomicU32::new(1);
    (*map).map_type = map_type;
    (*map).key_size = a.key_size;
    (*map).value_size = a.value_size;
    (*map).max_entries = a.max_entries;
    (*map).flags = a.map_flags;
    (*map).bytes = bytes;
    (*map).data = data;
    (*map).name = a.map_name;
    (*map).lock = IrqSpinLock::new();

    {
        let _g = MAP_LOCK.lock();
        let mut taken = slot;
        if !MAP_SLOTS[slot].is_null() {
            taken = usize::MAX;
            for i in 0..BPF_MAX_OBJECTS {
                if MAP_SLOTS[i].is_null() {
                    taken = i;
                    break;
                }
            }
        }
        if taken == usize::MAX || MAP_BYTES + bytes > BPF_TOTAL_MAP_BYTES {
            heap::kfree(data);
            heap::kfree(map as *mut u8);
            return ENFILE;
        }
        slot = taken;
        (*map).id = NEXT_MAP_ID;
        NEXT_MAP_ID = NEXT_MAP_ID.wrapping_add(1);
        if NEXT_MAP_ID == 0 {
            NEXT_MAP_ID = 1;
        }
        MAP_SLOTS[slot] = map;
        MAP_BYTES += bytes;
    }

    crate::linux::install_kind(FD_BPF_MAP, slot as u16, 0, 0, false)
}

unsafe fn map_elem(pml4: u64, a: AttrMapElem, command: u32) -> i64 {
    let slot = match map_slot_from_fd(a.map_fd as i32) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let map = map_slot_get(slot);
    if map.is_null() {
        return EBADF;
    }
    let key_size = (*map).key_size as usize;
    let value_size = (*map).value_size as usize;
    let ret = (|| -> i64 {
        let mut key = [0u8; BPF_MAX_KEY as usize];
        if command == BPF_MAP_GET_NEXT_KEY && a.key == 0 {
            if a.value == 0 {
                return EFAULT;
            }
            let mut next = [0u8; BPF_MAX_KEY as usize];
            let r = map_next_key_ptr(map, None, &mut next[..key_size]);
            if r != 0 {
                return r;
            }
            if crate::linux::write_user(pml4, a.value, &next[..key_size]).is_err() {
                return EFAULT;
            }
            return 0;
        }
        if a.key == 0 {
            return EFAULT;
        }
        if crate::linux::copy_from_user(pml4, a.key, &mut key[..key_size]).is_err() {
            return EFAULT;
        }
        match command {
            BPF_MAP_LOOKUP_ELEM => {
                if a.value == 0 {
                    return EFAULT;
                }
                let mut value = alloc::vec![0u8; value_size];
                let p = map_lookup_ptr(map, &key[..key_size]);
                if p.is_null() {
                    return ENOENT;
                }
                core::ptr::copy_nonoverlapping(p, value.as_mut_ptr(), value_size);
                if crate::linux::write_user(pml4, a.value, &value).is_err() {
                    return EFAULT;
                }
                0
            }
            BPF_MAP_UPDATE_ELEM => {
                if a.value == 0 {
                    return EFAULT;
                }
                if (*map).frozen != 0 {
                    return EPERM;
                }
                if a.flags > BPF_MAP_UPDATE_EXIST {
                    return EINVAL;
                }
                let mut value = alloc::vec![0u8; value_size];
                if crate::linux::copy_from_user(pml4, a.value, &mut value).is_err() {
                    return EFAULT;
                }
                map_update_ptr(map, &key[..key_size], value.as_ptr(), a.flags)
            }
            BPF_MAP_DELETE_ELEM => {
                if (*map).frozen != 0 {
                    return EPERM;
                }
                map_delete_ptr(map, &key[..key_size])
            }
            BPF_MAP_GET_NEXT_KEY => {
                if a.value == 0 {
                    return EFAULT;
                }
                let mut next = [0u8; BPF_MAX_KEY as usize];
                let r = map_next_key_ptr(map, Some(&key[..key_size]), &mut next[..key_size]);
                if r != 0 {
                    return r;
                }
                if crate::linux::write_user(pml4, a.value, &next[..key_size]).is_err() {
                    return EFAULT;
                }
                0
            }
            _ => EINVAL,
        }
    })();
    map_put(map);
    ret
}

unsafe fn prog_load(pml4: u64, a: AttrProgLoad) -> i64 {
    if a.prog_type != BPF_PROG_TYPE_SOCKET_FILTER {
        return EINVAL;
    }
    if a.insn_cnt == 0 {
        return EINVAL;
    }
    if a.insn_cnt as usize > BPF_MAX_INSNS {
        return E2BIG;
    }
    if a.insns == 0 {
        return EFAULT;
    }
    if a.kern_version != 0
        || a.prog_flags != 0
        || a.prog_ifindex != 0
        || a.expected_attach_type != 0
        || a.prog_btf_fd != 0
        || a.func_info_rec_size != 0
        || a.func_info != 0
        || a.func_info_cnt != 0
        || a.line_info_rec_size != 0
        || a.line_info != 0
        || a.line_info_cnt != 0
        || a.attach_btf_id != 0
        || a.attach_prog_fd != 0
        || a.core_relo_cnt != 0
        || a.fd_array != 0
        || a.core_relos != 0
        || a.core_relo_rec_size != 0
    {
        return EINVAL;
    }
    let log_level = a.log_level;
    let log_size = a.log_size;
    if log_level > 0 && log_size > 0 && a.log_buf == 0 {
        return EINVAL;
    }

    let count = a.insn_cnt as usize;
    let insns_bytes = count * core::mem::size_of::<BpfInsn>();
    let insns = heap::kzalloc(insns_bytes) as *mut BpfInsn;
    if insns.is_null() {
        return ENOMEM;
    }
    if crate::linux::copy_from_user(
        pml4,
        a.insns,
        core::slice::from_raw_parts_mut(insns as *mut u8, insns_bytes),
    )
    .is_err()
    {
        heap::kfree(insns as *mut u8);
        return EFAULT;
    }

    let mut vmaps: alloc::vec::Vec<*mut BpfMap> = alloc::vec::Vec::new();
    // Resolve every map-fd pseudo instruction and replace its immediate with
    // the object id.  The verifier and interpreter never see a user fd, and a
    // stale fd cannot outlive the load call because the program holds a map
    // reference from here on.
    let mut i = 0usize;
    while i < count {
        let ins = *insns.add(i);
        if ins.code == (BPF_LD | BPF_DW | BPF_IMM) {
            if ins.src() == BPF_PSEUDO_MAP_FD as usize {
                let slot = match map_slot_from_fd(ins.imm) {
                    Ok(s) => s,
                    Err(e) => {
                        for m in vmaps {
                            map_put(m);
                        }
                        heap::kfree(insns as *mut u8);
                        return e;
                    }
                };
                let map = map_slot_get(slot);
                if map.is_null() {
                    for m in vmaps {
                        map_put(m);
                    }
                    heap::kfree(insns as *mut u8);
                    return EBADF;
                }
                let mut known = false;
                for m in &vmaps {
                    if *m == map {
                        known = true;
                        break;
                    }
                }
                if known {
                    map_put(map);
                } else {
                    if vmaps.len() >= BPF_MAX_PROG_MAPS {
                        map_put(map);
                        for m in vmaps {
                            map_put(m);
                        }
                        heap::kfree(insns as *mut u8);
                        return E2BIG;
                    }
                    vmaps.push(map);
                }
                let map_id = (*map).id;
                (*insns.add(i)).imm = map_id as i32;
            } else if ins.src() == BPF_PSEUDO_MAP_VALUE as usize {
                for m in vmaps {
                    map_put(m);
                }
                heap::kfree(insns as *mut u8);
                return EINVAL;
            }
            i += 2;
        } else {
            i += 1;
        }
    }

    let mut vlog = VLog::new();
    let verified = verify(core::slice::from_raw_parts(insns, count), &vmaps, &mut vlog);
    vlog.terminate();
    if verified != 0 {
        if log_level > 0 {
            let _ = vlog.copy_out(pml4, a.log_buf, log_size);
        }
        drop(vlog);
        for m in vmaps {
            map_put(m);
        }
        heap::kfree(insns as *mut u8);
        return verified;
    }
    if log_level > 0 {
        if let Err(e) = vlog.copy_out(pml4, a.log_buf, log_size) {
            drop(vlog);
            for m in vmaps {
                map_put(m);
            }
            heap::kfree(insns as *mut u8);
            return e;
        }
    }
    drop(vlog);

    let p = heap::kzalloc(core::mem::size_of::<BpfProg>()) as *mut BpfProg;
    if p.is_null() {
        for m in vmaps {
            map_put(m);
        }
        heap::kfree(insns as *mut u8);
        return ENOMEM;
    }
    let mut slot = usize::MAX;
    {
        let _g = PROG_LOCK.lock();
        for i in 0..BPF_MAX_OBJECTS {
            if PROG_SLOTS[i].is_null() {
                slot = i;
                break;
            }
        }
        if slot == usize::MAX {
            heap::kfree(p as *mut u8);
            for m in vmaps {
                map_put(m);
            }
            heap::kfree(insns as *mut u8);
            return ENFILE;
        }
    }
    (*p).refs = AtomicU32::new(1);
    (*p).prog_type = a.prog_type;
    (*p).len = a.insn_cnt;
    (*p).insns = insns;
    for (dst, src) in (*p).maps.iter_mut().zip(vmaps.iter()) {
        *dst = *src;
    }
    (*p).nmaps = vmaps.len() as u32;
    (*p).name = a.prog_name;
    (*p).tag = tag_of(core::slice::from_raw_parts(insns, count));
    (*p).gpl = match read_gpl(pml4, a.license) {
        Ok(g) => g,
        Err(e) => {
            for m in vmaps {
                map_put(m);
            }
            heap::kfree(insns as *mut u8);
            heap::kfree(p as *mut u8);
            return e;
        }
    };
    (*p).load_time = crate::pit::ticks().saturating_mul(1_000_000);
    {
        let _g = PROG_LOCK.lock();
        let mut taken = slot;
        if !PROG_SLOTS[slot].is_null() {
            taken = usize::MAX;
            for i in 0..BPF_MAX_OBJECTS {
                if PROG_SLOTS[i].is_null() {
                    taken = i;
                    break;
                }
            }
        }
        if taken == usize::MAX {
            heap::kfree(p as *mut u8);
            for m in vmaps {
                map_put(m);
            }
            heap::kfree(insns as *mut u8);
            return ENFILE;
        }
        slot = taken;
        (*p).id = NEXT_PROG_ID;
        NEXT_PROG_ID = NEXT_PROG_ID.wrapping_add(1);
        if NEXT_PROG_ID == 0 {
            NEXT_PROG_ID = 1;
        }
        PROG_SLOTS[slot] = p;
    }
    crate::linux::install_kind(FD_BPF_PROG, slot as u16, 0, 0, false)
}

unsafe fn prog_test_run(pml4: u64, a: AttrTestRun, uattr: u64) -> i64 {
    let slot = match prog_slot_from_fd(a.prog_fd as i32) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let prog = prog_slot_get(slot);
    if prog.is_null() {
        return EBADF;
    }
    let ret = (|| -> i64 {
        if (*prog).prog_type != BPF_PROG_TYPE_SOCKET_FILTER {
            return EINVAL;
        }
        if a.data_size_in == 0 || a.data_in == 0 {
            return EINVAL;
        }
        if a.data_size_in as usize > BPF_MAX_TEST_DATA {
            return E2BIG;
        }
        if a.flags != 0 || a.cpu != 0 || a.batch_size != 0 {
            return EINVAL;
        }
        if a.ctx_size_in > BPF_CTX_SIZE as u32 {
            return E2BIG;
        }
        let repeat = if a.repeat == 0 { 1 } else { a.repeat };
        if repeat > BPF_MAX_REPEAT {
            return E2BIG;
        }
        let n = a.data_size_in as usize;
        let mut data = alloc::vec![0u8; n];
        if crate::linux::copy_from_user(pml4, a.data_in, &mut data).is_err() {
            return EFAULT;
        }
        let mut ctx = SkbCtx::new(n as u32);
        if a.ctx_size_in > 0 {
            if a.ctx_in == 0 {
                return EFAULT;
            }
            let bytes = core::slice::from_raw_parts_mut(
                &mut ctx as *mut SkbCtx as *mut u8,
                a.ctx_size_in as usize,
            );
            if crate::linux::copy_from_user(pml4, a.ctx_in, bytes).is_err() {
                return EFAULT;
            }
            // The packet length always describes the data the program runs on.
            ctx.len = n as u32;
            ctx.data = 0;
            ctx.data_end = 0;
        }
        let start = crate::pit::ticks();
        let mut retval = 0u32;
        for _ in 0..repeat {
            retval = run_prog(prog, &data, &ctx) as u32;
        }
        let elapsed = crate::pit::ticks().saturating_sub(start);
        (*prog)
            .run_cnt
            .fetch_add(repeat as u64, Ordering::Relaxed);
        (*prog)
            .run_time_ns
            .fetch_add(elapsed.saturating_mul(1_000_000), Ordering::Relaxed);

        if a.data_out != 0 {
            if a.data_size_out < a.data_size_in {
                return ENOSPC;
            }
            if crate::linux::write_user(pml4, a.data_out, &data).is_err() {
                return EFAULT;
            }
        }
        if a.ctx_out != 0 {
            if a.ctx_size_out < BPF_CTX_SIZE as u32 {
                return ENOSPC;
            }
            let bytes =
                core::slice::from_raw_parts(&ctx as *const SkbCtx as *const u8, BPF_CTX_SIZE);
            if crate::linux::write_user(pml4, a.ctx_out, bytes).is_err() {
                return EFAULT;
            }
        }
        if crate::linux::write_user(pml4, uattr + 4, &retval.to_le_bytes()).is_err() {
            return EFAULT;
        }
        let duration = elapsed.saturating_mul(1_000_000) as u32;
        if crate::linux::write_user(pml4, uattr + 36, &duration.to_le_bytes()).is_err() {
            return EFAULT;
        }
        if crate::linux::write_user(pml4, uattr + 12, &(n as u32).to_le_bytes()).is_err() {
            return EFAULT;
        }
        if a.ctx_out != 0 {
            let ctx_len = BPF_CTX_SIZE as u32;
            if crate::linux::write_user(pml4, uattr + 44, &ctx_len.to_le_bytes()).is_err() {
                return EFAULT;
            }
        }
        0
    })();
    prog_put(prog);
    ret
}

unsafe fn obj_info(pml4: u64, a: AttrObjInfo) -> i64 {
    if a.info == 0 || a.info_len < 4 || a.info_len > 512 {
        return EINVAL;
    }
    let table = sched::peek_fdtable(sched::current());
    let open = fdtable::acquire(table, a.bpf_fd as i32);
    if open.is_null() {
        return EBADF;
    }
    let kind = (*open).kind;
    let slot = (*open).pipe as usize;
    fdtable::open_put(open);
    if kind == FD_BPF_MAP {
        let map = map_slot_get(slot);
        if map.is_null() {
            return EBADF;
        }
        let mut info: BpfMapInfo = core::mem::zeroed();
        info.type_ = (*map).map_type;
        info.id = (*map).id;
        info.key_size = (*map).key_size;
        info.value_size = (*map).value_size;
        info.max_entries = (*map).max_entries;
        info.map_flags = (*map).flags;
        info.name = (*map).name;
        map_put(map);
        let n = (a.info_len as usize).min(core::mem::size_of::<BpfMapInfo>());
        let bytes = core::slice::from_raw_parts(&info as *const BpfMapInfo as *const u8, n);
        if crate::linux::write_user(pml4, a.info, bytes).is_err() {
            return EFAULT;
        }
        return 0;
    }
    if kind != FD_BPF_PROG {
        return EBADF;
    }
    let prog = prog_slot_get(slot);
    if prog.is_null() {
        return EBADF;
    }
    let ret = (|| -> i64 {
        let mut input: BpfProgInfo = core::mem::zeroed();
        let n_in = (a.info_len as usize).min(core::mem::size_of::<BpfProgInfo>());
        let input_bytes =
            core::slice::from_raw_parts_mut(&mut input as *mut BpfProgInfo as *mut u8, n_in);
        if crate::linux::copy_from_user(pml4, a.info, input_bytes).is_err() {
            return EFAULT;
        }

        let mut info: BpfProgInfo = core::mem::zeroed();
        info.type_ = (*prog).prog_type;
        info.id = (*prog).id;
        info.tag = (*prog).tag.to_le_bytes();
        info.xlated_prog_len = (*prog).len * 8;
        info.load_time = (*prog).load_time;
        let t = sched::current();
        info.created_by_uid = if t.is_null() { 0 } else { (*t).cred.euid };
        info.nr_map_ids = (*prog).nmaps;
        info.name = (*prog).name;
        info.gpl = (*prog).gpl;
        info.run_time_ns = (*prog).run_time_ns.load(Ordering::Relaxed);
        info.run_cnt = (*prog).run_cnt.load(Ordering::Relaxed);
        info.verified_insns = (*prog).len;

        if n_in >= core::mem::size_of::<BpfProgInfo>() {
            let actual = (*prog).len as usize * 8;
            let cap = input.xlated_prog_len as usize;
            if input.xlated_prog_insns != 0 && cap != 0 {
                if cap < actual {
                    return ENOSPC;
                }
                let insns = core::slice::from_raw_parts((*prog).insns as *const u8, actual);
                if crate::linux::write_user(pml4, input.xlated_prog_insns, insns).is_err() {
                    return EFAULT;
                }
            }
            let map_cap = input.nr_map_ids as usize;
            if input.map_ids != 0 && map_cap != 0 {
                if map_cap < (*prog).nmaps as usize {
                    return ENOSPC;
                }
                let mut ids = [0u32; BPF_MAX_PROG_MAPS];
                for (i, m) in (*prog).maps.iter().enumerate() {
                    if !m.is_null() {
                        ids[i] = (**m).id;
                    }
                }
                let bytes = core::slice::from_raw_parts(
                    ids.as_ptr() as *const u8,
                    (*prog).nmaps as usize * 4,
                );
                if crate::linux::write_user(pml4, input.map_ids, bytes).is_err() {
                    return EFAULT;
                }
            }
        }

        let n = (a.info_len as usize).min(core::mem::size_of::<BpfProgInfo>());
        let bytes = core::slice::from_raw_parts(&info as *const BpfProgInfo as *const u8, n);
        if crate::linux::write_user(pml4, a.info, bytes).is_err() {
            return EFAULT;
        }
        0
    })();
    prog_put(prog);
    ret
}

unsafe fn obj_get_by_id(a: AttrGetId, prog: bool) -> i64 {
    if a.open_flags != 0 {
        return EINVAL;
    }
    if a.id == 0 {
        return ENOENT;
    }
    if prog {
        let p = prog_find_by_id(a.id);
        if p.is_null() {
            return ENOENT;
        }
        let mut slot = usize::MAX;
        {
            let _g = PROG_LOCK.lock();
            for i in 0..BPF_MAX_OBJECTS {
                if PROG_SLOTS[i] == p {
                    slot = i;
                    break;
                }
            }
        }
        if slot == usize::MAX {
            prog_put(p);
            return ENOENT;
        }
        crate::linux::install_kind(FD_BPF_PROG, slot as u16, 0, 0, false)
    } else {
        let m = map_find_by_id(a.id);
        if m.is_null() {
            return ENOENT;
        }
        let mut slot = usize::MAX;
        {
            let _g = MAP_LOCK.lock();
            for i in 0..BPF_MAX_OBJECTS {
                if MAP_SLOTS[i] == m {
                    slot = i;
                    break;
                }
            }
        }
        if slot == usize::MAX {
            map_put(m);
            return ENOENT;
        }
        crate::linux::install_kind(FD_BPF_MAP, slot as u16, 0, 0, false)
    }
}

unsafe fn map_freeze(a: AttrMapElem) -> i64 {
    let slot = match map_slot_from_fd(a.map_fd as i32) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let map = map_slot_get(slot);
    if map.is_null() {
        return EBADF;
    }
    (*map).frozen = 1;
    map_put(map);
    0
}

// ---------------------------------------------------------------------------
// bpf(2) entry
// ---------------------------------------------------------------------------

pub unsafe fn sys_bpf(pml4: u64, cmd: u32, uattr: u64, size: u32) -> i64 {
    if uattr == 0 {
        return EFAULT;
    }
    if size > BPF_ATTR_MAX {
        return E2BIG;
    }
    match cmd {
        BPF_MAP_CREATE => {
            let a: AttrMapCreate = match read_attr(pml4, uattr, size, 72) {
                Ok(a) => a,
                Err(e) => return e,
            };
            map_create(a)
        }
        BPF_MAP_LOOKUP_ELEM | BPF_MAP_UPDATE_ELEM | BPF_MAP_DELETE_ELEM => {
            let a: AttrMapElem = match read_attr(pml4, uattr, size, 32) {
                Ok(a) => a,
                Err(e) => return e,
            };
            map_elem(pml4, a, cmd)
        }
        BPF_MAP_GET_NEXT_KEY => {
            let a: AttrMapElem = match read_attr(pml4, uattr, size, 32) {
                Ok(a) => a,
                Err(e) => return e,
            };
            map_elem(pml4, a, cmd)
        }
        BPF_PROG_LOAD => {
            let a: AttrProgLoad = match read_attr(pml4, uattr, size, 72) {
                Ok(a) => a,
                Err(e) => return e,
            };
            prog_load(pml4, a)
        }
        BPF_PROG_TEST_RUN => {
            let a: AttrTestRun = match read_attr(pml4, uattr, size, 76) {
                Ok(a) => a,
                Err(e) => return e,
            };
            prog_test_run(pml4, a, uattr)
        }
        BPF_PROG_GET_NEXT_ID => {
            let a: AttrNextId = match read_attr(pml4, uattr, size, 8) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let id = prog_next_id(a.start_id);
            if id == 0 {
                return ENOENT;
            }
            if crate::linux::write_user(pml4, uattr + 4, &id.to_le_bytes()).is_err() {
                return EFAULT;
            }
            0
        }
        BPF_MAP_GET_NEXT_ID => {
            let a: AttrNextId = match read_attr(pml4, uattr, size, 8) {
                Ok(a) => a,
                Err(e) => return e,
            };
            let id = map_next_id(a.start_id);
            if id == 0 {
                return ENOENT;
            }
            if crate::linux::write_user(pml4, uattr + 4, &id.to_le_bytes()).is_err() {
                return EFAULT;
            }
            0
        }
        BPF_PROG_GET_FD_BY_ID | BPF_MAP_GET_FD_BY_ID => {
            let a: AttrGetId = match read_attr(pml4, uattr, size, 12) {
                Ok(a) => a,
                Err(e) => return e,
            };
            obj_get_by_id(a, cmd == BPF_PROG_GET_FD_BY_ID)
        }
        BPF_OBJ_GET_INFO_BY_FD => {
            let a: AttrObjInfo = match read_attr(pml4, uattr, size, 16) {
                Ok(a) => a,
                Err(e) => return e,
            };
            obj_info(pml4, a)
        }
        BPF_MAP_FREEZE => {
            let a: AttrMapElem = match read_attr(pml4, uattr, size, 4) {
                Ok(a) => a,
                Err(e) => return e,
            };
            map_freeze(a)
        }
        _ => EINVAL,
    }
}
