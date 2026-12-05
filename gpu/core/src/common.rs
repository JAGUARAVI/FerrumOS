//! Crate-root types and constants shared by the kernel wrapper and the host
//! tests.  Kept in its own file so the kernel can include exactly this
//! module without duplicating the crate attributes from `lib.rs`.

/// Page size used by every GPU address space in FerrumOS.
pub const PAGE: u64 = 4096;

/// Largest BAR window the kernel maps for one device, in bytes.  Real AMD
/// BAR0 is 256 KiB and NVIDIA BAR0 16 MiB; the VRAM apertures are larger but
/// are mapped on demand in 2 MiB chunks, not up front.
pub const MAX_MMIO_BAR: u64 = 16 * 1024 * 1024;

/// A small, explicit error type.  The kernel glue maps these onto errnos.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuError {
    /// The device is not the vendor/model this driver handles.
    NotSupported,
    /// A required BAR is missing, too small or not memory mapped.
    BadBar,
    /// A register poll exceeded its bounded timeout.
    Timeout,
    /// The supplied table/ROM/blob failed validation.
    BadBlob,
    /// Firmware authentication or handshake was rejected by the engine.
    FirmwareRejected,
    /// The firmware file was not present in the VFS blob path.
    FirmwareMissing,
    /// Address-space or object allocation exhausted its arena.
    NoSpace,
    /// The requested KMS configuration is invalid.
    InvalidMode,
    /// The command ring is full or the fence sequence wrapped.
    RingFull,
    /// The engine reported a fault.
    EngineFault,
}

pub type GpuResult<T> = Result<T, GpuError>;

/// Bounded busy-wait budget, in microseconds, for every hardware handshake.
/// The simulator honours the same numbers so a timeout path is testable.
pub const DEFAULT_POLL_US: u32 = 200_000;
