//! FerrumOS vendor-neutral GPU core.
//!
//! This crate is `#![no_std]` with `alloc` and adds no third-party dependency.
//! It holds the parts of a real AMD/NVIDIA driver that are not register
//! poking: device identification, BAR sizing, VRAM/GTT address-space
//! management, command rings and fences, KMS object/atomic validation,
//! EDID and DisplayPort link training, ATOMBIOS/NVIDIA VBIOS parsing and the
//! firmware-blob formats that the PSP/GSP boot paths consume.
//!
//! Hardware access is abstracted over [`Bus`].  Two implementations exist:
//! [`mmio::MmioBus`], which touches a mapped BAR through volatile accesses
//! and reaches system memory through a [`SystemMem`] provider, and the
//! deterministic register-level models in [`sim`], which run the *same*
//! driver code with no hardware.  That split is deliberate: the sequencing
//! below is the code a physical machine would execute, and the simulator is
//! evidence that it executes, not evidence that the register values are
//! correct on silicon.
//!
//! Register constants live in [`regs_amd`] and [`regs_nv`].  Each block is
//! annotated with its provenance; the ones marked *contract* are Ferrum's
//! own stable numbering for the simulated device and are the first thing
//! physical bring-up must reconcile against the shipped VBIOS/IP discovery
//! tables.  See `docs/GRAPHICS_GPU.md`.
//!
//! `unsafe` appears in exactly one place: [`mmio::MmioBus`]'s volatile BAR
//! accesses.  Every parser, allocator, state machine and the simulator are
//! safe code, and no module outside `mmio` may use `unsafe`.

#![no_std]

extern crate alloc;

pub mod amd;
pub mod dp;
pub mod edid;
pub mod fw;
pub mod kms;
pub mod mmio;
pub mod nvidia;
pub mod pci;
pub mod regs_amd;
pub mod regs_nv;
pub mod ring;
pub mod sim;
pub mod vbios;
pub mod vram;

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
