//! Register access abstraction.
//!
//! Driver sequencing is written once, against [`Bus`].  On real hardware
//! [`MmioBus`] performs volatile reads/writes into a mapped BAR and moves
//! command buffers through a [`SystemMem`] provider; in unit tests
//! [`crate::sim::SimBus`] interprets the same offsets with modelled state.
//!
//! Keeping this trait small (u32 registers, indexed ring writes, a bounded
//! delay and a DMA view) is what makes the simulated and the hardware path
//! the *same* code.  Anything that cannot be expressed here — MSI-X table
//! programming, PCI config space — stays in the kernel glue, where it is
//! already covered by `kernel/src/msi.rs` and `kernel/src/pci.rs`.

use crate::{GpuError, GpuResult, DEFAULT_POLL_US};

/// A DMA-capable system-memory window the device can read and write.
///
/// Offsets are byte offsets into one contiguous, physically contiguous
/// scratch arena owned by the kernel GPU layer.  The backend translates an
/// offset to a device-visible bus address via [`SystemMem::dma_addr`].
pub trait SystemMem {
    /// Number of bytes in the arena.
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read into `out`; returns the number of bytes copied.
    fn read(&self, off: usize, out: &mut [u8]) -> usize;

    /// Write from `src`; returns the number of bytes copied.
    fn write(&mut self, off: usize, src: &[u8]) -> usize;

    /// Fill a range with a byte value.
    fn fill(&mut self, off: usize, len: usize, value: u8) {
        let mut left = len;
        let mut at = off;
        let chunk = [value; 256];
        while left > 0 {
            let n = left.min(chunk.len());
            self.write(at, &chunk[..n]);
            at += n;
            left -= n;
        }
    }

    /// Device-visible address of an arena offset.  Identity on the kernel
    /// identity map and in the simulator.
    fn dma_addr(&self, off: usize) -> u64 {
        off as u64
    }
}

/// Result of polling a register for a condition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    Met,
    TimedOut,
}

/// MMIO register access plus the small amount of timing the drivers need.
pub trait Bus {
    /// Read a 32-bit register at `off` bytes into BAR0 (or a block window).
    fn read32(&self, off: u32) -> u32;

    /// Write a 32-bit register.
    fn write32(&mut self, off: u32, value: u32);

    /// Read a 64-bit register pair.  Default: low dword at `off`, high at
    /// `off + 4`, which is the layout of every AMD/NVIDIA 64-bit register
    /// used here.
    fn read64(&self, off: u32) -> u64 {
        (self.read32(off) as u64) | ((self.read32(off + 4) as u64) << 32)
    }

    fn write64(&mut self, off: u32, value: u64) {
        self.write32(off, value as u32);
        self.write32(off + 4, (value >> 32) as u32);
    }

    /// Read, modify, write one bit field.  `mask` selects the bits and
    /// `value` is shifted into place by the caller.
    fn update32(&mut self, off: u32, mask: u32, value: u32) {
        let old = self.read32(off);
        self.write32(off, (old & !mask) | (value & mask));
    }

    /// Wait until `(read32(off) & mask) == want`, bounded by `budget_us`.
    /// Delays are pure spin loops, so a shared reference is enough and a
    /// poll can be used while a memory borrow is live.
    fn poll32(&self, off: u32, mask: u32, want: u32, budget_us: u32) -> Poll {
        let mut waited = 0u32;
        loop {
            if self.read32(off) & mask == want {
                return Poll::Met;
            }
            if waited >= budget_us {
                return Poll::TimedOut;
            }
            spin_delay_us(1);
            waited += 1;
        }
    }

    /// Bounded delay in microseconds.
    fn delay_us(&mut self, us: u32);

    /// System-memory arena, if the device can DMA and has one.
    fn mem(&self) -> Option<&dyn SystemMem>;

    fn mem_mut(&mut self) -> Option<&mut dyn SystemMem>;
}

/// A conservative busy-wait used where only `&self` is available.  Real
/// callers should override `delay_us` with the kernel's calibrated loop.
#[inline]
pub fn spin_delay_us(us: u32) {
    let mut n = (us as u64).saturating_mul(200);
    while n > 0 {
        core::hint::spin_loop();
        n -= 1;
    }
}

/// Convenience wrapper that turns a [`Poll`] into a `GpuResult`.
pub fn poll_or_timeout(bus: &dyn Bus, off: u32, mask: u32, want: u32) -> GpuResult<()> {
    match bus.poll32(off, mask, want, DEFAULT_POLL_US) {
        Poll::Met => Ok(()),
        Poll::TimedOut => Err(GpuError::Timeout),
    }
}

/// A memory BAR mapped into the kernel's virtual address space.
///
/// The mapping itself is performed by the kernel glue (`vmm::map_page` with
/// `PCD|NX` for uncached register access); this type only knows the base.
/// It is `unsafe` to construct because every access assumes the caller
/// established a device mapping of at least `size` bytes.
pub struct MmioBus {
    base: u64,
    size: u64,
    mem: Option<alloc::boxed::Box<dyn SystemMem + Send>>,
}

impl MmioBus {
    /// # Safety
    /// `base` must be a valid mapping of at least `size` bytes of device
    /// memory, ideally with `PCD` set so reads are not speculated or cached.
    pub unsafe fn new(base: u64, size: u64) -> Self {
        MmioBus {
            base,
            size,
            mem: None,
        }
    }

    pub fn with_mem(
        mut self,
        mem: alloc::boxed::Box<dyn SystemMem + Send>,
    ) -> Self {
        self.mem = Some(mem);
        self
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    #[inline]
    fn checked(&self, off: u32) -> GpuResult<u64> {
        let end = (off as u64).checked_add(4).ok_or(GpuError::BadBar)?;
        if end > self.size {
            return Err(GpuError::BadBar);
        }
        Ok(self.base + off as u64)
    }
}

impl Bus for MmioBus {
    fn read32(&self, off: u32) -> u32 {
        match self.checked(off) {
            Ok(a) => unsafe { core::ptr::read_volatile(a as *const u32) },
            Err(_) => 0xffff_ffff,
        }
    }

    fn write32(&mut self, off: u32, value: u32) {
        if let Ok(a) = self.checked(off) {
            unsafe { core::ptr::write_volatile(a as *mut u32, value) };
        }
    }

    fn delay_us(&mut self, us: u32) {
        // `spin_loop` keeps this crate free of arch crates; the kernel glue
        // wraps the driver call in its own calibrated busy-wait when it can,
        // and this fallback is a conservative over-estimate on real cores.
        let mut n = (us as u64).saturating_mul(200);
        while n > 0 {
            core::hint::spin_loop();
            n -= 1;
        }
    }

    fn mem(&self) -> Option<&dyn SystemMem> {
        match &self.mem {
            Some(m) => Some(&**m),
            None => None,
        }
    }

    fn mem_mut(&mut self) -> Option<&mut dyn SystemMem> {
        match &mut self.mem {
            Some(m) => Some(&mut **m),
            None => None,
        }
    }
}
