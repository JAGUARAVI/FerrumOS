//! Owning physical frames and direction-typed DMA buffers.
//!
//! FerrumOS drivers pass raw physical addresses around (`alloc_page`,
//! `alloc_contig`, `free_pages`) and every error path is responsible for
//! remembering the free.  A missed free leaks; a second free corrupts the
//! buddy allocator; using a frame after free is silent.  `Frame` and
//! `FrameRange` make the allocator call the destructor, and `DmaBuf` makes the
//! CPU-access direction part of the type.
//!
//! The real kernel version would implement `FrameAllocator` over `pmm` and
//! `DmaBuf` would also carry a device/IOMMU domain.  The ownership shape is
//! the same.

use core::marker::PhantomData;
use core::ptr::NonNull;

/// A page-aligned physical allocation.
///
/// The fields are private: only an allocator can mint one, and only the
/// owning `Frame`/`FrameRange` can hand it back.  This is deliberately not
/// `Copy`, so a caller cannot duplicate the obligation to free it.
pub struct FrameMem {
    pa: u64,
    ptr: NonNull<u8>,
    len: usize,
    pages: usize,
}

impl FrameMem {
    /// # Safety
    /// `ptr` must point to `len` writable bytes that are exclusively owned by
    /// the returned value, and `pa` must be the physical address of `ptr`.
    pub unsafe fn from_raw_parts(pa: u64, ptr: NonNull<u8>, len: usize, pages: usize) -> Self {
        Self {
            pa,
            ptr,
            len,
            pages,
        }
    }

    pub fn pa(&self) -> u64 {
        self.pa
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn pages(&self) -> usize {
        self.pages
    }
}

/// The allocator side of the contract.  `free` consumes the allocation, so a
/// second free is not expressible without `unsafe`.
pub trait FrameAllocator {
    fn alloc(&self, pages: usize) -> Option<FrameMem>;
    fn free(&self, mem: FrameMem);
}

/// One owned page.
pub struct Frame<'a, A: FrameAllocator> {
    mem: Option<FrameMem>,
    alloc: &'a A,
}

impl<'a, A: FrameAllocator> Frame<'a, A> {
    pub fn new(alloc: &'a A) -> Option<Self> {
        alloc.alloc(1).map(|mem| Self { mem: Some(mem), alloc })
    }

    pub fn pa(&self) -> u64 {
        self.mem.as_ref().unwrap().pa
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `mem` owns `len` initialised (zeroed by the allocator)
        // bytes, and `&self` keeps the allocation alive.
        let mem = self.mem.as_ref().unwrap();
        unsafe { core::slice::from_raw_parts(mem.ptr.as_ptr(), mem.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `&mut self` is exclusive and the allocation is live.
        let mem = self.mem.as_ref().unwrap();
        unsafe { core::slice::from_raw_parts_mut(mem.ptr.as_ptr() as *mut u8, mem.len) }
    }
}

impl<A: FrameAllocator> Drop for Frame<'_, A> {
    fn drop(&mut self) {
        if let Some(mem) = self.mem.take() {
            self.alloc.free(mem);
        }
    }
}

/// A physically contiguous run of owned pages.
pub struct FrameRange<'a, A: FrameAllocator> {
    mem: Option<FrameMem>,
    alloc: &'a A,
}

impl<'a, A: FrameAllocator> FrameRange<'a, A> {
    pub fn new(alloc: &'a A, pages: usize) -> Option<Self> {
        if pages == 0 {
            return None;
        }
        alloc.alloc(pages).map(|mem| Self { mem: Some(mem), alloc })
    }

    pub fn pa(&self) -> u64 {
        self.mem.as_ref().unwrap().pa
    }
    pub fn pages(&self) -> usize {
        self.mem.as_ref().unwrap().pages
    }
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the range owns `len` live bytes.
        let mem = self.mem.as_ref().unwrap();
        unsafe { core::slice::from_raw_parts(mem.ptr.as_ptr(), mem.len) }
    }
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: exclusive borrow of a live allocation.
        let mem = self.mem.as_ref().unwrap();
        unsafe { core::slice::from_raw_parts_mut(mem.ptr.as_ptr() as *mut u8, mem.len) }
    }
}

impl<A: FrameAllocator> Drop for FrameRange<'_, A> {
    fn drop(&mut self) {
        if let Some(mem) = self.mem.take() {
            self.alloc.free(mem);
        }
    }
}

pub struct ToDevice;
pub struct FromDevice;
pub struct Bidirectional;

pub trait CpuWritable {}
impl CpuWritable for ToDevice {}
impl CpuWritable for Bidirectional {}

pub trait CpuReadable {}
impl CpuReadable for FromDevice {}
impl CpuReadable for Bidirectional {}

/// A DMA buffer whose CPU access direction is a type parameter.
///
/// A `ToDevice` buffer can be written by the CPU and read by the device; a
/// `FromDevice` buffer is the reverse.  `Bidirectional` allows both.  The
/// point is that a driver cannot accidentally read stale data from a
/// write-only buffer, or write over a buffer the device is filling, without
/// writing `unsafe`.
///
/// ```compile_fail
/// use rust_leverage::frame::*;
/// let a = MockAlloc::new();
/// let mut to = DmaBuf::<_, ToDevice>::new(&a, 1).unwrap();
/// let _ = to.as_bytes(); // ToDevice is not CpuReadable
/// ```
///
/// ```compile_fail
/// use rust_leverage::frame::*;
/// let a = MockAlloc::new();
/// let mut from = DmaBuf::<_, FromDevice>::new(&a, 1).unwrap();
/// from.as_bytes_mut(); // FromDevice is not CpuWritable
/// ```
pub struct DmaBuf<'a, A: FrameAllocator, D> {
    range: FrameRange<'a, A>,
    _dir: PhantomData<fn() -> D>,
}

impl<'a, A: FrameAllocator, D> DmaBuf<'a, A, D> {
    pub fn new(alloc: &'a A, pages: usize) -> Option<Self> {
        FrameRange::new(alloc, pages).map(|range| Self {
            range,
            _dir: PhantomData,
        })
    }

    pub fn phys(&self) -> u64 {
        self.range.pa()
    }

    pub fn len(&self) -> usize {
        self.range.pages() * 4096
    }
}

impl<A: FrameAllocator, D: CpuReadable> DmaBuf<'_, A, D> {
    pub fn as_bytes(&self) -> &[u8] {
        self.range.as_slice()
    }
}

impl<A: FrameAllocator, D: CpuWritable> DmaBuf<'_, A, D> {
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        self.range.as_mut_slice()
    }
}

/// A test allocator backed by `Box<[u8]>` allocations.  Under Miri this
/// catches use-after-free because the backing `Box` is dropped on `free`.
pub struct MockAlloc {
    state: core::cell::RefCell<Vec<FrameMem>>,
    next_pa: core::cell::Cell<u64>,
    allocs: core::cell::Cell<usize>,
    frees: core::cell::Cell<usize>,
}

impl MockAlloc {
    pub fn new() -> Self {
        Self {
            state: core::cell::RefCell::new(Vec::new()),
            next_pa: core::cell::Cell::new(0x1000),
            allocs: core::cell::Cell::new(0),
            frees: core::cell::Cell::new(0),
        }
    }
    pub fn live(&self) -> usize {
        self.state.borrow().len()
    }
    pub fn allocs(&self) -> usize {
        self.allocs.get()
    }
    pub fn frees(&self) -> usize {
        self.frees.get()
    }
}

impl FrameAllocator for MockAlloc {
    fn alloc(&self, pages: usize) -> Option<FrameMem> {
        let len = pages.checked_mul(4096)?;
        let boxed = vec![0u8; len].into_boxed_slice();
        let ptr = NonNull::new(Box::into_raw(boxed) as *mut u8)?;
        let pa = self.next_pa.get();
        self.next_pa.set(pa + len as u64);
        let mem = unsafe { FrameMem::from_raw_parts(pa, ptr, len, pages) };
        // Store a second handle for the allocator's own bookkeeping.  It is
        // not an owning handle; `free` reconstructs the Box exactly once.
        self.state.borrow_mut().push(unsafe {
            FrameMem::from_raw_parts(pa, ptr, len, pages)
        });
        self.allocs.set(self.allocs.get() + 1);
        Some(mem)
    }

    fn free(&self, mem: FrameMem) {
        let ptr = mem.ptr;
        let len = mem.len;
        let mut state = self.state.borrow_mut();
        let pos = state.iter().position(|m| m.pa == mem.pa).expect("double free");
        state.swap_remove(pos);
        // SAFETY: the pointer came from `Box::into_raw` in `alloc`, and this
        // is the unique `free` for that allocation.
        unsafe {
            drop(Box::from_raw(core::slice::from_raw_parts_mut(
                ptr.as_ptr(),
                len,
            )));
        }
        self.frees.set(self.frees.get() + 1);
    }
}

impl Drop for MockAlloc {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        for mem in state.drain(..) {
            // SAFETY: only allocations still live at allocator drop.
            unsafe {
                drop(Box::from_raw(core::slice::from_raw_parts_mut(
                    mem.ptr.as_ptr(),
                    mem.len,
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_is_freed_once() {
        let a = MockAlloc::new();
        {
            let mut f = Frame::new(&a).unwrap();
            assert_eq!(f.pa(), 0x1000);
            f.as_mut_slice()[0] = 0x5a;
            assert_eq!(f.as_slice()[0], 0x5a);
            assert_eq!(a.live(), 1);
        }
        assert_eq!(a.live(), 0);
        assert_eq!(a.allocs(), 1);
        assert_eq!(a.frees(), 1);
    }

    #[test]
    fn range_and_dma_direction() {
        let a = MockAlloc::new();
        {
            let mut to = DmaBuf::<_, ToDevice>::new(&a, 2).unwrap();
            assert_eq!(to.len(), 8192);
            to.as_bytes_mut()[8191] = 0xa5;
            let from = to.phys();
            assert_eq!(from, 0x1000);
        }
        assert_eq!(a.live(), 0);

        {
            let from = DmaBuf::<_, FromDevice>::new(&a, 1).unwrap();
            assert_eq!(from.as_bytes()[0], 0);
        }
        assert_eq!(a.live(), 0);
    }

    #[test]
    fn dma_and_frame_mixed() {
        let a = MockAlloc::new();
        let f = Frame::new(&a).unwrap();
        let mut d = DmaBuf::<_, Bidirectional>::new(&a, 1).unwrap();
        d.as_bytes_mut()[0] = 1;
        assert_eq!(d.as_bytes()[0], 1);
        drop(d);
        drop(f);
        assert_eq!(a.live(), 0);
    }
}
