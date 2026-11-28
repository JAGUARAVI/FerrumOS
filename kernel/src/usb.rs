//! Native xHCI (USB 3.x) host-controller driver with polled HID support.
//!
//! This is written against the xHCI specification rather than against QEMU:
//! the controller is located over PCI (class 0x0C, subclass 0x03, prog-if
//! 0x30), its 64-bit MMIO BAR is mapped uncached in the kernel PML4 device
//! window, and it is reset, configured, run, and enumerated with the normal
//! command/event-ring protocol.  Interrupts, MSI/MSI-X and the IOAPIC are not
//! used: the PIT tick calls [`poll`] at 1 kHz, which drains the event ring.
//!
//! Supported devices are HID boot keyboards and boot mice, absolute HID
//! pointer reports (QEMU `usb-tablet`), USB 2.0 hubs, and USB mass storage
//! using the Bulk-Only Transport (BOT) with the SCSI transparent command set.
//! USB 3.x root ports are enumerated at SuperSpeed: the xHCI Supported
//! Protocol capabilities identify the USB2/USB3 port ranges, BOS and
//! SuperSpeed endpoint companion descriptors are parsed, and the slot/endpoint
//! contexts carry bMaxBurst and the SuperSpeed exit latency.  HID devices get
//! one interrupt-IN endpoint kept queued with normal TRBs; storage devices get
//! a bulk-IN + bulk-OUT pair, BOT command/status/data stages and one LUN.
//! SuperSpeed hub downstream enumeration, isochronous endpoints, UAS,
//! multiple LUNs, 4 KiB logical sectors and USB-attached SATA bridges remain
//! out of scope; QEMU 8.2 has no USB3 hub model, so an SS hub class descriptor
//! is parsed, logged and rejected rather than claimed as supported.
//!
//! All DMA memory is allocated from the physical page allocator, which the
//! kernel identity-maps, so physical and virtual addresses are equal for
//! these buffers.

use crate::pci::{self, PciDevice};
use crate::pmm;
use crate::sync::IrqSpinLock;
use crate::usb_hid::{self, HidLayout, HidState};
use crate::usb_wifi;
use crate::wifi;
use crate::vmm;
use crate::kprintln;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, AtomicBool, AtomicU32, Ordering};

/// Distinct from e1000's 0xFFFF_C000_0000_0000 so both drivers can be mapped.
const DEVICE_WINDOW: u64 = 0xFFFF_C100_0000_0000;

const MAX_DEVS: usize = 8;
const CMD_TRBS: usize = 64;
const EV_TRBS: usize = 256;
const EP0_TRBS: usize = 16;
const HID_TRBS: usize = 8;
const REPORT_STRIDE: usize = 64;
const CTL_BUF_SIZE: usize = 1024;

// ---- USB mass storage (BOT) --------------------------------------------
const STORAGE_SLOTS: usize = 4;
const STORAGE_TRBS: usize = 16;
/// One BOT data stage is bounded to 64 KiB of bounce buffer.  Larger block
/// requests are split into bounded SCSI READ/WRITE commands.
const STORAGE_DATA_PAGES: usize = 16;
const STORAGE_DATA_SIZE: usize = STORAGE_DATA_PAGES * 4096;
const STORAGE_MAX_SECTORS: u32 = (STORAGE_DATA_SIZE / 512) as u32;
const STORAGE_TIMEOUT_MS: u64 = 5000;

// AR9271 WiFi M0 (see usb_wifi.rs / wifi.rs).
const WIFI_TRBS: usize = 16;
const WIFI_BUF_SIZE: usize = 4096;
const EP_TYPE_INTERRUPT_OUT: u32 = 3;
const EP_TYPE_INTERRUPT_IN: u32 = 7;

const BOT_CBW_SIGNATURE: u32 = 0x4342_5355; // "USBC" on the wire
const BOT_CSW_SIGNATURE: u32 = 0x5342_5355; // "USBS" on the wire

const USB_CLASS_MASS_STORAGE: u8 = 0x08;
const MS_SUBCLASS_SCSI: u8 = 0x06;
const MS_PROTOCOL_BOT: u8 = 0x50;

const SCSI_TEST_UNIT_READY: u8 = 0x00;
const SCSI_REQUEST_SENSE: u8 = 0x03;
const SCSI_INQUIRY: u8 = 0x12;
const SCSI_READ_CAPACITY10: u8 = 0x25;
const SCSI_READ10: u8 = 0x28;
const SCSI_WRITE10: u8 = 0x2a;
const SCSI_SYNC_CACHE10: u8 = 0x35;
const SCSI_READ16: u8 = 0x88;
const SCSI_WRITE16: u8 = 0x8a;
const SCSI_SERVICE_ACTION_IN16: u8 = 0x9e;
const SCSI_READ_CAPACITY16_SA: u8 = 0x10;

// ---- USB hubs ----------------------------------------------------------
const USB_CLASS_HUB: u8 = 0x09;
const DT_HUB: u16 = 0x29;
const HUB_MAX_PORTS: u8 = 15;
const ROOT_POLL_TICKS: u32 = 10; // 1 kHz PIT
const HUB_POLL_TICKS: u32 = 200;

const HUB_PORT_CONNECTION: u16 = 1 << 0;
const HUB_PORT_ENABLE: u16 = 1 << 1;
const HUB_PORT_SUSPEND: u16 = 1 << 2;
const HUB_PORT_OVER_CURRENT: u16 = 1 << 3;
const HUB_PORT_RESET: u16 = 1 << 4;
const HUB_PORT_POWER: u16 = 1 << 8;
const HUB_PORT_LOW_SPEED: u16 = 1 << 9;
const HUB_PORT_HIGH_SPEED: u16 = 1 << 10;
const HUB_C_PORT_CONNECTION: u16 = 1 << 0;
const HUB_C_PORT_ENABLE: u16 = 1 << 1;
const HUB_C_PORT_SUSPEND: u16 = 1 << 2;
const HUB_C_PORT_OVER_CURRENT: u16 = 1 << 3;
const HUB_C_PORT_RESET: u16 = 1 << 4;

const HUB_FEAT_PORT_CONNECTION: u16 = 0;
const HUB_FEAT_PORT_ENABLE: u16 = 1;
const HUB_FEAT_PORT_OVER_CURRENT: u16 = 3;
const HUB_FEAT_PORT_RESET: u16 = 4;
const HUB_FEAT_PORT_POWER: u16 = 8;
const HUB_FEAT_C_PORT_CONNECTION: u16 = 16;
const HUB_FEAT_C_PORT_ENABLE: u16 = 17;
const HUB_FEAT_C_PORT_OVER_CURRENT: u16 = 19;
const HUB_FEAT_C_PORT_RESET: u16 = 20;

const ROOT_PARENT: u8 = 0xFF;

// ---- capability register offsets (from BAR0) ----------------------------
const CAP_HCIVERSION: u32 = 0x02;
const CAP_HCSPARAMS1: u32 = 0x04;
const CAP_HCSPARAMS2: u32 = 0x08;
const CAP_HCCPARAMS1: u32 = 0x10;
const CAP_DBOFF: u32 = 0x14;
const CAP_RTOFF: u32 = 0x18;

// ---- operational register offsets (from BAR0 + CAPLENGTH) ---------------
const OP_USBCMD: u32 = 0x00;
const OP_USBSTS: u32 = 0x04;
const OP_CRCR: u32 = 0x18;
const OP_DCBAAP: u32 = 0x30;
const OP_CONFIG: u32 = 0x38;
const OP_PORTSC: u32 = 0x400;
const PORT_STRIDE: u32 = 0x10;

// ---- runtime / interrupter offsets (from BAR0 + RTOFF) ------------------
const IR_IMAN: u32 = 0x00;
const IR_ERSTSZ: u32 = 0x08;
const IR_ERSTBA: u32 = 0x10;
const IR_ERDP: u32 = 0x18;
/// RTSOFF points at the runtime register space; MFINDEX is at +0x00 and
/// interrupter 0's register set starts at +0x20 (xHCI 5.5.2).
const RT_IR0: u32 = 0x20;

// ---- USBCMD / USBSTS ----------------------------------------------------
const CMD_RUN: u32 = 1 << 0;
const CMD_RESET: u32 = 1 << 1;
const STS_HCH: u32 = 1 << 0;
const STS_EINT: u32 = 1 << 3;
const STS_PCD: u32 = 1 << 4;
const STS_CNR: u32 = 1 << 11;
const STS_HCE: u32 = 1 << 12;

// ---- HCCPARAMS1 ---------------------------------------------------------
const HCC_64BIT_ADDR: u32 = 1 << 0;
const HCC_64BYTE_CONTEXT: u32 = 1 << 2;
const HCC_PPC: u32 = 1 << 3;

// ---- PORTSC -------------------------------------------------------------
const PORT_CCS: u32 = 1 << 0;
const PORT_PED: u32 = 1 << 1;
const PORT_OCA: u32 = 1 << 3;
const PORT_PR: u32 = 1 << 4;
const PORT_PLS_MASK: u32 = 0xf << 5;
const PORT_PP: u32 = 1 << 9;
const PORT_SPEED_SHIFT: u32 = 10;
const PORT_LWS: u32 = 1 << 16;
const PORT_CSC: u32 = 1 << 17;
const PORT_PEC: u32 = 1 << 18;
const PORT_WRC: u32 = 1 << 19;
const PORT_OCC: u32 = 1 << 20;
const PORT_RC: u32 = 1 << 21;
const PORT_PLC: u32 = 1 << 22;
const PORT_CEC: u32 = 1 << 23;
const PORT_CAS: u32 = 1 << 24;
const PORT_WR: u32 = 1 << 31;
/// RW1C bits: writing a one clears them, so never include them accidentally
/// when changing PP/PR.
const PORT_CHANGE_BITS: u32 =
    PORT_CSC | PORT_PEC | PORT_WRC | PORT_OCC | PORT_RC | PORT_PLC | PORT_CEC | PORT_CAS;

// ---- PORTSC Port Link State (PLS) --------------------------------------
const PLS_U0: u8 = 0;
const PLS_U3: u8 = 3;
const PLS_DISABLED: u8 = 4;
const PLS_RX_DETECT: u8 = 5;
const PLS_INACTIVE: u8 = 6;
const PLS_POLLING: u8 = 7;
const PLS_RECOVERY: u8 = 8;
const PLS_HOT_RESET: u8 = 9;
const PLS_COMPLIANCE: u8 = 10;
const PLS_TEST_MODE: u8 = 11;
const PLS_RESUME: u8 = 15;

// ---- TRB types ----------------------------------------------------------
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDR_DEV: u32 = 11;
const TRB_CONFIG_EP: u32 = 12;
const TRB_EVAL_CONTEXT: u32 = 13;
const TRB_RESET_EP: u32 = 14;
const TRB_STOP_EP: u32 = 15;
const TRB_SET_DEQ: u32 = 16;
const TRB_TRANSFER_EVENT: u32 = 32;
const TRB_COMMAND_EVENT: u32 = 33;
const TRB_PORT_EVENT: u32 = 34;

const TRB_CYCLE: u32 = 1 << 0;
const TRB_TC: u32 = 1 << 1;
const TRB_ISP: u32 = 1 << 2;
const TRB_IOC: u32 = 1 << 5;
const TRB_IDT: u32 = 1 << 6;
const TRB_DIR_IN: u32 = 1 << 16;
const TRB_TRT_NONE: u32 = 0 << 16;
const TRB_TRT_IN: u32 = 2 << 16;
const TRB_TRT_OUT: u32 = 3 << 16;

const TRB_BSR: u32 = 1 << 9;

const COMP_SUCCESS: u8 = 1;
const COMP_STALL: u8 = 6;
const COMP_SHORT: u8 = 13;

const ERDP_EHB: u64 = 1 << 3;

// ---- descriptor types ---------------------------------------------------
const DT_DEVICE: u16 = 1;
const DT_CONFIG: u16 = 2;
const DT_INTERFACE: u8 = 4;
const DT_ENDPOINT: u8 = 5;
const DT_BOS: u16 = 0x0f;
const DT_DEVICE_CAPABILITY: u8 = 0x10;
const DT_SS_EP_COMPANION: u8 = 0x30;
const DT_HID: u8 = 0x21;
const DT_HID_REPORT: u16 = 0x22;

// ---- BOS device capability types ---------------------------------------
const DEVCAP_USB2_EXT: u8 = 2;
const DEVCAP_SUPERSPEED: u8 = 3;

// ---- xHCI extended capabilities ----------------------------------------
const XCAP_SUPPORTED_PROTOCOL: u32 = 2;
const MAX_PROTOCOLS: usize = 4;

// ---- USB 3.0 hub class descriptor --------------------------------------
/// The USB 3.0 hub descriptor adds bHubHdrDecLat, wHubDelay and a 16-bit
/// DeviceRemovable field to the 9-byte USB 2.0 layout.
const DT_HUB_SS_LEN: usize = 12;

// ---- HID / USB request helpers -----------------------------------------
const REQ_GET_DESCRIPTOR: u8 = 0x06;
const REQ_SET_CONFIGURATION: u8 = 0x09;
const REQ_SET_IDLE: u8 = 0x0A;
const REQ_SET_PROTOCOL: u8 = 0x0B;
const REQ_CLEAR_FEATURE: u8 = 0x01;
const REQ_GET_MAX_LUN: u8 = 0xFE;
const REQ_BOT_RESET: u8 = 0xFF;

// ---- xHCI endpoint types (Table 6-9) -----------------------------------
const EP_TYPE_BULK_OUT: u32 = 2;
const EP_TYPE_BULK_IN: u32 = 6;

#[derive(Clone, Copy)]
enum UsbError {
    NoMemory,
    Timeout,
    MapFailed,
    RingFull,
    Stall,
    Short,
    BadDescriptor,
    Transfer(u8),
    Command(u8),
    NoDevice,
    StorageFail,
    Protocol,
    Unsupported,
}

impl UsbError {
    fn name(self) -> &'static str {
        match self {
            UsbError::NoMemory => "out of DMA memory",
            UsbError::Timeout => "timeout",
            UsbError::MapFailed => "BAR mapping failed",
            UsbError::RingFull => "TRB ring full",
            UsbError::Stall => "endpoint stalled",
            UsbError::Short => "short descriptor",
            UsbError::BadDescriptor => "malformed descriptor",
            UsbError::Transfer(c) => match c {
                2 => "data buffer error",
                3 => "babble detected",
                4 => "USB transaction error",
                5 => "TRB error",
                7 => "resource error",
                8 => "bandwidth error",
                _ => "transfer error",
            },
            UsbError::Command(c) => match c {
                9 => "no slots available",
                11 => "slot not enabled",
                17 => "parameter error",
                19 => "context state error",
                22 => "incompatible device",
                _ => "command failed",
            },
            UsbError::NoDevice => "no device",
            UsbError::StorageFail => "SCSI command failed",
            UsbError::Protocol => "BOT protocol error",
            UsbError::Unsupported => "unsupported device",
        }
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Trb {
    param: u64,
    status: u32,
    control: u32,
}

#[repr(C, align(64))]
struct AlignedCtlBuf {
    data: [u8; CTL_BUF_SIZE],
}

static mut CTL_BUF: AlignedCtlBuf = AlignedCtlBuf {
    data: [0; CTL_BUF_SIZE],
};

#[repr(C)]
struct ErstEntry {
    base: u64,
    size: u32,
    reserved: u32,
}

fn trb_type(control: u32) -> u32 {
    (control >> 10) & 0x3f
}

fn completion_code(status: u32) -> u8 {
    (status >> 24) as u8
}

/// A TRB ring.  The last `pa + usable * 16` slot is a Link TRB with the
/// Toggle Cycle bit; the producer cycle flips on every wrap.
#[derive(Clone, Copy)]
struct Ring {
    pa: u64,
    usable: usize,
    idx: usize,
    cycle: u32,
}

impl Ring {
    const fn empty() -> Self {
        Ring {
            pa: 0,
            usable: 0,
            idx: 0,
            cycle: 1,
        }
    }

    /// Initialise the ring and write its Link TRB with cycle state 1.
    unsafe fn init(pa: u64, usable: usize) -> Self {
        let mut r = Ring {
            pa,
            usable,
            idx: 0,
            cycle: TRB_CYCLE,
        };
        r.write_link(TRB_CYCLE);
        r
    }

    fn write_link(&self, cycle: u32) {
        let p = (self.pa + self.usable as u64 * 16) as *mut Trb;
        unsafe {
            write_volatile(core::ptr::addr_of_mut!((*p).param), self.pa);
            write_volatile(core::ptr::addr_of_mut!((*p).status), 0);
            write_volatile(
                core::ptr::addr_of_mut!((*p).control),
                (TRB_LINK << 10) | TRB_TC | (cycle & TRB_CYCLE),
            );
        }
    }

    /// Reserve the next usable slot, wrapping through the Link TRB first.
    fn slot(&mut self) -> (usize, u32) {
        if self.idx >= self.usable {
            self.write_link(self.cycle);
            self.idx = 0;
            self.cycle ^= TRB_CYCLE;
        }
        (self.idx, self.cycle)
    }

    fn advance(&mut self) {
        self.idx += 1;
    }

    /// Append a TRB and return its physical address.
    fn push(&mut self, param: u64, status: u32, flags: u32) -> u64 {
        let (idx, cycle) = self.slot();
        let pa = self.pa + idx as u64 * 16;
        unsafe {
            let p = pa as *mut Trb;
            write_volatile(core::ptr::addr_of_mut!((*p).param), param);
            write_volatile(core::ptr::addr_of_mut!((*p).status), status);
            write_volatile(
                core::ptr::addr_of_mut!((*p).control),
                (flags & !TRB_CYCLE) | cycle,
            );
        }
        self.advance();
        fence(Ordering::SeqCst);
        pa
    }
}

/// Write one bulk endpoint context into the shared input context.  For a
/// SuperSpeed endpoint `burst` comes from the endpoint companion's bMaxBurst
/// and `avg_trb` is the average TRB length hint.
unsafe fn ep_ctx_write(
    in_ctx: u64,
    cs: u32,
    dci: u8,
    ty: u32,
    maxp: u16,
    burst: u8,
    ring_pa: u64,
    avg_trb: u32,
    interval: u8,
) {
    let ep = (in_ctx + (dci as u64 + 1) * cs as u64) as *mut u32;
    write_volatile(ep, (interval as u32) << 16);
    write_volatile(
        ep.add(1),
        (ty << 3)
            | (3 << 1)
            | ((burst as u32) << 8)
            | ((maxp as u32) << 16),
    );
    write_volatile(ep.add(2), (ring_pa as u32) | 1);
    write_volatile(ep.add(3), (ring_pa >> 32) as u32);
    write_volatile(ep.add(4), avg_trb.min(0xffff));
}

/// xHCI device context index for an endpoint address (IN endpoints use the
/// odd DCI).
fn endpoint_dci(addr: u8) -> u8 {
    (addr & 0x0f) * 2 + if addr & 0x80 != 0 { 1 } else { 0 }
}

/// Convert a USB endpoint `bInterval` into the xHCI endpoint context interval
/// field.  High-speed interrupt endpoints encode 2^(bInterval-1) microframes;
/// full/low-speed endpoints use the descriptor value directly.
fn hci_interval(binterval: u8, speed: u8) -> u8 {
    let b = binterval.max(1).min(16);
    if speed == 3 {
        (1u8 << (b - 1).min(4)).min(16)
    } else {
        b
    }
}

#[derive(Clone, Copy)]
struct Setup {
    bm: u8,
    request: u8,
    value: u16,
    index: u16,
    len: u16,
}

impl Setup {
    const fn new(bm: u8, request: u8, value: u16, index: u16, len: u16) -> Self {
        Setup {
            bm,
            request,
            value,
            index,
            len,
        }
    }

    fn bytes(self) -> [u8; 8] {
        [
            self.bm,
            self.request,
            (self.value & 0xff) as u8,
            (self.value >> 8) as u8,
            (self.index & 0xff) as u8,
            (self.index >> 8) as u8,
            (self.len & 0xff) as u8,
            (self.len >> 8) as u8,
        ]
    }

    fn immediate(self) -> u64 {
        u64::from_le_bytes(self.bytes())
    }
}

#[derive(Clone, Copy)]
struct UsbDev {
    used: bool,
    slot: u8,
    port: u8,
    parent: u8,
    parent_port: u8,
    route: u32,
    tier: u8,
    speed: u8,
    link_state: u8,
    bcd_usb: u16,
    vid: u16,
    pid: u16,
    class: u8,
    subclass: u8,
    protocol: u8,
    i_class: u8,
    i_subclass: u8,
    i_protocol: u8,
    iface: u8,
    config_value: u8,
    kind: u8,
    ep_addr: u8,
    ep_dci: u8,
    ep_maxp: u16,
    ep_interval: u8,
    ep_ring_pa: u64,
    ep_ring: Ring,
    report_pa: u64,
    layout: HidLayout,
    state: HidState,
    ep0_maxp: u16,
    ep0: Ring,
    dev_ctx_pa: u64,
    is_storage: bool,
    storage_ok: bool,
    is_hub: bool,
    is_wifi: bool,
    wifi_ok: bool,
    hub_ports: u8,
    hub_power_ms: u16,
    hub_mtt: bool,
    hub_tt_think: u8,
    tt_slot: u8,
    tt_port: u8,
    offline: bool,
    // ---- USB 3.x descriptors --------------------------------------------
    bos_valid: bool,
    bos_len: u8,
    bos_caps: u8,
    bos_usb2_attr: u32,
    bos_ss_speeds: u16,
    bos_ss_func: u8,
    bos_u1_lat: u8,
    bos_u2_lat: u16,
    max_exit_latency: u16,
    ss_burst: u8,
    ss_bpi: u16,
    ss_attr: u8,
}

impl UsbDev {
    const fn empty() -> Self {
        UsbDev {
            used: false,
            slot: 0,
            port: 0,
            parent: ROOT_PARENT,
            parent_port: 0,
            route: 0,
            tier: 1,
            speed: 0,
            link_state: PLS_RX_DETECT,
            bcd_usb: 0,
            vid: 0,
            pid: 0,
            class: 0,
            subclass: 0,
            protocol: 0,
            i_class: 0,
            i_subclass: 0,
            i_protocol: 0,
            iface: 0,
            config_value: 0,
            kind: usb_hid::HID_NONE,
            ep_addr: 0,
            ep_dci: 0,
            ep_maxp: 0,
            ep_interval: 0,
            ep_ring_pa: 0,
            ep_ring: Ring::empty(),
            report_pa: 0,
            layout: HidLayout::empty(),
            state: HidState::new(),
            ep0_maxp: 8,
            ep0: Ring::empty(),
            dev_ctx_pa: 0,
            is_storage: false,
            storage_ok: false,
            is_hub: false,
            is_wifi: false,
            wifi_ok: false,
            hub_ports: 0,
            hub_power_ms: 0,
            hub_mtt: false,
            hub_tt_think: 0,
            tt_slot: 0,
            tt_port: 0,
            offline: false,
            bos_valid: false,
            bos_len: 0,
            bos_caps: 0,
            bos_usb2_attr: 0,
            bos_ss_speeds: 0,
            bos_ss_func: 0,
            bos_u1_lat: 0,
            bos_u2_lat: 0,
            max_exit_latency: 0,
            ss_burst: 0,
            ss_bpi: 0,
            ss_attr: 0,
        }
    }
}

/// One USB mass-storage device using Bulk-Only Transport.  The xHCI device
/// slot lives in `Controller.devices[dev]`; the two endpoint rings and the
/// DMA bounce buffers are private to this record.
#[derive(Clone, Copy)]
struct Storage {
    used: bool,
    dev: usize,
    slot: u8,
    iface: u8,
    lun: u8,
    in_addr: u8,
    out_addr: u8,
    in_dci: u8,
    out_dci: u8,
    in_maxp: u16,
    out_maxp: u16,
    in_burst: u8,
    out_burst: u8,
    in_bpi: u16,
    out_bpi: u16,
    in_ring: Ring,
    out_ring: Ring,
    cbw_pa: u64,
    csw_pa: u64,
    data_pa: u64,
    tag: u32,
    sectors: u64,
    sector_size: u32,
    use_lba16: bool,
    inq: [u8; 36],
    last_sense: [u8; 18],
    sense_valid: bool,
    errors: u32,
    block_dev: u8,
    offline: bool,
}

impl Storage {
    const fn empty() -> Self {
        Storage {
            used: false,
            dev: 0,
            slot: 0,
            iface: 0,
            lun: 0,
            in_addr: 0,
            out_addr: 0,
            in_dci: 0,
            out_dci: 0,
            in_maxp: 0,
            out_maxp: 0,
            in_burst: 0,
            out_burst: 0,
            in_bpi: 0,
            out_bpi: 0,
            in_ring: Ring::empty(),
            out_ring: Ring::empty(),
            cbw_pa: 0,
            csw_pa: 0,
            data_pa: 0,
            tag: 0,
            sectors: 0,
            sector_size: 0,
            use_lba16: false,
            inq: [0; 36],
            last_sense: [0; 18],
            sense_valid: false,
            errors: 0,
            block_dev: 0xFF,
            offline: false,
        }
    }

    fn vendor(&self) -> &str {
        trim_fixed(&self.inq[8..16])
    }

    fn product(&self) -> &str {
        trim_fixed(&self.inq[16..32])
    }
}

/// One claimed AR9271 vendor interface.  The HTC/WMI protocol state lives in
/// `usb_wifi`; this record owns the four xHCI endpoint rings and the DMA
/// bounce pages the transport adapter hands to that module.
#[derive(Clone, Copy)]
struct Wifi {
    used: bool,
    dev: usize,
    slot: u8,
    iface: u8,
    config_value: u8,
    bulk_out_dci: u8,
    bulk_in_dci: u8,
    reg_out_dci: u8,
    reg_in_dci: u8,
    bulk_out_maxp: u16,
    bulk_in_maxp: u16,
    reg_out_maxp: u16,
    reg_in_maxp: u16,
    bulk_out_ring: Ring,
    bulk_in_ring: Ring,
    reg_out_ring: Ring,
    reg_in_ring: Ring,
    ctl_pa: u64,
    tx_pa: u64,
    rx_pa: u64,
}

impl Wifi {
    const fn empty() -> Self {
        Wifi {
            used: false,
            dev: 0,
            slot: 0,
            iface: 0,
            config_value: 0,
            bulk_out_dci: 0,
            bulk_in_dci: 0,
            reg_out_dci: 0,
            reg_in_dci: 0,
            bulk_out_maxp: 0,
            bulk_in_maxp: 0,
            reg_out_maxp: 0,
            reg_in_maxp: 0,
            bulk_out_ring: Ring::empty(),
            bulk_in_ring: Ring::empty(),
            reg_out_ring: Ring::empty(),
            reg_in_ring: Ring::empty(),
            ctl_pa: 0,
            tx_pa: 0,
            rx_pa: 0,
        }
    }
}

/// A registered storage snapshot for the block layer.  Kept allocation-free:
/// the block layer copies the three scalars it needs.
#[derive(Clone, Copy)]
pub struct StorageInfo {
    pub sectors: u64,
    pub sector_size: u32,
    pub read_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageError {
    NoDevice,
    OutOfRange,
    Unsupported,
    Io,
    ReadOnly,
}

fn trim_fixed(bytes: &[u8]) -> &str {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b' ' || bytes[end - 1] == 0) {
        end -= 1;
    }
    let mut start = 0usize;
    while start < end && bytes[start] == b' ' {
        start += 1;
    }
    core::str::from_utf8(&bytes[start..end]).unwrap_or("?")
}

/// Build a READ(10)/WRITE(10) or READ(16)/WRITE(16) CDB.  Returns the CDB
/// length (10 or 16).  `sectors` is capped by the caller to the DMA bounce
/// buffer size, so the 16-bit READ(10) length field cannot overflow.
fn build_rw_cdb(cdb: &mut [u8; 16], lba: u64, sectors: u32, write: bool, use16: bool) -> usize {
    cdb.fill(0);
    if use16 {
        cdb[0] = if write { SCSI_WRITE16 } else { SCSI_READ16 };
        cdb[2..10].copy_from_slice(&lba.to_be_bytes());
        cdb[10..14].copy_from_slice(&sectors.to_be_bytes());
        16
    } else {
        cdb[0] = if write { SCSI_WRITE10 } else { SCSI_READ10 };
        cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
        cdb[7..9].copy_from_slice(&(sectors as u16).to_be_bytes());
        10
    }
}

fn sense_key(s: &Storage) -> u8 {
    if s.sense_valid {
        s.last_sense[2] & 0x0f
    } else {
        0
    }
}

fn sense_retryable(s: &Storage) -> bool {
    if !s.sense_valid {
        return false;
    }
    let key = s.last_sense[2] & 0x0f;
    key == 2 || key == 6
}

/// One xHCI Supported Protocol capability (xHCI 7.2.1).  QEMU exposes two:
/// USB 2.0 with the USB2 port range and USB 3.0 with the USB3 range; the
/// arrays are ordered so `port_is_usb3` can classify a PORTSC register without
/// hard-coding QEMU's SS-first layout.
#[derive(Clone, Copy)]
struct ProtocolInfo {
    used: bool,
    major: u8,
    minor: u8,
    port_offset: u8,
    port_count: u8,
    defined: u16,
}

impl ProtocolInfo {
    const fn empty() -> Self {
        ProtocolInfo {
            used: false,
            major: 0,
            minor: 0,
            port_offset: 0,
            port_count: 0,
            defined: 0,
        }
    }
}

struct Controller {
    present: bool,
    mmio: *mut u8,
    op: *mut u8,
    rt: *mut u8,
    db: *mut u32,
    caplen: u8,
    version: u16,
    max_ports: u8,
    max_slots: u8,
    max_slots_en: u8,
    ctx_size: u32,
    hcc: u32,
    protocols: [ProtocolInfo; MAX_PROTOCOLS],
    nprotocols: usize,
    cmd: Ring,
    cmd_done: bool,
    cmd_done_pa: u64,
    cmd_code: u8,
    cmd_slot: u8,
    ev_pa: u64,
    ev_idx: usize,
    ev_cycle: u32,
    erst_pa: u64,
    dcbaa_pa: u64,
    in_ctx_pa: u64,
    scratch_pa: u64,
    scratch_pages: usize,
    ctl_done: bool,
    ctl_slot: u8,
    ctl_pa: u64,
    ctl_pas: [u64; 3],
    ctl_npa: u8,
    ctl_code: u8,
    ctl_residual: u32,
    bulk_done: bool,
    bulk_slot: u8,
    bulk_dci: u8,
    bulk_pa: u64,
    bulk_code: u8,
    bulk_residual: u32,
    root_scan: bool,
    last_root_poll: u32,
    last_hub_poll: u32,
    hotplug_busy: bool,
    devices: [UsbDev; MAX_DEVS],
    ndev: usize,
    stage: &'static str,
}

impl Controller {
    const fn empty() -> Self {
        Controller {
            present: false,
            mmio: core::ptr::null_mut(),
            op: core::ptr::null_mut(),
            rt: core::ptr::null_mut(),
            db: core::ptr::null_mut(),
            caplen: 0,
            version: 0,
            max_ports: 0,
            max_slots: 0,
            max_slots_en: 0,
            ctx_size: 32,
            hcc: 0,
            protocols: [ProtocolInfo::empty(); MAX_PROTOCOLS],
            nprotocols: 0,
            cmd: Ring::empty(),
            cmd_done: false,
            cmd_done_pa: 0,
            cmd_code: 0,
            cmd_slot: 0,
            ev_pa: 0,
            ev_idx: 0,
            ev_cycle: 1,
            erst_pa: 0,
            dcbaa_pa: 0,
            in_ctx_pa: 0,
            scratch_pa: 0,
            scratch_pages: 0,
            ctl_done: false,
            ctl_slot: 0,
            ctl_pa: 0,
            ctl_pas: [0; 3],
            ctl_npa: 0,
            ctl_code: 0,
            ctl_residual: 0,
            bulk_done: false,
            bulk_slot: 0,
            bulk_dci: 0,
            bulk_pa: 0,
            bulk_code: 0,
            bulk_residual: 0,
            root_scan: false,
            last_root_poll: 0,
            last_hub_poll: 0,
            hotplug_busy: false,
            devices: [UsbDev::empty(); MAX_DEVS],
            ndev: 0,
            stage: "probe",
        }
    }
}

static mut CTRL: Controller = Controller::empty();
static PRESENT: AtomicBool = AtomicBool::new(false);
static INIT_STARTED: AtomicBool = AtomicBool::new(false);
static DMA_64BIT: AtomicBool = AtomicBool::new(true);
static DEV_EVENTS: [AtomicU32; MAX_DEVS] = [const { AtomicU32::new(0) }; MAX_DEVS];
static PORT_CHANGES: AtomicU32 = AtomicU32::new(0);
static EVENT_COUNT: AtomicU32 = AtomicU32::new(0);
static ERROR_COUNT: AtomicU32 = AtomicU32::new(0);
static mut STORAGE: [Storage; STORAGE_SLOTS] = [Storage::empty(); STORAGE_SLOTS];
/// Only one AR9271 is driven in M0; the hardware supports more but a single
/// firmware/HTC session is the honest bound.
static mut WIFI: Wifi = Wifi::empty();
/// Serialises BOT command execution and all xHCI ring/event state used by
/// storage.  The lock disables interrupts, so the PIT poller cannot drain a
/// transfer event between a command TRB and its waiter.  HID polling resumes
/// when the lock is released.
static STORAGE_LOCK: IrqSpinLock = IrqSpinLock::new();
static WIFI_LOCK: IrqSpinLock = IrqSpinLock::new();

#[inline]
unsafe fn rd32(base: *mut u8, off: u32) -> u32 {
    read_volatile(base.add(off as usize) as *const u32)
}

#[inline]
unsafe fn wr32(base: *mut u8, off: u32, v: u32) {
    write_volatile(base.add(off as usize) as *mut u32, v)
}

#[inline]
unsafe fn rd64(base: *mut u8, off: u32) -> u64 {
    read_volatile(base.add(off as usize) as *const u64)
}

#[inline]
unsafe fn wr64(base: *mut u8, off: u32, v: u64) {
    write_volatile(base.add(off as usize) as *mut u64, v)
}

fn elapsed_ms(start: u64) -> u64 {
    let hz = crate::pit::tsc_hz();
    if hz == 0 {
        return 0;
    }
    crate::pit::tsc().wrapping_sub(start).wrapping_mul(1000) / hz
}

fn delay_ms(ms: u64) {
    if ms == 0 {
        return;
    }
    if crate::pit::tsc_hz() != 0 {
        let start = crate::pit::tsc();
        while elapsed_ms(start) < ms {
            core::hint::spin_loop();
        }
    } else {
        let start = crate::pit::ticks();
        while crate::pit::ticks().wrapping_sub(start) < ms {
            core::hint::spin_loop();
        }
    }
}

fn wait_until<F: FnMut() -> bool>(mut cond: F, timeout_ms: u64) -> bool {
    let start = crate::pit::tsc();
    let mut spins = 0u64;
    loop {
        if cond() {
            return true;
        }
        if crate::pit::tsc_hz() != 0 && elapsed_ms(start) > timeout_ms {
            return false;
        }
        spins = spins.wrapping_add(1);
        if spins > 200_000_000 {
            return false;
        }
        core::hint::spin_loop();
    }
}

fn dma64() -> bool {
    DMA_64BIT.load(Ordering::Relaxed)
}

fn alloc_dma_page() -> Result<u64, UsbError> {
    let mut i = 0;
    while i < 32 {
        let pa = pmm::alloc_zeroed_page().ok_or(UsbError::NoMemory)?;
        if dma64() || pa < 0x1_0000_0000 {
            return Ok(pa);
        }
        // The controller cannot address above 4 GiB.  Leave the high page
        // allocated and let the PMM hint move on; this is a boot-time path.
        i += 1;
    }
    Err(UsbError::NoMemory)
}

fn alloc_dma_pages(n: usize) -> Result<u64, UsbError> {
    let mut i = 0;
    while i < 32 {
        let pa = pmm::alloc_contig(n.max(1)).ok_or(UsbError::NoMemory)?;
        if dma64() || pa + (n as u64) * 4096 <= 0x1_0000_0000 {
            return Ok(pa);
        }
        i += 1;
    }
    Err(UsbError::NoMemory)
}

unsafe fn zero_page(pa: u64) {
    core::ptr::write_bytes(pa as *mut u8, 0, 4096);
}

fn speed_name(speed: u8) -> &'static str {
    match speed {
        1 => "full-speed",
        2 => "low-speed",
        3 => "high-speed",
        4 => "super-speed",
        5 => "super-speed+",
        _ => "unknown-speed",
    }
}

/// Decode an xHCI PORTSC Port Link State (PLS) field.
fn pls_name(pls: u8) -> &'static str {
    match pls {
        PLS_U0 => "U0",
        1 => "U1",
        2 => "U2",
        PLS_U3 => "U3",
        PLS_DISABLED => "Disabled",
        PLS_RX_DETECT => "RxDetect",
        PLS_INACTIVE => "Inactive",
        PLS_POLLING => "Polling",
        PLS_RECOVERY => "Recovery",
        PLS_HOT_RESET => "HotReset",
        PLS_COMPLIANCE => "Compliance",
        PLS_TEST_MODE => "TestMode",
        PLS_RESUME => "Resume",
        _ => "unknown",
    }
}

fn speed_is_superspeed(speed: u8) -> bool {
    speed >= 4
}

fn hid_name(kind: u8) -> &'static str {
    match kind {
        usb_hid::HID_KEYBOARD => "HID keyboard",
        usb_hid::HID_MOUSE => "HID mouse",
        usb_hid::HID_TABLET => "HID tablet",
        _ => "not HID",
    }
}

impl Controller {
    #[inline]
    fn r32(&self, off: u32) -> u32 {
        unsafe { rd32(self.mmio, off) }
    }

    #[inline]
    fn w32(&self, off: u32, v: u32) {
        unsafe { wr32(self.mmio, off, v) }
    }

    #[inline]
    fn opr32(&self, off: u32) -> u32 {
        unsafe { rd32(self.op, off) }
    }

    #[inline]
    fn opw32(&self, off: u32, v: u32) {
        unsafe { wr32(self.op, off, v) }
    }

    #[inline]
    fn rtr32(&self, off: u32) -> u32 {
        unsafe { rd32(self.rt, off) }
    }

    #[inline]
    fn rtw32(&self, off: u32, v: u32) {
        unsafe { wr32(self.rt, off, v) }
    }

    #[inline]
    fn opw64(&self, off: u32, v: u64) {
        unsafe { wr64(self.op, off, v) }
    }

    #[inline]
    fn rtw64(&self, off: u32, v: u64) {
        unsafe { wr64(self.rt, off, v) }
    }

    fn port_read(&self, port: u8) -> u32 {
        self.opr32(OP_PORTSC + PORT_STRIDE * (port as u32 - 1))
    }

    fn port_write(&self, port: u8, value: u32) {
        self.opw32(OP_PORTSC + PORT_STRIDE * (port as u32 - 1), value);
    }

    fn port_link_state(&self, port: u8) -> u8 {
        ((self.port_read(port) >> 5) & 0xf) as u8
    }

    /// True when the xHCI Supported Protocol capability classifies `port` as a
    /// USB 3.x port.  QEMU's qemu-xhci puts the USB3 ports first (1..4) and
    /// the USB2 ports after them (5..8); real controllers vary, so this is
    /// derived from the capability list rather than from the port number.
    fn port_is_usb3(&self, port: u8) -> bool {
        for p in &self.protocols[..self.nprotocols.min(MAX_PROTOCOLS)] {
            if !p.used || p.major < 3 {
                continue;
            }
            let start = p.port_offset as u16;
            let end = start + p.port_count as u16;
            if (port as u16) >= start && (port as u16) < end {
                return true;
            }
        }
        false
    }

    fn doorbell(&self, slot: u8, target: u8) {
        unsafe {
            write_volatile(self.db.add(slot as usize), target as u32);
        }
    }

    /// Take ownership from the firmware's legacy USB SMI handler, if one is
    /// advertised.  Without this, real firmware may keep generating SMIs and
    /// steal the controller after the OS starts using it.
    fn legacy_handoff(&self) {
        let xecp = ((self.hcc >> 16) & 0xffff) as u32;
        if xecp == 0 {
            return;
        }
        let mut off = xecp;
        let mut guard = 0;
        while guard < 64 && off != 0 {
            let cap = self.r32(off.saturating_mul(4));
            let id = cap & 0xff;
            let next = (cap >> 8) & 0xff;
            if id == 1 {
                let base = off.saturating_mul(4);
                let ctl = self.r32(base);
                if ctl & (1 << 16) != 0 {
                    self.w32(base, ctl | (1 << 24));
                    if wait_until(|| self.r32(base) & (1 << 16) == 0, 1000) {
                        kprintln!("  xhci: legacy BIOS handoff complete");
                    } else {
                        // Some firmware never clears BIOS_OWNED.  Claim the
                        // controller anyway, as Linux does for buggy BIOSes.
                        self.w32(base, (ctl | (1 << 24)) & !(1 << 16));
                        kprintln!("  xhci: legacy BIOS handoff timed out");
                    }
                }
                // Clear (turn off) enabled SMI sources, then write one to the
                // RW1C SMI event bits to acknowledge them.
                let sts = self.r32(base + 4);
                let enables = ((0x7u32 << 1) | (0xffu32 << 5) | (0x7u32 << 17))
                    & sts;
                self.w32(base + 4, enables | (0x7u32 << 29));
                return;
            }
            guard += 1;
            if next == 0 {
                break;
            }
            off = off.wrapping_add(next);
        }
    }

    fn reset(&mut self) -> Result<(), UsbError> {
        // The controller may still be busy from firmware; wait for CNR first.
        if !wait_until(|| self.opr32(OP_USBSTS) & STS_CNR == 0, 5000) {
            kprintln!("  xhci: controller not ready before reset (CNR set)");
        }
        // Halt the controller first if firmware left it running.
        let cmd = self.opr32(OP_USBCMD);
        if cmd & CMD_RUN != 0 {
            self.opw32(OP_USBCMD, cmd & !CMD_RUN);
            if !wait_until(|| self.opr32(OP_USBSTS) & STS_HCH != 0, 100) {
                return Err(UsbError::Timeout);
            }
        }
        self.opw32(OP_USBCMD, CMD_RESET);
        let done = wait_until(
            || {
                let cmd = self.opr32(OP_USBCMD);
                let sts = self.opr32(OP_USBSTS);
                cmd & CMD_RESET == 0 && sts & STS_CNR == 0
            },
            2000,
        );
        if !done {
            return Err(UsbError::Timeout);
        }
        // After a reset the controller must report Halted before software
        // programs the rings (xHCI 4.2).
        let _ = wait_until(|| self.opr32(OP_USBSTS) & STS_HCH != 0, 100);
        // Acknowledge any firmware leftovers.
        self.opw32(OP_USBSTS, STS_EINT | STS_PCD | STS_HCE);
        Ok(())
    }

    fn event_init(&mut self) -> Result<(), UsbError> {
        let ev = alloc_dma_page()?;
        let erst = alloc_dma_page()?;
        unsafe {
            zero_page(ev);
            zero_page(erst);
        }
        let e = erst as *mut ErstEntry;
        unsafe {
            write_volatile(core::ptr::addr_of_mut!((*e).base), ev);
            write_volatile(core::ptr::addr_of_mut!((*e).size), EV_TRBS as u32);
            write_volatile(core::ptr::addr_of_mut!((*e).reserved), 0);
        }
        self.ev_pa = ev;
        self.ev_idx = 0;
        self.ev_cycle = TRB_CYCLE;
        self.erst_pa = erst;
        self.rtw32(RT_IR0 + IR_ERSTSZ, 1);
        self.rtw64(RT_IR0 + IR_ERSTBA, erst);
        // EHB is write-one-to-clear; writing it acknowledges a stale event.
        self.rtw64(RT_IR0 + IR_ERDP, ev | ERDP_EHB);
        self.rtw32(RT_IR0 + IR_IMAN, 0); // no interrupt generation, we poll
        Ok(())
    }

    fn next_event(&mut self) -> Option<Trb> {
        let p = (self.ev_pa as *const Trb).wrapping_add(self.ev_idx);
        let control = unsafe { read_volatile(core::ptr::addr_of!((*p).control)) };
        if control & TRB_CYCLE != self.ev_cycle {
            return None;
        }
        let param = unsafe { read_volatile(core::ptr::addr_of!((*p).param)) };
        let status = unsafe { read_volatile(core::ptr::addr_of!((*p).status)) };
        self.ev_idx += 1;
        if self.ev_idx >= EV_TRBS {
            self.ev_idx = 0;
            self.ev_cycle ^= TRB_CYCLE;
        }
        let deq = self.ev_pa + self.ev_idx as u64 * 16;
        self.rtw64(RT_IR0 + IR_ERDP, deq | ERDP_EHB);
        Some(Trb {
            param,
            status,
            control,
        })
    }

    fn drain_events(&mut self) {
        let mut n = 0;
        while let Some(ev) = self.next_event() {
            self.process_event(ev);
            n += 1;
            EVENT_COUNT.fetch_add(1, Ordering::Relaxed);
            if n >= 128 {
                break;
            }
        }
    }

    fn process_event(&mut self, ev: Trb) {
        match trb_type(ev.control) {
            TRB_TRANSFER_EVENT => {
                let slot = ((ev.control >> 24) & 0xff) as u8;
                let ep = ((ev.control >> 16) & 0x1f) as u8;
                let code = completion_code(ev.status);
                let residual = ev.status & 0x00ff_ffff;
                if ep == 1 {
                    self.ctl_done = true;
                    self.ctl_slot = slot;
                    self.ctl_pa = ev.param;
                    self.ctl_code = code;
                    self.ctl_residual = residual;
                } else if self.is_wifi_slot(slot) {
                    // WiFi boot holds WIFI_LOCK (interrupts disabled), so at
                    // most one WiFi transfer is outstanding.  Record the
                    // completion exactly like a BOT bulk wait.
                    self.bulk_done = true;
                    self.bulk_slot = slot;
                    self.bulk_dci = ep;
                    self.bulk_pa = ev.param;
                    self.bulk_code = code;
                    self.bulk_residual = residual;
                } else if self.is_storage_slot(slot) {
                    // BOT waits are serialised by STORAGE_LOCK, so recording
                    // the completion here is race-free: the PIT poller cannot
                    // run while a storage command holds the lock.
                    self.bulk_done = true;
                    self.bulk_slot = slot;
                    self.bulk_dci = ep;
                    self.bulk_pa = ev.param;
                    self.bulk_code = code;
                    self.bulk_residual = residual;
                } else {
                    self.hid_transfer(slot, ep, code, residual, ev.param);
                }
            }
            TRB_COMMAND_EVENT => {
                self.cmd_done = true;
                self.cmd_done_pa = ev.param;
                self.cmd_code = completion_code(ev.status);
                self.cmd_slot = ((ev.control >> 24) & 0xff) as u8;
            }
            TRB_PORT_EVENT => {
                PORT_CHANGES.fetch_add(1, Ordering::Relaxed);
                // The PIT poller is the only context allowed to enumerate;
                // storage commands also drain events, so just request a root
                // port scan here and leave PORTSC change bits for poll().
                self.root_scan = true;
            }
            _ => {}
        }
    }

    fn is_storage_slot(&self, slot: u8) -> bool {
        for i in 0..MAX_DEVS {
            let d = &self.devices[i];
            if d.used && d.slot == slot && d.is_storage {
                return true;
            }
        }
        false
    }

    fn is_wifi_slot(&self, slot: u8) -> bool {
        for i in 0..MAX_DEVS {
            let d = &self.devices[i];
            if d.used && d.slot == slot && d.is_wifi {
                return true;
            }
        }
        false
    }

    fn hid_transfer(&mut self, slot: u8, ep: u8, code: u8, residual: u32, trb_pa: u64) {
        let mut found = None;
        for i in 0..MAX_DEVS {
            let d = &self.devices[i];
            if d.used && d.slot == slot && d.ep_dci == ep {
                found = Some(i);
                break;
            }
        }
        let Some(i) = found else {
            return;
        };
        if code != COMP_SUCCESS && code != COMP_SHORT {
            ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
            // A transaction/missed-service error leaves the pipe usable;
            // re-arm it.  A STALL halts the endpoint and needs a Reset
            // Endpoint command, which HID boot devices do not require.
            if code != COMP_STALL {
                self.hid_queue(i);
            }
            return;
        }
        let d = &self.devices[i];
        if trb_pa < d.ep_ring_pa {
            ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let idx = ((trb_pa - d.ep_ring_pa) / 16) as usize;
        if idx >= HID_TRBS {
            ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let maxp = d.ep_maxp.min(REPORT_STRIDE as u16) as usize;
        let actual = maxp.saturating_sub(residual as usize).min(maxp);
        let mut report = [0u8; REPORT_STRIDE];
        unsafe {
            core::ptr::copy_nonoverlapping(
                (d.report_pa + idx as u64 * REPORT_STRIDE as u64) as *const u8,
                report.as_mut_ptr(),
                actual,
            );
        }
        let kind = d.kind;
        let layout = d.layout;
        match kind {
            usb_hid::HID_KEYBOARD => {
                usb_hid::keyboard_report(
                    &mut self.devices[i].state,
                    &report[..actual],
                    crate::evdev::DEV_USB_KEYBOARD,
                );
            }
            usb_hid::HID_MOUSE => {
                if layout.valid {
                    usb_hid::generic_report(
                        &layout,
                        &report[..actual],
                        &mut self.devices[i].state,
                        crate::evdev::DEV_USB_POINTER,
                    );
                } else {
                    usb_hid::boot_mouse_report(
                        &mut self.devices[i].state,
                        &report[..actual],
                        crate::evdev::DEV_USB_POINTER,
                    );
                }
            }
            usb_hid::HID_TABLET => {
                usb_hid::generic_report(
                    &layout,
                    &report[..actual],
                    &mut self.devices[i].state,
                    crate::evdev::DEV_USB_TABLET,
                );
            }
            _ => {}
        }
        if actual > 0 {
            DEV_EVENTS[i].fetch_add(1, Ordering::Relaxed);
        }
        // Re-arm this slot immediately.  The HC consumed the oldest TRB and
        // the producer index is now at that slot.
        self.hid_queue(i);
    }

    fn hid_queue(&mut self, i: usize) {
        let mut ring = self.devices[i].ep_ring;
        let (idx, cycle) = ring.slot();
        let buf = self.devices[i].report_pa + idx as u64 * REPORT_STRIDE as u64;
        let trb = (ring.pa + idx as u64 * 16) as *mut Trb;
        unsafe {
            write_volatile(core::ptr::addr_of_mut!((*trb).param), buf);
            write_volatile(
                core::ptr::addr_of_mut!((*trb).status),
                self.devices[i].ep_maxp.min(REPORT_STRIDE as u16) as u32,
            );
            write_volatile(
                core::ptr::addr_of_mut!((*trb).control),
                (TRB_NORMAL << 10) | TRB_IOC | TRB_ISP | cycle,
            );
        }
        ring.advance();
        self.devices[i].ep_ring = ring;
        fence(Ordering::SeqCst);
        self.doorbell(self.devices[i].slot, self.devices[i].ep_dci);
    }

    fn command(
        &mut self,
        kind: u32,
        slot: u8,
        param: u64,
        extra: u32,
    ) -> Result<Trb, UsbError> {
        let control = (kind << 10) | ((slot as u32) << 24) | extra;
        let pa = self.cmd.push(param, 0, control);
        self.cmd_done = false;
        fence(Ordering::SeqCst);
        self.doorbell(0, 0);
        let start = crate::pit::tsc();
        loop {
            self.drain_events();
            if self.cmd_done && self.cmd_done_pa == pa {
                let code = self.cmd_code;
                if code == COMP_SUCCESS {
                    return Ok(Trb {
                        param,
                        status: 0,
                        control: (self.cmd_slot as u32) << 24,
                    });
                }
                return Err(UsbError::Command(code));
            }
            if crate::pit::tsc_hz() != 0 && elapsed_ms(start) > 2000 {
                return Err(UsbError::Timeout);
            }
        }
    }

    unsafe fn ctl_buf(&self) -> *mut u8 {
        core::ptr::addr_of_mut!(CTL_BUF.data) as *mut u8
    }

    fn control_in(&mut self, di: usize, setup: Setup) -> Result<usize, UsbError> {
        let len = setup.len as usize;
        if len > CTL_BUF_SIZE {
            return Err(UsbError::BadDescriptor);
        }
        unsafe {
            core::ptr::write_bytes(self.ctl_buf(), 0, len);
        }
        self.control_transfer(di, setup)
    }

    fn control_out(&mut self, di: usize, setup: Setup) -> Result<usize, UsbError> {
        self.control_transfer(di, setup)
    }

    /// Control transfer with an external, page-aligned DMA data buffer.  The
    /// AR9271 firmware download sends 4096-byte vendor requests, larger than
    /// the shared 1024-byte descriptor buffer used by `control_in*`.
    fn control_out_buf(
        &mut self,
        di: usize,
        setup: Setup,
        buf_pa: u64,
    ) -> Result<usize, UsbError> {
        if setup.len as usize > 4096 || buf_pa == 0 {
            return Err(UsbError::BadDescriptor);
        }
        self.control_transfer_buf(di, setup, buf_pa)
    }

    fn control_transfer(&mut self, di: usize, setup: Setup) -> Result<usize, UsbError> {
        let buf = unsafe { self.ctl_buf() as u64 };
        self.control_transfer_buf(di, setup, buf)
    }

    fn control_transfer_buf(
        &mut self,
        di: usize,
        setup: Setup,
        buf_pa: u64,
    ) -> Result<usize, UsbError> {
        let slot = self.devices[di].slot;
        let mut ring = self.devices[di].ep0;
        let len = setup.len as usize;
        let dir_in = setup.bm & 0x80 != 0;
        let trt = if len == 0 {
            TRB_TRT_NONE
        } else if dir_in {
            TRB_TRT_IN
        } else {
            TRB_TRT_OUT
        };
        let setup_pa = ring.push(setup.immediate(), 8, (TRB_SETUP << 10) | TRB_IDT | trt);
        let mut pas = [0u64; 3];
        let mut npa = 0usize;
        pas[npa] = setup_pa;
        npa += 1;
        if len != 0 {
            let flags = (TRB_DATA << 10) | if dir_in { TRB_DIR_IN } else { 0 };
            pas[npa] = ring.push(buf_pa, len as u32, flags);
            npa += 1;
        }
        // Status stage: OUT for an IN data stage, IN for OUT/no data.
        let status_dir = if len == 0 || !dir_in { TRB_DIR_IN } else { 0 };
        let status_pa = ring.push(0, 0, (TRB_STATUS << 10) | TRB_IOC | status_dir);
        pas[npa] = status_pa;
        npa += 1;
        self.devices[di].ep0 = ring;
        self.ctl_done = false;
        self.ctl_pa = 0;
        self.ctl_pas = pas;
        self.ctl_npa = npa as u8;
        fence(Ordering::SeqCst);
        self.doorbell(slot, 1);
        let start = crate::pit::tsc();
        loop {
            self.drain_events();
            let mut matched = false;
            if self.ctl_done && self.ctl_slot == slot {
                for i in 0..self.ctl_npa.min(3) as usize {
                    if self.ctl_pas[i] == self.ctl_pa {
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                let code = self.ctl_code;
                if code == COMP_SUCCESS || code == COMP_SHORT {
                    let actual = len.saturating_sub(self.ctl_residual as usize);
                    return Ok(actual.min(len));
                }
                if code == COMP_STALL {
                    return Err(UsbError::Stall);
                }
                return Err(UsbError::Transfer(code));
            }
            if crate::pit::tsc_hz() != 0 && elapsed_ms(start) > 2000 {
                return Err(UsbError::Timeout);
            }
        }
    }

    /// Reset EP0 and move its dequeue to the producer's next slot after a
    /// timed-out control transfer.  Without this, queued SETUP/DATA/STATUS
    /// TRBs from the abandoned attempt could satisfy the next request with a
    /// stale Transfer Event, which is why every control wait also matches the
    /// TRB addresses of the current SETUP/DATA/STATUS transfer.
    fn recover_ep0(&mut self, di: usize) {
        let slot = self.devices[di].slot;
        let ring = self.devices[di].ep0;
        let _ = self.reset_ring_ep(slot, 1, &ring);
        self.devices[di].ep0 = ring;
        self.ctl_done = false;
        self.ctl_pa = 0;
        self.ctl_npa = 0;
    }

    /// GET_DESCRIPTOR reads are retried three times on timeout/transaction
    /// errors (never on STALL).  The retry is preceded by an EP0 endpoint
    /// reset so a stale completion cannot be mistaken for the new transfer.
    fn control_in_retry(&mut self, di: usize, setup: Setup) -> Result<usize, UsbError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.control_in(di, setup) {
                Ok(n) => return Ok(n),
                Err(UsbError::Stall) => return Err(UsbError::Stall),
                Err(UsbError::BadDescriptor) => return Err(UsbError::BadDescriptor),
                Err(e) => {
                    if attempt >= 3 {
                        return Err(e);
                    }
                    kprintln!(
                        "  usb: descriptor retry {}/3 on slot {} after {}",
                        attempt,
                        self.devices[di].slot,
                        e.name()
                    );
                    self.recover_ep0(di);
                    delay_ms(10);
                }
            }
        }
    }

    /// Queue one Normal TRB on a bulk endpoint and wait for its Transfer
    /// Event.  The ring producer state is advanced even on timeout; recovery
    /// moves the HC dequeue past the abandoned TRB.
    fn bulk_xfer(
        &mut self,
        slot: u8,
        dci: u8,
        ring: &mut Ring,
        buf_pa: u64,
        len: u32,
        timeout_ms: u64,
    ) -> Result<(u8, u32, u64), UsbError> {
        if len == 0 || len > 0x1ffff {
            return Err(UsbError::Protocol);
        }
        let pa = ring.push(buf_pa, len, (TRB_NORMAL << 10) | TRB_IOC | TRB_ISP);
        self.bulk_done = false;
        self.bulk_slot = slot;
        self.bulk_dci = dci;
        self.bulk_pa = pa;
        fence(Ordering::SeqCst);
        self.doorbell(slot, dci);
        let start = crate::pit::tsc();
        let mut spins = 0u64;
        loop {
            self.drain_events();
            if self.bulk_done
                && self.bulk_slot == slot
                && self.bulk_dci == dci
                && self.bulk_pa == pa
            {
                return Ok((self.bulk_code, self.bulk_residual, pa));
            }
            if crate::pit::tsc_hz() != 0 && elapsed_ms(start) > timeout_ms {
                return Err(UsbError::Timeout);
            }
            spins = spins.wrapping_add(1);
            if spins > 200_000_000 {
                return Err(UsbError::Timeout);
            }
            core::hint::spin_loop();
        }
    }

    /// Address of the next TRB the producer would submit, with the cycle bit
    /// (DCS) to program into Set TR Dequeue Pointer.
    fn next_dequeue(ring: &Ring) -> (u64, u32) {
        if ring.idx >= ring.usable {
            (ring.pa, ring.cycle ^ TRB_CYCLE)
        } else {
            (ring.pa + ring.idx as u64 * 16, ring.cycle)
        }
    }

    /// Recover a bulk endpoint after a STALL or timeout: Stop (best effort),
    /// Reset Endpoint, then Set TR Dequeue Pointer to the next unsubmitted
    /// TRB and ring the doorbell.  A Stop on an already-halted endpoint and a
    /// Reset on a stopped endpoint legitimately return context-state errors.
    fn reset_ring_ep(&mut self, slot: u8, dci: u8, ring: &Ring) -> bool {
        let extra = (dci as u32) << 16;
        let _ = self.command(TRB_STOP_EP, slot, 0, extra);
        self.drain_events();
        let _ = self.command(TRB_RESET_EP, slot, 0, extra);
        let (pa, cycle) = Self::next_dequeue(ring);
        let ok = self
            .command(TRB_SET_DEQ, slot, pa | (cycle as u64 & TRB_CYCLE as u64), extra)
            .is_ok();
        if !ok {
            ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        self.bulk_done = false;
        self.doorbell(slot, dci);
        ok
    }

    /// BOT reset recovery: class-specific Bulk-Only Mass Storage Reset, then
    /// ClearFeature(ENDPOINT_HALT) on both pipes, then the xHCI endpoint
    /// reset/dequeue sequence.  Control errors are deliberately ignored: the
    /// class reset is the recovery action, and a device that STALLs it still
    /// needs the host-side endpoint reset.
    fn bot_recover(&mut self, s: &mut Storage) -> bool {
        let _ = self.control_out(
            s.dev,
            Setup::new(0x21, REQ_BOT_RESET, 0, s.iface as u16, 0),
        );
        let _ = self.control_out(
            s.dev,
            Setup::new(0x02, REQ_CLEAR_FEATURE, 0, s.in_addr as u16, 0),
        );
        let _ = self.control_out(
            s.dev,
            Setup::new(0x02, REQ_CLEAR_FEATURE, 0, s.out_addr as u16, 0),
        );
        let in_ok = self.reset_ring_ep(s.slot, s.in_dci, &s.in_ring);
        let out_ok = self.reset_ring_ep(s.slot, s.out_dci, &s.out_ring);
        s.sense_valid = false;
        in_ok && out_ok
    }

    /// REQUEST SENSE after a failed CSW (status 1).  The sense command itself
    /// never fetches sense recursively, so a broken device cannot loop.
    fn bot_fetch_sense(&mut self, s: &mut Storage) {
        s.sense_valid = false;
        let cdb = [SCSI_REQUEST_SENSE, 0, 0, 0, 18, 0];
        match self.bot_cmd_ext(s, &cdb, 18, true, false) {
            Ok(n) if n >= 18 => {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        s.data_pa as *const u8,
                        s.last_sense.as_mut_ptr(),
                        18,
                    );
                }
                s.sense_valid = true;
            }
            _ => {}
        }
    }

    /// Execute one BOT transaction: CBW, optional data stage, CSW.  Data is
    /// always transferred through the device's bounded DMA bounce buffer;
    /// callers choose the CDB and validate the returned byte count.
    fn bot_cmd_ext(
        &mut self,
        s: &mut Storage,
        cdb: &[u8],
        data_len: u32,
        dir_in: bool,
        fetch_sense: bool,
    ) -> Result<u32, UsbError> {
        if cdb.is_empty()
            || cdb.len() > 16
            || data_len as usize > STORAGE_DATA_SIZE
            || s.data_pa == 0
        {
            return Err(UsbError::Protocol);
        }
        s.sense_valid = false;
        s.tag = s.tag.wrapping_add(1);
        if s.tag == 0 {
            s.tag = 1;
        }
        unsafe {
            let p = s.cbw_pa as *mut u8;
            core::ptr::write_bytes(p, 0, 31);
            write_volatile(p as *mut u32, BOT_CBW_SIGNATURE);
            write_volatile(p.add(4) as *mut u32, s.tag);
            write_volatile(p.add(8) as *mut u32, data_len);
            write_volatile(p.add(12), if dir_in { 0x80u8 } else { 0 });
            write_volatile(p.add(13), s.lun & 0x0f);
            write_volatile(p.add(14), cdb.len() as u8);
            core::ptr::copy_nonoverlapping(cdb.as_ptr(), p.add(15), cdb.len());
        }

        let cmd = self.bulk_xfer(
            s.slot,
            s.out_dci,
            &mut s.out_ring,
            s.cbw_pa,
            31,
            STORAGE_TIMEOUT_MS,
        );
        let (code, residual, _) = match cmd {
            Ok(v) => v,
            Err(e) => {
                self.bot_recover(s);
                return Err(e);
            }
        };
        if code != COMP_SUCCESS && code != COMP_SHORT {
            let e = UsbError::Transfer(code);
            self.bot_recover(s);
            return Err(e);
        }
        if residual != 0 {
            self.bot_recover(s);
            return Err(UsbError::Protocol);
        }

        let mut actual = 0u32;
        if data_len != 0 {
            let data = if dir_in {
                self.bulk_xfer(
                    s.slot,
                    s.in_dci,
                    &mut s.in_ring,
                    s.data_pa,
                    data_len,
                    STORAGE_TIMEOUT_MS,
                )
            } else {
                self.bulk_xfer(
                    s.slot,
                    s.out_dci,
                    &mut s.out_ring,
                    s.data_pa,
                    data_len,
                    STORAGE_TIMEOUT_MS,
                )
            };
            let (code, residual, _) = match data {
                Ok(v) => v,
                Err(e) => {
                    self.bot_recover(s);
                    return Err(e);
                }
            };
            if code != COMP_SUCCESS && code != COMP_SHORT {
                let e = UsbError::Transfer(code);
                self.bot_recover(s);
                return Err(e);
            }
            if residual > data_len {
                self.bot_recover(s);
                return Err(UsbError::Protocol);
            }
            actual = data_len - residual;
            if !dir_in && actual != data_len {
                self.bot_recover(s);
                return Err(UsbError::Protocol);
            }
        }

        let csw = self.bulk_xfer(
            s.slot,
            s.in_dci,
            &mut s.in_ring,
            s.csw_pa,
            13,
            STORAGE_TIMEOUT_MS,
        );
        let (code, residual, _) = match csw {
            Ok(v) => v,
            Err(e) => {
                self.bot_recover(s);
                return Err(e);
            }
        };
        if code != COMP_SUCCESS && code != COMP_SHORT {
            let e = UsbError::Transfer(code);
            self.bot_recover(s);
            return Err(e);
        }
        if residual != 0 {
            self.bot_recover(s);
            return Err(UsbError::Protocol);
        }

        let (sig, tag, residue, status) = unsafe {
            let p = s.csw_pa as *const u8;
            (
                u32::from_le_bytes([
                    read_volatile(p),
                    read_volatile(p.add(1)),
                    read_volatile(p.add(2)),
                    read_volatile(p.add(3)),
                ]),
                u32::from_le_bytes([
                    read_volatile(p.add(4)),
                    read_volatile(p.add(5)),
                    read_volatile(p.add(6)),
                    read_volatile(p.add(7)),
                ]),
                u32::from_le_bytes([
                    read_volatile(p.add(8)),
                    read_volatile(p.add(9)),
                    read_volatile(p.add(10)),
                    read_volatile(p.add(11)),
                ]),
                read_volatile(p.add(12)),
            )
        };
        if sig != BOT_CSW_SIGNATURE || tag != s.tag {
            self.bot_recover(s);
            return Err(UsbError::Protocol);
        }
        if status == 0 {
            if residue > data_len || data_len - residue != actual {
                self.bot_recover(s);
                return Err(UsbError::Protocol);
            }
            Ok(actual)
        } else if status == 1 {
            if fetch_sense {
                self.bot_fetch_sense(s);
            }
            Err(UsbError::StorageFail)
        } else {
            self.bot_recover(s);
            Err(UsbError::Protocol)
        }
    }

    /// Fill the xHCI slot context for `di`.  Route string, speed, hub/MTT
    /// flags and TT routing are carried on every Address/Evaluate/Configure
    /// Endpoint command so downstream devices behind hubs keep their topology.
    unsafe fn fill_slot_ctx(&self, in_ctx: u64, cs: u32, di: usize, entries: u32) {
        let d = &self.devices[di];
        let slot = (in_ctx + cs as u64) as *mut u32;
        let mut info = (d.route & 0x000f_ffff)
            | ((d.speed as u32) << 20)
            | ((entries & 0x1f) << 27);
        if d.is_hub {
            info |= 1 << 25;
            if d.hub_mtt {
                info |= 1 << 24;
            }
        }
        let info2 = ((d.port as u32) << 16)
            | ((d.max_exit_latency as u32) & 0xffff)
            | if d.is_hub {
                ((d.hub_ports as u32) << 24) & 0xff00_0000
            } else {
                0
            };
        let tt = if d.tt_slot != 0 {
            ((d.tt_port as u32) << 8) | d.tt_slot as u32
        } else {
            0
        } | if d.is_hub {
            (d.hub_tt_think as u32) << 16
        } else {
            0
        };
        write_volatile(slot, info);
        write_volatile(slot.add(1), info2);
        write_volatile(slot.add(2), tt);
        write_volatile(slot.add(3), 0);
    }

    fn active_count(&self) -> usize {
        let mut n = 0;
        for i in 0..MAX_DEVS {
            if self.devices[i].used {
                n += 1;
            }
        }
        n
    }

    fn alloc_device(&mut self) -> Option<usize> {
        for i in 0..MAX_DEVS {
            if !self.devices[i].used {
                DEV_EVENTS[i].store(0, Ordering::Relaxed);
                return Some(i);
            }
        }
        None
    }

    fn find_root_device(&self, root_port: u8) -> Option<usize> {
        for i in 0..MAX_DEVS {
            let d = &self.devices[i];
            if d.used && d.parent == ROOT_PARENT && d.port == root_port {
                return Some(i);
            }
        }
        None
    }

    fn find_child(&self, parent: usize, port: u8) -> Option<usize> {
        for i in 0..MAX_DEVS {
            let d = &self.devices[i];
            if d.used && d.parent as usize == parent && d.parent_port == port {
                return Some(i);
            }
        }
        None
    }

    /// Fill the shared input context with slot + EP0.  A fresh device context
    /// and EP0 ring are required for Address Device.
    fn address_device(&mut self, di: usize) -> Result<(), UsbError> {
        let slot = self.devices[di].slot;
        let maxp = self.devices[di].ep0_maxp;
        let ep0_pa = self.devices[di].ep0.pa;
        let cs = self.ctx_size;
        let in_ctx = self.in_ctx_pa;
        unsafe {
            zero_page(in_ctx);
            let icc = in_ctx as *mut u32;
            write_volatile(icc, 0);
            write_volatile(icc.add(1), (1 << 0) | (1 << 1));
            self.fill_slot_ctx(in_ctx, cs, di, 1);
            let ep0 = (in_ctx + 2 * cs as u64) as *mut u32;
            write_volatile(ep0, 0);
            write_volatile(
                ep0.add(1),
                (4 << 3) | (3 << 1) | ((maxp as u32) << 16),
            );
            write_volatile(ep0.add(2), (ep0_pa as u32) | 1);
            write_volatile(ep0.add(3), (ep0_pa >> 32) as u32);
            write_volatile(ep0.add(4), 8);
        }
        fence(Ordering::SeqCst);
        self.command(TRB_ADDR_DEV, slot, in_ctx, 0)?;
        Ok(())
    }

    /// Update EP0's max packet size after reading bMaxPacketSize0.  The
    /// input endpoint context is copied from the HC's output context so the
    /// current dequeue pointer is preserved (xHCI 4.6.6 / Linux
    /// xhci_check_ep0_maxpacket).
    fn evaluate_ep0(&mut self, di: usize, maxp: u16) -> Result<(), UsbError> {
        let slot = self.devices[di].slot;
        let dev_ctx = self.devices[di].dev_ctx_pa;
        let cs = self.ctx_size as usize;
        let in_ctx = self.in_ctx_pa;
        let mut ep = [0u8; 64];
        unsafe {
            core::ptr::copy_nonoverlapping(
                (dev_ctx + cs as u64) as *const u8,
                ep.as_mut_ptr(),
                cs,
            );
        }
        let info = u32::from_le_bytes([ep[0], ep[1], ep[2], ep[3]]) & !0x7;
        let info2 = u32::from_le_bytes([ep[4], ep[5], ep[6], ep[7]]);
        let info2 = (info2 & !(0xffff << 16)) | ((maxp as u32) << 16);
        unsafe {
            zero_page(in_ctx);
            let icc = in_ctx as *mut u32;
            write_volatile(icc, 0);
            write_volatile(icc.add(1), 1 << 1); // EP0 only
            self.fill_slot_ctx(in_ctx, cs as u32, di, 1);
            let dst = (in_ctx + 2 * cs as u64) as *mut u8;
            core::ptr::copy_nonoverlapping(ep.as_ptr(), dst, cs);
            let p = dst as *mut u32;
            write_volatile(p, info);
            write_volatile(p.add(1), info2);
        }
        fence(Ordering::SeqCst);
        self.command(TRB_EVAL_CONTEXT, slot, in_ctx, 0)?;
        Ok(())
    }

    fn configure_hid_endpoint(&mut self, di: usize) -> Result<(), UsbError> {
        let slot = self.devices[di].slot;
        let dci = self.devices[di].ep_dci as u32;
        let maxp = self.devices[di].ep_maxp as u32;
        let burst = self.devices[di].ss_burst as u32;
        let interval = self.devices[di].ep_interval as u32;
        let ring_pa = self.devices[di].ep_ring.pa;
        let cs = self.ctx_size;
        let in_ctx = self.in_ctx_pa;
        unsafe {
            zero_page(in_ctx);
            let icc = in_ctx as *mut u32;
            write_volatile(icc, 0);
            write_volatile(icc.add(1), (1 << 0) | (1 << dci));
            self.fill_slot_ctx(in_ctx, cs, di, dci);
            let ep = (in_ctx + (dci as u64 + 1) * cs as u64) as *mut u32;
            write_volatile(ep, (interval.min(255)) << 16);
            write_volatile(
                ep.add(1),
                (7 << 3) | (3 << 1) | (burst << 8) | (maxp << 16),
            );
            write_volatile(ep.add(2), (ring_pa as u32) | 1);
            write_volatile(ep.add(3), (ring_pa >> 32) as u32);
            write_volatile(ep.add(4), maxp);
        }
        fence(Ordering::SeqCst);
        self.command(TRB_CONFIG_EP, slot, in_ctx, 0)?;
        Ok(())
    }

    /// Configure both bulk endpoints in one Configure Endpoint command.  The
    /// slot context's Context Entries field must name the highest DCI added.
    fn configure_storage_endpoints(&mut self, s: &Storage) -> Result<(), UsbError> {
        let di = s.dev;
        let slot = self.devices[di].slot;
        let cs = self.ctx_size;
        let in_ctx = self.in_ctx_pa;
        let highest = s.in_dci.max(s.out_dci) as u32;
        unsafe {
            zero_page(in_ctx);
            let icc = in_ctx as *mut u32;
            write_volatile(icc, 0);
            write_volatile(
                icc.add(1),
                (1 << 0) | (1 << s.in_dci) | (1 << s.out_dci),
            );
            self.fill_slot_ctx(in_ctx, cs, di, highest);
            ep_ctx_write(
                in_ctx,
                cs,
                s.in_dci,
                EP_TYPE_BULK_IN,
                s.in_maxp,
                s.in_burst,
                s.in_ring.pa,
                (s.in_maxp as u32) * (s.in_burst as u32 + 1),
                0,
            );
            ep_ctx_write(
                in_ctx,
                cs,
                s.out_dci,
                EP_TYPE_BULK_OUT,
                s.out_maxp,
                s.out_burst,
                s.out_ring.pa,
                (s.out_maxp as u32) * (s.out_burst as u32 + 1),
                0,
            );
        }
        fence(Ordering::SeqCst);
        let result = self.command(TRB_CONFIG_EP, slot, in_ctx, 0);
        result?;
        Ok(())
    }

    /// Configure the four AR9271 endpoints in one Configure Endpoint command.
    /// The bulk pair carries 802.11 TX/RX; the interrupt pair carries HTC
    /// control and WMI.  EP5/EP6 exist on some boards but `ath9k_htc` does
    /// not use them, so they stay unconfigured here.
    fn configure_wifi_endpoints(
        &mut self,
        w: &Wifi,
        cfg: &wifi::WifiConfig,
    ) -> Result<(), UsbError> {
        let di = w.dev;
        let slot = self.devices[di].slot;
        let cs = self.ctx_size;
        let in_ctx = self.in_ctx_pa;
        let highest = w
            .bulk_out_dci
            .max(w.bulk_in_dci)
            .max(w.reg_out_dci)
            .max(w.reg_in_dci) as u32;
        let interval = hci_interval(cfg.reg_in.interval, self.devices[di].speed);
        unsafe {
            zero_page(in_ctx);
            let icc = in_ctx as *mut u32;
            write_volatile(icc, 0);
            write_volatile(
                icc.add(1),
                (1 << 0)
                    | (1 << w.bulk_out_dci)
                    | (1 << w.bulk_in_dci)
                    | (1 << w.reg_out_dci)
                    | (1 << w.reg_in_dci),
            );
            self.fill_slot_ctx(in_ctx, cs, di, highest);
            ep_ctx_write(
                in_ctx,
                cs,
                w.bulk_out_dci,
                EP_TYPE_BULK_OUT,
                w.bulk_out_maxp,
                0,
                w.bulk_out_ring.pa,
                w.bulk_out_maxp as u32,
                0,
            );
            ep_ctx_write(
                in_ctx,
                cs,
                w.bulk_in_dci,
                EP_TYPE_BULK_IN,
                w.bulk_in_maxp,
                0,
                w.bulk_in_ring.pa,
                w.bulk_in_maxp as u32,
                0,
            );
            ep_ctx_write(
                in_ctx,
                cs,
                w.reg_out_dci,
                EP_TYPE_INTERRUPT_OUT,
                w.reg_out_maxp,
                0,
                w.reg_out_ring.pa,
                w.reg_out_maxp as u32,
                interval,
            );
            ep_ctx_write(
                in_ctx,
                cs,
                w.reg_in_dci,
                EP_TYPE_INTERRUPT_IN,
                w.reg_in_maxp,
                0,
                w.reg_in_ring.pa,
                w.reg_in_maxp as u32,
                interval,
            );
        }
        fence(Ordering::SeqCst);
        self.command(TRB_CONFIG_EP, slot, in_ctx, 0)?;
        Ok(())
    }

    /// Claim one AR9271 vendor interface, allocate its four rings and three
    /// DMA pages, and publish the enumerated state.  Firmware is not touched
    /// here: `/disk` is not mounted yet during boot.
    fn configure_wifi(&mut self, di: usize, cfg: &wifi::WifiConfig) -> Result<(), UsbError> {
        if unsafe { (*core::ptr::addr_of!(WIFI)).used } {
            kprintln!(
                "  usb: additional AR9271 {:04x}:{:04x} ignored (M0 drives one WiFi device)",
                self.devices[di].vid,
                self.devices[di].pid
            );
            return Ok(());
        }
        // Put the device in its single configuration before any endpoint is
        // configured.
        self.control_out(
            di,
            Setup::new(
                0x00,
                REQ_SET_CONFIGURATION,
                cfg.config_value as u16,
                0,
                0,
            ),
        )?;

        let bulk_out_pa = alloc_dma_page()?;
        let bulk_in_pa = alloc_dma_page()?;
        let reg_out_pa = alloc_dma_page()?;
        let reg_in_pa = alloc_dma_page()?;
        let ctl_pa = alloc_dma_page()?;
        let tx_pa = alloc_dma_page()?;
        let rx_pa = alloc_dma_page()?;
        unsafe {
            zero_page(bulk_out_pa);
            zero_page(bulk_in_pa);
            zero_page(reg_out_pa);
            zero_page(reg_in_pa);
            zero_page(ctl_pa);
            zero_page(tx_pa);
            zero_page(rx_pa);
        }

        let mut w = Wifi::empty();
        w.used = true;
        w.dev = di;
        w.slot = self.devices[di].slot;
        w.iface = cfg.interface;
        w.config_value = cfg.config_value;
        w.bulk_out_dci = endpoint_dci(cfg.bulk_out.addr);
        w.bulk_in_dci = endpoint_dci(cfg.bulk_in.addr);
        w.reg_out_dci = endpoint_dci(cfg.reg_out.addr);
        w.reg_in_dci = endpoint_dci(cfg.reg_in.addr);
        w.bulk_out_maxp = cfg.bulk_out.max_packet;
        w.bulk_in_maxp = cfg.bulk_in.max_packet;
        w.reg_out_maxp = cfg.reg_out.max_packet;
        w.reg_in_maxp = cfg.reg_in.max_packet;
        w.bulk_out_ring = unsafe { Ring::init(bulk_out_pa, WIFI_TRBS) };
        w.bulk_in_ring = unsafe { Ring::init(bulk_in_pa, WIFI_TRBS) };
        w.reg_out_ring = unsafe { Ring::init(reg_out_pa, WIFI_TRBS) };
        w.reg_in_ring = unsafe { Ring::init(reg_in_pa, WIFI_TRBS) };
        w.ctl_pa = ctl_pa;
        w.tx_pa = tx_pa;
        w.rx_pa = rx_pa;

        self.stage = "configure wifi endpoints";
        self.configure_wifi_endpoints(&w, cfg)?;

        self.devices[di].is_wifi = true;
        self.devices[di].wifi_ok = true;
        self.devices[di].iface = cfg.interface;
        self.devices[di].i_class = wifi::USB_CLASS_VENDOR;
        self.devices[di].i_subclass = 0;
        self.devices[di].i_protocol = 0;
        self.devices[di].config_value = cfg.config_value;
        self.devices[di].ep_addr = cfg.reg_in.addr;
        unsafe {
            WIFI = w;
        }
        usb_wifi::record_device(
            di,
            self.devices[di].slot,
            self.devices[di].port,
            self.devices[di].route,
            self.devices[di].speed,
            speed_name(self.devices[di].speed),
            self.devices[di].vid,
            self.devices[di].pid,
            cfg,
        );
        kprintln!(
            "  usb: AR9271 WiFi interface claimed (root port {} route {:#x}, slot {}, {:04x}:{:04x}, {}), firmware not loaded (M0)",
            self.devices[di].port,
            self.devices[di].route,
            self.devices[di].slot,
            self.devices[di].vid,
            self.devices[di].pid,
            speed_name(self.devices[di].speed)
        );
        Ok(())
    }

    fn detach_wifi(&mut self, di: usize) {
        let w = unsafe { &mut *core::ptr::addr_of_mut!(WIFI) };
        if w.used && w.dev == di {
            w.used = false;
            usb_wifi::record_unplugged();
        }
    }

    /// Probe one BOT interface: GET MAX LUN (best effort), TEST UNIT READY
    /// with retries, INQUIRY, READ CAPACITY(10)/(16).  Returns Ok(false) for a
    /// well-formed device the block layer cannot expose (non-direct-access or
    /// unsupported logical block size); those cases are logged here with the
    /// exact reason and never registered as a block device.
    fn storage_probe(&mut self, s: &mut Storage, index: usize) -> Result<bool, UsbError> {
        // A single-LUN bridge may STALL this request instead of returning 0.
        if let Ok(1) = self.control_in(
            s.dev,
            Setup::new(0xA1, REQ_GET_MAX_LUN, 0, s.iface as u16, 1),
        ) {
            let mut lun = [0u8; 1];
            unsafe {
                self.ctl_copy_out(&mut lun, 1);
            }
            if lun[0] != 0 {
                kprintln!(
                    "  usb: mass storage reports {} LUN(s); using LUN 0 only",
                    lun[0] as u32 + 1
                );
            }
        }

        let mut ready = false;
        for attempt in 0..10 {
            let cdb = [SCSI_TEST_UNIT_READY, 0, 0, 0, 0, 0];
            match self.bot_cmd_ext(s, &cdb, 0, false, true) {
                Ok(_) => {
                    ready = true;
                    break;
                }
                Err(UsbError::StorageFail) => {
                    // NOT READY (becoming ready) and UNIT ATTENTION (reset)
                    // are the two expected transient responses.
                    let key = sense_key(s);
                    let asc = if s.sense_valid { s.last_sense[12] } else { 0 };
                    if (key == 2 || key == 6) && attempt < 9 {
                        delay_ms(200);
                        continue;
                    }
                    break;
                }
                Err(e) => return Err(e),
            }
        }
        if !ready {
            kprintln!(
                "  usb: mass storage TEST UNIT READY failed (sense {:02x}/{:02x}/{:02x})",
                sense_key(s),
                if s.sense_valid { s.last_sense[12] } else { 0 },
                if s.sense_valid { s.last_sense[13] } else { 0 }
            );
            return Ok(false);
        }

        let inquiry = [SCSI_INQUIRY, 0, 0, 0, 36, 0];
        let n = match self.bot_cmd_ext(s, &inquiry, 36, true, true) {
            Ok(n) => n,
            Err(e) => {
                kprintln!("  usb: mass storage INQUIRY failed: {}", e.name());
                return Ok(false);
            }
        };
        if n < 36 {
            kprintln!("  usb: mass storage INQUIRY returned {} bytes, expected 36", n);
            return Ok(false);
        }
        unsafe {
            core::ptr::copy_nonoverlapping(s.data_pa as *const u8, s.inq.as_mut_ptr(), 36);
        }
        let device_type = s.inq[0] & 0x1f;
        if device_type != 0 {
            kprintln!(
                "  usb: mass storage peripheral type {:#04x} is not direct-access, ignored",
                device_type
            );
            return Ok(false);
        }

        let mut capacity: Option<(u64, u32, bool)> = None;
        let rc10 = [SCSI_READ_CAPACITY10, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut rc10_last = 0u32;
        let mut rc10_bs = 0u32;
        let mut rc10_ok = false;
        match self.bot_cmd_ext(s, &rc10, 8, true, true) {
            Ok(n) if n >= 8 => unsafe {
                let p = s.data_pa as *const u8;
                rc10_last = u32::from_be_bytes([
                    read_volatile(p),
                    read_volatile(p.add(1)),
                    read_volatile(p.add(2)),
                    read_volatile(p.add(3)),
                ]);
                rc10_bs = u32::from_be_bytes([
                    read_volatile(p.add(4)),
                    read_volatile(p.add(5)),
                    read_volatile(p.add(6)),
                    read_volatile(p.add(7)),
                ]);
                rc10_ok = true;
            },
            Ok(_) => {}
            Err(e) => {
                kprintln!("  usb: mass storage READ CAPACITY(10) failed: {}", e.name());
            }
        }

        if rc10_ok && rc10_last != u32::MAX {
            capacity = Some((rc10_last as u64 + 1, rc10_bs, false));
        } else {
            let mut cdb = [0u8; 16];
            cdb[0] = SCSI_SERVICE_ACTION_IN16;
            cdb[1] = SCSI_READ_CAPACITY16_SA;
            cdb[13] = 32;
            match self.bot_cmd_ext(s, &cdb, 32, true, true) {
                Ok(n) if n >= 12 => unsafe {
                    let p = s.data_pa as *const u8;
                    let mut b = [0u8; 8];
                    let mut i = 0;
                    while i < 8 {
                        b[i] = read_volatile(p.add(i));
                        i += 1;
                    }
                    let last = u64::from_be_bytes(b);
                    let bs = u32::from_be_bytes([
                        read_volatile(p.add(8)),
                        read_volatile(p.add(9)),
                        read_volatile(p.add(10)),
                        read_volatile(p.add(11)),
                    ]);
                    if let Some(count) = last.checked_add(1) {
                        capacity = Some((count, bs, last > u32::MAX as u64));
                    }
                },
                Ok(_) => {
                    if rc10_ok {
                        // READ CAPACITY(10) saturated: report the 2 TiB limit
                        // honestly instead of pretending the device is larger.
                        capacity = Some((1u64 << 32, rc10_bs, false));
                    }
                }
                Err(e) => {
                    kprintln!("  usb: mass storage READ CAPACITY(16) failed: {}", e.name());
                    if rc10_ok {
                        capacity = Some((1u64 << 32, rc10_bs, false));
                    }
                }
            }
        }

        let Some((sectors, block_size, use_lba16)) = capacity else {
            kprintln!("  usb: mass storage has no usable READ CAPACITY response");
            return Ok(false);
        };
        if block_size != 512 {
            kprintln!(
                "  usb: mass storage: unsupported logical block size {} (only 512-byte logical sectors are supported); device not registered",
                block_size
            );
            return Ok(false);
        }
        if sectors == 0 {
            kprintln!("  usb: mass storage reports zero capacity; device not registered");
            return Ok(false);
        }

        s.sectors = sectors;
        s.sector_size = block_size;
        s.use_lba16 = use_lba16;
        s.tag = 0;
        s.errors = 0;
        s.used = true;

        let mib = sectors.saturating_mul(512) / (1024 * 1024);
        kprintln!(
            "  usb: mass storage ready (port {}, {}, slot {}, {:04x}:{:04x}, BOT LUN {}{})",
            self.devices[s.dev].port,
            speed_name(self.devices[s.dev].speed),
            s.slot,
            self.devices[s.dev].vid,
            self.devices[s.dev].pid,
            s.lun,
            if s.in_burst != 0 {
                ", SS bulk burst"
            } else {
                ""
            }
        );
        if s.in_burst != 0 {
            kprintln!(
                "  usb: mass storage SuperSpeed endpoints: IN burst {} x {} B, OUT burst {} x {} B",
                s.in_burst,
                s.in_maxp,
                s.out_burst,
                s.out_maxp
            );
        }
        kprintln!(
            "  usb{}: {} {} {} x {}-byte sectors ({} MiB), BOT, {} LBA",
            index,
            s.vendor(),
            s.product(),
            sectors,
            block_size,
            mib,
            if use_lba16 { "64-bit" } else { "32-bit" }
        );
        Ok(true)
    }

    /// Allocate the BOT rings and bounce buffers, configure the two xHCI bulk
    /// endpoints and run the SCSI probe.  The STORAGE lock is held across the
    /// probe so PIT polling cannot consume a bulk Transfer Event.
    fn configure_storage(&mut self, di: usize, info: &BotInfo) -> Result<(), UsbError> {
        self.devices[di].is_storage = true;
        let in_pa = alloc_dma_page()?;
        let out_pa = alloc_dma_page()?;
        let cbw_pa = alloc_dma_page()?;
        let csw_pa = alloc_dma_page()?;
        let data_pa = alloc_dma_pages(STORAGE_DATA_PAGES)?;
        unsafe {
            zero_page(in_pa);
            zero_page(out_pa);
            zero_page(cbw_pa);
            zero_page(csw_pa);
            core::ptr::write_bytes(data_pa as *mut u8, 0, STORAGE_DATA_SIZE);
        }
        // Put the device in its single configuration before configuring the
        // endpoints; the bulk pipes only exist in that configuration.
        self.control_out(
            di,
            Setup::new(0x00, REQ_SET_CONFIGURATION, info.config_value as u16, 0, 0),
        )?;

        let in_dci = (info.in_addr & 0x0f) * 2 + 1;
        let out_dci = (info.out_addr & 0x0f) * 2;
        let mut s = Storage::empty();
        s.dev = di;
        s.slot = self.devices[di].slot;
        s.iface = info.iface;
        s.lun = 0;
        s.in_addr = info.in_addr;
        s.out_addr = info.out_addr;
        s.in_dci = in_dci;
        s.out_dci = out_dci;
        s.in_maxp = info.in_maxp;
        s.out_maxp = info.out_maxp;
        s.in_burst = info.in_burst;
        s.out_burst = info.out_burst;
        s.in_bpi = info.in_bpi;
        s.out_bpi = info.out_bpi;
        s.in_ring = unsafe { Ring::init(in_pa, STORAGE_TRBS) };
        s.out_ring = unsafe { Ring::init(out_pa, STORAGE_TRBS) };
        s.cbw_pa = cbw_pa;
        s.csw_pa = csw_pa;
        s.data_pa = data_pa;

        self.stage = "configure storage endpoints";
        self.configure_storage_endpoints(&s)?;

        let mut slot_index = None;
        for i in 0..STORAGE_SLOTS {
            unsafe {
                if !(*core::ptr::addr_of!(STORAGE[i])).used {
                    slot_index = Some(i);
                    break;
                }
            }
        }
        let Some(index) = slot_index else {
            return Err(UsbError::NoMemory);
        };
        s.used = true;
        unsafe {
            STORAGE[index] = s;
        }
        self.devices[di].storage_ok = false;
        let probe = {
            let _g = STORAGE_LOCK.lock();
            unsafe {
                let st = &mut *core::ptr::addr_of_mut!(STORAGE[index]);
                self.storage_probe(st, index)
            }
        };
        match probe {
            Ok(true) => {
                self.devices[di].storage_ok = true;
                if crate::block::is_initialized() {
                    let (sectors, sector_size) = unsafe {
                        let st = &*core::ptr::addr_of!(STORAGE[index]);
                        (st.sectors, st.sector_size)
                    };
                    if let Some(block_dev) =
                        crate::block::add_usb_storage(index, sectors, sector_size as u16)
                    {
                        unsafe {
                            (*core::ptr::addr_of_mut!(STORAGE[index])).block_dev =
                                block_dev as u8;
                        }
                        kprintln!(
                            "  block: hotplug usb{} registered as block device {}",
                            index,
                            block_dev
                        );
                    } else {
                        kprintln!(
                            "  block: hotplug usb{} registration failed (no block slot)",
                            index
                        );
                    }
                }
                Ok(())
            }
            Ok(false) => {
                unsafe {
                    (*core::ptr::addr_of_mut!(STORAGE[index])).used = false;
                }
                Ok(())
            }
            Err(e) => {
                unsafe {
                    (*core::ptr::addr_of_mut!(STORAGE[index])).used = false;
                }
                Err(e)
            }
        }
    }

    /// Configure a USB 2.0 hub: set configuration, read the class descriptor,
    /// refresh the slot context with DEV_HUB / port count / TT think time,
    /// power the downstream ports and enumerate anything already attached.
    fn configure_hub(&mut self, di: usize, cfg: &[u8]) -> Result<(), UsbError> {
        let info = parse_hub_config(cfg);
        let config_value = info.map(|i| i.config_value).unwrap_or_else(|| cfg[5]);
        let iface = info.map(|i| i.iface).unwrap_or(0);
        self.devices[di].iface = iface;
        self.devices[di].i_class = USB_CLASS_HUB;
        self.devices[di].i_subclass = 0;
        self.devices[di].i_protocol = self.devices[di].protocol;
        self.devices[di].config_value = config_value;
        if speed_is_superspeed(self.devices[di].speed) || self.devices[di].protocol == 3 {
            // USB 3.0 hubs use a 12-byte class descriptor.  Parse and report
            // it even though downstream SS hub enumeration is not enabled:
            // QEMU 8.2 has no USB3 hub model, so claiming support would be
            // untested.  The USB2 path below is unchanged.
            let n = self.control_in_retry(
                di,
                Setup::new(
                    0xA0,
                    REQ_GET_DESCRIPTOR,
                    DT_HUB << 8,
                    0,
                    DT_HUB_SS_LEN as u16,
                ),
            )?;
            if n < DT_HUB_SS_LEN {
                return Err(UsbError::Short);
            }
            let mut hub = [0u8; DT_HUB_SS_LEN];
            unsafe {
                self.ctl_copy_out(&mut hub, DT_HUB_SS_LEN);
            }
            if hub[1] != 0x29 || hub[0] < DT_HUB_SS_LEN as u8 {
                return Err(UsbError::BadDescriptor);
            }
            let ports = hub[2];
            let chars = u16::from_le_bytes([hub[3], hub[4]]);
            let power_ms = (hub[5] as u16).saturating_mul(2).min(1000);
            let hdr_lat = hub[7] as u16;
            let delay = u16::from_le_bytes([hub[8], hub[9]]);
            let removable = u16::from_le_bytes([hub[10], hub[11]]);
            kprintln!(
                "  usb: SuperSpeed hub descriptor (root port {}, route {:#x}, {}): {} ports, characteristic {:#06x}, power {} ms, header decode latency {} us, hub delay {} us, removable {:#06x}",
                self.devices[di].port,
                self.devices[di].route,
                speed_name(self.devices[di].speed),
                ports,
                chars,
                power_ms,
                hdr_lat,
                delay,
                removable
            );
            kprintln!(
                "  usb: SuperSpeed hub downstream enumeration is not supported (QEMU 8.2 has no USB3 hub model); USB 2.0 hubs only"
            );
            return Err(UsbError::Unsupported);
        }
        self.control_out(
            di,
            Setup::new(0x00, REQ_SET_CONFIGURATION, config_value as u16, 0, 0),
        )?;

        let n = self.control_in(
            di,
            Setup::new(0xA0, REQ_GET_DESCRIPTOR, DT_HUB << 8, 0, 9),
        )?;
        if n < 7 {
            return Err(UsbError::Short);
        }
        let mut hub = [0u8; 9];
        unsafe {
            self.ctl_copy_out(&mut hub, n.min(9));
        }
        if hub[1] != 0x29 || hub[0] < 7 {
            return Err(UsbError::BadDescriptor);
        }
        let ports = hub[2];
        let chars = u16::from_le_bytes([hub[3], hub[4]]);
        if ports == 0 || ports > HUB_MAX_PORTS {
            kprintln!(
                "  usb: hub route {:#x} reports {} ports; only 1..={} supported",
                self.devices[di].route,
                ports,
                HUB_MAX_PORTS
            );
            return Err(UsbError::Unsupported);
        }
        self.devices[di].is_hub = true;
        self.devices[di].hub_ports = ports;
        self.devices[di].hub_power_ms = (hub[5] as u16).saturating_mul(2).min(1000);
        // USB 2.0 multi-TT hubs expose per-port TTs in alternate setting 1;
        // this driver stays on alt 0 (single TT), so never claim DEV_MTT.
        let multi_tt = self.devices[di].protocol == 2;
        self.devices[di].hub_mtt = false;
        self.devices[di].hub_tt_think = if self.devices[di].speed == 3 {
            ((chars >> 5) & 0x3) as u8
        } else {
            0
        };
        self.stage = "hub context";
        self.update_hub_context(di)?;

        kprintln!(
            "  usb: hub ready (root port {}, route {:#x}, {}, {} ports, power {} ms, {})",
            self.devices[di].port,
            self.devices[di].route,
            speed_name(self.devices[di].speed),
            ports,
            self.devices[di].hub_power_ms,
            if multi_tt {
                "multi-TT descriptor, using single TT"
            } else {
                "single TT"
            }
        );

        for port in 1..=ports {
            let _ = self.hub_set_feature(di, port, HUB_FEAT_PORT_POWER);
        }
        if self.devices[di].hub_power_ms != 0 {
            delay_ms(self.devices[di].hub_power_ms as u64);
        }
        self.scan_hub_ports(di);
        Ok(())
    }

    /// Push the hub slot context (DEV_HUB, Number of Ports, TT think time)
    /// after the class descriptor is known.
    fn update_hub_context(&mut self, di: usize) -> Result<(), UsbError> {
        let slot = self.devices[di].slot;
        let cs = self.ctx_size;
        let in_ctx = self.in_ctx_pa;
        unsafe {
            zero_page(in_ctx);
            let icc = in_ctx as *mut u32;
            write_volatile(icc, 0);
            write_volatile(icc.add(1), 1 << 0);
            self.fill_slot_ctx(in_ctx, cs, di, 1);
        }
        fence(Ordering::SeqCst);
        self.command(TRB_CONFIG_EP, slot, in_ctx, 0)?;
        Ok(())
    }

    fn hub_port_status(&mut self, di: usize, port: u8) -> Result<(u16, u16), UsbError> {
        let n = self.control_in(
            di,
            Setup::new(0xA3, 0x00, 0, port as u16, 4),
        )?;
        if n < 4 {
            return Err(UsbError::Short);
        }
        let mut b = [0u8; 4];
        unsafe {
            self.ctl_copy_out(&mut b, 4);
        }
        Ok((
            u16::from_le_bytes([b[0], b[1]]),
            u16::from_le_bytes([b[2], b[3]]),
        ))
    }

    fn hub_set_feature(&mut self, di: usize, port: u8, feature: u16) -> Result<(), UsbError> {
        self.control_out(
            di,
            Setup::new(0x23, 0x03, feature, port as u16, 0),
        )
        .map(|_| ())
    }

    fn hub_clear_feature(&mut self, di: usize, port: u8, feature: u16) -> Result<(), UsbError> {
        self.control_out(
            di,
            Setup::new(0x23, 0x01, feature, port as u16, 0),
        )
        .map(|_| ())
    }

    /// Reset a downstream hub port and decode the resulting USB 2.0 speed and
    /// link state.  Only USB 2.0 hubs reach this path; USB 3.0 hub
    /// descriptors are parsed and rejected in `configure_hub`.
    fn hub_port_reset(&mut self, di: usize, port: u8) -> Result<(u8, u8), UsbError> {
        self.hub_set_feature(di, port, HUB_FEAT_PORT_RESET)?;
        delay_ms(20);
        let start = crate::pit::tsc();
        loop {
            let (st, ch) = self.hub_port_status(di, port)?;
            if ch & HUB_C_PORT_RESET != 0 || st & HUB_PORT_ENABLE != 0 {
                if ch & HUB_C_PORT_RESET != 0 {
                    let _ = self.hub_clear_feature(di, port, HUB_FEAT_C_PORT_RESET);
                }
                if ch & HUB_C_PORT_ENABLE != 0 {
                    let _ = self.hub_clear_feature(di, port, HUB_FEAT_C_PORT_ENABLE);
                }
                break;
            }
            if crate::pit::tsc_hz() != 0 && elapsed_ms(start) > 500 {
                return Err(UsbError::Timeout);
            }
            delay_ms(10);
        }
        let (st, ch) = self.hub_port_status(di, port)?;
        if ch & HUB_C_PORT_OVER_CURRENT != 0 {
            let _ = self.hub_clear_feature(di, port, HUB_FEAT_C_PORT_OVER_CURRENT);
            return Err(UsbError::NoDevice);
        }
        if st & HUB_PORT_ENABLE == 0 {
            return Err(UsbError::NoDevice);
        }
        let speed = if st & HUB_PORT_LOW_SPEED != 0 {
            2
        } else if st & HUB_PORT_HIGH_SPEED != 0 {
            3
        } else {
            1
        };
        // A USB2 hub port that is enabled has trained to U0; the USB2 status
        // word has no PLS field of its own.
        Ok((speed, PLS_U0))
    }

    /// Reset and enumerate the device on one downstream hub port.
    fn hub_attach_port(&mut self, hub: usize, port: u8) -> Result<(), UsbError> {
        if let Some(old) = self.find_child(hub, port) {
            self.remove_device(old);
        }
        let parent = self.devices[hub];
        if parent.tier >= 6 {
            kprintln!(
                "  usb: hub route {:#x} port {} exceeds the 5-hub route depth",
                parent.route,
                port
            );
            return Err(UsbError::Unsupported);
        }
        let (speed, link_state) = self.hub_port_reset(hub, port)?;
        let tier = parent.tier + 1;
        let route = parent.route | ((port as u32) << (4 * (parent.tier as u32 - 1)));
        kprintln!(
            "  usb: hub route {:#x} port {} attached ({}), enumerating route {:#x}",
            parent.route,
            port,
            speed_name(speed),
            route
        );
        self.enumerate_device(
            hub as u8,
            port,
            parent.port,
            route,
            tier,
            speed,
            link_state,
        )
    }

    /// Scan every port of one hub.  Called at hub setup and from the PIT
    /// poller; connect/disconnect/reset changes are consumed here.
    fn scan_hub_ports(&mut self, hub: usize) {
        if !self.devices[hub].used || !self.devices[hub].is_hub {
            return;
        }
        let ports = self.devices[hub].hub_ports;
        for port in 1..=ports {
            let (st, ch) = match self.hub_port_status(hub, port) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let child = self.find_child(hub, port);
            if ch & HUB_C_PORT_CONNECTION != 0 {
                if child.is_some() {
                    self.remove_device(child.unwrap());
                }
                if st & HUB_PORT_CONNECTION != 0 {
                    if let Err(e) = self.hub_attach_port(hub, port) {
                        kprintln!(
                            "  xhci: hub route {:#x} port {} attach failed: {}",
                            self.devices[hub].route,
                            port,
                            e.name()
                        );
                    }
                }
                let _ = self.hub_clear_feature(hub, port, HUB_FEAT_C_PORT_CONNECTION);
            } else if st & HUB_PORT_CONNECTION == 0 {
                if let Some(child) = child {
                    self.remove_device(child);
                }
            } else if child.is_none() && st & HUB_PORT_CONNECTION != 0 {
                // Initial scan after power-on; no change bit is promised.
                if let Err(e) = self.hub_attach_port(hub, port) {
                    kprintln!(
                        "  xhci: hub route {:#x} port {} attach failed: {}",
                        self.devices[hub].route,
                        port,
                        e.name()
                    );
                }
            }
            if ch & HUB_C_PORT_ENABLE != 0 {
                let _ = self.hub_clear_feature(hub, port, HUB_FEAT_C_PORT_ENABLE);
            }
            if ch & HUB_C_PORT_RESET != 0 {
                let _ = self.hub_clear_feature(hub, port, HUB_FEAT_C_PORT_RESET);
            }
            if ch & HUB_C_PORT_OVER_CURRENT != 0 {
                let _ = self.hub_clear_feature(hub, port, HUB_FEAT_C_PORT_OVER_CURRENT);
                kprintln!(
                    "  usb: hub route {:#x} port {} over-current",
                    self.devices[hub].route,
                    port
                );
            }
        }
    }

    fn subtree_has_mounted_storage(&self, di: usize) -> bool {
        if self.devices[di].is_storage {
            for i in 0..STORAGE_SLOTS {
                let s = unsafe { &*core::ptr::addr_of!(STORAGE[i]) };
                if s.used
                    && s.dev == di
                    && s.block_dev != 0xFF
                    && crate::mount::device_in_use(s.block_dev)
                {
                    return true;
                }
            }
        }
        for i in 0..MAX_DEVS {
            if self.devices[i].used
                && self.devices[i].parent as usize == di
                && self.subtree_has_mounted_storage(i)
            {
                return true;
            }
        }
        false
    }

    fn detach_storage(&mut self, di: usize) -> bool {
        for i in 0..STORAGE_SLOTS {
            let s = unsafe { &mut *core::ptr::addr_of_mut!(STORAGE[i]) };
            if !s.used || s.dev != di {
                continue;
            }
            if s.block_dev != 0xFF && crate::mount::device_in_use(s.block_dev) {
                s.offline = true;
                s.dev = 0xFF;
                kprintln!(
                    "  usb{}: remove refused: filesystem mounted (EBUSY); block I/O will fail",
                    i
                );
                return false;
            }
            if s.block_dev != 0xFF {
                crate::block::remove_usb(s.block_dev as usize);
            }
            s.used = false;
            s.offline = false;
            s.block_dev = 0xFF;
            return true;
        }
        true
    }

    /// Tear down one device and all of its downstream children.  Mounted USB
    /// storage is kept in the block layer but marked offline so a later read
    /// returns an I/O error instead of silently switching media.
    fn remove_device(&mut self, di: usize) {
        if di >= MAX_DEVS || !self.devices[di].used {
            return;
        }
        loop {
            let mut child = None;
            for i in 0..MAX_DEVS {
                if self.devices[i].used && self.devices[i].parent as usize == di {
                    child = Some(i);
                    break;
                }
            }
            let Some(child) = child else { break };
            self.remove_device(child);
        }
        if self.devices[di].is_storage {
            let _ = self.detach_storage(di);
        }
        if self.devices[di].is_wifi {
            self.detach_wifi(di);
        }
        let slot = self.devices[di].slot;
        let label = if self.devices[di].is_hub {
            "hub"
        } else if self.devices[di].is_storage {
            "mass storage"
        } else if self.devices[di].is_wifi {
            "AR9271 WiFi"
        } else {
            hid_name(self.devices[di].kind)
        };
        let route = self.devices[di].route;
        let root_port = self.devices[di].port;
        let _ = self.command(TRB_DISABLE_SLOT, slot, 0, 0);
        self.devices[di].used = false;
        self.drain_events();
        unsafe {
            write_volatile((self.dcbaa_pa + slot as u64 * 8) as *mut u64, 0);
        }
        self.devices[di].offline = false;
        DEV_EVENTS[di].store(0, Ordering::Relaxed);
        self.ndev = self.ndev.saturating_sub(1);
        kprintln!(
            "  usb: removed {} on root port {} route {:#x} (slot {})",
            label,
            root_port,
            route,
            slot
        );
    }

    fn root_connect(&mut self, port: u8) {
        if let Some(old) = self.find_root_device(port) {
            self.remove_device(old);
        }
        match self.reset_port(port) {
            Ok((speed, link_state)) if speed != 0 => {
                kprintln!(
                    "  usb: root port {} connected, {} (id {}), link {}",
                    port,
                    speed_name(speed),
                    speed,
                    pls_name(link_state)
                );
                if let Err(e) = self.enumerate_device(
                    ROOT_PARENT,
                    0,
                    port,
                    0,
                    1,
                    speed,
                    link_state,
                ) {
                    kprintln!(
                        "  xhci: root port {} {} failed: {}",
                        port,
                        self.stage,
                        e.name()
                    );
                    ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(_) => {}
            Err(e) => kprintln!("  xhci: root port {} reset failed: {}", port, e.name()),
        }
    }

    fn root_disconnect(&mut self, port: u8) {
        if let Some(di) = self.find_root_device(port) {
            kprintln!("  usb: root port {} disconnected", port);
            self.remove_device(di);
        }
    }

    fn poll_root_ports(&mut self) {
        for port in 1..=self.max_ports {
            let sc = self.port_read(port);
            let changes = sc & PORT_CHANGE_BITS;
            let existing = self.find_root_device(port);
            if sc & PORT_CSC != 0 {
                if sc & PORT_CCS != 0 {
                    self.root_connect(port);
                } else {
                    self.root_disconnect(port);
                }
            } else if existing.is_some() && sc & PORT_CCS == 0 {
                self.root_disconnect(port);
            }
            if changes != 0 {
                // Clear after reset/connect handling so reset_port still
                // sees PORT_CAS and can choose a warm reset on USB3 ports.
                let now = self.port_read(port);
                let bits = now & PORT_CHANGE_BITS;
                if bits != 0 {
                    // Only ack RW1C bits, preserving PP; PED is RW1CS and
                    // must stay 0 here or the port would be disabled.
                    self.port_write(port, bits | (now & PORT_PP));
                }
            }
            if let Some(di) = self.find_root_device(port) {
                let pls = self.port_link_state(port);
                if pls != self.devices[di].link_state {
                    let old = self.devices[di].link_state;
                    self.devices[di].link_state = pls;
                    if old != PLS_U0 || pls != PLS_U0 {
                        kprintln!(
                            "  usb: root port {} link {} -> {}",
                            port,
                            pls_name(old),
                            pls_name(pls)
                        );
                    }
                }
            }
        }
    }

    fn poll_hubs(&mut self) {
        for hub in 0..MAX_DEVS {
            if self.devices[hub].used
                && self.devices[hub].is_hub
                && !self.devices[hub].offline
            {
                self.scan_hub_ports(hub);
            }
        }
    }

    fn enable_slot(&mut self) -> Result<u8, UsbError> {
        let ev = self.command(TRB_ENABLE_SLOT, 0, 0, 0)?;
        let slot = ((ev.control >> 24) & 0xff) as u8;
        if slot == 0 {
            return Err(UsbError::Command(17));
        }
        Ok(slot)
    }

    fn port_power(&mut self, port: u8) -> bool {
        let v = self.port_read(port);
        if v & PORT_PP != 0 || self.hcc & HCC_PPC == 0 {
            return true;
        }
        // PED is RW1CS: writing 1 disables the port, so never preserve it.
        self.port_write(port, (v & !(PORT_CHANGE_BITS | PORT_PED)) | PORT_PP);
        let ok = wait_until(|| self.port_read(port) & PORT_PP != 0, 100);
        if ok {
            delay_ms(20);
        }
        ok
    }

    fn reset_port(&mut self, port: u8) -> Result<(u8, u8), UsbError> {
        let is_ss = self.port_is_usb3(port);
        let v = self.port_read(port);
        // A USB3 port with Cold Attach Status needs a warm reset; USB2 ports
        // use the normal port reset.  Both preserve PP/PIC while dropping the
        // RW1C change bits and the link-state strobe.
        let warm = v & PORT_CAS != 0;
        let trigger = if warm { PORT_WR } else { PORT_PR };
        let done_bit = if warm { PORT_WRC } else { PORT_RC };
        self.port_write(port, (v & !(PORT_CHANGE_BITS | PORT_PED | PORT_LWS)) | trigger);
        delay_ms(1);
        let start = crate::pit::tsc();
        let mut settled = false;
        let mut spins = 0u64;
        loop {
            let s = self.port_read(port);
            if s & trigger == 0 && s & done_bit != 0 {
                settled = true;
                break;
            }
            if s & trigger == 0 && s & PORT_PED != 0 && elapsed_ms(start) > 5 {
                settled = true;
                break;
            }
            if crate::pit::tsc_hz() != 0 && elapsed_ms(start) > 500 {
                break;
            }
            spins = spins.wrapping_add(1);
            if spins > 100_000_000 {
                break;
            }
            core::hint::spin_loop();
        }
        if !settled {
            return Err(UsbError::Timeout);
        }
        // Acknowledge reset/connect/enable changes so no stale event remains.
        // PORTSC.PED is RW1CS (writing 1 disables the port) and PORT_PP is RW
        // (writing 0 powers it off), so ack only the change bits while
        // preserving the current port-power state.
        let s = self.port_read(port);
        self.port_write(port, (s & PORT_CHANGE_BITS) | (s & PORT_PP));
        // Link training can take longer than the reset handshake on real
        // SuperSpeed hardware; wait up to 200 ms for the port to be enabled.
        let start = crate::pit::tsc();
        let mut ok = false;
        loop {
            let s = self.port_read(port);
            if s & PORT_PED != 0 && s & PORT_CCS != 0 {
                ok = true;
                break;
            }
            if crate::pit::tsc_hz() != 0 && elapsed_ms(start) > 200 {
                break;
            }
            core::hint::spin_loop();
        }
        if !ok {
            return Err(UsbError::NoDevice);
        }
        let mut s = self.port_read(port);
        let mut pls = ((s >> 5) & 0xf) as u8;
        if is_ss {
            // A SuperSpeed link is usable only in U0.  Give the receiver one
            // 100 ms window, then try a single warm reset (LTSSM recovery)
            // before declaring the port dead.  This path is not exercised by
            // QEMU (its USB3 ports report U0 immediately) but keeps a real
            // controller from creating a slot against a non-U0 link.
            if pls != PLS_U0 {
                let _ = wait_until(|| self.port_link_state(port) == PLS_U0, 100);
                s = self.port_read(port);
                pls = ((s >> 5) & 0xf) as u8;
            }
            if pls != PLS_U0 && !warm {
                kprintln!(
                    "  xhci: root port {} USB3 link {}, attempting warm reset",
                    port,
                    pls_name(pls)
                );
                let cur = self.port_read(port);
                self.port_write(
                    port,
                    (cur & !(PORT_CHANGE_BITS | PORT_PED | PORT_LWS)) | PORT_WR,
                );
                let _ = wait_until(
                    || {
                        let x = self.port_read(port);
                        x & PORT_WR == 0 && x & PORT_WRC != 0
                    },
                    200,
                );
                let x = self.port_read(port);
                self.port_write(port, (x & PORT_CHANGE_BITS) | (x & PORT_PP));
                let _ = wait_until(
                    || {
                        let x = self.port_read(port);
                        x & PORT_CCS != 0
                            && x & PORT_PED != 0
                            && ((x >> 5) & 0xf) as u8 == PLS_U0
                    },
                    200,
                );
                s = self.port_read(port);
                pls = ((s >> 5) & 0xf) as u8;
            }
            if s & PORT_CCS == 0 || s & PORT_PED == 0 || pls != PLS_U0 {
                kprintln!(
                    "  xhci: root port {} USB3 link training failed (state {}, CCS {}, PED {})",
                    port,
                    pls_name(pls),
                    (s & PORT_CCS != 0) as u8,
                    (s & PORT_PED != 0) as u8
                );
                return Err(UsbError::NoDevice);
            }
        }
        Ok((((s >> PORT_SPEED_SHIFT) & 0xf) as u8, pls))
    }

    unsafe fn ctl_copy_out(&self, dst: &mut [u8], n: usize) {
        let n = n.min(dst.len());
        core::ptr::copy_nonoverlapping(self.ctl_buf(), dst.as_mut_ptr(), n);
    }

    fn get_device_descriptor(&mut self, di: usize) -> Result<[u8; 18], UsbError> {
        let n = self.control_in_retry(
            di,
            Setup::new(0x80, REQ_GET_DESCRIPTOR, (DT_DEVICE << 8) | 0, 0, 8),
        )?;
        if n < 8 {
            return Err(UsbError::Short);
        }
        let mut first = [0u8; 8];
        unsafe {
            self.ctl_copy_out(&mut first, 8);
        }
        // USB 2.0 stores the actual bMaxPacketSize0 (8/16/32/64); USB 3.x
        // stores the exponent 9 (512 bytes for EP0).
        let speed = self.devices[di].speed;
        let bmax = first[7] as u16;
        if speed < 4 && bmax >= 8 && bmax != self.devices[di].ep0_maxp {
            self.evaluate_ep0(di, bmax)?;
            self.devices[di].ep0_maxp = bmax;
        }
        let n = self.control_in_retry(
            di,
            Setup::new(0x80, REQ_GET_DESCRIPTOR, (DT_DEVICE << 8) | 0, 0, 18),
        )?;
        if n < 18 {
            return Err(UsbError::Short);
        }
        let mut dd = [0u8; 18];
        unsafe {
            self.ctl_copy_out(&mut dd, 18);
        }
        Ok(dd)
    }

    /// Read and decode the BOS descriptor of a SuperSpeed device.  The
    /// descriptor is optional for enumeration: a failure is logged by the
    /// caller and enumeration continues with max_exit_latency = 0.  The
    /// SuperSpeed USB Device Capability (type 3) supplies the U1/U2 exit
    /// latencies that go into the xHCI slot context's Max Exit Latency field.
    fn get_bos(&mut self, di: usize) -> Result<BosInfo, UsbError> {
        let n = self.control_in_retry(
            di,
            Setup::new(0x80, REQ_GET_DESCRIPTOR, (DT_BOS << 8) | 0, 0, 5),
        )?;
        if n < 5 {
            return Err(UsbError::Short);
        }
        let mut head = [0u8; 5];
        unsafe {
            self.ctl_copy_out(&mut head, 5);
        }
        if head[1] != DT_BOS as u8 {
            return Err(UsbError::BadDescriptor);
        }
        let total = u16::from_le_bytes([head[2], head[3]]) as usize;
        let total = total.clamp(5, 512);
        let n = self.control_in_retry(
            di,
            Setup::new(
                0x80,
                REQ_GET_DESCRIPTOR,
                (DT_BOS << 8) | 0,
                0,
                total as u16,
            ),
        )?;
        if n < 5 {
            return Err(UsbError::Short);
        }
        let mut buf = [0u8; 512];
        unsafe {
            self.ctl_copy_out(&mut buf, n.min(512));
        }
        let len = u16::from_le_bytes([buf[2], buf[3]]) as usize;
        let len = len.min(n).min(512);
        let caps = buf[4];
        let mut info = BosInfo {
            total: len as u8,
            caps,
            ..BosInfo::empty()
        };
        let mut i = 5usize;
        while i + 3 <= len {
            let blen = buf[i] as usize;
            let btype = buf[i + 1];
            let cap = buf[i + 2];
            if blen < 3 || i + blen > len {
                break;
            }
            if btype == DT_DEVICE_CAPABILITY {
                match cap {
                    DEVCAP_USB2_EXT if blen >= 7 => {
                        info.usb2_attr = u32::from_le_bytes([
                            buf[i + 3],
                            buf[i + 4],
                            buf[i + 5],
                            buf[i + 6],
                        ]);
                        info.has_usb2 = true;
                    }
                    DEVCAP_SUPERSPEED if blen >= 10 => {
                        info.ss_attr = buf[i + 3];
                        info.ss_speeds = u16::from_le_bytes([buf[i + 4], buf[i + 5]]);
                        info.ss_func = buf[i + 6];
                        info.u1_lat = buf[i + 7];
                        info.u2_lat = u16::from_le_bytes([buf[i + 8], buf[i + 9]]);
                        info.has_ss = true;
                        // Max Exit Latency is a 16-bit microsecond field; the
                        // larger of U1/U2 is the conservative value.
                        info.max_exit = (info.u1_lat as u16).max(info.u2_lat);
                    }
                    _ => {}
                }
            }
            i += blen;
        }
        Ok(info)
    }

    fn get_config_descriptor(
        &mut self,
        di: usize,
    ) -> Result<([u8; 512], usize), UsbError> {
        let n = self.control_in_retry(
            di,
            Setup::new(0x80, REQ_GET_DESCRIPTOR, (DT_CONFIG << 8) | 0, 0, 9),
        )?;
        if n < 9 {
            return Err(UsbError::Short);
        }
        let mut head = [0u8; 9];
        unsafe {
            self.ctl_copy_out(&mut head, 9);
        }
        let total = u16::from_le_bytes([head[2], head[3]]) as usize;
        let total = total.clamp(9, 512);
        let n = self.control_in_retry(
            di,
            Setup::new(
                0x80,
                REQ_GET_DESCRIPTOR,
                (DT_CONFIG << 8) | 0,
                0,
                total as u16,
            ),
        )?;
        if n < 9 {
            return Err(UsbError::Short);
        }
        let mut cfg = [0u8; 512];
        unsafe {
            self.ctl_copy_out(&mut cfg, n.min(512));
        }
        Ok((cfg, n.min(512)))
    }

    fn enumerate_device(
        &mut self,
        parent: u8,
        parent_port: u8,
        root_port: u8,
        route: u32,
        tier: u8,
        speed: u8,
        link_state: u8,
    ) -> Result<(), UsbError> {
        let Some(di) = self.alloc_device() else {
            return Err(UsbError::NoMemory);
        };
        self.stage = "enable slot";
        let slot = self.enable_slot()?;
        self.stage = "DMA allocation";
        let dev_ctx = alloc_dma_page()?;
        let ep0_pa = alloc_dma_page()?;
        unsafe {
            zero_page(dev_ctx);
            zero_page(ep0_pa);
        }
        let ep0 = unsafe { Ring::init(ep0_pa, EP0_TRBS - 1) };
        unsafe {
            write_volatile((self.dcbaa_pa + slot as u64 * 8) as *mut u64, dev_ctx);
        }
        self.devices[di] = UsbDev::empty();
        self.devices[di].used = true;
        self.devices[di].slot = slot;
        self.devices[di].port = root_port;
        self.devices[di].parent = parent;
        self.devices[di].parent_port = parent_port;
        self.devices[di].route = route;
        self.devices[di].tier = tier;
        self.devices[di].speed = speed;
        self.devices[di].link_state = link_state;
        self.devices[di].dev_ctx_pa = dev_ctx;
        self.devices[di].ep0 = ep0;
        self.devices[di].ep0_maxp = match speed {
            1 => 8,
            2 => 8,
            3 => 64,
            4 | 5 => 512,
            _ => 8,
        };
        if parent != ROOT_PARENT {
            let p = self.devices[parent as usize];
            // A low/full-speed device behind a high-speed hub needs the hub
            // slot/port in the xHCI TT fields; a full-speed hub has no TT.
            if p.speed == 3 && speed < 3 {
                self.devices[di].tt_slot = p.slot;
                self.devices[di].tt_port = parent_port;
            }
        }
        self.stage = "address device";
        if let Err(e) = self.address_device(di) {
            self.devices[di].used = false;
            let _ = self.command(10, slot, 0, 0); // Disable Slot, best effort
            return Err(e);
        }
        self.stage = "device descriptor";
        let dd = match self.get_device_descriptor(di) {
            Ok(dd) => dd,
            Err(e) => {
                self.devices[di].used = false;
                let _ = self.command(10, slot, 0, 0);
                return Err(e);
            }
        };
        self.devices[di].vid = u16::from_le_bytes([dd[8], dd[9]]);
        self.devices[di].pid = u16::from_le_bytes([dd[10], dd[11]]);
        self.devices[di].bcd_usb = u16::from_le_bytes([dd[2], dd[3]]);
        self.devices[di].class = dd[4];
        self.devices[di].subclass = dd[5];
        self.devices[di].protocol = dd[6];
        let bcd = self.devices[di].bcd_usb;
        kprintln!(
            "  usb: device {:04x}:{:04x} on root port {} route {:#x}, {}, link {}, bcdUSB {}.{:02x}, slot {}",
            self.devices[di].vid,
            self.devices[di].pid,
            root_port,
            route,
            speed_name(speed),
            pls_name(link_state),
            bcd >> 8,
            bcd & 0xff,
            slot
        );
        if speed_is_superspeed(speed) {
            self.stage = "BOS descriptor";
            match self.get_bos(di) {
                Ok(bos) => {
                    self.devices[di].bos_valid = true;
                    self.devices[di].bos_len = bos.total;
                    self.devices[di].bos_caps = bos.caps;
                    self.devices[di].bos_usb2_attr = bos.usb2_attr;
                    self.devices[di].bos_ss_speeds = bos.ss_speeds;
                    self.devices[di].bos_ss_func = bos.ss_func;
                    self.devices[di].bos_u1_lat = bos.u1_lat;
                    self.devices[di].bos_u2_lat = bos.u2_lat;
                    self.devices[di].max_exit_latency = bos.max_exit;
                    kprintln!(
                        "  usb: BOS {} bytes, {} cap(s), USB2-ext attr {:#010x}, SS speeds {:#06x} func {}, U1 {} us, U2 {} us, max exit {} us",
                        bos.total,
                        bos.caps,
                        bos.usb2_attr,
                        bos.ss_speeds,
                        bos.ss_func,
                        bos.u1_lat,
                        bos.u2_lat,
                        bos.max_exit
                    );
                }
                Err(e) => kprintln!(
                    "  usb: BOS read failed on root port {} route {:#x}: {} (continuing)",
                    root_port,
                    route,
                    e.name()
                ),
            }
        }

        self.stage = "configuration descriptor";
        let (cfg, n) = match self.get_config_descriptor(di) {
            Ok(v) => v,
            Err(e) => {
                self.devices[di].used = false;
                let _ = self.command(10, slot, 0, 0);
                return Err(e);
            }
        };
        let info = parse_config(&cfg[..n]);
        let bot = parse_bot_config(&cfg[..n]);
        let hub_iface = parse_hub_config(&cfg[..n]);
        if info.is_some() && bot.is_some() {
            kprintln!(
                "  usb: device {:04x}:{:04x} on root port {} route {:#x} has both HID and BOT interfaces; HID only (composite not supported)",
                self.devices[di].vid,
                self.devices[di].pid,
                root_port,
                route
            );
        }
        if dd[4] == USB_CLASS_HUB || hub_iface.is_some() {
            self.stage = "hub setup";
            let result = self.configure_hub(di, &cfg[..n]);
            self.ndev += 1;
            if let Err(e) = result {
                kprintln!(
                    "  xhci: hub on root port {} route {:#x} setup failed: {}",
                    root_port,
                    route,
                    e.name()
                );
                self.devices[di].used = false;
                let _ = self.command(TRB_DISABLE_SLOT, slot, 0, 0);
                self.ndev = self.ndev.saturating_sub(1);
                ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(());
        }
        // AR9271 WiFi.  Match the USB id table first, then require the exact
        // vendor interface/endpoint shape.  A malformed or unsupported AR9271
        // interface is reported and its slot disabled rather than left in a
        // half-claimed state.  The AR7010 shares the HTC protocol but uses a
        // different firmware download base, so M0 rejects it explicitly.
        match wifi::classify_device(self.devices[di].vid, self.devices[di].pid) {
            wifi::Chip::Ar9271 => {
                self.ndev += 1;
                self.stage = "wifi interface";
                match wifi::parse_config(&cfg[..n]) {
                    Ok(wcfg) => {
                        self.stage = "wifi setup";
                        if let Err(e) = self.configure_wifi(di, &wcfg) {
                            kprintln!(
                                "  xhci: AR9271 on root port {} route {:#x} setup failed: {}",
                                root_port,
                                route,
                                e.name()
                            );
                            self.devices[di].used = false;
                            let _ = self.command(TRB_DISABLE_SLOT, slot, 0, 0);
                            self.ndev = self.ndev.saturating_sub(1);
                            ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(pe) => {
                        kprintln!(
                            "  usb: AR9271 {:04x}:{:04x} on root port {} route {:#x}: {} (ignored)",
                            self.devices[di].vid,
                            self.devices[di].pid,
                            root_port,
                            route,
                            pe.name()
                        );
                        self.devices[di].used = false;
                        let _ = self.command(TRB_DISABLE_SLOT, slot, 0, 0);
                        self.ndev = self.ndev.saturating_sub(1);
                    }
                }
                return Ok(());
            }
            wifi::Chip::Ar7010 => {
                kprintln!(
                    "  usb: AR7010 {:04x}:{:04x} on root port {} route {:#x} is not supported by WiFi M0 (AR9271 only)",
                    self.devices[di].vid,
                    self.devices[di].pid,
                    root_port,
                    route
                );
                self.ndev += 1;
                return Ok(());
            }
            _ => {}
        }

        if info.is_none() {
            if let Some(bot) = bot {
                self.devices[di].iface = bot.iface;
                self.devices[di].i_class = bot.iface_class;
                self.devices[di].i_subclass = bot.iface_subclass;
                self.devices[di].i_protocol = bot.iface_protocol;
                self.devices[di].config_value = bot.config_value;
                self.devices[di].ep_addr = bot.in_addr;
                self.devices[di].ss_burst = bot.in_burst.max(bot.out_burst);
                self.devices[di].ss_bpi = bot.in_bpi;
                self.devices[di].ss_attr = 0;
                if bot.in_burst != 0 || bot.out_burst != 0 {
                    kprintln!(
                        "  usb: SuperSpeed BOT endpoint companions: IN max burst {}, OUT max burst {}, bytes/interval {}/{}",
                        bot.in_burst,
                        bot.out_burst,
                        bot.in_bpi,
                        bot.out_bpi
                    );
                }
                let result = self.configure_storage(di, &bot);
                self.ndev += 1;
                if let Err(e) = result {
                    kprintln!(
                        "  xhci: root port {} route {:#x} mass storage setup failed: {}",
                        root_port,
                        route,
                        e.name()
                    );
                    ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
                }
                return Ok(());
            }
        }
        let Some(info) = info else {
            kprintln!(
                "  usb: device {:04x}:{:04x} on root port {} route {:#x} has no HID, BOT or hub interface (ignored)",
                self.devices[di].vid,
                self.devices[di].pid,
                root_port,
                route
            );
            self.ndev += 1;
            return Ok(());
        };

        self.devices[di].iface = info.iface;
        self.devices[di].i_class = info.iface_class;
        self.devices[di].i_subclass = info.iface_subclass;
        self.devices[di].i_protocol = info.iface_protocol;
        self.devices[di].config_value = info.config_value;
        self.devices[di].ep_addr = info.ep_addr;
        self.devices[di].ep_maxp = info.ep_maxp;
        self.devices[di].ss_burst = info.ss_burst;
        self.devices[di].ss_bpi = info.ss_bpi;
        self.devices[di].ss_attr = info.ss_attr;
        if info.ss_burst != 0 || info.ss_bpi != 0 {
            kprintln!(
                "  usb: SuperSpeed interrupt endpoint companion: max burst {}, bytes/interval {}",
                info.ss_burst,
                info.ss_bpi
            );
        }
        let interval = if speed >= 3 {
            info.ep_interval.saturating_sub(1).max(1).min(15)
        } else {
            info.ep_interval.max(1)
        };
        self.devices[di].ep_interval = interval;
        let epnum = info.ep_addr & 0x0f;
        let dci = epnum * 2 + if info.ep_addr & 0x80 != 0 { 1 } else { 0 };
        self.devices[di].ep_dci = dci;

        let mut kind = usb_hid::HID_NONE;
        let mut layout = HidLayout::empty();
        match info.iface_class {
            3 => {
                if info.iface_protocol == 1 {
                    kind = usb_hid::HID_KEYBOARD;
                } else if info.iface_protocol == 2 {
                    kind = usb_hid::HID_MOUSE;
                } else if info.report_len != 0 {
                    self.stage = "HID report descriptor";
                    let want = (info.report_len as usize).min(256);
                    match self.control_in(
                        di,
                        Setup::new(
                            0x81,
                            REQ_GET_DESCRIPTOR,
                            (DT_HID_REPORT << 8) | 0,
                            info.iface as u16,
                            want as u16,
                        ),
                    ) {
                        Ok(rn) if rn > 0 => {
                            let mut rd = [0u8; 256];
                            unsafe {
                                self.ctl_copy_out(&mut rd, rn.min(256));
                            }
                            layout = usb_hid::parse_report_descriptor(&rd[..rn.min(256)]);
                            if layout.valid {
                                if layout.x_relative || layout.y_relative {
                                    kind = usb_hid::HID_MOUSE;
                                } else {
                                    kind = usb_hid::HID_TABLET;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if kind == usb_hid::HID_NONE && info.iface_class == 3 {
            kprintln!(
                "  usb: HID device {:04x}:{:04x} root port {} route {:#x} protocol {} is not a boot keyboard/mouse (ignored)",
                self.devices[di].vid,
                self.devices[di].pid,
                root_port,
                route,
                info.iface_protocol
            );
            self.ndev += 1;
            return Ok(());
        }
        if kind == usb_hid::HID_NONE {
            kprintln!(
                "  usb: device {:04x}:{:04x} root port {} route {:#x} class {:02x}/{:02x}/{:02x} (no HID, ignored)",
                self.devices[di].vid,
                self.devices[di].pid,
                root_port,
                route,
                self.devices[di].class,
                self.devices[di].subclass,
                self.devices[di].protocol
            );
            self.ndev += 1;
            return Ok(());
        }

        // Put the device in its single configuration.
        self.stage = "set configuration";
        if let Err(e) = self.control_out(
            di,
            Setup::new(
                0x00,
                REQ_SET_CONFIGURATION,
                info.config_value as u16,
                0,
                0,
            ),
        ) {
            self.devices[di].used = false;
            let _ = self.command(10, slot, 0, 0);
            return Err(e);
        }
        if kind != usb_hid::HID_TABLET {
            // Boot protocol; ignore STALL because the endpoint descriptor
            // still tells us the report layout.
            let _ = self.control_out(
                di,
                Setup::new(0x21, REQ_SET_PROTOCOL, 0, info.iface as u16, 0),
            );
        }
        let _ = self.control_out(
            di,
            Setup::new(0x21, REQ_SET_IDLE, 0, info.iface as u16, 0),
        );

        let ep_ring_pa = match alloc_dma_page() {
            Ok(p) => p,
            Err(e) => {
                self.devices[di].used = false;
                let _ = self.command(10, slot, 0, 0);
                return Err(e);
            }
        };
        let report_pa = match alloc_dma_page() {
            Ok(p) => p,
            Err(e) => {
                self.devices[di].used = false;
                let _ = self.command(10, slot, 0, 0);
                return Err(e);
            }
        };
        unsafe {
            zero_page(ep_ring_pa);
            zero_page(report_pa);
        }
        self.devices[di].ep_ring_pa = ep_ring_pa;
        self.devices[di].ep_ring = unsafe { Ring::init(ep_ring_pa, HID_TRBS) };
        self.devices[di].report_pa = report_pa;
        self.devices[di].layout = layout;
        self.stage = "configure endpoint";
        if let Err(e) = self.configure_hid_endpoint(di) {
            self.devices[di].used = false;
            let _ = self.command(10, slot, 0, 0);
            return Err(e);
        }
        self.devices[di].kind = kind;
        // Keep the endpoint pipe full; polling drains and re-arms slots.
        self.stage = "interrupt queue";
        for _ in 0..HID_TRBS {
            self.hid_queue(di);
        }
        self.ndev += 1;

        match kind {
            usb_hid::HID_KEYBOARD => kprintln!(
                "  usb: HID keyboard ready (root port {}, route {:#x}, {}, slot {}, {:04x}:{:04x})",
                root_port,
                route,
                speed_name(speed),
                slot,
                self.devices[di].vid,
                self.devices[di].pid
            ),
            usb_hid::HID_MOUSE => kprintln!(
                "  usb: HID mouse ready (root port {}, route {:#x}, {}, slot {}, {:04x}:{:04x})",
                root_port,
                route,
                speed_name(speed),
                slot,
                self.devices[di].vid,
                self.devices[di].pid
            ),
            usb_hid::HID_TABLET => kprintln!(
                "  usb: HID tablet ready (root port {}, route {:#x}, {}, slot {}, {:04x}:{:04x})",
                root_port,
                route,
                speed_name(speed),
                slot,
                self.devices[di].vid,
                self.devices[di].pid
            ),
            _ => {}
        }
        Ok(())
    }
}

struct BosInfo {
    total: u8,
    caps: u8,
    has_usb2: bool,
    usb2_attr: u32,
    has_ss: bool,
    ss_attr: u8,
    ss_speeds: u16,
    ss_func: u8,
    u1_lat: u8,
    u2_lat: u16,
    max_exit: u16,
}

impl BosInfo {
    const fn empty() -> Self {
        BosInfo {
            total: 0,
            caps: 0,
            has_usb2: false,
            usb2_attr: 0,
            has_ss: false,
            ss_attr: 0,
            ss_speeds: 0,
            ss_func: 0,
            u1_lat: 0,
            u2_lat: 0,
            max_exit: 0,
        }
    }
}

struct ConfigInfo {
    config_value: u8,
    iface: u8,
    iface_class: u8,
    iface_subclass: u8,
    iface_protocol: u8,
    report_len: u16,
    ep_addr: u8,
    ep_maxp: u16,
    ep_interval: u8,
    ss_burst: u8,
    ss_bpi: u16,
    ss_attr: u8,
}

/// Walk a configuration descriptor and return the first HID interface with an
/// interrupt IN endpoint.  Handles multi-interface configurations and the
/// SuperSpeed endpoint companion descriptor (type 0x30) that follows the
/// endpoint it describes on USB 3.x devices.
fn parse_config(cfg: &[u8]) -> Option<ConfigInfo> {
    if cfg.len() < 9 || cfg[1] != DT_CONFIG as u8 {
        return None;
    }
    let total = u16::from_le_bytes([cfg[2], cfg[3]]) as usize;
    let len = total.min(cfg.len());
    let config_value = cfg[5];
    let mut i = 0usize;
    let mut best: Option<ConfigInfo> = None;
    let mut cur: Option<ConfigInfo> = None;
    // 0 = no preceding endpoint, 1 = the selected interrupt IN endpoint,
    // 2 = some other endpoint.  A companion applies only to case 1.
    let mut last_ep: u8 = 0;
    while i + 2 <= len {
        let blen = cfg[i] as usize;
        let btype = cfg[i + 1];
        if blen < 2 || i + blen > len {
            break;
        }
        match btype {
            DT_INTERFACE => {
                if let Some(c) = cur.take() {
                    if best.is_none() && c.iface_class == 3 && c.ep_addr != 0 {
                        best = Some(c);
                    }
                }
                last_ep = 0;
                if blen >= 9 {
                    cur = Some(ConfigInfo {
                        config_value,
                        iface: cfg[i + 2],
                        iface_class: cfg[i + 5],
                        iface_subclass: cfg[i + 6],
                        iface_protocol: cfg[i + 7],
                        report_len: 0,
                        ep_addr: 0,
                        ep_maxp: 0,
                        ep_interval: 0,
                        ss_burst: 0,
                        ss_bpi: 0,
                        ss_attr: 0,
                    });
                }
            }
            DT_HID => {
                if let Some(c) = cur.as_mut() {
                    if blen >= 9 {
                        c.report_len = u16::from_le_bytes([cfg[i + 7], cfg[i + 8]]);
                    }
                }
            }
            DT_ENDPOINT => {
                last_ep = 2;
                if let Some(c) = cur.as_mut() {
                    if blen >= 7 && c.ep_addr == 0 {
                        let addr = cfg[i + 2];
                        let attrs = cfg[i + 3];
                        if attrs & 0x03 == 3 && addr & 0x80 != 0 {
                            c.ep_addr = addr;
                            c.ep_maxp =
                                u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]) & 0x07ff;
                            c.ep_interval = cfg[i + 6];
                            last_ep = 1;
                        }
                    }
                }
            }
            DT_SS_EP_COMPANION => {
                if last_ep == 1 {
                    if let Some(c) = cur.as_mut() {
                        if blen >= 6 {
                            c.ss_burst = cfg[i + 2];
                            c.ss_attr = cfg[i + 3];
                            c.ss_bpi = u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]);
                        }
                    }
                }
            }
            _ => {}
        }
        i += blen;
    }
    if let Some(c) = cur.take() {
        if best.is_none() && c.iface_class == 3 && c.ep_addr != 0 {
            best = Some(c);
        }
    }
    let c = best?;
    if c.ep_maxp == 0 {
        return None;
    }
    Some(c)
}

/// One BOT mass-storage interface: class 0x08, subclass 0x06 (SCSI
/// transparent), protocol 0x50 (Bulk-Only Transport), with one bulk IN and
/// one bulk OUT endpoint.  Only the first such interface is used.
struct BotInfo {
    config_value: u8,
    iface: u8,
    iface_class: u8,
    iface_subclass: u8,
    iface_protocol: u8,
    in_addr: u8,
    in_maxp: u16,
    out_addr: u8,
    out_maxp: u16,
    in_burst: u8,
    out_burst: u8,
    in_bpi: u16,
    out_bpi: u16,
}

fn parse_bot_config(cfg: &[u8]) -> Option<BotInfo> {
    if cfg.len() < 9 || cfg[1] != DT_CONFIG as u8 {
        return None;
    }
    let total = u16::from_le_bytes([cfg[2], cfg[3]]) as usize;
    let len = total.min(cfg.len());
    let config_value = cfg[5];
    let mut i = 0usize;
    let mut cur: Option<BotInfo> = None;
    // 0 = none, 1 = the bulk IN endpoint, 2 = the bulk OUT endpoint.
    let mut last_ep: u8 = 0;
    while i + 2 <= len {
        let blen = cfg[i] as usize;
        let btype = cfg[i + 1];
        if blen < 2 || i + blen > len {
            break;
        }
        match btype {
            DT_INTERFACE => {
                if let Some(c) = cur.take() {
                    if c.in_addr != 0 && c.out_addr != 0 {
                        return Some(c);
                    }
                }
                last_ep = 0;
                if blen >= 9
                    && cfg[i + 5] == USB_CLASS_MASS_STORAGE
                    && cfg[i + 6] == MS_SUBCLASS_SCSI
                    && cfg[i + 7] == MS_PROTOCOL_BOT
                    && cfg[i + 3] == 0
                {
                    cur = Some(BotInfo {
                        config_value,
                        iface: cfg[i + 2],
                        iface_class: cfg[i + 5],
                        iface_subclass: cfg[i + 6],
                        iface_protocol: cfg[i + 7],
                        in_addr: 0,
                        in_maxp: 0,
                        out_addr: 0,
                        out_maxp: 0,
                        in_burst: 0,
                        out_burst: 0,
                        in_bpi: 0,
                        out_bpi: 0,
                    });
                }
            }
            DT_ENDPOINT => {
                last_ep = 0;
                if let Some(c) = cur.as_mut() {
                    if blen >= 7 && cfg[i + 3] & 0x03 == 2 {
                        let addr = cfg[i + 2];
                        let maxp = u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]) & 0x07ff;
                        if addr & 0x80 != 0 {
                            if c.in_addr == 0 && maxp != 0 && maxp <= 1024 {
                                c.in_addr = addr;
                                c.in_maxp = maxp;
                                last_ep = 1;
                            }
                        } else if c.out_addr == 0 && maxp != 0 && maxp <= 1024 {
                            c.out_addr = addr;
                            c.out_maxp = maxp;
                            last_ep = 2;
                        }
                    }
                }
            }
            DT_SS_EP_COMPANION => {
                if let Some(c) = cur.as_mut() {
                    if blen >= 6 {
                        let burst = cfg[i + 2];
                        let bpi = u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]);
                        if last_ep == 1 {
                            c.in_burst = burst;
                            c.in_bpi = bpi;
                        } else if last_ep == 2 {
                            c.out_burst = burst;
                            c.out_bpi = bpi;
                        }
                    }
                }
            }
            _ => {}
        }
        i += blen;
    }
    if let Some(c) = cur.take() {
        if c.in_addr != 0 && c.out_addr != 0 {
            return Some(c);
        }
    }
    None
}

/// Hub interface (class 0x09) in a configuration descriptor.
#[derive(Clone, Copy)]
struct HubInfo {
    config_value: u8,
    iface: u8,
}

fn parse_hub_config(cfg: &[u8]) -> Option<HubInfo> {
    if cfg.len() < 9 || cfg[1] != DT_CONFIG as u8 {
        return None;
    }
    let total = u16::from_le_bytes([cfg[2], cfg[3]]) as usize;
    let len = total.min(cfg.len());
    let config_value = cfg[5];
    let mut i = 0usize;
    while i + 2 <= len {
        let blen = cfg[i] as usize;
        let btype = cfg[i + 1];
        if blen < 2 || i + blen > len {
            break;
        }
        if btype == DT_INTERFACE && blen >= 9 && cfg[i + 5] == USB_CLASS_HUB {
            return Some(HubInfo {
                config_value,
                iface: cfg[i + 2],
            });
        }
        i += blen;
    }
    None
}

/// Walk the xHCI Extended Capabilities list and decode every Supported
/// Protocol capability (ID 2).  The returned major revision is what
/// classifies ports as USB 2.0 or USB 3.x; QEMU's qemu-xhci reports USB 3.0
/// at ports 1..4 and USB 2.0 at ports 5..8 (SS-first layout).
fn parse_protocol_caps(
    mmio: *mut u8,
    hcc: u32,
    max_ports: u8,
    out: &mut [ProtocolInfo; MAX_PROTOCOLS],
) -> usize {
    let mut n = 0usize;
    let xecp = ((hcc >> 16) & 0xffff) as u32;
    if xecp == 0 {
        return 0;
    }
    let mut off = xecp;
    let mut guard = 0;
    while off != 0 && guard < 64 {
        let dw0 = unsafe { rd32(mmio, off.wrapping_mul(4)) };
        let id = dw0 & 0xff;
        let next = (dw0 >> 8) & 0xff;
        if id == XCAP_SUPPORTED_PROTOCOL && n < MAX_PROTOCOLS {
            let base = off.wrapping_mul(4);
            // dword 1 is the four-character protocol name ("USB "); dword 2
            // carries Port Offset[7:0], Port Count[15:8] and Protocol
            // Defined[31:16].
            let dw2 = unsafe { rd32(mmio, base.wrapping_add(8)) };
            let major = ((dw0 >> 24) & 0xff) as u8;
            let minor = ((dw0 >> 16) & 0xff) as u8;
            let port_offset = (dw2 & 0xff) as u8;
            let port_count = ((dw2 >> 8) & 0xff) as u8;
            let defined = ((dw2 >> 16) & 0xffff) as u16;
            let end = port_offset as u16 + port_count as u16;
            if (major == 2 || major == 3)
                && port_count != 0
                && port_offset != 0
                && end <= max_ports as u16 + 1
            {
                out[n] = ProtocolInfo {
                    used: true,
                    major,
                    minor,
                    port_offset,
                    port_count,
                    defined,
                };
                n += 1;
            }
        }
        guard += 1;
        if next == 0 {
            break;
        }
        off = off.wrapping_add(next);
    }
    n
}

unsafe fn bring_up(dev: &PciDevice) -> Result<(), (&'static str, UsbError)> {
    pci::enable_device(dev);
    let bar = dev.bar[0];
    if bar == 0 {
        return Err(("BAR0", UsbError::NoDevice));
    }
    let size = if dev.bar_size[0] != 0 {
        dev.bar_size[0] as u64
    } else {
        0x1_0000
    };
    if size == 0 || size > 16 * 1024 * 1024 {
        return Err(("BAR0 size", UsbError::NoDevice));
    }
    let Some(bar_end) = bar.checked_add(size) else {
        return Err(("BAR0 range", UsbError::NoDevice));
    };
    if bar_end > (1u64 << 52) {
        return Err(("BAR0 range", UsbError::NoDevice));
    }
    let pages = ((size + 4095) / 4096).max(1).min(4096);
    let mut p = 0;
    while p < pages {
        let Some(pa) = (bar & !0xfff).checked_add(p * 4096) else {
            return Err(("BAR mapping", UsbError::MapFailed));
        };
        if pa >= (1u64 << 52) {
            return Err(("BAR mapping", UsbError::MapFailed));
        }
        if !vmm::map_page(
            vmm::kernel_pml4_phys(),
            DEVICE_WINDOW + p * 4096,
            pa,
            vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
            || pmm::alloc_zeroed_page(),
        ) {
            return Err(("BAR mapping", UsbError::MapFailed));
        }
        p += 1;
    }
    vmm::flush_tlb();

    let mmio = DEVICE_WINDOW as *mut u8;
    // Read the combined CAPLENGTH/HCIVERSION dword in one 32-bit access:
    // QEMU and some real controllers do not implement 16-bit access at +2.
    let cap0 = rd32(mmio, 0);
    let caplen = (cap0 & 0xff) as u8;
    let version = (cap0 >> 16) as u16;
    let hcs1 = rd32(mmio, CAP_HCSPARAMS1);
    let hcs2 = rd32(mmio, CAP_HCSPARAMS2);
    let hcc = rd32(mmio, CAP_HCCPARAMS1);
    let dboff = rd32(mmio, CAP_DBOFF);
    let rtoff = rd32(mmio, CAP_RTOFF);
    let max_slots = (hcs1 & 0xff) as u8;
    let max_ports = ((hcs1 >> 24) & 0xff) as u8;
    if caplen < 0x40 || caplen as u32 > 0x100 || version < 0x0090 {
        return Err(("capability registers", UsbError::BadDescriptor));
    }
    // Register offsets come from the device.  Reject any that fall outside
    // the BAR we just mapped instead of dereferencing an adjacent window.
    if caplen as u64 > size || rtoff as u64 >= size || dboff as u64 + 8 > size {
        return Err(("register offsets", UsbError::BadDescriptor));
    }
    if max_slots == 0 || max_ports == 0 {
        return Err(("capability registers", UsbError::BadDescriptor));
    }
    if hcc & HCC_64BIT_ADDR == 0 {
        DMA_64BIT.store(false, Ordering::Relaxed);
    }
    let ctx_size = if hcc & HCC_64BYTE_CONTEXT != 0 {
        64u32
    } else {
        32u32
    };
    let max_slots_en = max_slots.min(64);

    let c = &mut *core::ptr::addr_of_mut!(CTRL);
    c.mmio = mmio;
    c.op = mmio.add(caplen as usize);
    c.rt = mmio.add(rtoff as usize);
    c.db = mmio.add(dboff as usize) as *mut u32;
    c.caplen = caplen;
    c.version = version;
    c.max_ports = max_ports;
    c.max_slots = max_slots;
    c.max_slots_en = max_slots_en;
    c.ctx_size = ctx_size;
    c.hcc = hcc;

    c.legacy_handoff();

    c.nprotocols = parse_protocol_caps(mmio, hcc, max_ports, &mut c.protocols);
    let mut usb3_ports = 0u16;
    for p in &c.protocols[..c.nprotocols.min(MAX_PROTOCOLS)] {
        if p.major >= 3 {
            usb3_ports = usb3_ports.saturating_add(p.port_count as u16);
        }
        kprintln!(
            "  xhci: supported protocol USB {}.{} at ports {}..={} ({} ports, defined {:#06x})",
            p.major,
            p.minor,
            p.port_offset,
            p.port_offset as u16 + p.port_count as u16 - 1,
            p.port_count,
            p.defined
        );
    }
    if c.nprotocols == 0 {
        kprintln!(
            "  xhci: no Supported Protocol capabilities; ports are treated as USB2 unless CAS forces a warm reset"
        );
    }

    kprintln!(
        "  xhci: controller {}.{}, {} ports, {} slots, {}-byte contexts, {} USB3 port(s)",
        version >> 8,
        (version >> 4) & 0xf,
        max_ports,
        max_slots,
        ctx_size,
        usb3_ports
    );

    c.reset().map_err(|e| ("controller reset", e))?;
    c.stage = "ring allocation";

    let dcbaa = alloc_dma_page().map_err(|e| ("DCBAA allocation", e))?;
    let cmd_pa = alloc_dma_page().map_err(|e| ("command ring allocation", e))?;
    let in_ctx = alloc_dma_page().map_err(|e| ("input context allocation", e))?;
    zero_page(dcbaa);
    zero_page(cmd_pa);
    zero_page(in_ctx);
    c.dcbaa_pa = dcbaa;
    c.in_ctx_pa = in_ctx;
    c.cmd = Ring::init(cmd_pa, CMD_TRBS - 1);

    // Optional scratchpad buffers (required by some real controllers).
    let nsp = ((((hcs2 >> 21) & 0x1f) << 5) | ((hcs2 >> 27) & 0x1f)) as usize;
    if nsp > 0 {
        let pages = (nsp * 8 + 4095) / 4096;
        let arr = alloc_dma_pages(pages).map_err(|e| ("scratchpad array", e))?;
        zero_page(arr);
        let mut i = 0;
        while i < nsp {
            let page = alloc_dma_page().map_err(|e| ("scratchpad buffer", e))?;
            write_volatile((arr + i as u64 * 8) as *mut u64, page);
            i += 1;
        }
        write_volatile(dcbaa as *mut u64, arr);
        c.scratch_pa = arr;
        c.scratch_pages = pages;
    }

    c.event_init().map_err(|e| ("event ring", e))?;

    // Program the controller while halted, then run it.
    c.opw64(OP_DCBAAP, dcbaa);
    c.opw64(OP_CRCR, c.cmd.pa | 1);
    c.opw32(OP_CONFIG, max_slots_en as u32);
    fence(Ordering::SeqCst);
    c.opw32(OP_USBCMD, CMD_RUN);
    c.stage = "controller run";
    if !wait_until(|| c.opr32(OP_USBSTS) & STS_HCH == 0, 1000) {
        return Err(("controller run", UsbError::Timeout));
    }

    for port in 1..=max_ports {
        if !c.port_power(port) {
            continue;
        }
        let sc = c.port_read(port);
        if sc & PORT_CCS == 0 {
            continue;
        }
        if sc & PORT_OCA != 0 {
            kprintln!("  usb: port {} over-current, skipped", port);
            continue;
        }
        let (speed, link_state) = match c.reset_port(port) {
            Ok(v) => v,
            Err(e) => {
                kprintln!("  xhci: port {} reset failed: {}", port, e.name());
                ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        if speed == 0 {
            kprintln!("  xhci: port {} has no valid speed after reset", port);
            continue;
        }
        kprintln!(
            "  usb: port {} enabled, {} (id {}), link {}",
            port,
            speed_name(speed),
            speed,
            pls_name(link_state)
        );
        match c.enumerate_device(ROOT_PARENT, 0, port, 0, 1, speed, link_state) {
            Ok(()) => {}
            Err(e) => {
                kprintln!(
                    "  xhci: port {} {} failed: {}",
                    port,
                    c.stage,
                    e.name()
                );
                ERROR_COUNT.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    c.present = true;
    PRESENT.store(true, Ordering::SeqCst);
    kprintln!(
        "  xhci: running, {} device(s) on {} port(s)",
        c.ndev,
        max_ports
    );
    Ok(())
}

/// Probe PCI for an xHCI controller and enumerate its root ports.  Called
/// once from `kernel_main` after the TSC is calibrated (the command/event
/// waits need a working millisecond clock).
pub fn init() {
    if INIT_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut list = [PciDevice::empty(); pci::MAX_DEVICES];
    let n = pci::list(&mut list);
    let mut found = None;
    for d in &list[..n] {
        if d.class == 0x0c && d.subclass == 0x03 && d.prog_if == 0x30 {
            found = Some(*d);
            break;
        }
    }
    let Some(dev) = found else {
        kprintln!("  usb: no xHCI controller");
        return;
    };
    match unsafe { bring_up(&dev) } {
        Ok(()) => {}
        Err((stage, e)) => {
            if let UsbError::Command(code) = e {
                kprintln!(
                    "  xhci: bring-up failed at {}: {} (completion code {})",
                    stage,
                    e.name(),
                    code
                );
            } else {
                kprintln!("  xhci: bring-up failed at {}: {}", stage, e.name());
            }
        }
    }
}

pub fn present() -> bool {
    PRESENT.load(Ordering::Relaxed)
}

/// Read-only snapshot of one enumerated USB device, for the synthetic sysfs
/// layer.  `index` is the controller's device slot (0..MAX_DEVS); the root hub
/// is represented by the sysfs layer itself because it has no `UsbDev` entry.
#[derive(Clone, Copy)]
pub struct DevInfo {
    pub slot: u8,
    pub port: u8,
    pub tier: u8,
    pub speed: u8,
    pub bcd_usb: u16,
    pub vid: u16,
    pub pid: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub is_hub: bool,
    pub hub_ports: u8,
    pub config_value: u8,
    pub iface: u8,
}

pub fn device_info(index: usize) -> Option<DevInfo> {
    if !present() || index >= MAX_DEVS {
        return None;
    }
    let c = unsafe { &*core::ptr::addr_of!(CTRL) };
    let d = c.devices[index];
    if !d.used {
        return None;
    }
    Some(DevInfo {
        slot: d.slot,
        port: d.port,
        tier: d.tier,
        speed: d.speed,
        bcd_usb: d.bcd_usb,
        vid: d.vid,
        pid: d.pid,
        class: d.class,
        subclass: d.subclass,
        protocol: d.protocol,
        is_hub: d.is_hub,
        hub_ports: d.hub_ports,
        config_value: d.config_value,
        iface: d.iface,
    })
}

pub fn device_slots() -> usize {
    MAX_DEVS
}

/// Number of root ports on the xHCI controller (the root hub's `bNumPorts`).
pub fn root_ports() -> u8 {
    if !present() {
        return 0;
    }
    unsafe { (*core::ptr::addr_of!(CTRL)).max_ports }
}

/// Linux's sysfs device name for an enumerated device: `1-<rootport>` at tier
/// one, and `parent.<downstream-port>` behind a hub.  The parent chain is the
/// real topology recorded during enumeration.
pub fn device_name(index: usize, out: &mut [u8]) -> Option<usize> {
    if !present() || index >= MAX_DEVS {
        return None;
    }
    let c = unsafe { &*core::ptr::addr_of!(CTRL) };
    if !c.devices[index].used {
        return None;
    }
    let mut tmp = [0u8; 64];
    let n = unsafe { name_into(&*core::ptr::addr_of!(CTRL), index, &mut tmp, 0) }?;
    let n = n.min(out.len());
    out[..n].copy_from_slice(&tmp[..n]);
    Some(n)
}

/// Recursive path builder.  `depth` is a hard recursion bound (the controller
/// admits at most 7 tiers, and the table is fixed), so a corrupt parent link
/// cannot loop forever.
unsafe fn name_into(c: &Controller, index: usize, out: &mut [u8; 64], depth: u8) -> Option<usize> {
    if depth > 7 || index >= MAX_DEVS {
        return None;
    }
    let d = c.devices[index];
    if !d.used {
        return None;
    }
    if d.parent == ROOT_PARENT {
        return Some(format_into(out, format_args!("1-{}", d.port)));
    }
    let n = name_into(c, d.parent as usize, out, depth + 1)?;
    let mut tail = [0u8; 8];
    let t = format_into(&mut tail, format_args!(".{}", d.parent_port));
    if n + t > out.len() {
        return None;
    }
    out[n..n + t].copy_from_slice(&tail[..t]);
    Some(n + t)
}

/// Format into a fixed byte buffer without allocating (the kernel has no
/// `format!`).
fn format_into(out: &mut [u8], args: core::fmt::Arguments) -> usize {
    struct W<'a> {
        buf: &'a mut [u8],
        len: usize,
    }
    impl core::fmt::Write for W<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let room = self.buf.len().saturating_sub(self.len);
            let n = room.min(s.len());
            self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
            self.len += n;
            Ok(())
        }
    }
    let mut w = W { buf: out, len: 0 };
    let _ = core::fmt::write(&mut w, args);
    w.len
}

/// True while an enumerated HID interface of `kind` exists.  Used by the
/// devtmpfs/evdev layer to decide whether `/dev/input/eventN` should appear;
/// hotplug therefore changes future `open` results but not an existing node.
pub fn hid_present(kind: u8) -> bool {
    if !present() || kind == usb_hid::HID_NONE {
        return false;
    }
    let c = unsafe { &*core::ptr::addr_of!(CTRL) };
    for d in c.devices.iter() {
        if d.used && d.kind == kind && !d.is_storage {
            return true;
        }
    }
    false
}

/// Drain the event ring.  Called from the PIT at 1 kHz; it never blocks and
/// only touches the event ring and endpoint state after `PRESENT` is set.
pub fn poll() {
    if !PRESENT.load(Ordering::Relaxed) {
        return;
    }
    let c = unsafe { &mut *core::ptr::addr_of_mut!(CTRL) };
    c.drain_events();
    let ticks = crate::pit::ticks() as u32;
    if c.root_scan || ticks.wrapping_sub(c.last_root_poll) >= ROOT_POLL_TICKS {
        c.root_scan = false;
        c.last_root_poll = ticks;
        c.poll_root_ports();
    }
    if ticks.wrapping_sub(c.last_hub_poll) >= HUB_POLL_TICKS {
        c.last_hub_poll = ticks;
        c.poll_hubs();
    }
    // A stuck event ring shows up as HCE; clear it once and keep polling.
    let sts = c.opr32(OP_USBSTS);
    if sts & (STS_HCE | STS_EINT) != 0 {
        c.opw32(OP_USBSTS, sts & (STS_HCE | STS_EINT));
    }
}

/// Shell `usb` command: the primary machine-checkable evidence on hardware.
pub fn shell_info() {
    if !present() {
        kprintln!("usb: no xHCI controller");
        return;
    }
    let c = unsafe { &*core::ptr::addr_of!(CTRL) };
    let v = c.version;
    kprintln!(
        "xhci: controller {}.{} (HCIVERSION {:#06x}), {} ports, {} slots, {}-byte contexts",
        v >> 8,
        (v >> 4) & 0xf,
        v,
        c.max_ports,
        c.max_slots,
        c.ctx_size
    );
    if c.nprotocols == 0 {
        kprintln!("xhci: supported protocols: none (ports treated as USB2 by default)");
    } else {
        for p in &c.protocols[..c.nprotocols.min(MAX_PROTOCOLS)] {
            kprintln!(
                "xhci: supported protocol USB {}.{} ports {}..{} ({} ports, defined {:#06x})",
                p.major,
                p.minor,
                p.port_offset,
                p.port_offset as u16 + p.port_count as u16 - 1,
                p.port_count,
                p.defined
            );
        }
    }
    kprintln!(
        "usb: {} device(s), {} events, {} port change(s), {} error(s)",
        c.ndev,
        EVENT_COUNT.load(Ordering::Relaxed),
        PORT_CHANGES.load(Ordering::Relaxed),
        ERROR_COUNT.load(Ordering::Relaxed)
    );
    for i in 0..MAX_DEVS {
        let d = &c.devices[i];
        if !d.used {
            continue;
        }
        let label = if d.is_hub {
            "hub"
        } else if d.storage_ok {
            "mass storage"
        } else if d.is_storage {
            "mass storage (not registered)"
        } else if d.is_wifi {
            if d.wifi_ok {
                "AR9271 WiFi M0"
            } else {
                "AR9271 WiFi (not claimed)"
            }
        } else {
            hid_name(d.kind)
        };
        kprintln!(
            "  idx {} addr {} port {} {} {:04x}:{:04x} class {:02x}/{:02x}/{:02x} route {:#x} parent {}:{} iface {:02x}/{:02x}/{:02x} {} ep=0x{:02x} events={} bcdUSB {}.{:02x} link {}",
            i,
            d.slot,
            d.port,
            speed_name(d.speed),
            d.vid,
            d.pid,
            d.class,
            d.subclass,
            d.protocol,
            d.route,
            if d.parent == ROOT_PARENT { 0xFFu32 } else { d.parent as u32 },
            d.parent_port,
            d.i_class,
            d.i_subclass,
            d.i_protocol,
            label,
            d.ep_addr,
            DEV_EVENTS[i].load(Ordering::Relaxed),
            d.bcd_usb >> 8,
            d.bcd_usb & 0xff,
            pls_name(d.link_state)
        );
        if d.bos_valid {
            kprintln!(
                "      BOS: {} bytes, {} cap(s), USB2-ext attr {:#010x}, SS speeds {:#06x} func {}, U1 {} us, U2 {} us, max exit {} us",
                d.bos_len,
                d.bos_caps,
                d.bos_usb2_attr,
                d.bos_ss_speeds,
                d.bos_ss_func,
                d.bos_u1_lat,
                d.bos_u2_lat,
                d.max_exit_latency
            );
        }
        if d.ss_burst != 0 {
            kprintln!(
                "      SuperSpeed endpoint: max burst {}, bytes/interval {}",
                d.ss_burst,
                d.ss_bpi
            );
        }
    }
    for i in 0..STORAGE_SLOTS {
        if let Some(s) = storage_snapshot(i) {
            kprintln!(
                "  usb{}: {} {} {} x {}-byte sectors ({} MiB), BOT LUN {}, {} LBA, {} error(s){}",
                i,
                s.vendor(),
                s.product(),
                s.sectors,
                s.sector_size,
                s.sectors.saturating_mul(s.sector_size as u64) / (1024 * 1024),
                s.lun,
                if s.use_lba16 { "64-bit" } else { "32-bit" },
                s.errors,
                if s.offline { ", OFFLINE (mounted removal EBUSY)" } else { "" }
            );
        }
    }
}

/// Shell entry point: `usb`, `usb info`, `usb reset`.
pub fn shell_command(args: &[&str]) {
    match args.first().copied() {
        None | Some("info") => shell_info(),
        Some("reset") => shell_reset(),
        Some("remove") => {
            if let Some(Ok(index)) = args.get(1).map(|s| s.parse::<usize>()) {
                shell_remove(index);
            } else {
                kprintln!("usage: usb remove <device-index>");
            }
        }
        Some(_) => kprintln!("usage: usb [info|reset|remove <index>]"),
    }
}

/// Explicit removal entry point.  A mounted filesystem (or a mounted child of
/// a hub) is refused with EBUSY; physical unplug cannot return to userspace,
/// so the PIT path logs the same condition and marks storage offline.
fn shell_remove(index: usize) {
    if !present() {
        kprintln!("usb: no xHCI controller");
        return;
    }
    let _g = STORAGE_LOCK.lock();
    let c = unsafe { &mut *core::ptr::addr_of_mut!(CTRL) };
    if index >= MAX_DEVS || !c.devices[index].used {
        kprintln!("usb: no device at index {}", index);
        return;
    }
    if c.subtree_has_mounted_storage(index) {
        kprintln!(
            "usb: remove {}: EBUSY (a filesystem is mounted; unmount first)",
            index
        );
        return;
    }
    c.remove_device(index);
}

/// BOT reset + xHCI endpoint reset for every registered storage device.  This
/// is the recovery path used after a STALL or a timed-out bulk transfer; it
/// is also exposed through `usb reset` so the path is testable when nothing
/// has failed yet.
fn shell_reset() {
    if !present() {
        kprintln!("usb: no xHCI controller");
        return;
    }
    let _g = STORAGE_LOCK.lock();
    let c = unsafe { &mut *core::ptr::addr_of_mut!(CTRL) };
    let mut any = false;
    for i in 0..STORAGE_SLOTS {
        let s = unsafe { &mut *core::ptr::addr_of_mut!(STORAGE[i]) };
        if !s.used || s.offline {
            continue;
        }
        any = true;
        let ok = c.bot_recover(s);
        kprintln!(
            "usb{}: reset {} (BOT reset, ClearFeature halt, xHCI endpoint reset), {} prior error(s)",
            i,
            if ok { "complete" } else { "incomplete" },
            s.errors
        );
    }
    if !any {
        kprintln!("usb: no mass-storage device");
    }
}

fn storage_snapshot(index: usize) -> Option<Storage> {
    if index >= STORAGE_SLOTS {
        return None;
    }
    let _g = STORAGE_LOCK.lock();
    let s = unsafe { &*core::ptr::addr_of!(STORAGE[index]) };
    if s.used {
        Some(*s)
    } else {
        None
    }
}

/// Number of storage slots the block layer may probe (holes are skipped).
pub fn storage_slots() -> usize {
    STORAGE_SLOTS
}

/// Record the block-layer device index for a registered storage slot.
pub fn set_block_dev(storage: usize, dev: u8) {
    if storage < STORAGE_SLOTS {
        unsafe {
            (*core::ptr::addr_of_mut!(STORAGE[storage])).block_dev = dev;
        }
    }
}

/// Capacity and native sector size of one registered BOT device.
pub fn storage_info(index: usize) -> Option<StorageInfo> {
    if !present() || index >= STORAGE_SLOTS {
        return None;
    }
    let _g = STORAGE_LOCK.lock();
    let s = unsafe { &*core::ptr::addr_of!(STORAGE[index]) };
    if !s.used || s.offline {
        return None;
    }
    Some(StorageInfo {
        sectors: s.sectors,
        sector_size: s.sector_size,
        read_only: false,
    })
}

fn map_storage_error(s: &Storage, e: UsbError) -> StorageError {
    match e {
        UsbError::NoDevice => StorageError::NoDevice,
        UsbError::StorageFail
            if s.sense_valid && (s.last_sense[2] & 0x0f) == 0x07 =>
        {
            StorageError::ReadOnly
        }
        _ => StorageError::Io,
    }
}

fn log_io_error(s: &Storage, index: usize, op: &str, lba: u64, count: u32, e: UsbError) {
    if s.errors <= 3 {
        kprintln!(
            "usb{}: {} lba {} sectors {} failed: {} (sense {:02x}/{:02x}/{:02x}, {} prior error(s))",
            index,
            op,
            lba,
            count,
            e.name(),
            sense_key(s),
            if s.sense_valid { s.last_sense[12] } else { 0 },
            if s.sense_valid { s.last_sense[13] } else { 0 },
            s.errors
        );
    }
}

/// Read whole 512-byte logical sectors from one USB BOT device.  Requests are
/// split into at most 128-sector (64 KiB) SCSI READ(10)/READ(16) commands, and
/// every LBA is checked against the READ CAPACITY result.
pub fn storage_read(
    index: usize,
    lba: u64,
    count: u32,
    out: &mut [u8],
) -> Result<(), StorageError> {
    if index >= STORAGE_SLOTS {
        return Err(StorageError::NoDevice);
    }
    if count == 0 {
        return Ok(());
    }
    let _g = STORAGE_LOCK.lock();
    let c = unsafe { &mut *core::ptr::addr_of_mut!(CTRL) };
    if !c.present {
        return Err(StorageError::NoDevice);
    }
    let s = unsafe { &mut *core::ptr::addr_of_mut!(STORAGE[index]) };
    if !s.used || s.offline || s.sector_size != 512 {
        return Err(StorageError::NoDevice);
    }
    let bytes = (count as usize)
        .checked_mul(512)
        .ok_or(StorageError::Unsupported)?;
    if out.len() < bytes {
        return Err(StorageError::Unsupported);
    }
    let end = lba.checked_add(count as u64).ok_or(StorageError::OutOfRange)?;
    if end > s.sectors {
        return Err(StorageError::OutOfRange);
    }
    if !s.use_lba16 && end > 0x1_0000_0000u64 {
        return Err(StorageError::OutOfRange);
    }

    let mut done = 0u32;
    while done < count {
        let chunk = (count - done).min(STORAGE_MAX_SECTORS);
        let clba = lba + done as u64;
        let len = chunk * 512;
        let mut cdb = [0u8; 16];
        let n = build_rw_cdb(&mut cdb, clba, chunk, false, s.use_lba16);
        let mut attempt = 0u32;
        loop {
            match c.bot_cmd_ext(s, &cdb[..n], len, true, true) {
                Ok(got) if got == len => break,
                Ok(_) => {
                    s.errors += 1;
                    log_io_error(
                        s,
                        index,
                        "read",
                        clba,
                        chunk,
                        UsbError::Protocol,
                    );
                    return Err(StorageError::Io);
                }
                Err(e) => {
                    if matches!(e, UsbError::StorageFail)
                        && attempt < 2
                        && sense_retryable(s)
                    {
                        attempt += 1;
                        delay_ms(50);
                        continue;
                    }
                    s.errors += 1;
                    log_io_error(s, index, "read", clba, chunk, e);
                    return Err(map_storage_error(s, e));
                }
            }
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                s.data_pa as *const u8,
                out[done as usize * 512..].as_mut_ptr(),
                len as usize,
            );
        }
        done += chunk;
    }
    Ok(())
}

/// Write whole 512-byte logical sectors to one USB BOT device, using the same
/// 128-sector bound and capacity checks as [`storage_read`].  Writes are
/// cached by the device until `storage_flush` (SYNCHRONIZE CACHE(10)).
pub fn storage_write(
    index: usize,
    lba: u64,
    count: u32,
    data: &[u8],
) -> Result<(), StorageError> {
    if index >= STORAGE_SLOTS {
        return Err(StorageError::NoDevice);
    }
    if count == 0 {
        return Ok(());
    }
    let _g = STORAGE_LOCK.lock();
    let c = unsafe { &mut *core::ptr::addr_of_mut!(CTRL) };
    if !c.present {
        return Err(StorageError::NoDevice);
    }
    let s = unsafe { &mut *core::ptr::addr_of_mut!(STORAGE[index]) };
    if !s.used || s.offline || s.sector_size != 512 {
        return Err(StorageError::NoDevice);
    }
    let bytes = (count as usize)
        .checked_mul(512)
        .ok_or(StorageError::Unsupported)?;
    if data.len() < bytes {
        return Err(StorageError::Unsupported);
    }
    let end = lba.checked_add(count as u64).ok_or(StorageError::OutOfRange)?;
    if end > s.sectors {
        return Err(StorageError::OutOfRange);
    }
    if !s.use_lba16 && end > 0x1_0000_0000u64 {
        return Err(StorageError::OutOfRange);
    }

    let mut done = 0u32;
    while done < count {
        let chunk = (count - done).min(STORAGE_MAX_SECTORS);
        let clba = lba + done as u64;
        let len = chunk * 512;
        unsafe {
            core::ptr::copy_nonoverlapping(
                data[done as usize * 512..].as_ptr(),
                s.data_pa as *mut u8,
                len as usize,
            );
        }
        let mut cdb = [0u8; 16];
        let n = build_rw_cdb(&mut cdb, clba, chunk, true, s.use_lba16);
        let mut attempt = 0u32;
        loop {
            match c.bot_cmd_ext(s, &cdb[..n], len, false, true) {
                Ok(got) if got == len => break,
                Ok(_) => {
                    s.errors += 1;
                    log_io_error(s, index, "write", clba, chunk, UsbError::Protocol);
                    return Err(StorageError::Io);
                }
                Err(e) => {
                    if matches!(e, UsbError::StorageFail)
                        && attempt < 2
                        && sense_retryable(s)
                    {
                        attempt += 1;
                        delay_ms(50);
                        continue;
                    }
                    s.errors += 1;
                    log_io_error(s, index, "write", clba, chunk, e);
                    return Err(map_storage_error(s, e));
                }
            }
        }
        done += chunk;
    }
    Ok(())
}

/// Flush the device's write cache with SYNCHRONIZE CACHE(10) (LBA 0, count 0
/// means "all remaining cached blocks").
pub fn storage_flush(index: usize) -> Result<(), StorageError> {
    if index >= STORAGE_SLOTS {
        return Err(StorageError::NoDevice);
    }
    let _g = STORAGE_LOCK.lock();
    let c = unsafe { &mut *core::ptr::addr_of_mut!(CTRL) };
    if !c.present {
        return Err(StorageError::NoDevice);
    }
    let s = unsafe { &mut *core::ptr::addr_of_mut!(STORAGE[index]) };
    if !s.used || s.offline {
        return Err(StorageError::NoDevice);
    }
    let cdb = [SCSI_SYNC_CACHE10, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    match c.bot_cmd_ext(s, &cdb, 0, false, true) {
        Ok(_) => Ok(()),
        Err(e) => {
            s.errors += 1;
            log_io_error(s, index, "flush", 0, 0, e);
            Err(map_storage_error(s, e))
        }
    }
}

// ---------------------------------------------------------------------------
// AR9271 WiFi transport adapter and shell command
// ---------------------------------------------------------------------------

/// Adapter that lets `usb_wifi`'s HTC/WMI state machine use the xHCI rings
/// owned by this driver.  A single `WIFI_LOCK` serialises the whole boot
/// sequence; the PIT poller is disabled while it runs.
struct WifiBus<'a> {
    c: &'a mut Controller,
    w: &'a mut Wifi,
}

fn wifi_usb_error(e: UsbError) -> usb_wifi::WifiError {
    usb_wifi::WifiError::Usb(e.name())
}

fn wifi_completion_error(code: u8) -> usb_wifi::WifiError {
    usb_wifi::WifiError::UsbCode(code)
}

impl usb_wifi::Transport for WifiBus<'_> {
    fn control_out(
        &mut self,
        request: u8,
        value: u16,
        data: &[u8],
    ) -> Result<(), usb_wifi::WifiError> {
        if data.len() > WIFI_BUF_SIZE {
            return Err(usb_wifi::WifiError::Protocol("control data too large"));
        }
        let di = self.w.dev;
        let pa = self.w.ctl_pa;
        if data.len() != 0 {
            unsafe {
                core::ptr::copy_nonoverlapping(data.as_ptr(), pa as *mut u8, data.len());
            }
        }
        let setup = Setup::new(0x40, request, value, 0, data.len() as u16);
        match self.c.control_out_buf(di, setup, pa) {
            Ok(n) if n == data.len() => Ok(()),
            Ok(_) => {
                self.c.recover_ep0(di);
                Err(usb_wifi::WifiError::Protocol("short control transfer"))
            }
            Err(e) => {
                self.c.recover_ep0(di);
                Err(wifi_usb_error(e))
            }
        }
    }

    fn frame_out(
        &mut self,
        ep: usb_wifi::EpKind,
        data: &[u8],
        timeout_ms: u64,
    ) -> Result<(), usb_wifi::WifiError> {
        if data.is_empty() || data.len() > WIFI_BUF_SIZE {
            return Err(usb_wifi::WifiError::Protocol("bad HTC frame length"));
        }
        let slot = self.w.slot;
        let (dci, buf_pa, ring) = match ep {
            usb_wifi::EpKind::BulkOut => (
                self.w.bulk_out_dci,
                self.w.tx_pa,
                &mut self.w.bulk_out_ring,
            ),
            usb_wifi::EpKind::RegOut => (
                self.w.reg_out_dci,
                self.w.ctl_pa,
                &mut self.w.reg_out_ring,
            ),
            _ => return Err(usb_wifi::WifiError::Protocol("wrong OUT pipe")),
        };
        unsafe {
            core::ptr::copy_nonoverlapping(data.as_ptr(), buf_pa as *mut u8, data.len());
        }
        match self
            .c
            .bulk_xfer(slot, dci, ring, buf_pa, data.len() as u32, timeout_ms)
        {
            Ok((code, _, _)) if code == COMP_SUCCESS || code == COMP_SHORT => Ok(()),
            Ok((code, _, _)) => {
                let _ = self.c.reset_ring_ep(slot, dci, ring);
                Err(wifi_completion_error(code))
            }
            Err(UsbError::Timeout) => {
                let _ = self.c.reset_ring_ep(slot, dci, ring);
                Err(usb_wifi::WifiError::Timeout("usb"))
            }
            Err(e) => {
                let _ = self.c.reset_ring_ep(slot, dci, ring);
                Err(wifi_usb_error(e))
            }
        }
    }

    fn frame_in(
        &mut self,
        ep: usb_wifi::EpKind,
        out: &mut [u8],
        timeout_ms: u64,
    ) -> Result<usize, usb_wifi::WifiError> {
        if out.is_empty() || out.len() > WIFI_BUF_SIZE {
            return Err(usb_wifi::WifiError::Protocol("bad HTC receive length"));
        }
        let slot = self.w.slot;
        let (dci, ring) = match ep {
            usb_wifi::EpKind::BulkIn => (self.w.bulk_in_dci, &mut self.w.bulk_in_ring),
            usb_wifi::EpKind::RegIn => (self.w.reg_in_dci, &mut self.w.reg_in_ring),
            _ => return Err(usb_wifi::WifiError::Protocol("wrong IN pipe")),
        };
        let buf_pa = self.w.rx_pa;
        let requested = out.len().min(WIFI_BUF_SIZE);
        unsafe {
            core::ptr::write_bytes(buf_pa as *mut u8, 0, requested);
        }
        match self
            .c
            .bulk_xfer(slot, dci, ring, buf_pa, requested as u32, timeout_ms)
        {
            Ok((code, residual, _)) if code == COMP_SUCCESS || code == COMP_SHORT => {
                let actual = requested.saturating_sub(residual as usize).min(out.len());
                unsafe {
                    core::ptr::copy_nonoverlapping(buf_pa as *const u8, out.as_mut_ptr(), actual);
                }
                Ok(actual)
            }
            Ok((code, _, _)) => {
                let _ = self.c.reset_ring_ep(slot, dci, ring);
                Err(wifi_completion_error(code))
            }
            Err(UsbError::Timeout) => {
                let _ = self.c.reset_ring_ep(slot, dci, ring);
                Err(usb_wifi::WifiError::Timeout("usb"))
            }
            Err(e) => {
                let _ = self.c.reset_ring_ep(slot, dci, ring);
                Err(wifi_usb_error(e))
            }
        }
    }
}

/// Shell entry point: `wifi`, `wifi info`, `wifi load [path]`, `wifi selftest`.
pub fn shell_wifi(args: &[&str]) {
    match args.first().copied() {
        None | Some("info") | Some("status") => usb_wifi::print_status(),
        Some("load") | Some("fw") => wifi_load(args.get(1).copied()),
        Some("selftest") => {
            let failures = usb_wifi::selftest();
            kprintln!("WIFI-SELFTEST-RC failures={}", failures);
        }
        Some("help") => kprintln!(
            "usage: wifi [info|status] | wifi load [path] | wifi selftest"
        ),
        Some(_) => kprintln!("usage: wifi [info|status] | wifi load [path] | wifi selftest"),
    }
}

fn wifi_load(explicit: Option<&str>) {
    if !present() {
        kprintln!("wifi: no xHCI controller");
        return;
    }
    if !unsafe { (*core::ptr::addr_of!(WIFI)).used } {
        kprintln!(
            "wifi: no claimed AR9271 device; QEMU has no AR9271 model, so this path is hardware-only"
        );
        return;
    }
    // Read the firmware with interrupts enabled; the VFS read can touch the
    // page cache and must not run with a spinlock held.  The device can be
    // unplugged between this read and the lock, which the re-check handles.
    let fw = match usb_wifi::load_firmware(explicit) {
        Ok(fw) => fw,
        Err(e) => {
            usb_wifi::record_failure("firmware file", e);
            kprintln!(
                "wifi: {} (run 'wifi load /path/to/htc_9271-1.4.0.fw' after mounting /disk)",
                e.name()
            );
            return;
        }
    };

    let _g = WIFI_LOCK.lock();
    let w = unsafe { &mut *core::ptr::addr_of_mut!(WIFI) };
    if !w.used {
        usb_wifi::record_failure("firmware", usb_wifi::WifiError::NoDevice);
        kprintln!("wifi: device disappeared before firmware download");
        return;
    }
    usb_wifi::record_firmware(fw.path(), fw.data.len());
    kprintln!(
        "wifi: downloading {} bytes from {} (bounded HTC/WMI bring-up)...",
        fw.data.len(),
        fw.path()
    );
    let c = unsafe { &mut *core::ptr::addr_of_mut!(CTRL) };
    let mut bus = WifiBus { c, w };
    match usb_wifi::boot(&mut bus, &fw.data) {
        Ok(o) => kprintln!(
            "wifi: M0 bring-up complete (HTC credits {} x {} B, WMI ep {}, firmware {}.{}); no scan/association implemented",
            o.htc_credits,
            o.htc_credit_size,
            o.wmi_endpoint,
            o.fw_major,
            o.fw_minor
        ),
        Err(e) => {
            let s = usb_wifi::status();
            kprintln!(
                "wifi: bring-up failed at '{}': {} (device remains enumerated; retry 'wifi load')",
                s.last_stage,
                e.name()
            );
        }
    }
}
