//! Bounded Linux `io_uring` M1.
//!
//! This is a deliberately small, real implementation of the shared
//! submission/completion ring model:
//!
//! * one `mmap` region contains the SQ ring (head/tail/mask/array) and the CQ
//!   ring (head/tail/mask/CQEs) as advertised by `IORING_FEAT_SINGLE_MMAP`;
//! * the SQE array is a second mapping (`IORING_OFF_SQES`);
//! * `io_uring_setup` accepts 2..4096 entries and up to 4096 CQ entries
//!   (`IORING_SETUP_CQSIZE`), rejects `SQPOLL`, `IOPOLL` and every other
//!   setup flag;
//! * `io_uring_enter` submits SQEs synchronously.  NOP, READV, WRITEV,
//!   READ_FIXED, WRITE_FIXED, FSYNC, POLL_ADD and POLL_REMOVE are supported.
//!   There is no worker-thread offload and no linked/drained chains;
//! * `io_uring_enter` honours `IORING_ENTER_EXT_ARG`: the `ts` inside
//!   `struct io_uring_getevents_arg` is a real relative deadline and the
//!   `sigmask` temporarily replaces the blocked set for the wait (see
//!   `parse_ext_arg`/`apply_wait_sigmask`);
//! * `io_uring_register` implements registered files, in-place fixed-file
//!   updates (`FILES_UPDATE`/`FILES_UPDATE2`) and registered buffers
//!   (no eventfd/personality/restriction registration).
//!
//! The ring pages are contiguous PMM allocations shared with user space with
//! `PTE.SHARED`.  They are only returned to the PMM after the last fd/mapping
//! reference is gone.  User head/tail indices are accessed with acquire/
//! release atomics; ring metadata and the bounded registration tables are
//! protected by an IRQ-safe lock.  Linux ring-3 tasks are BSP-pinned, so one
//! syscall at a time drives a ring, but two threads may share the fd and the
//! shared SQ/CQ indices remain well-defined.
//!
//! Not implemented: SQPOLL, IOPOLL, overflow CQEs (back-pressure instead),
//! provided-buffer selection, buffered-write/`IOSQE_CQE_SKIP`,
//! `IORING_REGISTER_EVENTFD`, personalities, restrictions, registered-buffer
//! page pinning and `IORING_ENTER_EXT_ARG_REG`/`ABS_TIMER`.  Resource tags are
//! validated on update but never readable, because `IORING_FEAT_RSRC_TAGS` is
//! not advertised.
//! A wait is always bounded: the `EXT_ARG` deadline, or 60 s when there is
//! none (the same bounded-wait policy as the rest of the kernel).

use crate::pmm;
use crate::sched::fdtable;
use crate::sync::IrqSpinLock;
use core::sync::atomic::{fence, AtomicU32, Ordering};

pub const MAX_RINGS: usize = 64;
pub const MAX_FILES: usize = 64;
pub const MAX_BUFFERS: usize = 16;
pub const MAX_POLLS: usize = 64;
/// 4096 entries need 21 ring pages and 64 SQE pages.
const MAX_MAP_PAGES: usize = 96;

pub const IORING_OFF_SQ_RING: u64 = 0x0000_0000;
pub const IORING_OFF_CQ_RING: u64 = 0x0800_0000;
pub const IORING_OFF_SQES: u64 = 0x1000_0000;

pub const IORING_SETUP_CQSIZE: u32 = 1 << 3;
pub const IORING_FEAT_SINGLE_MMAP: u32 = 1 << 0;
pub const IORING_FEAT_NODROP: u32 = 1 << 1;
pub const IORING_FEAT_SUBMIT_STABLE: u32 = 1 << 2;
pub const IORING_FEAT_RW_CUR_POS: u32 = 1 << 3;

pub const IORING_ENTER_GETEVENTS: u32 = 1 << 0;
pub const IORING_ENTER_EXT_ARG: u32 = 1 << 3;
/// Ring fd is a registered ring index instead of a real descriptor.
pub const IORING_ENTER_REGISTERED_RING: u32 = 1 << 4;
/// `ts` is an absolute `CLOCK_MONOTONIC` deadline instead of a relative one.
/// Note the bit numbers: `REGISTERED_RING` is bit 4, so a wrong shift here
/// would silently alias it.
pub const IORING_ENTER_ABS_TIMER: u32 = 1 << 5;
/// Read the wait arguments from a registered region instead of user memory.
pub const IORING_ENTER_EXT_ARG_REG: u32 = 1 << 6;
/// A single enter call waits at most this long, even with no deadline.  The
/// same policy as every other blocking syscall here: a lost wakeup must not
/// pin the only CPU forever.
const ENTER_MAX_WAIT_MS: u64 = 60_000;

/// `struct io_uring_getevents_arg` (24 bytes on x86_64): `sigmask`,
/// `sigmask_sz`, `min_wait_usec` and `ts`.  A non-NULL `sigmask` must be an
/// 8-byte `sigset_t` (`sigmask_sz == 8`) because this kernel has no larger
/// sigset ABI; a NULL one ignores the size, as `set_user_sigmask` does.
const GETEVENTS_ARG_SIZE: usize = 24;
const GETEVENTS_SIGMASK_SZ: u32 = 8;

pub const IORING_OP_NOP: u8 = 0;
pub const IORING_OP_READV: u8 = 1;
pub const IORING_OP_WRITEV: u8 = 2;
pub const IORING_OP_FSYNC: u8 = 3;
pub const IORING_OP_READ_FIXED: u8 = 4;
pub const IORING_OP_WRITE_FIXED: u8 = 5;
pub const IORING_OP_POLL_ADD: u8 = 6;
pub const IORING_OP_POLL_REMOVE: u8 = 7;

pub const IOSQE_FIXED_FILE: u8 = 1 << 0;

/// `IORING_OP_POLL_REMOVE` request flags (`sqe.len`) and the `POLL_ADD`
/// multishot bit.
const POLL_UPDATE_EVENTS: u32 = 1 << 1;
const POLL_UPDATE_USER_DATA: u32 = 1 << 2;
const POLL_ADD_MULTI: u32 = 1 << 0;

pub const IORING_REGISTER_BUFFERS: u32 = 0;
pub const IORING_UNREGISTER_BUFFERS: u32 = 1;
pub const IORING_REGISTER_FILES: u32 = 2;
pub const IORING_UNREGISTER_FILES: u32 = 3;
pub const IORING_REGISTER_FILES_UPDATE: u32 = 6;
pub const IORING_REGISTER_FILES_UPDATE2: u32 = 14;

/// Fixed-file update sentinels, matching `IORING_REGISTER_FILES_*`:
/// `-2` skips a slot (leaves it untouched) and `-1` clears it.
const FILES_UPDATE_SKIP: i32 = -2;
const FILES_UPDATE_CLEAR: i32 = -1;

const EINVAL: i32 = -22;
const ENOMEM: i32 = -12;
const EBADF: i32 = -9;
const EAGAIN: i32 = -11;
const ENOENT: i32 = -2;
const EFAULT: i32 = -14;
/// `ETIME` (62), the "deadline expired" result `io_cqring_wait` returns.
const ETIME: i32 = -62;
/// `ECANCELED` (125), the completion result of a removed `POLL_ADD`.
const ECANCELED: i32 = -125;
/// `ENXIO` (6): a fixed-file update on a ring that registered no table.
const ENXIO: i32 = -6;
/// `EOVERFLOW` (75): `offset + nr` wrapped a `u32` in a fixed-file update.
const EOVERFLOW: i32 = -75;
/// `EOPNOTSUPP` as a local code, so `parse_ext_arg` can report it.
const EOPNOTSUPP_CODE: i32 = -95;

/// Offsets are relative to the single SQ/CQ mmap and are byte offsets, as the
/// Linux ABI requires.  The CQ ring follows the SQ array (its `cqes` offset is
/// absolute), which is the layout `liburing` expects with SINGLE_MMAP.
#[derive(Clone, Copy)]
pub struct Setup {
    pub id: u16,
    pub sq_entries: u32,
    pub cq_entries: u32,
    pub features: u32,
    pub sq_head: u32,
    pub sq_tail: u32,
    pub sq_ring_mask: u32,
    pub sq_ring_entries: u32,
    pub sq_flags: u32,
    pub sq_dropped: u32,
    pub sq_array: u32,
    pub cq_head: u32,
    pub cq_tail: u32,
    pub cq_ring_mask: u32,
    pub cq_ring_entries: u32,
    pub cq_overflow: u32,
    pub cq_flags: u32,
    pub cqes: u32,
}

#[derive(Clone, Copy)]
pub struct Sqe {
    pub valid: bool,
    pub opcode: u8,
    pub flags: u8,
    pub ioprio: u16,
    pub fd: i32,
    pub off: u64,
    pub addr: u64,
    pub len: u32,
    pub op_flags: u32,
    pub user_data: u64,
    pub buf_index: u16,
    pub personality: u16,
    /// `sqe->file_index`/`sqe->buf_group` (offset 44).  For
    /// `IOSQE_FIXED_FILE` Linux takes the slot from `sqe->fd`, so this field
    /// is only the buffer group for `IOSQE_BUFFER_SELECT`, which is not
    /// implemented; it is kept so the 64-byte layout stays explicit.
    pub file_index: u32,
}

#[derive(Clone, Copy)]
pub struct PollReq {
    /// Open-file description pinned at submission time.  The queue owns this
    /// reference; `poll_clear`/ring teardown drop it.
    pub open: *mut fdtable::OpenFile,
    pub events: u16,
    pub user_data: u64,
    used: bool,
}

impl PollReq {
    const fn empty() -> Self {
        PollReq {
            open: core::ptr::null_mut(),
            events: 0,
            user_data: 0,
            used: false,
        }
    }
}

#[derive(Clone, Copy)]
struct RegBuffer {
    used: bool,
    addr: u64,
    len: u64,
}

impl RegBuffer {
    const fn empty() -> Self {
        RegBuffer { used: false, addr: 0, len: 0 }
    }
}

#[derive(Clone, Copy)]
struct Ring {
    used: bool,
    dead: bool,
    sq_entries: u32,
    cq_entries: u32,
    /// Kernel-consumed SQ head.  Mirrored into the userspace SQ ring.
    sq_head: u32,
    ring_bytes: u32,
    sqes_bytes: u32,
    ring_pages: u32,
    sqes_pages: u32,
    /// Pages currently mapped into Linux address spaces (mmap + fork clones).
    map_pages: u32,
    ring_pa: u64,
    sqes_pa: u64,
    ring_base: u64,
    sqes_base: u64,
    sq_array_off: u32,
    cq_head_off: u32,
    cq_tail_off: u32,
    cq_mask_off: u32,
    cq_cqes_off: u32,
    files: [*mut fdtable::OpenFile; MAX_FILES],
    nr_files: u16,
    buffers: [RegBuffer; MAX_BUFFERS],
    polls: [PollReq; MAX_POLLS],
}

impl Ring {
    const fn new() -> Self {
        Ring {
            used: false,
            dead: false,
            sq_entries: 0,
            cq_entries: 0,
            sq_head: 0,
            ring_bytes: 0,
            sqes_bytes: 0,
            ring_pages: 0,
            sqes_pages: 0,
            map_pages: 0,
            ring_pa: 0,
            sqes_pa: 0,
            ring_base: 0,
            sqes_base: 0,
            sq_array_off: 0,
            cq_head_off: 0,
            cq_tail_off: 0,
            cq_mask_off: 0,
            cq_cqes_off: 0,
            files: [core::ptr::null_mut(); MAX_FILES],
            nr_files: 0,
            buffers: [RegBuffer::empty(); MAX_BUFFERS],
            polls: [PollReq::empty(); MAX_POLLS],
        }
    }
}

static RING_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut RINGS: [Ring; MAX_RINGS] = [Ring::new(); MAX_RINGS];

#[inline]
unsafe fn load_acquire(p: *mut u32) -> u32 {
    (*(p as *const AtomicU32)).load(Ordering::Acquire)
}

#[inline]
unsafe fn store_release(p: *mut u32, v: u32) {
    (*(p as *mut AtomicU32)).store(v, Ordering::Release);
}

#[inline]
fn align_up(v: u32, a: u32) -> u32 {
    (v + a - 1) & !(a - 1)
}

/// Allocate `n` contiguous zeroed pages.  `alloc_contig` returns physical
/// memory; the kernel identity map makes `phys_to_virt(pa)` a flat pointer.
unsafe fn alloc_contig_zeroed(n: usize) -> Option<u64> {
    let pa = pmm::alloc_contig(n)?;
    core::ptr::write_bytes(pa as *mut u8, 0, n * 4096);
    Some(pa)
}

pub fn setup(entries: u32, cq_req: u32, flags: u32) -> Result<Setup, i32> {
    if flags & !IORING_SETUP_CQSIZE != 0 {
        return Err(EINVAL);
    }
    if !(2..=4096).contains(&entries) {
        return Err(EINVAL);
    }
    let sq_entries = entries.next_power_of_two();
    if sq_entries > 4096 {
        return Err(EINVAL);
    }
    let cq_entries = if flags & IORING_SETUP_CQSIZE != 0 {
        if !(sq_entries..=4096).contains(&cq_req) {
            return Err(EINVAL);
        }
        cq_req.next_power_of_two()
    } else {
        sq_entries
    };
    if cq_entries > 4096 {
        return Err(EINVAL);
    }

    let sq_array_off = 0x20u32;
    let Some(sq_end) = sq_array_off.checked_add(sq_entries * 4) else {
        return Err(EINVAL);
    };
    let cq_base = align_up(sq_end, 64);
    let Some(cq_flags) = cq_base.checked_add(20) else {
        return Err(EINVAL);
    };
    let cqes = align_up(cq_base + 64, 64);
    let Some(ring_end) = cqes.checked_add(cq_entries * 16) else {
        return Err(EINVAL);
    };
    let ring_bytes = align_up(ring_end, 4096);
    let sqes_bytes = align_up(sq_entries * 64, 4096);
    let ring_pages = (ring_bytes / 4096) as usize;
    let sqes_pages = (sqes_bytes / 4096) as usize;
    if ring_pages == 0 || ring_pages > MAX_MAP_PAGES || sqes_pages == 0
        || sqes_pages > MAX_MAP_PAGES
    {
        return Err(EINVAL);
    }

    let _g = RING_LOCK.lock();
    let mut slot = None;
    for (i, r) in unsafe { RINGS.iter() }.enumerate() {
        if !r.used {
            slot = Some(i);
            break;
        }
    }
    let Some(slot) = slot else { return Err(ENOMEM) };
    let Some(ring_pa) = (unsafe { alloc_contig_zeroed(ring_pages) }) else {
        return Err(ENOMEM);
    };
    let Some(sqes_pa) = (unsafe { alloc_contig_zeroed(sqes_pages) }) else {
        unsafe { pmm::free_pages(ring_pa, ring_pages) };
        return Err(ENOMEM);
    };
    let ring_base = crate::vmm::phys_to_virt(ring_pa);
    let sqes_base = crate::vmm::phys_to_virt(sqes_pa);

    let r = unsafe { &mut RINGS[slot] };
    *r = Ring::new();
    r.used = true;
    r.sq_entries = sq_entries;
    r.cq_entries = cq_entries;
    r.ring_bytes = ring_bytes;
    r.sqes_bytes = sqes_bytes;
    r.ring_pages = ring_pages as u32;
    r.sqes_pages = sqes_pages as u32;
    r.ring_pa = ring_pa;
    r.sqes_pa = sqes_pa;
    r.ring_base = ring_base;
    r.sqes_base = sqes_base;
    r.sq_array_off = sq_array_off;
    r.cq_head_off = cq_base;
    r.cq_tail_off = cq_base + 4;
    r.cq_mask_off = cq_base + 8;
    r.cq_cqes_off = cqes;

    unsafe {
        store_release((ring_base + 8) as *mut u32, sq_entries - 1);
        store_release((ring_base + 12) as *mut u32, sq_entries);
        store_release((ring_base + cq_base as u64 + 8) as *mut u32, cq_entries - 1);
        store_release((ring_base + cq_base as u64 + 12) as *mut u32, cq_entries);
    }

    Ok(Setup {
        id: slot as u16,
        sq_entries,
        cq_entries,
        features: IORING_FEAT_SINGLE_MMAP
            | IORING_FEAT_NODROP
            | IORING_FEAT_SUBMIT_STABLE
            | IORING_FEAT_RW_CUR_POS,
        sq_head: 0,
        sq_tail: 4,
        sq_ring_mask: 8,
        sq_ring_entries: 12,
        sq_flags: 16,
        sq_dropped: 20,
        sq_array: sq_array_off,
        cq_head: cq_base,
        cq_tail: cq_base + 4,
        cq_ring_mask: cq_base + 8,
        cq_ring_entries: cq_base + 12,
        cq_overflow: cq_base + 16,
        cq_flags,
        cqes,
    })
}

/// Drop the last descriptor reference.  Pages stay alive while a user mapping
/// still exists; the final `unmap_pages` then returns them to the PMM.
pub unsafe fn release_fd(id: u16) {
    if id as usize >= MAX_RINGS {
        return;
    }
    let mut files = [core::ptr::null_mut(); MAX_FILES];
    let mut nfiles = 0usize;
    let mut polls = [core::ptr::null_mut(); MAX_POLLS];
    let mut npolls = 0usize;
    {
        let _g = RING_LOCK.lock();
        let r = &mut RINGS[id as usize];
        if !r.used {
            return;
        }
        r.dead = true;
        for i in 0..MAX_FILES {
            if !r.files[i].is_null() {
                files[nfiles] = r.files[i];
                nfiles += 1;
                r.files[i] = core::ptr::null_mut();
            }
        }
        r.nr_files = 0;
        r.buffers = [RegBuffer::empty(); MAX_BUFFERS];
        for p in r.polls.iter() {
            if p.used && !p.open.is_null() {
                polls[npolls] = p.open;
                npolls += 1;
            }
        }
        r.polls = [PollReq::empty(); MAX_POLLS];
        if r.map_pages == 0 {
            free_pages_locked(r);
        }
    }
    for p in files.iter().take(nfiles) {
        fdtable::open_put(*p);
    }
    for p in polls.iter().take(npolls) {
        fdtable::open_put(*p);
    }
}

/// Free a ring's contiguous allocations.  Caller holds `RING_LOCK`.
unsafe fn free_pages_locked(r: &mut Ring) {
    if r.ring_pa != 0 {
        pmm::free_pages(r.ring_pa, r.ring_pages as usize);
    }
    if r.sqes_pa != 0 {
        pmm::free_pages(r.sqes_pa, r.sqes_pages as usize);
    }
    *r = Ring::new();
}

/// True while the slot exists (including a dead ring whose pages are still
/// mapped).  Used by the lifetime hooks and tests.
pub fn alive(id: u16) -> bool {
    let _g = RING_LOCK.lock();
    (id as usize) < MAX_RINGS && unsafe { RINGS[id as usize].used }
}

pub fn dead(id: u16) -> bool {
    let _g = RING_LOCK.lock();
    (id as usize) < MAX_RINGS
        && unsafe { RINGS[id as usize].used && RINGS[id as usize].dead }
}

/// Map one part of the ring into a Linux address space.  `off` is
/// `IORING_OFF_SQ_RING`/`IORING_OFF_CQ_RING`/`IORING_OFF_SQES`; `len` has
/// already been rounded up to a page by the mmap syscall.
pub unsafe fn map_pages(pml4: u64, id: u16, base: u64, len: u64, off: u64) -> Result<(), i32> {
    if id as usize >= MAX_RINGS || len == 0 || len & 0xfff != 0 {
        return Err(EINVAL);
    }
    let _g = RING_LOCK.lock();
    let r = &mut RINGS[id as usize];
    if !r.used || r.dead {
        return Err(EINVAL);
    }
    let (pa, bytes) = match off {
        IORING_OFF_SQ_RING | IORING_OFF_CQ_RING => (r.ring_pa, r.ring_bytes as u64),
        IORING_OFF_SQES => (r.sqes_pa, r.sqes_bytes as u64),
        _ => return Err(EINVAL),
    };
    if len != bytes {
        return Err(EINVAL);
    }
    let pages = (len / 4096) as u32;
    let mut i = 0u64;
    while i < len {
        if !super::map_user_page_ex(
            pml4,
            base + i,
            pa + i,
            true,
            false,
            true,
        ) {
            let mut j = 0u64;
            while j < i {
                let _ = crate::vmm::unmap_page(pml4, base + j);
                j += 4096;
            }
            return Err(ENOMEM);
        }
        i += 4096;
    }
    r.map_pages = r.map_pages.saturating_add(pages);
    Ok(())
}

/// Take one reference per page for a fork-cloned VMA.
pub unsafe fn map_hold(id: u16, pages: u32) {
    if id as usize >= MAX_RINGS || pages == 0 {
        return;
    }
    let _g = RING_LOCK.lock();
    let r = &mut RINGS[id as usize];
    if r.used {
        r.map_pages = r.map_pages.saturating_add(pages);
    }
}

/// Drop `pages` mapping references.  The caller must have removed the PTEs
/// first.  A dead ring is freed when its last mapping disappears.
pub unsafe fn unmap_pages(id: u16, pages: u32) {
    if id as usize >= MAX_RINGS || pages == 0 {
        return;
    }
    let _g = RING_LOCK.lock();
    let r = &mut RINGS[id as usize];
    if !r.used {
        return;
    }
    r.map_pages = r.map_pages.saturating_sub(pages);
    if r.dead && r.map_pages == 0 {
        free_pages_locked(r);
    }
}

/// Number of SQEs the user has published but the kernel has not consumed.
pub unsafe fn sq_ready(id: u16) -> u32 {
    let r = &RINGS[id as usize];
    if !r.used {
        return 0;
    }
    let tail = load_acquire((r.ring_base + 4) as *mut u32);
    let ready = tail.wrapping_sub(r.sq_head);
    if ready > r.sq_entries {
        // A corrupt tail must not turn into an unbounded loop.
        return r.sq_entries;
    }
    ready
}

/// Read the next SQE without advancing the SQ head.  An invalid SQ array
/// index yields `valid = false` so the caller can post -EINVAL and consume it.
pub unsafe fn peek_sqe(id: u16) -> Option<Sqe> {
    let r = &RINGS[id as usize];
    if !r.used {
        return None;
    }
    let idx = r.sq_head & (r.sq_entries - 1);
    let array = (r.ring_base + r.sq_array_off as u64) as *const u32;
    let slot = core::ptr::read_volatile(array.add(idx as usize));
    if slot >= r.sq_entries {
        return Some(Sqe {
            valid: false,
            opcode: 0,
            flags: 0,
            ioprio: 0,
            fd: -1,
            off: 0,
            addr: 0,
            len: 0,
            op_flags: 0,
            user_data: 0,
            buf_index: 0,
            personality: 0,
            file_index: 0,
        });
    }
    let p = (r.sqes_base + slot as u64 * 64) as *const u8;
    let mut b = [0u8; 64];
    core::ptr::copy_nonoverlapping(p, b.as_mut_ptr(), 64);
    Some(Sqe {
        valid: true,
        opcode: b[0],
        flags: b[1],
        ioprio: u16::from_le_bytes([b[2], b[3]]),
        fd: i32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        off: u64::from_le_bytes(b[8..16].try_into().unwrap()),
        addr: u64::from_le_bytes(b[16..24].try_into().unwrap()),
        len: u32::from_le_bytes(b[24..28].try_into().unwrap()),
        op_flags: u32::from_le_bytes(b[28..32].try_into().unwrap()),
        user_data: u64::from_le_bytes(b[32..40].try_into().unwrap()),
        buf_index: u16::from_le_bytes([b[40], b[41]]),
        personality: u16::from_le_bytes([b[42], b[43]]),
        file_index: u32::from_le_bytes(b[44..48].try_into().unwrap()),
    })
}

/// Consume the SQE returned by `peek_sqe` and publish the new SQ head.
pub unsafe fn sq_advance(id: u16) {
    let r = &mut RINGS[id as usize];
    if !r.used {
        return;
    }
    r.sq_head = r.sq_head.wrapping_add(1);
    store_release((r.ring_base) as *mut u32, r.sq_head);
}

/// Number of CQEs available to the user.
pub unsafe fn cq_ready(id: u16) -> u32 {
    let r = &RINGS[id as usize];
    if !r.used {
        return 0;
    }
    let tail = load_acquire((r.ring_base + r.cq_tail_off as u64) as *mut u32);
    let head = load_acquire((r.ring_base + r.cq_head_off as u64) as *mut u32);
    let ready = tail.wrapping_sub(head);
    if ready > r.cq_entries {
        0
    } else {
        ready
    }
}

/// Publish one CQE.  Returns false when the CQ ring is full; callers use this
/// as back-pressure and leave the SQE unconsumed rather than dropping a CQE.
pub unsafe fn push_cqe(id: u16, user_data: u64, result: i32, flags: u32) -> bool {
    let r = &mut RINGS[id as usize];
    if !r.used {
        return false;
    }
    if cq_ready(id) >= r.cq_entries {
        return false;
    }
    let tail = load_acquire((r.ring_base + r.cq_tail_off as u64) as *mut u32);
    let slot = tail & (r.cq_entries - 1);
    let p = (r.ring_base + r.cq_cqes_off as u64 + slot as u64 * 16) as *mut u8;
    core::ptr::write_unaligned(p as *mut u64, user_data.to_le());
    core::ptr::write_unaligned(p.add(8) as *mut i32, result.to_le());
    core::ptr::write_unaligned(p.add(12) as *mut u32, flags.to_le());
    fence(Ordering::Release);
    store_release((r.ring_base + r.cq_tail_off as u64) as *mut u32, tail.wrapping_add(1));
    true
}

pub unsafe fn poll_add(id: u16, req: PollReq) -> bool {
    if id as usize >= MAX_RINGS {
        return false;
    }
    let r = &mut RINGS[id as usize];
    if !r.used {
        return false;
    }
    for p in r.polls.iter_mut() {
        if !p.used {
            *p = req;
            p.used = true;
            return true;
        }
    }
    false
}

pub unsafe fn poll_get(id: u16, i: usize) -> Option<PollReq> {
    if id as usize >= MAX_RINGS {
        return None;
    }
    let r = &RINGS[id as usize];
    if i >= MAX_POLLS || !r.used || !r.polls[i].used {
        return None;
    }
    Some(r.polls[i])
}

pub unsafe fn poll_clear(id: u16, i: usize) {
    if id as usize >= MAX_RINGS || i >= MAX_POLLS {
        return;
    }
    let mut open = core::ptr::null_mut();
    {
        let _g = RING_LOCK.lock();
        let r = &mut RINGS[id as usize];
        if r.used && r.polls[i].used {
            open = r.polls[i].open;
            r.polls[i] = PollReq::empty();
        }
    }
    if !open.is_null() {
        fdtable::open_put(open);
    }
}

/// Disarm the `POLL_ADD` whose `user_data` matches.  `ENOENT` means nothing
/// matched; the caller then publishes `-ECANCELED` on the removed request's
/// `user_data` so the application observes the original poll completing with
/// a cancellation (`io_poll_remove` sets that CQE to `-ECANCELED` and
/// completes the remove itself with result 0) instead of leaking a wait.
/// Only `user_data` identifies a poll in this bounded model; poll updates
/// (`IORING_POLL_UPDATE_*`) are not implemented.
pub unsafe fn poll_remove(id: u16, user_data: u64) -> Result<(), i32> {
    if id as usize >= MAX_RINGS {
        return Err(EINVAL);
    }
    let mut open = core::ptr::null_mut();
    let mut found = false;
    {
        let _g = RING_LOCK.lock();
        let r = &mut RINGS[id as usize];
        if !r.used {
            return Err(EBADF);
        }
        for p in r.polls.iter_mut() {
            if p.used && p.user_data == user_data {
                open = p.open;
                *p = PollReq::empty();
                found = true;
                break;
            }
        }
    }
    if !found {
        return Err(ENOENT);
    }
    if !open.is_null() {
        fdtable::open_put(open);
    }
    Ok(())
}

/// Resolve the fixed-file slot from the raw `sqe->fd` field.
///
/// With `IOSQE_FIXED_FILE` Linux treats `sqe->fd` as a table index
/// (`io_file_get_fixed(req, req->cqe.fd, ...)` where `cqe.fd` comes from
/// `sqe->fd`), and a negative value is simply out of range.  Reading
/// `sqe->file_index` instead would silently open the wrong slot.
pub unsafe fn acquire_fixed(id: u16, fd: i32) -> *mut fdtable::OpenFile {
    if fd < 0 {
        return core::ptr::null_mut();
    }
    acquire_file(id, fd as u32)
}

/// Take a temporary reference on a registered file.  The caller must
/// `open_put` it after the operation.
pub unsafe fn acquire_file(id: u16, index: u32) -> *mut fdtable::OpenFile {
    if id as usize >= MAX_RINGS || index as usize >= MAX_FILES {
        return core::ptr::null_mut();
    }
    let _g = RING_LOCK.lock();
    let r = &RINGS[id as usize];
    if !r.used || index as usize >= r.nr_files as usize {
        return core::ptr::null_mut();
    }
    let p = r.files[index as usize];
    if !p.is_null() {
        fdtable::open_ref(p);
    }
    p
}

pub unsafe fn files_count(id: u16) -> usize {
    if id as usize >= MAX_RINGS {
        return 0;
    }
    let _g = RING_LOCK.lock();
    if !RINGS[id as usize].used {
        0
    } else {
        RINGS[id as usize].nr_files as usize
    }
}

/// Transfer ownership of one reference per entry in `files` to the ring.
/// Existing registered files are released after the new table is installed.
pub unsafe fn set_files(id: u16, files: &[*mut fdtable::OpenFile]) -> Result<(), i32> {
    if id as usize >= MAX_RINGS || files.len() > MAX_FILES {
        return Err(EINVAL);
    }
    let mut old = [core::ptr::null_mut(); MAX_FILES];
    let mut nold = 0usize;
    {
        let _g = RING_LOCK.lock();
        let r = &mut RINGS[id as usize];
        if !r.used {
            return Err(EBADF);
        }
        for i in 0..MAX_FILES {
            if !r.files[i].is_null() {
                old[nold] = r.files[i];
                nold += 1;
            }
            r.files[i] = core::ptr::null_mut();
        }
        for (i, p) in files.iter().enumerate() {
            r.files[i] = *p;
        }
        r.nr_files = files.len() as u16;
    }
    for p in old.iter().take(nold) {
        fdtable::open_put(*p);
    }
    Ok(())
}

/// Replace one entry of the registered-file table in place.  The ring already
/// owns a reference on every non-null slot, so the new reference replaces the
/// old one and the old one is released *after* the lock is dropped.  `None`
/// clears the slot.  This is Linux `IORING_REGISTER_FILES_UPDATE`: the table
/// keeps its indices and length, which is what a server re-registering a
/// per-connection descriptor relies on.
pub unsafe fn update_file(
    id: u16,
    index: u32,
    file: Option<*mut fdtable::OpenFile>,
) -> Result<(), i32> {
    if id as usize >= MAX_RINGS || index as usize >= MAX_FILES {
        return Err(EINVAL);
    }
    let mut old;
    {
        let _g = RING_LOCK.lock();
        let r = &mut RINGS[id as usize];
        if !r.used {
            return Err(EBADF);
        }
        if index as usize >= r.nr_files as usize {
            // Updating past the registered length would silently create a
            // hole the application never asked for; Linux bounds the update
            // by `nr_user_files` the same way.
            return Err(EINVAL);
        }
        old = r.files[index as usize];
        r.files[index as usize] = file.unwrap_or(core::ptr::null_mut());
    }
    if !old.is_null() {
        fdtable::open_put(old);
    }
    Ok(())
}

pub unsafe fn set_buffers(id: u16, bufs: &[(u64, u64)]) -> Result<(), i32> {
    if id as usize >= MAX_RINGS || bufs.len() > MAX_BUFFERS {
        return Err(EINVAL);
    }
    let _g = RING_LOCK.lock();
    let r = &mut RINGS[id as usize];
    if !r.used {
        return Err(EBADF);
    }
    r.buffers = [RegBuffer::empty(); MAX_BUFFERS];
    for (i, (addr, len)) in bufs.iter().enumerate() {
        r.buffers[i] = RegBuffer { used: true, addr: *addr, len: *len };
    }
    Ok(())
}

pub unsafe fn clear_buffers(id: u16) {
    if id as usize >= MAX_RINGS {
        return;
    }
    let _g = RING_LOCK.lock();
    if RINGS[id as usize].used {
        RINGS[id as usize].buffers = [RegBuffer::empty(); MAX_BUFFERS];
    }
}

pub unsafe fn buffer(id: u16, index: u32) -> Option<(u64, u64)> {
    if id as usize >= MAX_RINGS || index as usize >= MAX_BUFFERS {
        return None;
    }
    let _g = RING_LOCK.lock();
    let r = &RINGS[id as usize];
    if !r.used || !r.buffers[index as usize].used {
        return None;
    }
    let b = r.buffers[index as usize];
    Some((b.addr, b.len))
}

// ---------------------------------------------------------------------------
// Linux syscalls
// ---------------------------------------------------------------------------

#[inline]
fn put32(b: &mut [u8; 120], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
unsafe fn user_pml4() -> u64 {
    (*crate::sched::current()).pml4
}

pub fn sys_setup(r: &super::LinuxRegs) -> i64 {
    let pml4 = unsafe { user_pml4() };
    let mut inb = [0u8; 120];
    if unsafe { super::copy_from_user(pml4, r.rsi, &mut inb) }.is_err() {
        return super::EFAULT as i64;
    }
    let cq_req = u32::from_le_bytes(inb[4..8].try_into().unwrap());
    let flags = u32::from_le_bytes(inb[8..12].try_into().unwrap());
    let setup = match setup(r.rdi as u32, cq_req, flags) {
        Ok(s) => s,
        Err(e) => return e as i64,
    };
    let mut b = [0u8; 120];
    put32(&mut b, 0, setup.sq_entries);
    put32(&mut b, 4, setup.cq_entries);
    put32(&mut b, 8, 0);
    put32(&mut b, 20, setup.features);
    // struct io_sqring_offsets at byte 40.
    put32(&mut b, 40, setup.sq_head);
    put32(&mut b, 44, setup.sq_tail);
    put32(&mut b, 48, setup.sq_ring_mask);
    put32(&mut b, 52, setup.sq_ring_entries);
    put32(&mut b, 56, setup.sq_flags);
    put32(&mut b, 60, setup.sq_dropped);
    put32(&mut b, 64, setup.sq_array);
    // struct io_cqring_offsets at byte 80.
    put32(&mut b, 80, setup.cq_head);
    put32(&mut b, 84, setup.cq_tail);
    put32(&mut b, 88, setup.cq_ring_mask);
    put32(&mut b, 92, setup.cq_ring_entries);
    put32(&mut b, 96, setup.cq_overflow);
    put32(&mut b, 100, setup.cqes);
    put32(&mut b, 104, setup.cq_flags);
    if unsafe { super::write_user(pml4, r.rsi, &b) }.is_err() {
        unsafe { release_fd(setup.id) };
        return super::EFAULT as i64;
    }
    let fd = unsafe {
        super::install_kind(super::FD_IO_URING, setup.id, 0, 0, true)
    };
    if fd < 0 {
        unsafe { release_fd(setup.id) };
    }
    fd
}

/// Read one iovec from user memory.
unsafe fn read_iovec(pml4: u64, ptr: u64) -> Result<(u64, u64), i32> {
    let mut iv = [0u8; 16];
    super::copy_from_user(pml4, ptr, &mut iv)?;
    let base = u64::from_le_bytes(iv[0..8].try_into().unwrap());
    let len = u64::from_le_bytes(iv[8..16].try_into().unwrap());
    Ok((base, len))
}

unsafe fn fsync_open(open: *mut fdtable::OpenFile) -> i64 {
    match (*open).kind {
        crate::pipe::FD_FILE => match crate::vfs::node_mount((*open).node) {
            Some(0) | None => 0,
            Some(m) => match crate::mount::sync(m) {
                Ok(()) => 0,
                Err(e) => crate::mount::errno(e),
            },
        },
        crate::pipe::FD_MEMFD => 0,
        _ => super::EINVAL as i64,
    }
}

/// Synchronous read on a description, optionally at an explicit file offset.
unsafe fn read_open_at(
    open: *mut fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
    off: Option<u64>,
) -> i64 {
    let kind = (*open).kind;
    let id = (*open).pipe;
    match kind {
        crate::pipe::FD_FILE => super::read_file_open(open, pml4, ptr, len, off),
        crate::procfs::FD_PROCFS => super::read_proc_open(open, pml4, ptr, len, off),
        crate::pipe::FD_MEMFD => {
            let n = len.min(64 * 1024);
            let mut data = match super::try_zeroed_vec(n) {
                Ok(v) => v,
                Err(e) => return e as i64,
            };
            let at = off.unwrap_or((*open).offset);
            match crate::memfd::read(id, at, &mut data) {
                Ok(got) => {
                    if got > 0 {
                        if super::write_user(pml4, ptr, &data[..got]).is_err() {
                            return super::EFAULT as i64;
                        }
                    }
                    if off.is_none() {
                        (*open).offset = (*open).offset.saturating_add(got as u64);
                    }
                    got as i64
                }
                Err(e) => e as i64,
            }
        }
        crate::pipe::FD_DEV => {
            if off.is_some() {
                super::ESPIPE as i64
            } else {
                super::dev_read(open, pml4, ptr, len)
            }
        }
        crate::pipe::FD_PIPE_READ
        | crate::pipe::FD_UNIX
        | crate::pipe::FD_PTY_MASTER
        | crate::pipe::FD_PTY_SLAVE
        | crate::net::FD_SOCKET => {
            if off.is_some() {
                super::ESPIPE as i64
            } else {
                super::read_ipc(open, pml4, ptr, len)
            }
        }
        fdtable::FD_CONSOLE_IN => 0,
        _ => super::EOPNOTSUPP as i64,
    }
}

unsafe fn write_open_at(
    open: *mut fdtable::OpenFile,
    pml4: u64,
    ptr: u64,
    len: usize,
    off: Option<u64>,
) -> i64 {
    if len > 8 * 1024 * 1024 {
        return super::EINVAL as i64;
    }
    let kind = (*open).kind;
    let id = (*open).pipe;
    match kind {
        crate::pipe::FD_FILE => {
            if off.is_none() {
                return super::write_file_open(open, pml4, ptr, len);
            }
            if !fdtable::file_node_valid(open) {
                return super::ESTALE as i64;
            }
            if (*open).flags & fdtable::O_ACCMODE == 0 {
                return super::EBADF as i64;
            }
            let mut data = match super::try_zeroed_vec(len) {
                Ok(v) => v,
                Err(e) => return e as i64,
            };
            if super::copy_from_user(pml4, ptr, &mut data).is_err() {
                return super::EFAULT as i64;
            }
            let node = (*open).node;
            let at = if (*open).flags & fdtable::O_APPEND != 0 {
                crate::vfs::size(node)
            } else {
                off.unwrap()
            };
            match crate::vfs::write_node_at_result(node, at, &data) {
                Ok(()) => {
                    (*open).offset = at.saturating_add(len as u64);
                    len as i64
                }
                Err(e) => crate::mount::errno(e),
            }
        }
        crate::pipe::FD_MEMFD => {
            let mut data = match super::try_zeroed_vec(len) {
                Ok(v) => v,
                Err(e) => return e as i64,
            };
            if super::copy_from_user(pml4, ptr, &mut data).is_err() {
                return super::EFAULT as i64;
            }
            let at = off.unwrap_or((*open).offset);
            match crate::memfd::write(id, at, &data) {
                Ok(w) => {
                    if off.is_none() {
                        (*open).offset = (*open).offset.saturating_add(w as u64);
                    }
                    w as i64
                }
                Err(e) => e as i64,
            }
        }
        crate::pipe::FD_DEV => {
            if off.is_some() {
                super::ESPIPE as i64
            } else {
                super::dev_write(open, pml4, ptr, len)
            }
        }
        crate::pipe::FD_PIPE_WRITE
        | crate::pipe::FD_UNIX
        | crate::pipe::FD_PTY_MASTER
        | crate::pipe::FD_PTY_SLAVE
        | crate::net::FD_SOCKET => {
            if off.is_some() {
                super::ESPIPE as i64
            } else {
                super::write_ipc(open, pml4, ptr, len)
            }
        }
        fdtable::FD_CONSOLE_OUT => {
            if off.is_some() {
                super::ESPIPE as i64
            } else {
                super::console_write(pml4, ptr, len)
            }
        }
        _ => super::EOPNOTSUPP as i64,
    }
}

unsafe fn uring_readv(
    id: u16,
    fixed: bool,
    fd: i32,
    sqe: &Sqe,
    pml4: u64,
) -> i64 {
    if sqe.len as usize > 16 {
        return super::EINVAL as i64;
    }
    let mut open = core::ptr::null_mut();
    if fixed {
        // Linux takes the fixed-file slot from `sqe->fd` when
        // `IOSQE_FIXED_FILE` is set; `sqe->file_index` is the buffer group.
        open = acquire_fixed(id, sqe.fd);
        if open.is_null() {
            return super::EBADF as i64;
        }
    } else if sqe.off != u64::MAX {
        open = super::fd_open(fd);
        if open.is_null() {
            return super::EBADF as i64;
        }
    }
    let mut total = 0i64;
    let mut cur = sqe.off;
    for i in 0..sqe.len as u64 {
        let Some(iv_ptr) = sqe.addr.checked_add(i * 16) else {
            total = super::EFAULT as i64;
            break;
        };
        let (base, len) = match read_iovec(pml4, iv_ptr) {
            Ok(v) => v,
            Err(e) => {
                total = e as i64;
                break;
            }
        };
        if len > 1024 * 1024 {
            total = super::EINVAL as i64;
            break;
        }
        let n = if fixed || sqe.off != u64::MAX {
            let off = if sqe.off == u64::MAX { None } else { Some(cur) };
            read_open_at(open, pml4, base, len as usize, off)
        } else {
            super::read_fd(fd, pml4, base, len as usize)
        };
        if n < 0 {
            if total > 0 {
                break;
            }
            total = n;
            break;
        }
        total += n;
        if sqe.off != u64::MAX {
            cur = cur.saturating_add(n as u64);
        }
        if (n as u64) < len {
            break;
        }
    }
    if !open.is_null() {
        fdtable::open_put(open);
    }
    total
}

unsafe fn uring_writev(
    id: u16,
    fixed: bool,
    fd: i32,
    sqe: &Sqe,
    pml4: u64,
) -> i64 {
    if sqe.len as usize > 16 {
        return super::EINVAL as i64;
    }
    let mut open = core::ptr::null_mut();
    if fixed {
        // Linux takes the fixed-file slot from `sqe->fd` when
        // `IOSQE_FIXED_FILE` is set; `sqe->file_index` is the buffer group.
        open = acquire_fixed(id, sqe.fd);
        if open.is_null() {
            return super::EBADF as i64;
        }
    } else if sqe.off != u64::MAX {
        open = super::fd_open(fd);
        if open.is_null() {
            return super::EBADF as i64;
        }
    }
    let mut total = 0i64;
    let mut cur = sqe.off;
    let mut stop = false;
    for i in 0..sqe.len as u64 {
        if stop {
            break;
        }
        let Some(iv_ptr) = sqe.addr.checked_add(i * 16) else {
            total = super::EFAULT as i64;
            break;
        };
        let (base, len) = match read_iovec(pml4, iv_ptr) {
            Ok(v) => v,
            Err(e) => {
                total = e as i64;
                break;
            }
        };
        if len > 1024 * 1024 {
            total = super::EINVAL as i64;
            break;
        }
        let mut done = 0u64;
        while done < len {
            let chunk = ((len - done) as usize).min(4096);
            let ptr = match base.checked_add(done) {
                Some(p) => p,
                None => {
                    total = super::EFAULT as i64;
                    stop = true;
                    break;
                }
            };
            let off = if sqe.off == u64::MAX {
                None
            } else {
                Some(cur.saturating_add(done))
            };
            let w = if fixed || sqe.off != u64::MAX {
                write_open_at(open, pml4, ptr, chunk, off)
            } else {
                super::write_fd(fd, pml4, ptr, chunk)
            };
            if w < 0 {
                if total == 0 {
                    total = w;
                }
                stop = true;
                break;
            }
            done += w as u64;
            total += w;
            if w == 0 {
                stop = true;
                break;
            }
        }
        if stop {
            break;
        }
        if sqe.off != u64::MAX {
            cur = cur.saturating_add(done);
        }
        if done < len {
            break;
        }
    }
    if !open.is_null() {
        fdtable::open_put(open);
    }
    total
}

unsafe fn poll_open(open: *mut fdtable::OpenFile, events: u16) -> Option<u16> {
    let kind = (*open).kind;
    let id = (*open).pipe;
    let ready = match kind {
        super::FD_EVENTFD => {
            let e = (id as usize) < super::EVENTFD_MAX
                && super::EVENTFDS[id as usize].used;
            Some((
                e && super::EVENTFDS[id as usize].count > 0,
                e && super::EVENTFDS[id as usize].count < u64::MAX,
                false,
            ))
        }
        super::FD_TIMERFD => Some((super::timerfd_poll(id) > 0, false, false)),
        crate::pipe::FD_INOTIFY => Some((crate::inotify::pending(id), false, false)),
        crate::pipe::FD_PIDFD => Some((crate::pidfd::exited(id as u8), false, false)),
        crate::pipe::FD_SIGNALFD => Some((super::signalfd_ready(id), false, false)),
        _ => fdtable::open_readiness(open),
    };
    let Some((r, w, hup)) = ready else { return None };
    let mut rev = 0u16;
    if r && events & super::POLLIN != 0 {
        rev |= super::POLLIN;
    }
    if w && events & super::POLLOUT != 0 {
        rev |= super::POLLOUT;
    }
    if hup {
        rev |= super::POLLHUP;
    }
    Some(rev)
}

/// Execute one SQE.  `Some(result)` means publish a CQE now; `None` means the
/// request is queued and will publish a CQE later (POLL_ADD).
unsafe fn submit_sqe(id: u16, sqe: &Sqe, pml4: u64) -> Option<i64> {
    if !sqe.valid {
        return Some(super::EINVAL as i64);
    }
    if sqe.flags & !IOSQE_FIXED_FILE != 0 || sqe.personality != 0 || sqe.ioprio != 0 {
        return Some(super::EINVAL as i64);
    }
    let fixed = sqe.flags & IOSQE_FIXED_FILE != 0;
    match sqe.opcode {
        IORING_OP_NOP => Some(0),
        IORING_OP_READV | IORING_OP_WRITEV => {
            if sqe.op_flags != 0 {
                return Some(super::EOPNOTSUPP as i64);
            }
            if !fixed && sqe.fd < 0 {
                return Some(super::EBADF as i64);
            }
            if sqe.opcode == IORING_OP_READV {
                Some(uring_readv(id, fixed, sqe.fd, sqe, pml4))
            } else {
                Some(uring_writev(id, fixed, sqe.fd, sqe, pml4))
            }
        }
        IORING_OP_READ_FIXED | IORING_OP_WRITE_FIXED => {
            if sqe.op_flags != 0 {
                return Some(super::EOPNOTSUPP as i64);
            }
            let Some((base, blen)) = buffer(id, sqe.buf_index as u32) else {
                return Some(super::EINVAL as i64);
            };
            if sqe.addr > blen || (sqe.len as u64) > blen - sqe.addr {
                return Some(super::EINVAL as i64);
            }
            let ptr = match base.checked_add(sqe.addr) {
                Some(p) => p,
                None => return Some(super::EFAULT as i64),
            };
            if !fixed && sqe.fd < 0 {
                return Some(super::EBADF as i64);
            }
            let off = if sqe.off == u64::MAX { None } else { Some(sqe.off) };
            let mut open = core::ptr::null_mut();
            if fixed {
                open = acquire_fixed(id, sqe.fd);
            } else if off.is_some() {
                open = super::fd_open(sqe.fd);
            }
            let n = if !open.is_null() {
                let r = if sqe.opcode == IORING_OP_READ_FIXED {
                    read_open_at(open, pml4, ptr, sqe.len as usize, off)
                } else {
                    write_open_at(open, pml4, ptr, sqe.len as usize, off)
                };
                fdtable::open_put(open);
                r
            } else if fixed {
                super::EBADF as i64
            } else if sqe.opcode == IORING_OP_READ_FIXED {
                super::read_fd(sqe.fd, pml4, ptr, sqe.len as usize)
            } else {
                super::write_fd(sqe.fd, pml4, ptr, sqe.len as usize)
            };
            Some(n)
        }
        IORING_OP_FSYNC => {
            if sqe.op_flags & !1 != 0 {
                return Some(super::EINVAL as i64);
            }
            let mut open = core::ptr::null_mut();
            if fixed {
                open = acquire_fixed(id, sqe.fd);
            } else if sqe.fd >= 0 {
                open = super::fd_open(sqe.fd);
            }
            let n = if open.is_null() {
                super::EBADF as i64
            } else {
                let r = fsync_open(open);
                fdtable::open_put(open);
                r
            };
            Some(n)
        }
        IORING_OP_POLL_ADD => {
            let events = sqe.op_flags as u16;
            let mut open = core::ptr::null_mut();
            if fixed {
                open = acquire_fixed(id, sqe.fd);
            } else if sqe.fd >= 0 {
                open = super::fd_open(sqe.fd);
            }
            if open.is_null() {
                return Some(super::EBADF as i64);
            }
            let rev = poll_open(open, events);
            match rev {
                None => {
                    fdtable::open_put(open);
                    Some(super::EBADF as i64)
                }
                Some(0) => {
                    let req = PollReq {
                        open,
                        events,
                        user_data: sqe.user_data,
                        used: false,
                    };
                    if poll_add(id, req) {
                        // The poll queue owns the OpenFile reference now.
                        None
                    } else {
                        fdtable::open_put(open);
                        Some(super::EBUSY as i64)
                    }
                }
                Some(r) => {
                    fdtable::open_put(open);
                    Some(r as i64)
                }
            }
        }
        IORING_OP_POLL_REMOVE => {
            // Linux layout: `addr` carries the *target* poll's user_data,
            // `len` the update flags, `off` the replacement user_data and
            // `op_flags` the replacement event mask.  The validations below
            // follow `io_poll_remove_prep` in order.
            let upd = sqe.len;
            if sqe.buf_index != 0 {
                return Some(super::EINVAL as i64);
            }
            if upd & !(POLL_UPDATE_EVENTS | POLL_UPDATE_USER_DATA | POLL_ADD_MULTI) != 0 {
                return Some(super::EINVAL as i64);
            }
            // `IORING_POLL_ADD_MULTI` alone is meaningless without an update.
            if upd == POLL_ADD_MULTI {
                return Some(super::EINVAL as i64);
            }
            // A replacement user_data is only addressable together with
            // IORING_POLL_UPDATE_USER_DATA, and an event mask only with
            // IORING_POLL_UPDATE_EVENTS.
            if upd & POLL_UPDATE_USER_DATA == 0 && sqe.off != 0 {
                return Some(super::EINVAL as i64);
            }
            if upd & POLL_UPDATE_EVENTS == 0 && sqe.op_flags != 0 {
                return Some(super::EINVAL as i64);
            }
            // Re-arming an armed poll with new events/user_data needs the
            // wait request to stay in place while its key changes; this
            // bounded model keeps one key per poll, so an update is refused
            // rather than silently turning into a cancellation.
            if upd & (POLL_UPDATE_EVENTS | POLL_UPDATE_USER_DATA) != 0 {
                return Some(super::EOPNOTSUPP as i64);
            }
            match poll_remove(id, sqe.addr) {
                Ok(()) => {
                    // Linux queues the disarmed poll's completion through
                    // task_work and completes the remove inline, so the
                    // remove's own CQE (res 0) is published *before* the
                    // cancelled poll's -ECANCELED.  `sys_enter` reserved both
                    // CQ slots before calling here, so neither push can fail.
                    if !push_cqe(id, sqe.user_data, 0, 0) {
                        return Some(super::EBUSY as i64);
                    }
                    let _ = push_cqe(id, sqe.addr, ECANCELED as i32, 0);
                    None
                }
                Err(e) => Some(e as i64),
            }
        }
        _ => Some(super::EINVAL as i64),
    }
}

unsafe fn process_polls(id: u16) -> u32 {
    let mut done = 0u32;
    for i in 0..MAX_POLLS {
        let Some(req) = poll_get(id, i) else { continue };
        if cq_ready(id) >= RINGS[id as usize].cq_entries {
            break;
        }
        let rev = poll_open(req.open, req.events);
        match rev {
            None => {
                if push_cqe(id, req.user_data, super::EBADF as i32, 0) {
                    poll_clear(id, i);
                    done += 1;
                }
            }
            Some(0) => {}
            Some(r) => {
                if push_cqe(id, req.user_data, r as i32, 0) {
                    poll_clear(id, i);
                    done += 1;
                }
            }
        }
    }
    done
}

/// Parse `struct io_uring_getevents_arg` when `IORING_ENTER_EXT_ARG` is set.
/// Returns the *relative* timeout in milliseconds (`None` = wait forever),
/// the sigmask pointer and its size.  `argsz` must equal the struct size, as
/// Linux checks in `io_get_ext_arg`; a zero `ts` pointer means "no timeout",
/// and a zero `sigmask` means "leave the caller's mask alone".
unsafe fn parse_ext_arg(pml4: u64, argp: u64, argsz: u64) -> Result<(Option<u64>, u64, u32), i32> {
    if argsz as usize != GETEVENTS_ARG_SIZE {
        return Err(EINVAL);
    }
    let mut b = [0u8; GETEVENTS_ARG_SIZE];
    super::copy_from_user(pml4, argp, &mut b)?;
    let sigmask = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let sigmask_sz = u32::from_le_bytes(b[8..12].try_into().unwrap());
    let min_wait_usec = u32::from_le_bytes(b[12..16].try_into().unwrap());
    let ts = u64::from_le_bytes(b[16..24].try_into().unwrap());
    // `min_wait_usec` only has meaning together with `IORING_FEAT_MIN_TIMEOUT`
    // (hybrid-poll minimum wait), which is not advertised.  Refusing a
    // non-zero value is honest: silently ignoring it would return *earlier*
    // than the application asked.
    if min_wait_usec != 0 {
        return Err(EOPNOTSUPP_CODE);
    }
    // `set_user_sigmask` returns 0 for a NULL set without looking at the
    // size, and only a non-NULL set has to match `sizeof(sigset_t)`.
    if sigmask != 0 && sigmask_sz != GETEVENTS_SIGMASK_SZ {
        return Err(EINVAL);
    }
    if ts == 0 {
        return Ok((None, sigmask, sigmask_sz));
    }
    // `ts` is a relative `struct __kernel_timespec`.  Only the absolute form
    // goes through `timespec64_valid()`; a relative timeout is normalised by
    // `timespec64_to_ktime`, so a negative value is an already-expired
    // deadline and `nsec >= 1e9` simply carries into seconds.  Verified
    // against Linux: `{0,1000000000}` waits 1 s and `{-1,0}` returns ETIME
    // at once instead of EINVAL.
    let mut tb = [0u8; 16];
    super::copy_from_user(pml4, ts, &mut tb)?;
    let sec = i64::from_le_bytes(tb[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(tb[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 {
        return Ok((Some(0), sigmask, sigmask_sz));
    }
    let ms = (sec as u64)
        .saturating_mul(1000)
        .saturating_add((nsec as u64) / 1_000_000);
    Ok((Some(ms), sigmask, sigmask_sz))
}

/// Apply a temporary wait sigmask.  Returns the previous mask so it can be
/// restored, or `u64::MAX` when no mask was installed.  The set is the same
/// 8-byte `sigset_t` `rt_sigprocmask` takes, minus SIGKILL/SIGSTOP which
/// Linux never lets a caller block; any other set size is `EINVAL`, exactly
/// like `set_user_sigmask`.
unsafe fn apply_wait_sigmask(pml4: u64, sigmask: u64, sigmask_sz: u32) -> Result<Option<u64>, i32> {
    if sigmask == 0 {
        return Ok(None);
    }
    if sigmask_sz != GETEVENTS_SIGMASK_SZ {
        return Err(EINVAL);
    }
    let mut b = [0u8; 8];
    super::copy_from_user(pml4, sigmask, &mut b)?;
    let unblockable = super::sig_bit(super::SIGKILL) | super::sig_bit(super::SIGSTOP);
    let set = u64::from_le_bytes(b) & !unblockable;
    // The blocked mask is per thread, not in the shared `SigState`.
    if super::current_sig().is_none() {
        return Ok(None);
    }
    let old = super::current_blocked();
    super::set_current_blocked(set);
    Ok(Some(old))
}

unsafe fn restore_wait_sigmask(old: Option<u64>) {
    if let Some(old) = old {
        super::set_current_blocked(old);
    }
}

/// `io_uring_enter(2)`.
///
/// `IORING_ENTER_EXT_ARG` makes the wait honour a real relative deadline
/// (`ETIME` when it expires, as Linux `io_cqring_wait` reports) and
/// optionally install a temporary sigmask.  Without a deadline the wait is
/// still bounded to `ENTER_MAX_WAIT_MS` and reports `EAGAIN`, because a
/// syscall must never pin the only CPU on a lost wakeup; liburing retries on
/// `EAGAIN` exactly like `EINTR`, so a bounded wait stays invisible to it.
pub fn sys_enter(r: &super::LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let to_submit = r.rsi as u32;
    let mut min_complete = r.rdx as u32;
    let flags = r.r10 as u32;
    // `IORING_ENTER_ABS_TIMER` turns `ts` into an absolute CLOCK_MONOTONIC
    // deadline and `IORING_ENTER_EXT_ARG_REG` reads the wait arguments from
    // a registered region; neither is modelled, so say so instead of
    // pretending the flag worked.
    if flags & (IORING_ENTER_ABS_TIMER | IORING_ENTER_EXT_ARG_REG) != 0 {
        return super::EOPNOTSUPP as i64;
    }
    // Ignoring this one would be actively wrong: it makes `fd` an index into
    // a registered-ring table, so treating it as a descriptor would drive an
    // unrelated ring.  `IORING_REGISTER_RING_FDS` is not implemented.
    if flags & IORING_ENTER_REGISTERED_RING != 0 {
        return super::EOPNOTSUPP as i64;
    }
    // SQ_WAKEUP/SQ_WAIT only mean something for a SQPOLL ring (rejected by
    // `io_uring_setup`) and REGISTERED_RING needs `IORING_REGISTER_RING_FDS`;
    // Linux returns EINVAL for an unknown enter flag, and the SQPOLL-only
    // bits stay rejected so a caller cannot believe they did something.
    if flags & !(IORING_ENTER_GETEVENTS | IORING_ENTER_EXT_ARG) != 0 {
        return super::EINVAL as i64;
    }
    unsafe {
        let open = super::fd_open(fd);
        if open.is_null() {
            return super::EBADF as i64;
        }
        let ok = (*open).kind == super::FD_IO_URING;
        let id = (*open).pipe;
        fdtable::open_put(open);
        if !ok || id as usize >= MAX_RINGS || !RINGS[id as usize].used {
            return super::EBADF as i64;
        }
        let cq_entries = RINGS[id as usize].cq_entries;
        // Linux clamps the requested wait depth to the CQ size instead of
        // rejecting it (`min(min_complete, ctx->cq_entries)`).
        min_complete = min_complete.min(cq_entries);
        let pml4 = user_pml4();
        // Linux only interprets `argp`/`argsz` inside the GETEVENTS branch
        // (`io_get_ext_arg`), so a submission-only call ignores them.
        let (rel_ms, sigmask, sigmask_sz) = if flags & IORING_ENTER_GETEVENTS == 0 {
            (None, 0, 0)
        } else if flags & IORING_ENTER_EXT_ARG != 0 {
            match parse_ext_arg(pml4, r.r8, r.r9) {
                Ok(v) => v,
                Err(e) => return e as i64,
            }
        } else if r.r8 != 0 {
            // Without EXT_ARG the `argp` pointer *is* the sigset and `argsz`
            // its size (`io_uring_enter2`), which is what older liburing
            // passes.
            (None, r.r8, r.r9 as u32)
        } else {
            (None, 0, 0)
        };
        let mut submitted = 0u32;
        while submitted < to_submit {
            if sq_ready(id) == 0 {
                break;
            }
            // Every SQE publishes at most one CQE, except POLL_REMOVE, which
            // cancels a queued poll (one CQE) *and* completes itself (one
            // CQE).  Reserve both so a cancellation can never half-succeed.
            let pending = {
                let Some(sqe) = peek_sqe(id) else { break };
                let slots = if sqe.valid && sqe.opcode == IORING_OP_POLL_REMOVE { 2 } else { 1 };
                (sqe, slots)
            };
            let (sqe, slots) = pending;
            // Back-pressure instead of dropping a completion when the CQ ring
            // is full.
            if cq_ready(id).saturating_add(slots as u32) > cq_entries {
                break;
            }
            let outcome = submit_sqe(id, &sqe, pml4);
            if let Some(result) = outcome {
                if !push_cqe(id, sqe.user_data, result as i32, 0) {
                    break;
                }
            }
            sq_advance(id);
            submitted += 1;
        }
        // Linux returns the submission count without waiting when the SQ
        // could not be fully consumed (`if (ret != to_submit) goto out`) and
        // ignores the wait result whenever at least one SQE was submitted
        // (`if (!ret) ret = ret2`).
        if flags & IORING_ENTER_GETEVENTS == 0 || submitted != to_submit {
            return submitted as i64;
        }
        // The deadline is relative to the start of the *wait*, not to the
        // submission, which is where Linux takes `start_time`.
        let now = crate::pit::ticks();
        let wait_deadline = match rel_ms {
            Some(ms) => now.saturating_add(ms).min(now.saturating_add(ENTER_MAX_WAIT_MS)),
            None => now.saturating_add(ENTER_MAX_WAIT_MS),
        };
        let saved_mask = match apply_wait_sigmask(pml4, sigmask, sigmask_sz) {
            Ok(old) => old,
            Err(e) => return e as i64,
        };
        let mut rc = 0i64;
        loop {
            process_polls(id);
            if min_complete == 0 || cq_ready(id) >= min_complete {
                break;
            }
            // A pending signal ends the wait only when the *effective* mask
            // (the caller's, or the temporary override) leaves it unblocked;
            // `signal_pending` reads exactly that state.
            if super::signal_pending() {
                rc = super::EINTR as i64;
                break;
            }
            if crate::pit::ticks() >= wait_deadline {
                // A real deadline expires as ETIME, matching
                // `io_cqring_wait()`; the internal safety bound keeps EAGAIN
                // so the two are distinguishable.
                rc = if rel_ms.is_some() { ETIME as i64 } else { EAGAIN as i64 };
                break;
            }
            super::block_ticks(2);
        }
        restore_wait_sigmask(saved_mask);
        if submitted != 0 { submitted as i64 } else { rc }
    }
}

pub fn sys_register(r: &super::LinuxRegs) -> i64 {
    let fd = r.rdi as i32;
    let opcode = r.rsi as u32;
    let arg = r.rdx;
    let nr = r.r10 as u32;
    let pml4 = unsafe { user_pml4() };
    unsafe {
        let open = super::fd_open(fd);
        if open.is_null() {
            return super::EBADF as i64;
        }
        let ok = (*open).kind == super::FD_IO_URING;
        let id = (*open).pipe;
        fdtable::open_put(open);
        if !ok || id as usize >= MAX_RINGS || !RINGS[id as usize].used {
            return super::EBADF as i64;
        }
        match opcode {
            IORING_REGISTER_BUFFERS => {
                if nr as usize > MAX_BUFFERS {
                    return super::EINVAL as i64;
                }
                let mut bufs: [(u64, u64); MAX_BUFFERS] = [(0, 0); MAX_BUFFERS];
                let mut total = 0u64;
                for i in 0..nr as u64 {
                    let (base, len) = match read_iovec(pml4, arg + i * 16) {
                        Ok(v) => v,
                        Err(e) => return e as i64,
                    };
                    if len > 64 * 1024 * 1024 {
                        return super::EINVAL as i64;
                    }
                    total = match total.checked_add(len) {
                        Some(t) if t <= 256 * 1024 * 1024 => t,
                        _ => return super::EINVAL as i64,
                    };
                    if base.checked_add(len).is_none() {
                        return super::EINVAL as i64;
                    }
                    if len != 0 {
                        // Probe both ends now; pages are not pinned in M1.
                        let mut b = [0u8; 1];
                        if super::copy_from_user(pml4, base, &mut b).is_err()
                            || super::copy_from_user(pml4, base + len - 1, &mut b).is_err()
                        {
                            return super::EFAULT as i64;
                        }
                    }
                    bufs[i as usize] = (base, len);
                }
                match set_buffers(id, &bufs[..nr as usize]) {
                    Ok(()) => 0,
                    Err(e) => e as i64,
                }
            }
            IORING_UNREGISTER_BUFFERS => {
                if nr != 0 {
                    return super::EINVAL as i64;
                }
                clear_buffers(id);
                0
            }
            IORING_REGISTER_FILES => {
                // Linux: no entries is EINVAL, a second registration while a
                // table exists is EBUSY, and a too-large count is EMFILE.
                if nr == 0 {
                    return super::EINVAL as i64;
                }
                if nr as usize > MAX_FILES {
                    return super::EMFILE as i64;
                }
                match nr_files(id) {
                    Ok(_) => return super::EBUSY as i64,
                    Err(ENXIO) => {}
                    Err(e) => return e as i64,
                }
                let mut files: [*mut fdtable::OpenFile; MAX_FILES] =
                    [core::ptr::null_mut(); MAX_FILES];
                let mut got = 0usize;
                for i in 0..nr as u64 {
                    let mut b = [0u8; 4];
                    if super::copy_from_user(pml4, arg + i * 4, &mut b).is_err() {
                        for p in files.iter().take(got) {
                            if !p.is_null() {
                                fdtable::open_put(*p);
                            }
                        }
                        return super::EFAULT as i64;
                    }
                    let ufd = i32::from_le_bytes(b);
                    // Linux allows a sparse set: `-1` leaves that slot empty
                    // (`io_sqe_files_register`: "allow sparse sets").  Only a
                    // non-negative descriptor can be EBADF.
                    if ufd == -1 {
                        files[got] = core::ptr::null_mut();
                        got += 1;
                        continue;
                    }
                    let p = super::fd_open(ufd);
                    if p.is_null() {
                        for q in files.iter().take(got) {
                            if !q.is_null() {
                                fdtable::open_put(*q);
                            }
                        }
                        return super::EBADF as i64;
                    }
                    files[got] = p;
                    got += 1;
                }
                match set_files(id, &files[..got]) {
                    Ok(()) => 0,
                    Err(e) => {
                        for p in files.iter().take(got) {
                            if !p.is_null() {
                                fdtable::open_put(*p);
                            }
                        }
                        e as i64
                    }
                }
            }
            IORING_UNREGISTER_FILES => {
                if nr != 0 {
                    return super::EINVAL as i64;
                }
                // Linux `io_sqe_files_unregister`: nothing registered is
                // ENXIO, not a silent success.
                match nr_files(id) {
                    Ok(_) => {}
                    Err(e) => return e as i64,
                }
                match set_files(id, &[]) {
                    Ok(()) => 0,
                    Err(e) => e as i64,
                }
            }
            // In-place fixed-file replacement via the legacy 16-byte
            // `struct io_uring_files_update { u32 offset; u32 resv; u64 fds; }`
            // with the count in `nr_args`.  This is what lets a server swap
            // one connection without rebuilding the whole table.
            IORING_REGISTER_FILES_UPDATE => {
                if nr == 0 {
                    return super::EINVAL as i64;
                }
                let mut ub = [0u8; 16];
                if super::copy_from_user(pml4, arg, &mut ub).is_err() {
                    return super::EFAULT as i64;
                }
                let offset = u32::from_le_bytes(ub[0..4].try_into().unwrap());
                let resv = u32::from_le_bytes(ub[4..8].try_into().unwrap());
                let fds_ptr = u64::from_le_bytes(ub[8..16].try_into().unwrap());
                if resv != 0 {
                    return super::EINVAL as i64;
                }
                update_files(id, pml4, offset, fds_ptr, nr, 0)
            }
            // The same replacement described by a 32-byte
            // `struct io_uring_rsrc_update2`; here `nr_args` is the struct
            // size and the entry count lives in the struct.
            IORING_REGISTER_FILES_UPDATE2 => {
                if nr as usize != 32 {
                    return super::EINVAL as i64;
                }
                let mut ub = [0u8; 32];
                if super::copy_from_user(pml4, arg, &mut ub).is_err() {
                    return super::EFAULT as i64;
                }
                let offset = u32::from_le_bytes(ub[0..4].try_into().unwrap());
                let resv = u32::from_le_bytes(ub[4..8].try_into().unwrap());
                let fds_ptr = u64::from_le_bytes(ub[8..16].try_into().unwrap());
                let tags = u64::from_le_bytes(ub[16..24].try_into().unwrap());
                let count = u32::from_le_bytes(ub[24..28].try_into().unwrap());
                let resv2 = u32::from_le_bytes(ub[28..32].try_into().unwrap());
                if resv != 0 || resv2 != 0 {
                    return super::EINVAL as i64;
                }
                if count == 0 {
                    return super::EINVAL as i64;
                }
                // Tags are honoured exactly as far as this model can: they
                // are validated (a tag with no replacement file is EINVAL,
                // as Linux rejects) but never read back, because neither
                // `IORING_FEAT_RSRC_TAGS` nor `IORING_REGISTER_RESOURCE_UPDATE`
                // are advertised.  Verified against Linux: a tags pointer
                // with valid entries succeeds and returns the count.
                update_files(id, pml4, offset, fds_ptr, count, tags)
            }
            _ => super::EINVAL as i64,
        }
    }
}

/// Number of fixed-file slots currently registered, or `ENXIO` when the ring
/// never registered a table (Linux `__io_sqe_files_update`).
pub unsafe fn nr_files(id: u16) -> Result<u32, i32> {
    if id as usize >= MAX_RINGS {
        return Err(EINVAL);
    }
    let _g = RING_LOCK.lock();
    let r = &RINGS[id as usize];
    if !r.used {
        return Err(EBADF);
    }
    if r.nr_files == 0 {
        return Err(ENXIO);
    }
    Ok(r.nr_files as u32)
}

/// Shared body of `IORING_REGISTER_FILES_UPDATE`/`_UPDATE2`: replace `nr`
/// fixed-file slots starting at `offset` from the user `__s32[]` at
/// `fds_ptr`, matching Linux `__io_sqe_files_update` step for step.
///
/// * `-2` (`IORING_REGISTER_FILES_SKIP`) leaves the slot untouched,
/// * `-1` clears the slot,
/// * a valid fd replaces the slot,
/// * an invalid fd clears the slot and stops, and
/// * the return value is the number of slots processed before stopping (so a
///   partial update reports success and the caller sees the count).
///
/// Verified against Linux: `[valid, bad]` with `nr=2` returns 1 with slot 0
/// replaced and slot 1 cleared.  Tags are accepted and ignored because this
/// model never advertises `IORING_FEAT_RSRC_TAGS`.
unsafe fn update_files(
    id: u16,
    pml4: u64,
    offset: u32,
    fds_ptr: u64,
    nr: u32,
    tags_ptr: u64,
) -> i64 {
    let limit = match nr_files(id) {
        Ok(n) => n,
        Err(e) => return e as i64,
    };
    // Linux checks `offset + nr_args` with `check_add_overflow` and compares
    // against the registered length; an offset past the table is EINVAL, a
    // wrapping sum is EOVERFLOW.
    if offset.checked_add(nr).is_none() {
        return EOVERFLOW as i64;
    }
    if offset.saturating_add(nr) > limit {
        return super::EINVAL as i64;
    }
    let mut done = 0u32;
    for i in 0..nr as u64 {
        let mut b = [0u8; 4];
        if super::copy_from_user(pml4, fds_ptr + i * 4, &mut b).is_err() {
            return if done != 0 { done as i64 } else { super::EFAULT as i64 };
        }
        let ufd = i32::from_le_bytes(b);
        let tag = if tags_ptr != 0 {
            let mut tb = [0u8; 8];
            if super::copy_from_user(pml4, tags_ptr + i * 8, &mut tb).is_err() {
                return if done != 0 { done as i64 } else { super::EFAULT as i64 };
            }
            u64::from_le_bytes(tb)
        } else {
            0
        };
        // A tag without a replacement file has nothing to attach to.
        if (ufd == FILES_UPDATE_SKIP || ufd == FILES_UPDATE_CLEAR) && tag != 0 {
            return if done != 0 { done as i64 } else { super::EINVAL as i64 };
        }
        if ufd == FILES_UPDATE_SKIP {
            done += 1;
            continue;
        }
        let slot = offset + done;
        if ufd == FILES_UPDATE_CLEAR {
            if let Err(e) = update_file(id, slot, None) {
                return if done != 0 { done as i64 } else { e as i64 };
            }
            done += 1;
            continue;
        }
        // A bad fd still consumes the slot: Linux clears it before `fget`
        // and reports `done` for the entries it already processed.
        let p = super::fd_open(ufd);
        let installed = update_file(id, slot, if p.is_null() { None } else { Some(p) });
        if let Err(e) = installed {
            if !p.is_null() {
                fdtable::open_put(p);
            }
            return if done != 0 { done as i64 } else { e as i64 };
        }
        if p.is_null() {
            return if done != 0 { done as i64 } else { super::EBADF as i64 };
        }
        done += 1;
    }
    done as i64
}
