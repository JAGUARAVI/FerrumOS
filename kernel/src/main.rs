#![no_std]
#![no_main]
#![allow(static_mut_refs, improper_ctypes, dead_code, unused_unsafe, unused_variables, unused_mut)]

use core::panic::PanicInfo;

/// The kernel release string, in one place.
///
/// Linux guarantees `uname -r` reports the same value as
/// `/proc/sys/kernel/osrelease`; `/proc/version` and `/sys/kernel/osrelease`
/// carry it too.  Before this constant existed `uname(2)` answered `0.1.0`
/// while the other three answered `6.1.0-ferrum`, so a tool or a bug report
/// that cross-checked them saw two different kernels.
pub const KERNEL_RELEASE: &str = "6.1.0-ferrum";

#[macro_use]
extern crate alloc;

mod serial;

mod acpi;
mod alsa;
mod apic;
mod ata;
mod audit;
mod authority;
mod bench;
mod block;
mod bpf;
mod bootinfo;
mod console;
mod cpu;
mod cred;
mod e1000;
mod diskfs;
mod dcookie;
mod drm;
mod drm_hw;
mod elf;
mod evdev;
mod exfat;
mod ext4;
mod fat32;
mod fanotify;
mod ffs2;
mod ffs2_rw;
mod font;
mod gdt;
mod hda;
mod heap;
mod idt;
mod initrd;
mod inotify;
mod input;
mod io;
mod ioapic;
mod irq;
mod kexec;
mod keyboard;
mod fscontext;
mod landlock;
mod lsm;
mod mount;
mod mountapi;
mod msi;
mod mouse;
mod net;
mod netdev;
mod netif;
mod ntfs;
mod nvme;
mod ahci;
mod pci;
mod pcie;
mod iommu;
mod msix;
mod platform_cmd;
mod acpi_platform;
mod display;
mod perf;
mod pic;
mod pit;
mod libc;
mod linux_abi;
mod linux;
mod locks;
mod memfd;
mod module;
mod native_sig;
mod pipe;
mod pkey;
mod waitq;
mod pidfd;
mod pmm;
mod procfs;
mod secretmem;
mod swap;
mod sysfs;
mod pty;
mod frame;
mod pageref;
mod random;
mod rtl8139;
mod unix_socket;
mod userfaultfd;
mod rtc;
mod clipboard;
mod kstack;
mod sched;
mod serial_input;
mod session;
mod shell;
mod smp;
mod sync;
mod syscall;
mod user;
mod vfs;
mod vmm;
mod virtio;
mod virtio_blk;
mod virtio_input;
mod virtio_net;
mod usb;
mod usb_hid;
mod usb_wifi;
mod wifi;
mod devfs;

use bootinfo::{BootInfo, BOOT_MAGIC};

core::arch::global_asm!(include_str!("entry.s"));

#[no_mangle]
pub extern "C" fn kernel_main(bi: &BootInfo) -> ! {
    // entry.s has already enabled OSFXSR/OSXMMEXCPT.  XSAVE/XCR0 is per-CPU
    // state, so enable the AVX state components before any user task runs.
    unsafe {
        cpu::enable_xsave();
    }
    serial::init();
    sprintln!();
    sprintln!("FerrumOS kernel 0.1 (monolithic Rust)");
    sprintln!(
        "handoff @ {:p}  loader={}  fb={}x{}x{} @ {:#x}  rsdp={:#x}",
        bi,
        if bi.boot_type == 1 { "BIOS" } else { "UEFI" },
        bi.fb_width,
        bi.fb_height,
        bi.fb_bpp,
        bi.fb_addr,
        bi.rsdp
    );
    if bi.magic != BOOT_MAGIC {
        sprintln!("FATAL: bad boot magic");
        halt();
    }
    if let Err(e) = bi.validate() {
        sprintln!("FATAL: {}", e);
        halt();
    }
    // Keep the loader handoff available for a later kexec: the original
    // BootInfo/memmap pages sit below 16 MiB and survive an image copy, but
    // the in-kernel copy removes any dependence on that placement.
    kexec::capture_bootinfo(bi);
    let mut usable = 0u64;
    let mut entries = 0u32;
    unsafe {
        let map = bi.memmap();
        for e in map {
            entries += 1;
            if e.kind == bootinfo::MEM_USABLE {
                usable += e.len;
            }
            sprintln!(
                "  e820 base={:#012x} len={:#012x} type={}",
                e.base,
                e.len,
                e.kind
            );
        }
    }
    sprintln!(
        "  physical memory: {} MiB usable in {} entries",
        usable / 1024 / 1024,
        entries
    );

    let f = cpu::features();
    let vendor = cpu::cpu_vendor();
    let brand = cpu::brand_str();
    sprintln!(
        "  cpu: {} {}",
        core::str::from_utf8(&vendor).unwrap_or("?").trim(),
        brand
    );
    sprintln!(
        "  features: nx={} smep={} smap={} apic={} invtsc={} pcid={} invpcid={} xsave={} avx={} pku={}",
        f.nx,
        f.smep,
        f.smap,
        f.apic,
        f.invariant_tsc,
        f.pcid,
        f.invpcid,
        f.xsave,
        f.avx,
        f.pku
    );
    vmm::init(bi);
    pkey::init_cpu();
    sprintln!(
        "  paging: low identity map 0..8 GiB, pml4={:#x}",
        vmm::kernel_pml4_phys()
    );

    unsafe {
        if let Err(e) = pmm::init(bi) {
            sprintln!("FATAL: pmm: {}", e);
            halt();
        }
    }
    if let Err(e) = vmm::init_high() {
        sprintln!("FATAL: vmm: {}", e);
        halt();
    }
    // Loadable modules get one 16 MiB physically-contiguous arena below 1 GiB.
    // This also splits the arena's identity-map 2 MiB leaves so the loader can
    // enforce RX text / RW+NX data per page.  Failure only disables loading.
    module::init();
    // Reserve the memfd_secret pool and remove it from the direct map before
    // any SMP AP or user task exists.  Failure disables the facility.
    secretmem::init();
    frame::init();
    let ps = pmm::stats();
    sprintln!(
        "  paging: identity map up to {} GiB ({}), bitmap {} KiB @ {:#x}",
        vmm::PHYS_MAX / 1024 / 1024 / 1024,
        if vmm::uses_1g_pages() {
            "1 GiB pages above 8 GiB"
        } else {
            "2 MiB pages above 8 GiB"
        },
        pmm::bitmap_bytes() / 1024,
        pmm::bitmap_phys()
    );
    sprintln!(
        "  pmm: {} MiB usable, {} MiB free ({} MiB above 8 GiB), cap {} MiB",
        ps.total / 1024 / 1024,
        ps.free / 1024 / 1024,
        ps.free_high / 1024 / 1024,
        ps.cap / 1024 / 1024
    );
    console::init(bi);
    let fb_text = if bi.fb_present != 0 {
        if bi.fb_width > 0 {
            // The format machinery has no heap dependency.
            "linear framebuffer"
        } else {
            "framebuffer"
        }
    } else {
        "VGA text"
    };
    kprintln!(
        "\x1b[1;36mFerrumOS 0.1\x1b[0m  monolithic x86_64 Rust kernel"
    );
    kprintln!(
        "  boot: {}   display: {}   cpu: {}",
        if bi.boot_type == 1 { "BIOS" } else { "UEFI" },
        fb_text,
        brand
    );
    kprintln!(
        "  memory: {} MiB usable, {} MiB free ({} MiB >8 GiB), {} KiB reserved, cap {} MiB",
        ps.total / 1024 / 1024,
        ps.free / 1024 / 1024,
        ps.free_high / 1024 / 1024,
        ps.reserved / 1024,
        ps.cap / 1024 / 1024
    );
    kprintln!(
        "  paging: {} GiB identity map ({}), NX={} SMEP={}",
        vmm::PHYS_MAX / 1024 / 1024 / 1024,
        if vmm::uses_1g_pages() {
            "1 GiB pages above 8 GiB"
        } else {
            "2 MiB pages above 8 GiB"
        },
        f.nx,
        f.smep
    );
    unsafe { heap::init() };
    let stress_ok = unsafe { heap::stress(32) };
    let hs = heap::stats();
    kprintln!(
        "  heap: bitmap pages + slab caches, stress={} ({} allocs, {} KiB live)",
        stress_ok,
        hs.allocs,
        hs.bytes_in_use / 1024
    );
    unsafe {
        gdt::init();
        idt::init();
        linux::init();
    }
    irq::init();
    pic::init();
    pit::init();
    keyboard::init();
    serial_input::init();
    mouse::init();
    virtio_input::init();
    unsafe { cpu::sti() };
    pit::calibrate_tsc();
    perf::init();
    kprintln!(
        "  timer: {} Hz PIT, TSC {}.{:03} GHz",
        pit::HZ,
        pit::tsc_hz() / 1_000_000_000,
        (pit::tsc_hz() / 1_000_000) % 1000
    );

    // xHCI/HID bring-up needs the calibrated TSC for command/event timeouts.
    usb::init();

    // virtio-gpu is optional: without it the VBE console/desktop path is
    // untouched and devtmpfs simply has no /dev/dri/card0.
    drm::init();
    // Native AMD/NVIDIA bring-up.  It binds only to a display function whose
    // VBIOS and firmware are present; otherwise the virtio/VBE console stays.
    drm_hw::init();
    // Exercise the shared driver code against the register model so a boot
    // log shows whether the linked stack actually runs.  This is simulated
    // evidence, not a hardware probe (see docs/GRAPHICS_GPU.md).
    if let Err(e) = drm_hw::selftest() {
        kprintln!("  gpu: selftest FAILED: {}", e);
    }

    // Intel HDA is likewise optional.  It runs before vfs::init so devtmpfs
    // can decide whether /dev/audio exists; a missing or unusable controller
    // leaves the node out and boot continues.
    hda::init();
    alsa::announce();

    match unsafe { vfs::init() } {
        Ok(()) => kprintln!(
            "  vfs: initrd mounted, {} nodes, /tmp writable",
            vfs::count_nodes()
        ),
        Err(e) => kprintln!("  vfs: init failed: {}", e),
    }
    if let Some(ir) = initrd::stats() {
        if ir.compressed {
            kprintln!(
                "  initrd: {} bytes from {} embedded (LZ4, crc32c {:#010x})",
                ir.raw_len,
                ir.stored_len,
                ir.crc32c
            );
        } else {
            kprintln!("  initrd: {} bytes (uncompressed v1)", ir.raw_len);
        }
    }

    unsafe { acpi::init(bi.rsdp) };
    // Platform layer: MCFG/ECAM before any driver enumerates, then DMAR/IVRS
    // and the ACPI platform objects.  All are optional; a machine without
    // the tables keeps CF8 config, untranslated DMA and no invented thermal
    // or battery devices, and the boot report says so explicitly.
    unsafe { pcie::init() };
    unsafe { iommu::init() };
    unsafe { acpi_platform::init() };
    display::init(bi);
    let (slpa, slpb) = acpi::slp_types();
    kprintln!(
        "  acpi: {} logical CPUs detected, S5 poweroff {}/{}",
        acpi::cpu_count(),
        slpa,
        slpb
    );
    if acpi::madt_found() {
        unsafe { acpi::print_topology() };
        unsafe { smp::init() };
    } else {
        kprintln!("smp: no MADT, running uniprocessor");
    }
    // IOAPIC bring-up runs after SMP so the BSP LAPIC is definitely enabled;
    // it is idempotent and also enables xAPIC on a uniprocessor boot.  Failure
    // leaves the legacy PIC/PIT path exactly as before.
    ioapic::init();
    kprintln!(
        "  irq: {} ({} IOAPIC route(s), MSI vectors 0x{:02x}-0x{:02x})",
        if irq::mode() == irq::MODE_IOAPIC {
            "legacy IOAPIC routing on, PIT on PIC/ExtINT"
        } else {
            "PIC/PIT routing (IOAPIC/polled)"
        },
        ioapic::route_count(),
        irq::MSI_VECTOR_BASE,
        irq::MSI_VECTOR_END
    );

    // Networking is polled (no PCI IRQ) and comes up before the scheduler so
    // the boot log reports the NIC. A missing NIC is not fatal: the shell
    // commands explain that networking is disabled.
    net::init();
    nvme::init();
    ahci::init();
    // Drivers exist by now; attach an identity domain to every PCI function
    // the platform enumerated so a live IOMMU never blocks a driver that
    // predates it.  Devices claimed by an explicit translation domain are
    // attached by their owner instead.
    unsafe { iommu::attach_all_known() };
    iommu::finish();
    // Report once, after identity domains exist: each line is grep-able and
    // the BEGIN/END markers bound the block for the harness.
    iommu::report();
    acpi_platform::report();
    // The console owns the firmware framebuffer already (`console_same`);
    // record that the first KMS frame will be that live surface, not a black
    // modeset.
    if bi.fb_present != 0 {
        display::note_kms_first_frame();
    }
    display::report();
    // The block layer enumerates the legacy IDE positions, the AHCI ports and
    // NVMe namespace 1, then auto-mounts the FFS2 data partition at `/disk`
    // and the FAT32 ESP at `/esp`.  `diskfs::init` is the compatibility entry
    // point that drives `vfs::mount_boot`; the historical `vfs::mount_disk`
    // shim remains for code that only needs the boolean.
    if diskfs::init() {
        if vfs::mount_disk() {
            kprintln!("  vfs: persistent FFS2 attached at /disk");
        }
    }

    unsafe { sched::init() };
    smp::release_aps();
    kprintln!(
        "  scheduler: O(1) global bitmap queues, {} CPU(s) online, preemptive, PCID={}, lazy FPU={}",
        smp::online_count(),
        if vmm::pcid_hw() { "on" } else { "off" },
        if sched::lazy_fpu() { "on" } else { "off" }
    );
    kprintln!(
        "\x1b[1;32mboot complete\x1b[0m in {} ms",
        pit::uptime_ms()
    );
    kprintln!();
    sched::start();
}

fn halt() -> ! {
    unsafe {
        loop {
            cpu::halt();
        }
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    unsafe {
        cpu::cli();
    }
    serial::write_str("\n*** KERNEL PANIC ***\n");
    if let Some(loc) = info.location() {
        sprintln!("at {}:{}:{}", loc.file(), loc.line(), loc.column());
    }
    sprintln!("{}", info.message());
    halt();
}
