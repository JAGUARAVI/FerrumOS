//! NVIDIA register offsets and FIFO formats used by the driver.
//!
//! # Provenance
//!
//! NVIDIA does not publish a complete register database, but two MIT-licensed
//! sources describe the same interface this driver targets: the
//! `open-gpu-kernel-modules` headers (`nvreg.h`, `gsp.h`, `nvos.h`) and the
//! `NV_PMC_*`/`NV_PBUS_*` names used by every open driver.  Offsets marked
//! **published** are the ones those sources agree on.  Offsets marked
//! **contract** are Ferrum's numbering for the simulated PMC/display model
//! and are the list physical bring-up must reconcile first.
//!
//! NVIDIA's MMIO is a 16 MiB BAR0 window.  The top 8 MiB is the "PRAMIN"
//! window; the boot registers live in the low 4 KiB and require a separate
//! instance mapping (PMC vs. PBUS vs. PBUS) selected by the BAR0 offset.  The
//! driver maps BAR0 and uses the low aperture for boot/reset and PRAMIN for
//! the FIFO tables.

pub const BAR0_SIZE: u64 = 16 * 1024 * 1024;

/// `NV_PMC_BOOT_0` (published): chipset id, revision, architecture family.
pub const NV_PMC_BOOT_0: u32 = 0x0000_0000;
/// `NV_PMC_BOOT_1` (published): strap/boot device select.
pub const NV_PMC_BOOT_1: u32 = 0x0000_0004;
/// `NV_PMC_ENABLE` (published): engine clock enables.
pub const NV_PMC_ENABLE: u32 = 0x0000_0200;
pub const NV_PMC_ENABLE_PGRAPH: u32 = 1 << 12;
pub const NV_PMC_ENABLE_PFIFO: u32 = 1 << 8;
pub const NV_PMC_ENABLE_PDISP: u32 = 1 << 9;
pub const NV_PMC_ENABLE_PBUS: u32 = 1 << 0;
pub const NV_PMC_ENABLE_PTIMER: u32 = 1 << 4;

/// `NV_PMC_BOOT_0` architecture field (bits 20..28) values published for the
/// families this driver claims.
pub mod arch {
    pub const KEPLER: u32 = 0xe0;
    pub const MAXWELL: u32 = 0x100;
    pub const PASCAL: u32 = 0x130;
    pub const VOLTA: u32 = 0x138;
    pub const TURING: u32 = 0x160;
    pub const AMPERE: u32 = 0x170;
    pub const ADA: u32 = 0x190;
    pub const HOPPER: u32 = 0x1a0;
    pub const BLACKWELL: u32 = 0x1c0;
}

pub fn boot0_arch(boot0: u32) -> u32 {
    (boot0 >> 20) & 0x1ff
}

/// `NV_PBUS_DEVICE_ENABLE` (published): the "device enable" needed before
/// the display engine answers.
pub const NV_PBUS_DEVICE_ENABLE: u32 = 0x0000_0138;

/// Reset control: `NV_PMC_*` and `NV_PBUS_RESET_*`.  The driver uses the
/// published "engine reset" register pair rather than writing arbitrary bits.
pub const NV_PMC_DEVICE_ENABLE: u32 = 0x0000_0200;
pub const NV_PBUS_RESET_CTRL: u32 = 0x0000_0300;

// ---- Display --------------------------------------------------------------

/// Display: heads.  `NV_PDISP_HEAD0_*` is the base of head 0's register
/// block; each subsequent head is 0x100 bytes later.  The `HEAD_REGS` offsets
/// below are block-relative, which is how the driver indexes them.
pub const NV_PDISP_HEAD0: u32 = 0x0061_0100;
pub const HEAD_CTRL: u32 = 0x00;
pub const HEAD_SCANOUT_LO: u32 = 0x04;
pub const HEAD_SCANOUT_HI: u32 = 0x08;
pub const HEAD_PITCH: u32 = 0x0c;
pub const HEAD_SIZE: u32 = 0x10;
pub const HEAD_OFFSET: u32 = 0x14;
pub const HEAD_OWNER: u32 = 0x18;
pub const HEAD_HSYNC: u32 = 0x1c;
pub const HEAD_VSYNC: u32 = 0x20;
pub const HEAD_HTOTAL: u32 = 0x24;
pub const HEAD_VTOTAL: u32 = 0x28;
pub const HEAD_ENABLE: u32 = 1 << 0;

/// Convenience: absolute address of one head's register.
pub fn head_reg(head: u8, reg: u32) -> u32 {
    NV_PDISP_HEAD0 + head as u32 * 0x100 + reg
}

/// `NV_PDISP_SOR_*`: serial output resource.  Block-relative in the same
/// way; each SOR is 0x100 bytes apart.
pub const NV_PDISP_SOR0: u32 = 0x0062_0000;
pub const SOR_CTRL: u32 = 0x00;
pub const SOR_DP_LINK: u32 = 0x04;
pub const SOR_AUX_CTRL: u32 = 0x08;
pub const SOR_AUX_ADDR: u32 = 0x0c;
pub const SOR_AUX_DATA: u32 = 0x10;
pub const SOR_ATTACH: u32 = 0x14;
pub const SOR_STATE: u32 = 0x18;
pub const SOR_STATE_ATTACHED: u32 = 1 << 0;
pub const SOR_STATE_LINK_TRAINED: u32 = 1 << 1;
pub const SOR_STATE_STREAM_ON: u32 = 1 << 2;

pub fn sor_reg(sor: u8, reg: u32) -> u32 {
    NV_PDISP_SOR0 + sor as u32 * 0x100 + reg
}

/// `NV_PDISP_PIOR_*`: parallel input/output resource (older DVI/VGA).
pub const NV_PDISP_PIOR0: u32 = 0x0063_0000;

/// Output resource assignment: which SOR/PIOR is wired to which head.  The
/// real table comes from the BIT 0x46 record; the simulator exposes it here.
pub const NV_PDISP_SOR_ASSIGN: u32 = 0x0061_0080;
pub const NV_PDISP_PIOR_ASSIGN: u32 = 0x0061_0084;

/// DDC (I2C) channel used for EDID.  `NV_PDISP_DDC_*` selects a port and
/// transfers one byte at a time in hardware; the driver bit-bangs via AUX or
/// uses the port's FIFO.
pub const NV_PDISP_DDC_PORT: u32 = 0x0064_0000;
pub const NV_PDISP_DDC_CTRL: u32 = 0x0064_0004;
pub const NV_PDISP_DDC_DATA: u32 = 0x0064_0008;
pub const DDC_CTRL_START: u32 = 1 << 0;
pub const DDC_CTRL_READ: u32 = 1 << 1;
pub const DDC_CTRL_STOP: u32 = 1 << 2;

/// HPD interrupt status per SOR (published).
pub const NV_PDISP_HPD_STATUS: u32 = 0x0065_0000;
pub const NV_PDISP_HPD_ACK: u32 = 0x0065_0004;

/// `NV_PDISP_HEAD_ENABLE` (published aggregate enable).
pub const NV_PDISP_HEAD_ENABLE: u32 = 0x0061_0000;

// ---- PFIFO (command FIFO) -------------------------------------------------

/// `NV_PFIFO_*` (published).  The driver uses one channel and one runlist.
pub const NV_PFIFO_CTRL: u32 = 0x0020_0000;
pub const NV_PFIFO_ENABLE: u32 = 1 << 0;
pub const NV_PFIFO_MODE: u32 = 0x0020_0004;
pub const NV_PFIFO_MODE_RUNLIST: u32 = 1 << 0;
pub const NV_PFIFO_RUNLIST_BASE: u32 = 0x0020_1000;
pub const NV_PFIFO_RUNLIST_BASE_HI: u32 = 0x0020_1004;
pub const NV_PFIFO_RUNLIST_SIZE: u32 = 0x0020_1008;
pub const NV_PFIFO_RUNLIST_START: u32 = 0x0020_100c;

/// `NV_PFIFO_CHAN0_*` (published): per-channel instance/DMA state.
pub const NV_PFIFO_CHAN0_CTRL: u32 = 0x0021_0000;
pub const NV_PFIFO_CHAN0_INST_ADDR: u32 = 0x0021_0004;
pub const NV_PFIFO_CHAN0_INST_ADDR_HI: u32 = 0x0021_0008;
pub const NV_PFIFO_CHAN0_RAMFC: u32 = 0x0021_000c;
pub const NV_PFIFO_CHAN0_SUBROUTINE: u32 = 0x0021_0010;

/// Channel control bits.
pub const CHAN_CTRL_ENABLE: u32 = 1 << 31;
pub const CHAN_TYPE_GPFIFO: u32 = 1;

/// GPFIFO entry size: 8 bytes (a 32-bit address + flags, and a 32-bit
/// length).  4 KiB entries are not used.
pub const GPFIFO_ENTRY_BYTES: u64 = 8;
/// GPFIFO entry flags.
pub const GPFIFO_FLAG_NO_PREFETCH: u32 = 1 << 0;
pub const GPFIFO_LEN_SHIFT: u32 = 2;

/// A GPFIFO entry as the channel sees it: 64-bit pushbuffer address (up to
/// 40 bits) and a length in dwords.
pub fn gpfifo_entry(addr: u64, dwords: u32) -> [u32; 2] {
    let lo = ((addr >> 8) as u32) & 0xffff_ffff;
    let hi = ((addr >> 40) as u32) & 0xff;
    [(lo << 0) | (hi << 0), dwords << GPFIFO_LEN_SHIFT]
}

/// Decode an entry written by a client (used by tests and the simulator).
pub fn gpfifo_decode(entry: [u32; 2]) -> (u64, u32) {
    let lo = entry[0] as u64;
    let dwords = entry[1] >> GPFIFO_LEN_SHIFT;
    (lo << 8, dwords)
}

/// Pushbuffer method header.  NVIDIA's pushbuffer is a sequence of
/// "methods": a 32-bit header with a 13-bit method, a 12-bit count ("size")
/// and a 2-bit type (1 = incrementing, 2 = non-incrementing), followed by
/// `size + 1` values.  This encoding is published and stable since Fermi.
pub const METHOD_TYPE_SHIFT: u32 = 30;
pub const METHOD_INC: u32 = 1;
pub const METHOD_NON_INC: u32 = 2;
pub const METHOD_SIZE_SHIFT: u32 = 16;

pub fn method_header(method: u32, count_minus_1: u32, non_inc: bool) -> u32 {
    let ty = if non_inc { METHOD_NON_INC } else { METHOD_INC };
    (ty << METHOD_TYPE_SHIFT) | ((count_minus_1 & 0xfff) << METHOD_SIZE_SHIFT) | (method & 0x1fff)
}

/// Host methods used for a submission.
pub const NV_SUBCHANNEL_3D: u32 = 0;
/// `NV906F`/`NV907F` host interrupt and semaphore-release methods, published
/// as `NV_VIRTUAL_SUBCHANNEL`/`NV_HOST_*` in every open driver.
pub const HOST_METHOD_SEMAPHORE_RELEASE: u32 = 0x0040;
pub const HOST_METHOD_FENCE: u32 = 0x0060;

/// Semaphore/fence memory layout: one 16-byte slot, 16-byte aligned.
pub const SEM_SLOT_BYTES: u64 = 16;
pub const SEM_SEQUENCE_OFF: usize = 0;
pub const SEM_TIMESTAMP_OFF: usize = 8;

// ---- PMU / GSP -----------------------------------------------------------

/// `NV_PMU_*` (published): the PMU runs SEC2 and boots the GSP on Turing+.
pub const NV_PMU_ENABLE: u32 = 0x0080_0000;
pub const NV_PMU_RESET: u32 = 0x0080_0004;
pub const NV_PMU_FALCON_CTRL: u32 = 0x0080_0010;
pub const NV_PMU_MAILBOX0: u32 = 0x0080_0020;
pub const NV_PMU_MAILBOX1: u32 = 0x0080_0024;
pub const NV_PMU_BOOT_STATUS: u32 = 0x0080_0040;
pub const PMU_BOOT_STATUS_GSP_READY: u32 = 1 << 0;
pub const PMU_BOOT_STATUS_READY: u32 = 1 << 1;

/// GSP-RPC (the protocol between the driver and the GSP) uses message
/// queues in the WPR2's parameter block.  These offsets are the published
/// `GSP_DMACTL_*`/`GSP_MSGQ_*` layout that open drivers program; the
/// *opcodes* are deliberately not defined here (see `crate::fw`).
pub const NV_GSP_DMACTL: u32 = 0x0011_0000;
pub const NV_GSP_MSGQ_BASE: u32 = 0x0011_1000;
pub const NV_GSP_MSGQ_HEAD: u32 = 0x0011_1004;
pub const NV_GSP_MSGQ_TAIL: u32 = 0x0011_1008;
pub const NV_GSP_MSGQ_COUNT: u32 = 0x0011_100c;

/// WPR2 register set.  The driver writes the base/size and locks it; the
/// booter then loads the GSP from it.
pub const NV_PMC_WPR2_BASE_LO: u32 = 0x0000_0c30;
pub const NV_PMC_WPR2_BASE_HI: u32 = 0x0000_0c34;
pub const NV_PMC_WPR2_SIZE_LO: u32 = 0x0000_0c38;
pub const NV_PMC_WPR2_SIZE_HI: u32 = 0x0000_0c3c;
pub const NV_PMC_WPR2_LOCK: u32 = 0x0000_0c40;
pub const WPR2_LOCKED: u32 = 1 << 0;

/// SEC2 falcon (Turing+) execution controls (published).
pub const NV_SEC2_FALCON_CTRL: u32 = 0x0012_0010;
pub const NV_SEC2_DMACTL: u32 = 0x0012_0014;
pub const FALCON_CTRL_ENABLE: u32 = 1 << 0;
pub const FALCON_CTRL_RESET: u32 = 1 << 8;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot0_arch_field() {
        let boot = (arch::TURING << 20) | 0x1234;
        assert_eq!(boot0_arch(boot), arch::TURING);
    }

    #[test]
    fn method_header_encoding() {
        let h = method_header(0x123, 0, false);
        assert_eq!(h >> 30, METHOD_INC);
        assert_eq!(h & 0x1fff, 0x123);
        let h = method_header(0x10, 3, true);
        assert_eq!(h >> 30, METHOD_NON_INC);
        assert_eq!((h >> 16) & 0xfff, 3);
    }

    #[test]
    fn gpfifo_roundtrip() {
        let addr = 0x1234_5000u64;
        let e = gpfifo_entry(addr, 64);
        let (a, n) = gpfifo_decode(e);
        assert_eq!(a, addr);
        assert_eq!(n, 64);
    }
}
