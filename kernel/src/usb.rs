//! Native xHCI (USB 3.x) host-controller driver with polled HID support.
//!
//! This is written against the xHCI specification rather than against QEMU:
//! the controller is located over PCI (class 0x0C, subclass 0x03, prog-if
//! 0x30), its 64-bit MMIO BAR is mapped uncached in the kernel PML4 device
//! window, and it is reset, configured, run, and enumerated with the normal
//! command/event-ring protocol.  Interrupts, MSI/MSI-X and the IOAPIC are not
//! used: the PIT tick calls [`poll`] at 1 kHz, which drains the event ring.
//!
//! Supported devices are HID boot keyboards and boot mice, plus absolute HID
//! pointer reports (QEMU `usb-tablet`).  One interrupt-IN endpoint per device
//! is configured and kept queued with normal TRBs.  Hubs, hotplug, isochronous
//! endpoints and USB storage are explicitly out of scope.
//!
//! All DMA memory is allocated from the physical page allocator, which the
//! kernel identity-maps, so physical and virtual addresses are equal for
//! these buffers.

use crate::pci::{self, PciDevice};
use crate::pmm;
use crate::usb_hid::{self, HidLayout, HidState};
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

// ---- TRB types ----------------------------------------------------------
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_ADDR_DEV: u32 = 11;
const TRB_CONFIG_EP: u32 = 12;
const TRB_EVAL_CONTEXT: u32 = 13;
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
const DT_HID: u8 = 0x21;
const DT_HID_REPORT: u16 = 0x22;

// ---- HID / USB request helpers -----------------------------------------
const REQ_GET_DESCRIPTOR: u8 = 0x06;
const REQ_SET_CONFIGURATION: u8 = 0x09;
const REQ_SET_IDLE: u8 = 0x0A;
const REQ_SET_PROTOCOL: u8 = 0x0B;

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
    speed: u8,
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
}

impl UsbDev {
    const fn empty() -> Self {
        UsbDev {
            used: false,
            slot: 0,
            port: 0,
            speed: 0,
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
    ctl_code: u8,
    ctl_residual: u32,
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
            ctl_code: 0,
            ctl_residual: 0,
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
                    self.ctl_code = code;
                    self.ctl_residual = residual;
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
                let port = ((ev.control >> 24) & 0xff) as u8;
                if port >= 1 && port <= self.max_ports {
                    // Clear the change bits without touching PP/PR.
                    let v = self.port_read(port);
                    self.port_write(port, v | (v & PORT_CHANGE_BITS));
                }
            }
            _ => {}
        }
    }

    fn hid_transfer(&mut self, slot: u8, ep: u8, code: u8, residual: u32, trb_pa: u64) {
        let mut found = None;
        for i in 0..self.ndev {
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
                usb_hid::keyboard_report(&mut self.devices[i].state, &report[..actual]);
            }
            usb_hid::HID_MOUSE => {
                if layout.valid {
                    usb_hid::generic_report(&layout, &report[..actual], &mut self.devices[i].state);
                } else {
                    usb_hid::boot_mouse_report(&report[..actual]);
                }
            }
            usb_hid::HID_TABLET => {
                usb_hid::generic_report(&layout, &report[..actual], &mut self.devices[i].state);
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

    fn control_transfer(&mut self, di: usize, setup: Setup) -> Result<usize, UsbError> {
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
        if len != 0 {
            let buf = unsafe { self.ctl_buf() as u64 };
            let flags = (TRB_DATA << 10) | if dir_in { TRB_DIR_IN } else { 0 };
            ring.push(buf, len as u32, flags);
        }
        // Status stage: OUT for an IN data stage, IN for OUT/no data.
        let status_dir = if len == 0 || !dir_in { TRB_DIR_IN } else { 0 };
        ring.push(0, 0, (TRB_STATUS << 10) | TRB_IOC | status_dir);
        self.devices[di].ep0 = ring;
        self.ctl_done = false;
        fence(Ordering::SeqCst);
        self.doorbell(slot, 1);
        let _ = setup_pa;
        let start = crate::pit::tsc();
        loop {
            self.drain_events();
            if self.ctl_done && self.ctl_slot == slot {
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

    /// Fill the shared input context with slot + EP0.  A fresh device context
    /// and EP0 ring are required for Address Device.
    fn address_device(&mut self, di: usize) -> Result<(), UsbError> {
        let slot = self.devices[di].slot;
        let speed = self.devices[di].speed;
        let port = self.devices[di].port;
        let maxp = self.devices[di].ep0_maxp;
        let ep0_pa = self.devices[di].ep0.pa;
        let cs = self.ctx_size;
        let in_ctx = self.in_ctx_pa;
        unsafe {
            zero_page(in_ctx);
            let icc = in_ctx as *mut u32;
            write_volatile(icc, 0);
            write_volatile(icc.add(1), (1 << 0) | (1 << 1));
            let slot_ctx = (in_ctx + cs as u64) as *mut u32;
            write_volatile(
                slot_ctx,
                ((speed as u32) << 20) | (1 << 27),
            );
            write_volatile(slot_ctx.add(1), (port as u32) << 16);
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
        let speed = self.devices[di].speed;
        let port = self.devices[di].port;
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
            let dst = (in_ctx + 2 * cs as u64) as *mut u8;
            core::ptr::copy_nonoverlapping(ep.as_ptr(), dst, cs);
            let p = dst as *mut u32;
            write_volatile(p, info);
            write_volatile(p.add(1), info2);
        }
        fence(Ordering::SeqCst);
        self.command(TRB_EVAL_CONTEXT, slot, in_ctx, 0)?;
        let _ = (speed, port);
        Ok(())
    }

    fn configure_hid_endpoint(&mut self, di: usize) -> Result<(), UsbError> {
        let slot = self.devices[di].slot;
        let speed = self.devices[di].speed;
        let port = self.devices[di].port;
        let dci = self.devices[di].ep_dci as u32;
        let maxp = self.devices[di].ep_maxp as u32;
        let interval = self.devices[di].ep_interval as u32;
        let ring_pa = self.devices[di].ep_ring.pa;
        let cs = self.ctx_size;
        let in_ctx = self.in_ctx_pa;
        unsafe {
            zero_page(in_ctx);
            let icc = in_ctx as *mut u32;
            write_volatile(icc, 0);
            write_volatile(icc.add(1), (1 << 0) | (1 << dci));
            let slot_ctx = (in_ctx + cs as u64) as *mut u32;
            write_volatile(slot_ctx, ((speed as u32) << 20) | (dci << 27));
            write_volatile(slot_ctx.add(1), (port as u32) << 16);
            let ep = (in_ctx + (dci as u64 + 1) * cs as u64) as *mut u32;
            write_volatile(ep, (interval.min(255)) << 16);
            write_volatile(
                ep.add(1),
                (7 << 3) | (3 << 1) | (maxp << 16),
            );
            write_volatile(ep.add(2), (ring_pa as u32) | 1);
            write_volatile(ep.add(3), (ring_pa >> 32) as u32);
            write_volatile(ep.add(4), maxp);
        }
        fence(Ordering::SeqCst);
        self.command(TRB_CONFIG_EP, slot, in_ctx, 0)?;
        Ok(())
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
        self.port_write(port, (v & !PORT_CHANGE_BITS) | PORT_PP);
        let ok = wait_until(|| self.port_read(port) & PORT_PP != 0, 100);
        if ok {
            delay_ms(20);
        }
        ok
    }

    fn reset_port(&mut self, port: u8) -> Result<u8, UsbError> {
        let v = self.port_read(port);
        // A USB3 port with Cold Attach Status needs a warm reset; USB2 ports
        // use the normal port reset.  Both preserve PP/PIC while dropping the
        // RW1C change bits and the link-state strobe.
        let warm = v & PORT_CAS != 0;
        let trigger = if warm { PORT_WR } else { PORT_PR };
        let done_bit = if warm { PORT_WRC } else { PORT_RC };
        self.port_write(port, (v & !(PORT_CHANGE_BITS | PORT_LWS)) | trigger);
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
        let s = self.port_read(port);
        self.port_write(port, s | (s & PORT_CHANGE_BITS));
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
        let s = self.port_read(port);
        Ok(((s >> PORT_SPEED_SHIFT) & 0xf) as u8)
    }

    unsafe fn ctl_copy_out(&self, dst: &mut [u8], n: usize) {
        let n = n.min(dst.len());
        core::ptr::copy_nonoverlapping(self.ctl_buf(), dst.as_mut_ptr(), n);
    }

    fn get_device_descriptor(&mut self, di: usize) -> Result<[u8; 18], UsbError> {
        let n = self.control_in(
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
        let n = self.control_in(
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

    fn get_config_descriptor(
        &mut self,
        di: usize,
    ) -> Result<([u8; 512], usize), UsbError> {
        let n = self.control_in(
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
        let n = self.control_in(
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

    fn enumerate_port(&mut self, port: u8, speed: u8) -> Result<(), UsbError> {
        if self.ndev >= MAX_DEVS {
            return Err(UsbError::NoMemory);
        }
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
        let di = self.ndev;
        self.devices[di] = UsbDev::empty();
        self.devices[di].used = true;
        self.devices[di].slot = slot;
        self.devices[di].port = port;
        self.devices[di].speed = speed;
        self.devices[di].dev_ctx_pa = dev_ctx;
        self.devices[di].ep0 = ep0;
        self.devices[di].ep0_maxp = match speed {
            1 => 8,
            2 => 8,
            3 => 64,
            4 | 5 => 512,
            _ => 8,
        };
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
        self.devices[di].class = dd[4];
        self.devices[di].subclass = dd[5];
        self.devices[di].protocol = dd[6];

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
        let Some(info) = info else {
            kprintln!(
                "  usb: device {:04x}:{:04x} on port {} has no HID interface (ignored)",
                self.devices[di].vid,
                self.devices[di].pid,
                port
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
                "  usb: HID device {:04x}:{:04x} port {} protocol {} is not a boot keyboard/mouse (ignored)",
                self.devices[di].vid,
                self.devices[di].pid,
                port,
                info.iface_protocol
            );
            self.ndev += 1;
            return Ok(());
        }
        if kind == usb_hid::HID_NONE {
            kprintln!(
                "  usb: device {:04x}:{:04x} port {} class {:02x}/{:02x}/{:02x} (no HID, ignored)",
                self.devices[di].vid,
                self.devices[di].pid,
                port,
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
                "  usb: HID keyboard ready (port {}, {}, slot {}, {:04x}:{:04x})",
                port,
                speed_name(speed),
                slot,
                self.devices[di].vid,
                self.devices[di].pid
            ),
            usb_hid::HID_MOUSE => kprintln!(
                "  usb: HID mouse ready (port {}, {}, slot {}, {:04x}:{:04x})",
                port,
                speed_name(speed),
                slot,
                self.devices[di].vid,
                self.devices[di].pid
            ),
            usb_hid::HID_TABLET => kprintln!(
                "  usb: HID tablet ready (port {}, {}, slot {}, {:04x}:{:04x})",
                port,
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
}

/// Walk a configuration descriptor and return the first HID interface with an
/// interrupt IN endpoint.  Handles multi-interface configurations.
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
                if let Some(c) = cur.as_mut() {
                    if blen >= 7 && c.ep_addr == 0 {
                        let addr = cfg[i + 2];
                        let attrs = cfg[i + 3];
                        if attrs & 0x03 == 3 && addr & 0x80 != 0 {
                            c.ep_addr = addr;
                            c.ep_maxp = u16::from_le_bytes([cfg[i + 4], cfg[i + 5]]) & 0x07ff;
                            c.ep_interval = cfg[i + 6];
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

    kprintln!(
        "  xhci: controller {}.{}, {} ports, {} slots, {}-byte contexts",
        version >> 8,
        (version >> 4) & 0xf,
        max_ports,
        max_slots,
        ctx_size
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
        let speed = match c.reset_port(port) {
            Ok(s) => s,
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
            "  usb: port {} enabled, {} (id {})",
            port,
            speed_name(speed),
            speed
        );
        match c.enumerate_port(port, speed) {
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

/// Drain the event ring.  Called from the PIT at 1 kHz; it never blocks and
/// only touches the event ring and endpoint state after `PRESENT` is set.
pub fn poll() {
    if !PRESENT.load(Ordering::Relaxed) {
        return;
    }
    let c = unsafe { &mut *core::ptr::addr_of_mut!(CTRL) };
    c.drain_events();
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
    kprintln!(
        "usb: {} device(s), {} events, {} port change(s), {} error(s)",
        c.ndev,
        EVENT_COUNT.load(Ordering::Relaxed),
        PORT_CHANGES.load(Ordering::Relaxed),
        ERROR_COUNT.load(Ordering::Relaxed)
    );
    for i in 0..c.ndev {
        let d = &c.devices[i];
        if !d.used {
            continue;
        }
        kprintln!(
            "  addr {} port {} {} {:04x}:{:04x} class {:02x}/{:02x}/{:02x} iface {:02x}/{:02x}/{:02x} {} ep=0x{:02x} events={}",
            d.slot,
            d.port,
            speed_name(d.speed),
            d.vid,
            d.pid,
            d.class,
            d.subclass,
            d.protocol,
            d.i_class,
            d.i_subclass,
            d.i_protocol,
            hid_name(d.kind),
            d.ep_addr,
            DEV_EVENTS[i].load(Ordering::Relaxed)
        );
    }
}
