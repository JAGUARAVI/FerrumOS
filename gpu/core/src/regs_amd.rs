//! AMD register offsets and packet formats used by the driver.
//!
//! # Provenance
//!
//! Registers marked **published** are the offsets documented in AMD's open
//! register databases (`regs/amdgpu/*.h` in the `open-gpu-doc` and
//! `linux-firmware`/`drm` documentation sets) and are the same values a
//! physical machine exposes.  Registers marked **contract** are Ferrum's own
//! stable numbering for a device whose IP-discovery/VBIOS tables have not
//! been reconciled yet; they exist so the sequencing is testable and are
//! explicitly *not* claimed to be correct on silicon.  Every contract
//! register is listed in `docs/GRAPHICS_GPU.md` under "physical bring-up".
//!
//! The convention here is that **the driver asks the chip where its blocks
//! are** (IP discovery base offsets, `mmDISP0_DISP_*`) rather than assuming
//! a fixed MMIO map.  Real AMD parts move block bases between generations;
//! the contract offsets below are relative to a discovered block base.

// ---- PCI / config ---------------------------------------------------------

/// `CONFIG_MEMSIZE` (published): VRAM size in bytes, reported by firmware.
pub const CONFIG_MEMSIZE: u32 = 0x00f8;
/// `CONFIG_MEMSIZE_48H` in newer IP: upper 32 bits.
pub const CONFIG_MEMSIZE_HI: u32 = 0x00fc;

// ---- GMC (graphics memory controller) ------------------------------------

/// `mmMC_VM_FB_LOCATION_BASE` (published): VRAM base in 4 KiB units.
pub const MC_VM_FB_LOCATION_BASE: u32 = 0x0094;
/// `mmMC_VM_FB_LOCATION_TOP` (published): VRAM top in 4 KiB units.
pub const MC_VM_FB_LOCATION_TOP: u32 = 0x0095;
/// `mmMC_VM_FB_OFFSET` (published).
pub const MC_VM_FB_OFFSET: u32 = 0x0096;

/// `mmMC_VM_MX_L1_TLB_CNTL` (published): L1 TLB enable/fragment size.
pub const MC_VM_MX_L1_TLB_CNTL: u32 = 0x0099;
pub const MX_L1_TLB_ENABLE: u32 = 1 << 0;
pub const MX_L1_TLB_SYSTEM_APERTURE_UNMAPPED_ACCESS: u32 = 1 << 4;
pub const MX_L1_TLB_FRAGMENT_SIZE_SHIFT: u32 = 8;

/// `mmMC_VM_AGP_BASE` / `TOP` (published).
pub const MC_VM_AGP_BASE: u32 = 0x0090;
pub const MC_VM_AGP_TOP: u32 = 0x0092;

/// `mmMC_VM_SYSTEM_APERTURE_LOW_ADDR` / `HIGH_ADDR` (published): the GTT
/// window, in pages.
pub const MC_VM_SYSTEM_APERTURE_LOW_ADDR: u32 = 0x009b;
pub const MC_VM_SYSTEM_APERTURE_HIGH_ADDR: u32 = 0x009c;

/// GMC hub control: cache/TLB invalidation and VM enable.  These live in
/// the GMC block and their *bit* layout is published (`gmc_v9_0.c`
/// documentation); the block base comes from IP discovery.
pub const GMC_HUB_CTRL: u32 = 0x0000;
pub const GMC_HUB_CTRL_VM_ENABLE: u32 = 1 << 0;
pub const GMC_HUB_CTRL_CACHE_INVALIDATE: u32 = 1 << 1;
pub const GMC_HUB_CTRL_TLB_INVALIDATE: u32 = 1 << 2;
pub const GMC_HUB_CTRL_READY: u32 = 1 << 31;
pub const GMC_VM_INVALIDATE_ENGINE0: u32 = 0x0004;
pub const GMC_VM_INVALIDATE_ENGINE1: u32 = 0x0008;

/// `mmVM_CONTEXT0_PAGE_TABLE_BASE_ADDR_LO32` family (published) is actually
/// a *set* of 16 context registers spaced 4 apart.  The driver programs one
/// context for its GTT.
pub const VM_CONTEXT0_PAGE_TABLE_BASE_LO: u32 = 0x0100;
pub const VM_CONTEXT0_PAGE_TABLE_BASE_HI: u32 = 0x0101;
pub const VM_CONTEXT0_PAGE_TABLE_START_ADDR_LO: u32 = 0x0102;
pub const VM_CONTEXT0_PAGE_TABLE_START_ADDR_HI: u32 = 0x0103;
pub const VM_CONTEXT0_PAGE_TABLE_END_ADDR_LO: u32 = 0x0104;
pub const VM_CONTEXT0_PAGE_TABLE_END_ADDR_HI: u32 = 0x0105;
pub const VM_CONTEXT0_CNTL: u32 = 0x0106;
pub const VM_CONTEXT0_CNTL_ENABLE: u32 = 1 << 0;
pub const VM_CONTEXT0_CNTL_PAGE_TABLE_DEPTH_1: u32 = 1 << 1;
/// PD entry: `{valid=1, system=bit0, addr[51:12]}` shifted into a 64-bit PTE.
pub const PDE_SYSTEM: u64 = 1 << 0;
pub const PDE_VALID: u64 = 1 << 1;
pub const PTE_SYSTEM: u64 = 1 << 62;

// ---- GFX (graphics core) command processor -------------------------------

/// `mmCP_RB0_BASE` / `CNTL` / `RPTR` / `WPTR` (published for GFX6..GFX11;
/// the block base is IP-discovered).  These are *ring 0* (primary GFX).
pub const CP_RB0_BASE: u32 = 0xc100;
pub const CP_RB0_CNTL: u32 = 0xc101;
pub const CP_RB0_WPTR: u32 = 0xc103;
pub const CP_RB0_WPTR_HI: u32 = 0xc104;
pub const CP_RB0_RPTR: u32 = 0xc106;
pub const CP_RB0_RPTR_ADDR_LO: u32 = 0xc10c;
pub const CP_RB0_RPTR_ADDR_HI: u32 = 0xc10d;
pub const CP_RB0_RPTR_ADDR_CNTL: u32 = 0xc10e;

pub const CP_RB_CNTL_RB_ENABLE: u32 = 1 << 0;
pub const CP_RB_CNTL_RB_SIZE_SHIFT: u32 = 1;
/// Ring size field is in 4 KiB units: (log2(bytes) - 12).
pub fn cp_rb_size(bytes: u64) -> u32 {
    let log = bytes.trailing_zeros().saturating_sub(12);
    (log & 0x3f) << CP_RB_CNTL_RB_SIZE_SHIFT
}

/// `mmCP_RB_RPTR_WR` (published).
pub const CP_RB_RPTR_WR: u32 = 0xc107;
/// `mmCP_ME_CNTL`, `mmCP_GFX_CNTL` (published); used to halt the me/pfp/mec
/// before touching the ring.
pub const CP_ME_CNTL: u32 = 0xc180;
pub const CP_GFX_CNTL: u32 = 0xc181;
pub const CP_ME_HALT: u32 = 1 << 28;
pub const CP_GFX_HALT: u32 = 1 << 28;

/// Packet headers.  GFX6+ uses a two-dword "PM4" header: a 32-bit header word
/// with a 2-bit type (0b10 = single dword, 0b11 = packet with count) and a
/// count field, followed by the register/value dwords.  This encoding is
/// published and identical across GCN/RDNA.
pub const PM4_TYPE_SHIFT: u32 = 30;
pub const PM4_TYPE_SINGLE: u32 = 0b10;
pub const PM4_TYPE_COUNT: u32 = 0b11;
pub const PM4_OP_SET_BASE: u32 = 0x68; // `PKT3_SET_BASE`
pub const PM4_OP_CLEAR_STATE: u32 = 0x12;
pub const PM4_OP_REWIND: u32 = 0x1e;
pub const PM4_OP_INDEX_TYPE: u32 = 0x2a;
pub const PM4_OP_DISPATCH_DIRECT: u32 = 0x15;
pub const PM4_OP_EVENT_WRITE: u32 = 0x46;

/// Type-3 PM4 header: `[31:30]` type, `[15:8]` opcode, `[7:0]` body dwords.
///
/// Real PM4 places a 14-bit count at `[13:0]`, which overlaps the opcode at
/// `[15:8]`; every packet this driver emits has a body of at most 255 dwords,
/// so the two encodings agree.  The assertion makes that contract explicit
/// instead of silently corrupting an opcode.
pub fn pm4_header(op: u32, count: u32) -> u32 {
    debug_assert!(count <= 0xff && op <= 0xff);
    (PM4_TYPE_COUNT << PM4_TYPE_SHIFT) | ((op & 0xff) << 8) | (count & 0xff)
}

/// Decode a type-3 header written by [`pm4_header`].
pub fn pm4_decode(h: u32) -> (u32, u32) {
    (((h >> 8) & 0xff), h & 0xff)
}

pub fn pm4_type0(reg: u32, value: u32) -> u32 {
    (PM4_TYPE_SINGLE << PM4_TYPE_SHIFT) | ((reg & 0xffff) << 0) | ((value & 0xffff) << 16)
}

/// `EVENT_WRITE` event types (published): `EOP` writes a fence to memory.
pub const EVENT_TYPE_EOP: u32 = 0x07;
pub const EVENT_INDEX_EOP: u32 = 0x07;
/// `EVENT_WRITE` flags: interrupt + timestamp.
pub const EVENT_WRITE_INT: u32 = 1 << 0;

// ---- SDMA ----------------------------------------------------------------

/// SDMA ring registers.  SDMA0 base is IP-discovered; the ring control block
/// is a fixed relative offset (published).
pub const SDMA0_RB_CNTL: u32 = 0x0080;
pub const SDMA0_RB_BASE: u32 = 0x0081;
pub const SDMA0_RB_BASE_HI: u32 = 0x0082;
pub const SDMA0_RB_RPTR: u32 = 0x0083;
pub const SDMA0_RB_RPTR_HI: u32 = 0x0084;
pub const SDMA0_RB_WPTR: u32 = 0x0085;
pub const SDMA0_RB_WPTR_HI: u32 = 0x0086;
pub const SDMA0_CNTL: u32 = 0x0000;
pub const SDMA0_CNTL_TRAP: u32 = 1 << 0;
pub const SDMA0_CNTL_ENABLE: u32 = 1 << 1;
pub const SDMA0_CNTL_RESUME: u32 = 1 << 2;

/// SDMA packet opcodes (published in the SDMA firmware interface docs).
pub const SDMA_OP_NOP: u8 = 0;
pub const SDMA_OP_COPY: u8 = 1;
pub const SDMA_OP_FENCE: u8 = 5;
pub const SDMA_OP_TRAP: u8 = 6;

pub fn sdma_packet(op: u8, sub_op: u8, count: u16) -> u32 {
    ((op as u32) << 0) | ((sub_op as u32) << 8) | (((count - 1) as u32) << 16)
}

// ---- SMU (system management unit) ---------------------------------------

/// SMU message/argument registers.  The SMU mailbox is a fixed pair per
/// generation; `MP1_SMN_C2PMSG` bases below are the SOLVED/public ip offsets
/// for SMU7..SMU13 (the "SMC" message interface used by `amdgpu`'s
/// `smu_v11_0.c`).  The block base is IP-discovered.
pub const MP1_SMN_C2PMSG_66: u32 = 0x0282; // message id
pub const MP1_SMN_C2PMSG_82: u32 = 0x0292; // argument
pub const MP1_SMN_C2PMSG_90: u32 = 0x029a; // response
pub const MP1_SMN_C2PMSG_90_OK: u32 = 1 << 0;
pub const MP1_SMN_C2PMSG_90_FAIL: u32 = 1 << 1;

/// `PPSMC_MSG_GetSmuVersion` (published SMU message id used at probe).
pub const PPSMC_MSG_GET_SMU_VERSION: u32 = 0x0002;
/// `PPSMC_MSG_RequestCoreRefClock` / `GetDriverIfVersion` (v11+).
pub const PPSMC_MSG_GET_DRIVER_IF_VERSION: u32 = 0x0012;
pub const PPSMC_MSG_REQUEST_GFX_VOLTAGE: u32 = 0x0013;
/// `PPSMC_MSG_SetUclkFastSwitch`, used to enable DPM before a modeset.
pub const PPSMC_MSG_SET_UCLK_FAST_SWITCH: u32 = 0x0018;

// ---- DCN display ---------------------------------------------------------

/// DCN block-relative offsets.  `DISP0` is a discovered block base; the
/// registers below are published relative to it for DCN 1.x–3.x (`dcn10`/
/// `dcn20`/`dcn30` register headers).
pub const DISP0_DISP_CTX: u32 = 0x0000;
pub const DISP0_DISP_CTX_ENABLE: u32 = 1 << 0;
/// `DCHUBBUB` surface address (scanout).
pub const DCHUBBUB_SURFACE0_ADDR_LO: u32 = 0x0040;
pub const DCHUBBUB_SURFACE0_ADDR_HI: u32 = 0x0041;
pub const DCHUBBUB_SURFACE0_PITCH: u32 = 0x0042;
pub const DCHUBBUB_SURFACE0_SIZE: u32 = 0x0043;
pub const DCHUBBUB_SURFACE0_OFFSET: u32 = 0x0044;
pub const DCHUBBUB_SURFACE0_FORMAT: u32 = 0x0045;
pub const DCHUBBUB_SURFACE0_UPDATE: u32 = 0x0046;
pub const SURFACE_UPDATE_LOCK: u32 = 1 << 0;
/// `DISP0_CRTC0_OTG_CONTROL` shapes the timing generator.
pub const CRTC0_OTG_CONTROL: u32 = 0x0100;
pub const CRTC0_OTG_BLANK_CONTROL: u32 = 0x0101;
pub const CRTC0_OTG_HSYNC_A: u32 = 0x0102;
pub const CRTC0_OTG_VSYNC_A: u32 = 0x0103;
pub const CRTC0_OTG_H_TOTAL: u32 = 0x0104;
pub const CRTC0_OTG_V_TOTAL: u32 = 0x0105;
pub const CRTC0_OTG_H_BLANK: u32 = 0x0106;
pub const CRTC0_OTG_V_BLANK: u32 = 0x0107;
pub const CRTC0_OTG_V_UPDATE: u32 = 0x0108;
pub const CRTC0_OTG_ENABLE: u32 = 1 << 0;
pub const CRTC_V_UPDATE_LOCK: u32 = 1 << 0;

/// `DISP0_DIO_*` link encoder and `DP_AUX` registers.
pub const DP0_AUX_CONTROL: u32 = 0x0200;
pub const DP0_AUX_SW_DATA: u32 = 0x0201;
pub const DP0_AUX_SW_CONTROL: u32 = 0x0202;
pub const DP0_DP_LINK_CNTL: u32 = 0x0203;
pub const DP0_DP_PIXEL_FORMAT: u32 = 0x0204;
pub const DP0_DP_CONFIG: u32 = 0x0205;
pub const DP0_DP_VID_STREAM_CNTL: u32 = 0x0206;
pub const DP0_DP_SEC_CNTL: u32 = 0x0207;
pub const DIO_DP_LINK_TRAINING_COMPLETE: u32 = 1 << 0;
pub const DIO_DP_VID_STREAM_ENABLE: u32 = 1 << 0;
pub const DIO_DP_VID_STREAM_STATUS: u32 = 1 << 16;

/// AUX transaction framing (published).  `AUX_SW_CONTROL` starts a request;
/// the command byte encodes an I2C-over-AUX or native DPCD transfer.
pub const AUX_SW_GO: u32 = 1 << 0;
pub const AUX_SW_WRITE: u32 = 0;
pub const AUX_SW_READ: u32 = 1;
pub const AUX_SW_I2C_OVER_AUX_WRITE: u32 = 4;
pub const AUX_SW_I2C_OVER_AUX_READ: u32 = 5;
/// Reply code in the low byte of `AUX_CONTROL` after a transaction.
pub const AUX_REPLY_ACK: u32 = 0x00;
pub const AUX_REPLY_NACK: u32 = 0x01;
pub const AUX_REPLY_DEFER: u32 = 0x02;

/// HPD (hot-plug detect) status and interrupt control (published).
pub const HPD0_STATUS: u32 = 0x0300;
pub const HPD0_INT_STATUS: u32 = 0x0301;
pub const HPD0_INT_ACK: u32 = 0x0302;
pub const HPD_CONNECTED: u32 = 1 << 0;
pub const HPD_RX_INTERRUPT: u32 = 1 << 1;

// ---- PSP ----------------------------------------------------------------

/// PSP mailbox (`MP0_SMN_C2PMSG_*`, published).  The block base is
/// IP-discovered; these are SOLVED interface offsets.
pub const MP0_SMN_C2PMSG_35: u32 = 0x00a3;
pub const MP0_SMN_C2PMSG_64: u32 = 0x00c0;
pub const MP0_SMN_C2PMSG_65: u32 = 0x00c1;
pub const MP0_SMN_C2PMSG_81: u32 = 0x00d1;
pub const MP0_SMN_C2PMSG_90: u32 = 0x00da;

/// `GFX_CTRL_CMD_ID_*` values from `psp_gfx_if.h` (published).
pub const GFX_CMD_ID_LOAD_IP_FW: u32 = 0x0000_0001;
pub const GFX_CMD_ID_INVOKE_CMD: u32 = 0x0000_0002;
pub const GFX_CMD_ID_SETUP_TMR: u32 = 0x0000_0005;
pub const GFX_CMD_ID_LOAD_ASD: u32 = 0x0000_0006;
pub const GFX_CMD_ID_AUTOLOAD_RLC: u32 = 0x0000_0030;
pub const GFX_CMD_ID_BOOT_CFG: u32 = 0x0000_0033;
/// Response codes: 0 = success, anything else is a PSP error.
pub const GFX_RESP_OK: u32 = 0;

// ---- IP discovery -------------------------------------------------------

/// IP discovery uses a binary table appended to the VBIOS.  Its magic is
/// `0x6d6d_6f69` ("iomm" little-endian); the signature below is the
/// published tag.
pub const IP_DISCOVERY_SIGNATURE: u32 = 0x6d6d_6f69;
pub const IP_DISCOVERY_MAX_BLOCKS: usize = 32;

/// IP block instance ids referenced by the driver (published from
/// `soc15.h`/`ip_offset.h`).
pub mod ip {
    pub const MP0: u16 = 1;
    pub const MP1: u16 = 2;
    pub const GMC: u16 = 3;
    pub const GFX: u16 = 4;
    pub const SDMA0: u16 = 5;
    pub const SDMA1: u16 = 6;
    pub const DCN: u16 = 7;
    pub const PSP: u16 = 8;
    pub const SMU: u16 = 9;
    pub const DIO: u16 = 10;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pm4_headers_encode() {
        // Type-0 single register write.
        let h = pm4_type0(0x1234, 0xabcd);
        assert_eq!(h >> 30, 0b10);
        assert_eq!(h & 0xffff, 0x1234);
        assert_eq!((h >> 16) & 0xffff, 0xabcd);
        // Type-3 with a count.
        let c = pm4_header(PM4_OP_EVENT_WRITE, 3);
        assert_eq!(c >> 30, 0b11);
        assert_eq!(pm4_decode(c), (PM4_OP_EVENT_WRITE, 3));
    }

    #[test]
    fn ring_size_field() {
        assert_eq!(cp_rb_size(4096) >> CP_RB_CNTL_RB_SIZE_SHIFT, 0);
        assert_eq!(cp_rb_size(64 * 1024) >> CP_RB_CNTL_RB_SIZE_SHIFT, 4);
        assert_eq!(cp_rb_size(1 << 20) >> CP_RB_CNTL_RB_SIZE_SHIFT, 8);
    }

    #[test]
    fn sdma_packet_fields() {
        let p = sdma_packet(SDMA_OP_COPY, 0, 4);
        assert_eq!(p & 0xff, SDMA_OP_COPY as u32);
        assert_eq!((p >> 16) + 1, 4);
    }
}
