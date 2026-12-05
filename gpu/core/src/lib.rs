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
pub mod common;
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

pub use common::*;
