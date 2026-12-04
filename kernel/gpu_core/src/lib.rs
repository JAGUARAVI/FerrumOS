//! Thin `no_std` wrapper around the in-tree GPU core at `gpu/core`.
//!
//! The driver sequencing, parsers, allocators, KMS validator and the
//! register simulator are shared with the host unit tests, so what the
//! kernel runs and what the tests exercise are the same code.  This wrapper
//! includes the modules by path; it never enables `std` and adds no
//! dependency.
//!
//! Keep this module list in sync with `gpu/core/src/lib.rs` when a module is
//! added.  Every module here is `no_std`; the only `unsafe` in the core is
//! the volatile BAR access in `mmio`.

#![no_std]
#![allow(unexpected_cfgs)]

extern crate alloc;

#[path = "../../../gpu/core/src/amd.rs"]
pub mod amd;
#[path = "../../../gpu/core/src/common.rs"]
pub mod common;
#[path = "../../../gpu/core/src/dp.rs"]
pub mod dp;
#[path = "../../../gpu/core/src/edid.rs"]
pub mod edid;
#[path = "../../../gpu/core/src/fw.rs"]
pub mod fw;
#[path = "../../../gpu/core/src/kms.rs"]
pub mod kms;
#[path = "../../../gpu/core/src/mmio.rs"]
pub mod mmio;
#[path = "../../../gpu/core/src/nvidia.rs"]
pub mod nvidia;
#[path = "../../../gpu/core/src/pci.rs"]
pub mod pci;
#[path = "../../../gpu/core/src/regs_amd.rs"]
pub mod regs_amd;
#[path = "../../../gpu/core/src/regs_nv.rs"]
pub mod regs_nv;
#[path = "../../../gpu/core/src/ring.rs"]
pub mod ring;
#[path = "../../../gpu/core/src/sim.rs"]
pub mod sim;
#[path = "../../../gpu/core/src/vbios.rs"]
pub mod vbios;
#[path = "../../../gpu/core/src/vram.rs"]
pub mod vram;

pub use common::{GpuError, GpuResult, DEFAULT_POLL_US, MAX_MMIO_BAR, PAGE};
