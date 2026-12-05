//! PCI identity, BAR sizing and the vendor/device tables this stack claims.
//!
//! The tables below are the *subset* of each vendor's product line the
//! drivers intend to bind to.  They are deliberately explicit: an unknown
//! device is reported as `NotSupported` rather than driven with guessed
//! register layouts.  Adding a device means adding its PCI id here **and**
//! teaching the corresponding IP-discovery/engine tables about it.

use crate::{GpuError, GpuResult, MAX_MMIO_BAR};

pub const VENDOR_AMD: u16 = 0x1002;
pub const VENDOR_NVIDIA: u16 = 0x10de;
pub const VENDOR_QEMU_TEST: u16 = 0x1b36;
pub const QEMU_PCI_TESTDEV: u16 = 0x0005;

pub const CLASS_DISPLAY: u8 = 0x03;
pub const CLASS_SUBCLASS_DISPLAY_VGA: u8 = 0x00;
pub const CLASS_SUBCLASS_DISPLAY_XGA: u8 = 0x01;
pub const CLASS_SUBCLASS_DISPLAY_3D: u8 = 0x02;
pub const CLASS_SUBCLASS_DISPLAY_OTHER: u8 = 0x80;

/// Scanning-out engine family, used to select the modeset/ring tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmdFamily {
    /// GCN 1.0/1.1 "Southern Islands"/"Sea Islands" (SI/CIK), pre-IP-discovery.
    Gcn1,
    /// GCN 1.2 "Volcanic Islands" (VI).
    Gcn2,
    /// GCN 3/4 "Arctic Islands"/"Polaris"/"Vega".
    Gcn3Plus,
    /// RDNA 1/2 (Navi 10..23).
    Rdna1,
    /// RDNA 3 (Navi 31..33) with chiplet MCM.
    Rdna3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmdId {
    pub device: u16,
    pub family: AmdFamily,
    /// Marketing name for logs and `GPU_INFO`; never parsed by a client.
    pub name: &'static str,
    /// True when the display block is DCN (vs. legacy DCE).  DCN needs
    /// link training through DP AUX; DCE shares the same AUX register
    /// layout for the modes we support but has no DSC.
    pub dcn: bool,
}

/// AMD display/3D devices with a documented programming model this driver's
/// register tables cover.  The list spans GCN1 to RDNA3 as required by the
/// milestone; pre-GCN (TeraScale) parts are intentionally absent because
/// they use a different command processor and a different modeset block.
pub const AMD_IDS: &[AmdId] = &[
    // GCN1: SI (Tahiti/Pitcairn/Cape Verde) and CIK (Bonaire/Hawaii/Kaveri).
    AmdId { device: 0x6780, family: AmdFamily::Gcn1, name: "Tahiti", dcn: false },
    AmdId { device: 0x6798, family: AmdFamily::Gcn1, name: "Tahiti XT", dcn: false },
    AmdId { device: 0x6810, family: AmdFamily::Gcn1, name: "Pitcairn", dcn: false },
    AmdId { device: 0x6820, family: AmdFamily::Gcn1, name: "Cape Verde", dcn: false },
    AmdId { device: 0x6640, family: AmdFamily::Gcn1, name: "Hawaii", dcn: false },
    AmdId { device: 0x665c, family: AmdFamily::Gcn1, name: "Bonaire", dcn: false },
    // GCN2: VI (Tonga/Fiji/Polaris is GCN4 but shares VI tables closely).
    AmdId { device: 0x6938, family: AmdFamily::Gcn2, name: "Tonga", dcn: false },
    AmdId { device: 0x7300, family: AmdFamily::Gcn2, name: "Fiji", dcn: false },
    // GCN3/4: Polaris and Vega.
    AmdId { device: 0x67df, family: AmdFamily::Gcn3Plus, name: "Polaris 10", dcn: false },
    AmdId { device: 0x6fdf, family: AmdFamily::Gcn3Plus, name: "Polaris 20", dcn: false },
    AmdId { device: 0x687f, family: AmdFamily::Gcn3Plus, name: "Vega 10", dcn: false },
    AmdId { device: 0x686c, family: AmdFamily::Gcn3Plus, name: "Vega 20", dcn: false },
    // RDNA1: Navi 10/12/14.
    AmdId { device: 0x7310, family: AmdFamily::Rdna1, name: "Navi 10", dcn: true },
    AmdId { device: 0x7340, family: AmdFamily::Rdna1, name: "Navi 14", dcn: true },
    // RDNA2: Navi 21/22/23.
    AmdId { device: 0x73bf, family: AmdFamily::Rdna1, name: "Navi 21", dcn: true },
    AmdId { device: 0x73ef, family: AmdFamily::Rdna1, name: "Navi 23", dcn: true },
    // RDNA3: Navi 31/32/33 (chiplet).
    AmdId { device: 0x744c, family: AmdFamily::Rdna3, name: "Navi 31", dcn: true },
    AmdId { device: 0x7480, family: AmdFamily::Rdna3, name: "Navi 33", dcn: true },
];

pub fn amd_lookup(device: u16) -> Option<&'static AmdId> {
    AMD_IDS.iter().find(|d| d.device == device)
}

/// NVIDIA architecture generation.  Turing and later boot a GSP/PMU; the
/// pre-GSP path (Kepler..Pascal) drives display and GPFIFO directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvFamily {
    /// Kepler GK104..GK208.  Direct display, no GSP.
    Kepler,
    /// Maxwell GM10x/GM20x, direct display, no GSP.
    Maxwell,
    /// Pascal GP10x, direct display, no GSP.
    Pascal,
    /// Volta GV100: GSP-capable but display bring-up can start pre-GSP.
    Volta,
    /// Turing TU10x/TU11x: PMU/GSP bootstrap, display via SOR.
    Turing,
    /// Ampere GA10x.
    Ampere,
    /// Ada AD10x.
    Ada,
    /// Hopper GH100 (compute-oriented, display often absent).
    Hopper,
    /// Blackwell GB10x/GB20x.
    Blackwell,
}

impl NvFamily {
    /// Turing and later require the GSP/PMU bootstrap before display.
    pub fn needs_gsp(self) -> bool {
        matches!(
            self,
            NvFamily::Turing | NvFamily::Ampere | NvFamily::Ada | NvFamily::Hopper | NvFamily::Blackwell
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvId {
    pub device: u16,
    pub family: NvFamily,
    pub name: &'static str,
    /// Number of display heads (CRTCs) this part exposes.
    pub heads: u8,
}

pub const NV_IDS: &[NvId] = &[
    // Kepler
    NvId { device: 0x1180, family: NvFamily::Kepler, name: "GK104", heads: 4 },
    NvId { device: 0x1280, family: NvFamily::Kepler, name: "GK208", heads: 2 },
    // Maxwell
    NvId { device: 0x13c0, family: NvFamily::Maxwell, name: "GM204", heads: 4 },
    NvId { device: 0x1380, family: NvFamily::Maxwell, name: "GM107", heads: 2 },
    // Pascal
    NvId { device: 0x1b80, family: NvFamily::Pascal, name: "GP104", heads: 4 },
    NvId { device: 0x1c82, family: NvFamily::Pascal, name: "GP107", heads: 3 },
    // Volta
    NvId { device: 0x1d80, family: NvFamily::Volta, name: "GV100", heads: 4 },
    // Turing
    NvId { device: 0x1e04, family: NvFamily::Turing, name: "TU102", heads: 4 },
    NvId { device: 0x1f02, family: NvFamily::Turing, name: "TU106", heads: 4 },
    // Ampere
    NvId { device: 0x2204, family: NvFamily::Ampere, name: "GA102", heads: 4 },
    NvId { device: 0x2504, family: NvFamily::Ampere, name: "GA106", heads: 4 },
    // Ada
    NvId { device: 0x2684, family: NvFamily::Ada, name: "AD102", heads: 4 },
    NvId { device: 0x2882, family: NvFamily::Ada, name: "AD107", heads: 2 },
    // Hopper
    NvId { device: 0x2330, family: NvFamily::Hopper, name: "GH100", heads: 0 },
    // Blackwell
    NvId { device: 0x2901, family: NvFamily::Blackwell, name: "GB202", heads: 4 },
    NvId { device: 0x2d01, family: NvFamily::Blackwell, name: "GB206", heads: 3 },
];

pub fn nv_lookup(device: u16) -> Option<&'static NvId> {
    NV_IDS.iter().find(|d| d.device == device)
}

/// One decoded PCI function, as far as a GPU driver cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciFunction {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    /// Six BAR contexts; index 0 is BAR0.  A 64-bit BAR consumes two slots;
    /// the low slot holds the address and the high slot is left at 0 with
    /// `sizes[high] == 0`.
    pub bars: [u64; 6],
    pub sizes: [u32; 6],
    /// True when the function has a capability list (MSI/MSI-X live there).
    pub has_caps: bool,
}

impl PciFunction {
    pub const fn empty() -> Self {
        PciFunction {
            bus: 0,
            dev: 0,
            func: 0,
            vendor: 0,
            device: 0,
            class: 0,
            subclass: 0,
            bars: [0; 6],
            sizes: [0; 6],
            has_caps: false,
        }
    }

    pub fn is_display(&self) -> bool {
        self.class == CLASS_DISPLAY
    }

    /// A driver only maps a memory BAR it can size.  `max` bounds it so a
    /// broken/oversized firmware BAR cannot exhaust the kernel window.
    pub fn memory_bar(&self, index: usize) -> GpuResult<(u64, u64)> {
        let size = *self.sizes.get(index).ok_or(GpuError::BadBar)? as u64;
        let addr = *self.bars.get(index).ok_or(GpuError::BadBar)?;
        if size == 0 || size > MAX_MMIO_BAR || addr == 0 || addr & 0xf != 0 {
            return Err(GpuError::BadBar);
        }
        Ok((addr, size))
    }

    /// Vendor classification for the dispatch in `probe`.
    pub fn vendor_kind(&self) -> Vendor {
        match self.vendor {
            VENDOR_AMD if self.is_display() => Vendor::Amd,
            VENDOR_NVIDIA if self.is_display() => Vendor::Nvidia,
            VENDOR_QEMU_TEST if self.device == QEMU_PCI_TESTDEV => Vendor::Simulator,
            _ => Vendor::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vendor {
    Amd,
    Nvidia,
    Simulator,
    Unknown,
}

/// `class/subclass` probe-ability note.  Both vendors expose their display
/// class function at 0x030000 (VGA) on a primary adapter and 0x030002 (3D) on
/// a secondary function, so the classify step accepts all display subclasses
/// and then requires a matching device id.
pub fn is_display_class(class: u8, subclass: u8) -> bool {
    class == CLASS_DISPLAY
        && matches!(
            subclass,
            CLASS_SUBCLASS_DISPLAY_VGA
                | CLASS_SUBCLASS_DISPLAY_XGA
                | CLASS_SUBCLASS_DISPLAY_3D
                | CLASS_SUBCLASS_DISPLAY_OTHER
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amd_table_covers_every_family() {
        for fam in [
            AmdFamily::Gcn1,
            AmdFamily::Gcn2,
            AmdFamily::Gcn3Plus,
            AmdFamily::Rdna1,
            AmdFamily::Rdna3,
        ] {
            assert!(
                AMD_IDS.iter().any(|d| d.family == fam),
                "missing family {fam:?}"
            );
        }
    }

    #[test]
    fn nv_table_covers_generations() {
        for fam in [
            NvFamily::Kepler,
            NvFamily::Maxwell,
            NvFamily::Pascal,
            NvFamily::Volta,
            NvFamily::Turing,
            NvFamily::Ampere,
            NvFamily::Ada,
            NvFamily::Blackwell,
        ] {
            assert!(NV_IDS.iter().any(|d| d.family == fam), "missing {fam:?}");
        }
    }

    #[test]
    fn lookup_and_gsp_split() {
        assert_eq!(nv_lookup(0x1e04).unwrap().family, NvFamily::Turing);
        assert!(NvFamily::Turing.needs_gsp());
        assert!(!NvFamily::Pascal.needs_gsp());
        assert_eq!(amd_lookup(0x744c).unwrap().family, AmdFamily::Rdna3);
        assert!(amd_lookup(0x1234).is_none());
    }

    #[test]
    fn bar_validation() {
        let mut f = PciFunction::empty();
        f.vendor = VENDOR_NVIDIA;
        f.class = CLASS_DISPLAY;
        assert_eq!(f.vendor_kind(), Vendor::Nvidia);
        assert_eq!(f.memory_bar(0), Err(GpuError::BadBar));
        f.bars[0] = 0xf000_0000;
        f.sizes[0] = 16 * 1024 * 1024;
        assert_eq!(f.memory_bar(0), Ok((0xf000_0000, 16 * 1024 * 1024)));
        f.sizes[0] = 32 * 1024 * 1024;
        assert_eq!(f.memory_bar(0), Err(GpuError::BadBar));
    }
}
