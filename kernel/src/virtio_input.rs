//! Virtio-input absolute tablet/mouse driver (QEMU `virtio-tablet-pci`).
//!
//! The PS/2 mouse is relative and only works after QEMU grabs the host
//! pointer.  A virtio tablet reports absolute `ABS_X`/`ABS_Y` coordinates, so
//! the same VM works through GTK, VNC, SPICE or a headless test harness
//! without pointer capture.
//!
//! This is a polled virtio 1.0 PCI driver: event queue 0, descriptor table,
//! driver/device rings, and the input event struct from the virtio spec.  It
//! deliberately does not use interrupts or MSI-X; the PIT drains the used
//! ring at 1 kHz.

use crate::input::InputEvent;
use crate::pci::{self, PciDevice};
use crate::pmm;
use crate::vmm;
use core::ptr;
use core::sync::atomic::{fence, Ordering};

const VIRTIO_VENDOR: u16 = 0x1AF4;
const VIRTIO_INPUT_MODERN: u16 = 0x1052;
const VIRTIO_INPUT_LEGACY: u16 = 0x1012;

const VIRTQ_DESC_F_WRITE: u16 = 2;
const MAX_Q: usize = 64;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;

#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

#[repr(C)]
struct Avail {
    flags: u16,
    idx: u16,
    ring: [u16; MAX_Q],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UsedElem {
    id: u32,
    len: u32,
}

#[repr(C)]
struct Used {
    flags: u16,
    idx: u16,
    ring: [UsedElem; MAX_Q],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEventWire {
    type_: u16,
    code: u16,
    value: u32,
}

#[derive(Clone, Copy, Default)]
struct Cap {
    bar: u8,
    offset: u32,
    length: u32,
}

static mut PRESENT: bool = false;
static mut COMMON: u64 = 0;
static mut NOTIFY: u64 = 0;
static mut NOTIFY_OFF: u64 = 0;
static mut QSIZE: u16 = 0;
static mut DESC_VA: u64 = 0;
static mut AVAIL_VA: u64 = 0;
static mut USED_VA: u64 = 0;
static mut BUF_VA: u64 = 0;
static mut LAST_USED: u16 = 0;
static mut ABS_XVAL: i32 = 0;
static mut ABS_YVAL: i32 = 0;
static mut BUTTONS: u8 = 0;
static mut REL_XVAL: i32 = 0;
static mut REL_YVAL: i32 = 0;
static mut HAVE_ABS: bool = false;
/// High-BAR mappings live in PML4[392], which every Linux task copies from the
/// kernel.  The virtio-gpu driver owns the first 16 MiB of this slot; the input
/// BARs start at +16 MiB so a tablet and a GPU can coexist.
const VIRTIO_INPUT_WINDOW: u64 = 0xFFFF_C400_0100_0000;
const BAR_STRIDE: u64 = 0x0000_0010_0000;
static mut BAR_VA: [u64; 6] = [0; 6];

#[inline]
unsafe fn rd8(a: u64) -> u8 {
    ptr::read_volatile(a as *const u8)
}
#[inline]
unsafe fn rd16(a: u64) -> u16 {
    ptr::read_volatile(a as *const u16)
}
#[inline]
unsafe fn rd32(a: u64) -> u32 {
    ptr::read_volatile(a as *const u32)
}
#[inline]
unsafe fn wr8(a: u64, v: u8) {
    ptr::write_volatile(a as *mut u8, v);
}
#[inline]
unsafe fn wr16(a: u64, v: u16) {
    ptr::write_volatile(a as *mut u16, v);
}
#[inline]
unsafe fn wr32(a: u64, v: u32) {
    ptr::write_volatile(a as *mut u32, v);
}
#[inline]
unsafe fn wr64(a: u64, v: u64) {
    ptr::write_volatile(a as *mut u64, v);
}

unsafe fn parse_caps(dev: &PciDevice) -> Option<(Cap, Cap, Cap)> {
    let status = dev.read32(0x04) >> 16;
    if status & 0x10 == 0 {
        return None;
    }
    let mut ptr = pci::read8(dev.bus, dev.dev, dev.func, 0x34) & !3;
    let mut common = Cap::default();
    let mut notify = Cap::default();
    let mut isr = Cap::default();
    for _ in 0..48 {
        if ptr == 0 {
            break;
        }
        let id = pci::read8(dev.bus, dev.dev, dev.func, ptr);
        let next = pci::read8(dev.bus, dev.dev, dev.func, ptr + 1);
        let len = pci::read8(dev.bus, dev.dev, dev.func, ptr + 2);
        if id == 0x09 && len >= 16 {
            let cfg_type = pci::read8(dev.bus, dev.dev, dev.func, ptr + 3);
            let bar = pci::read8(dev.bus, dev.dev, dev.func, ptr + 4);
            let offset = pci::read32(dev.bus, dev.dev, dev.func, ptr + 8);
            let length = pci::read32(dev.bus, dev.dev, dev.func, ptr + 12);
            let cap = Cap { bar, offset, length };
            match cfg_type {
                1 => common = cap,
                2 => notify = cap,
                3 => isr = cap,
                _ => {}
            }
        }
        ptr = next & !3;
    }
    if common.length < 0x34 || notify.length < 4 || common.bar as usize >= 6 {
        return None;
    }
    Some((common, notify, isr))
}

/// Resolve one BAR.  Low BARs stay in the identity map; a 64-bit BAR above
/// `PHYS_MAX` is mapped lazily into a kernel-only uncached window.  QEMU's
/// virtio-tablet puts its common/notify/ISR capabilities in BAR4 at about
/// 14 TiB, outside the 8 GiB identity map and the 64 GiB RAM ceiling.
unsafe fn bar_addr(dev: &PciDevice, index: usize) -> Option<u64> {
    if index >= 6 {
        return None;
    }
    if BAR_VA[index] != 0 {
        return Some(BAR_VA[index]);
    }
    let bar = dev.bar[index];
    let size = dev.bar_size[index] as u64;
    if bar == 0 || size == 0 || size > 16 * 1024 * 1024 {
        return None;
    }
    let end = bar.checked_add(size)?;
    if end <= vmm::PHYS_MAX {
        BAR_VA[index] = bar;
        return Some(bar);
    }
    let pages = size.div_ceil(4096);
    let window = VIRTIO_INPUT_WINDOW.checked_add(index as u64 * BAR_STRIDE)?;
    if window.checked_add(pages.checked_mul(4096)?)? > 0xFFFF_C480_0000_0000 {
        return None;
    }
    let base = bar & !0xfff;
    let mut mapped = 0u64;
    while mapped < pages {
        let Some(pa) = base.checked_add(mapped * 4096) else {
            break;
        };
        if pa >= (1u64 << 52)
            || !vmm::map_page(
                vmm::kernel_pml4_phys(),
                window + mapped * 4096,
                pa,
                vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
                || pmm::alloc_zeroed_page(),
            ) {
            // Roll back a partial mapping; never leave a dangling PTE.
            let mut q = 0;
            while q < mapped {
                if let Some(old) = vmm::unmap_page(
                    vmm::kernel_pml4_phys(), window + q * 4096,
                ) {
                    pmm::free_page(old);
                }
                q += 1;
            }
            vmm::flush_tlb();
            return None;
        }
        mapped += 1;
    }
    vmm::flush_tlb();
    BAR_VA[index] = window + (bar & 0xfff);
    Some(BAR_VA[index])
}

unsafe fn cap_base(dev: &PciDevice, cap: Cap) -> Option<u64> {
    if cap.bar as usize >= 6 {
        return None;
    }
    let end = (cap.offset as u64).checked_add(cap.length as u64)?;
    if (dev.bar_size[cap.bar as usize] as u64) < end {
        return None;
    }
    let base = bar_addr(dev, cap.bar as usize)?;
    base.checked_add(cap.offset as u64)
}

unsafe fn setup(dev: &PciDevice) -> bool {
    let Some((cc, nc, _isr)) = parse_caps(dev) else {
        return false;
    };
    let (Some(common), Some(notify)) = (cap_base(dev, cc), cap_base(dev, nc)) else {
        return false;
    };

    pci::enable_device(dev);

    // Reset and acknowledge the device.
    wr8(common + 0x14, 0);
    for _ in 0..1000 {
        if rd8(common + 0x14) == 0 {
            break;
        }
    }
    wr8(common + 0x14, 1); // ACKNOWLEDGE
    wr8(common + 0x14, 3); // ACKNOWLEDGE | DRIVER

    // Require VIRTIO_F_VERSION_1 (bit 32 of the device feature space).
    wr32(common + 0x00, 0);
    let _ = rd32(common + 0x04);
    wr32(common + 0x00, 1);
    let hi = rd32(common + 0x04);
    if hi & 1 == 0 {
        return false;
    }
    wr32(common + 0x08, 0);
    wr32(common + 0x0C, 0);
    wr32(common + 0x08, 1);
    wr32(common + 0x0C, 1);
    wr8(common + 0x14, 3 | 8); // FEATURES_OK
    if rd8(common + 0x14) & 8 == 0 {
        return false;
    }

    wr16(common + 0x16, 0); // queue 0: eventq
    let max = rd16(common + 0x18);
    if max == 0 {
        return false;
    }
    let qsize = max.min(MAX_Q as u16) as usize;
    let desc_pa = match pmm::alloc_zeroed_page() {
        Some(p) => p,
        None => return false,
    };
    let avail_pa = match pmm::alloc_zeroed_page() {
        Some(p) => p,
        None => return false,
    };
    let used_pa = match pmm::alloc_zeroed_page() {
        Some(p) => p,
        None => return false,
    };
    let buf_pa = match pmm::alloc_zeroed_page() {
        Some(p) => p,
        None => return false,
    };

    let desc = desc_pa as *mut Desc;
    for i in 0..qsize {
        ptr::write(
            desc.add(i),
            Desc {
                addr: buf_pa + (i as u64) * 8,
                len: 8,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        );
    }
    let avail = avail_pa as *mut Avail;
    (*avail).flags = 0;
    (*avail).idx = qsize as u16;
    for i in 0..qsize {
        (*avail).ring[i] = i as u16;
    }
    let used = used_pa as *mut Used;
    (*used).flags = 0;
    (*used).idx = 0;

    wr16(common + 0x1A, 0xFFFF); // no MSI-X vector
    // The queue addresses must be programmed before queue_enable: QEMU
    // latches them when queue_enable goes 1 and ignores later writes.
    wr64(common + 0x20, desc_pa);
    wr64(common + 0x28, avail_pa);
    wr64(common + 0x30, used_pa);
    wr16(common + 0x1C, 1); // queue_enable

    let noff = rd16(common + 0x1E) as u64;
    // Queue notification offset is device-supplied: require the 16-bit write
    // at `notify + noff*4` to stay inside the notify capability.
    if noff
        .checked_mul(4)
        .and_then(|o| o.checked_add(2))
        .map_or(true, |end| end > nc.length as u64)
    {
        return false;
    }
    wr8(common + 0x14, 3 | 8 | 4); // DRIVER_OK
    fence(Ordering::SeqCst);
    wr16(notify + noff * 4, 0);

    COMMON = common;
    NOTIFY = notify;
    NOTIFY_OFF = noff;
    QSIZE = qsize as u16;
    DESC_VA = desc_pa;
    AVAIL_VA = avail_pa;
    USED_VA = used_pa;
    BUF_VA = buf_pa;
    LAST_USED = 0;
    ABS_XVAL = 0;
    ABS_YVAL = 0;
    BUTTONS = 0;
    HAVE_ABS = false;
    PRESENT = true;
    true
}

pub fn init() {
    let mut out = [PciDevice::empty(); pci::MAX_DEVICES];
    let n = pci::list(&mut out);
    for dev in out[..n].iter() {
        if dev.vendor == VIRTIO_VENDOR
            && (dev.device == VIRTIO_INPUT_MODERN || dev.device == VIRTIO_INPUT_LEGACY)
        {
            if unsafe { setup(dev) } {
                crate::kprintln!(
                    "  virtio-input: absolute tablet ready ({}:{}:{})",
                    dev.bus,
                    dev.dev,
                    dev.func
                );
                return;
            }
        }
    }
}

pub fn present() -> bool {
    unsafe { PRESENT }
}

pub fn poll() {
    if !unsafe { PRESENT } {
        return;
    }
    unsafe {
        let used = USED_VA as *const Used;
        let used_idx = ptr::read_volatile(ptr::addr_of!((*used).idx));
        let mut last = LAST_USED;
        if last == used_idx {
            return;
        }
        // A malicious device can jump used.idx arbitrarily; walking every
        // increment would spin for up to 65k iterations per poll and write a
        // notification each time.  Resynchronise instead.
        if used_idx.wrapping_sub(last) > QSIZE {
            LAST_USED = used_idx;
            return;
        }
        while last != used_idx {
            let slot = (last as usize) % (QSIZE as usize);
            let elem = ptr::read_volatile(ptr::addr_of!((*used).ring[slot]));
            LAST_USED = last.wrapping_add(1);
            last = LAST_USED;

            if elem.id as usize >= QSIZE as usize {
                continue;
            }
            let ev = ptr::read_volatile(
                (BUF_VA + (elem.id as u64) * 8) as *const InputEventWire
            );
            handle_wire(ev);

            let avail = AVAIL_VA as *mut Avail;
            let ai = ptr::read_volatile(ptr::addr_of!((*avail).idx));
            let aslot = (ai as usize) % (QSIZE as usize);
            ptr::write_volatile(ptr::addr_of_mut!((*avail).ring[aslot]), elem.id as u16);
            fence(Ordering::SeqCst);
            ptr::write_volatile(ptr::addr_of_mut!((*avail).idx), ai.wrapping_add(1));
            fence(Ordering::SeqCst);
            wr16(NOTIFY + NOTIFY_OFF * 4, 0);
        }
    }
}

unsafe fn handle_wire(ev: InputEventWire) {
    // Mirror the wire event into the Linux evdev node before the FerrumOS
    // GUI translation: evdev wants raw ABS 0..32767 and the device's own
    // EV_SYN boundaries, while the GUI wants framebuffer pixels.
    match ev.type_ {
        EV_ABS => crate::evdev::push_abs(
            crate::evdev::DEV_VIRTIO_TABLET,
            ev.code,
            ev.value as i32,
        ),
        EV_REL => crate::evdev::push_rel(
            crate::evdev::DEV_VIRTIO_TABLET,
            ev.code,
            ev.value as i32,
        ),
        EV_KEY => crate::evdev::push_key(
            crate::evdev::DEV_VIRTIO_TABLET,
            ev.code,
            ev.value as i32,
        ),
        EV_SYN if ev.code == SYN_REPORT => {
            crate::evdev::push_syn(crate::evdev::DEV_VIRTIO_TABLET)
        }
        _ => {}
    }
    match ev.type_ {
        EV_ABS => match ev.code {
            ABS_X => {
                ABS_XVAL = ev.value as i32;
                HAVE_ABS = true;
            }
            ABS_Y => {
                ABS_YVAL = ev.value as i32;
                HAVE_ABS = true;
            }
            _ => {}
        },
        EV_REL => match ev.code {
            REL_X => REL_XVAL += ev.value as i32,
            REL_Y => REL_YVAL += ev.value as i32,
            _ => {}
        },
        EV_KEY => {
            let bit = match ev.code {
                BTN_LEFT => 1u8,
                BTN_RIGHT => 2u8,
                BTN_MIDDLE => 4u8,
                _ => 0,
            };
            if bit != 0 {
                if ev.value != 0 {
                    BUTTONS |= bit;
                } else {
                    BUTTONS &= !bit;
                }
            }
        }
        EV_SYN if ev.code == SYN_REPORT => {
            // EV_MOUSE_ABS coordinates are framebuffer pixels, exactly like
            // the desktop and browser clamp them against gfx::width()/height().
            // console::dims() is the text grid (e.g. 128x48 cells), so using
            // it here would pin the pointer near the top-left corner.
            let (_, fbw, fbh, _, _, _, _, _, present) = crate::console::fb_geometry();
            let (w, h) = if present != 0 && fbw != 0 && fbh != 0 {
                (fbw as usize, fbh as usize)
            } else {
                crate::console::dims()
            };
            if w == 0 || h == 0 {
                return;
            }
            if HAVE_ABS {
                let x = (ABS_XVAL as i64 * (w as i64 - 1) / 32767) as i32;
                let y = (ABS_YVAL as i64 * (h as i64 - 1) / 32767) as i32;
                crate::input::push_event(InputEvent::mouse_abs(
                    x.clamp(0, 32767) as i16,
                    y.clamp(0, 32767) as i16,
                    BUTTONS,
                ));
            } else if REL_XVAL != 0 || REL_YVAL != 0 {
                crate::input::push_event(InputEvent::mouse(
                    REL_XVAL.clamp(-32768, 32767) as i16,
                    REL_YVAL.clamp(-32768, 32767) as i16,
                    BUTTONS,
                ));
                REL_XVAL = 0;
                REL_YVAL = 0;
            }
        }
        _ => {}
    }
}
