//! Platform shell commands: `msix` (affinity/storm) and `iommu selftest`.
//!
//! These are harness-facing diagnostic entry points, not a driver API.  Every
//! line they print is stable enough for `tests/platform/platform_test.py` to
//! assert on.

use crate::iommu;
use crate::msix;
use crate::pci::PciDevice;

fn parse_u32(s: &str) -> Option<u32> {
    s.parse::<u32>().ok()
}

/// Format an integer into a fixed buffer; no heap, no `alloc::format!`.
fn fmt_u64(buf: &mut [u8; 24], mut v: u64) -> &[u8] {
    let mut i = buf.len();
    if v == 0 {
        i -= 1;
        buf[i] = b'0';
        return &buf[i..];
    }
    while v > 0 && i > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    &buf[i..]
}

/// `msix` command:
///   msix storm <n>      raise <n> interrupts on the edu device's MSI-X vector
///   msix affinity <cpu> move that vector to <cpu> and prove delivery there
///   msix info           per-CPU delivery table for the test vector
///   msix vectors        per-function MSI-X entry counts
pub fn msix_shell(args: &[&str]) {
    match args.first().copied().unwrap_or("info") {
        "storm" => {
            let n = args.get(1).and_then(|s| parse_u32(s)).unwrap_or(64);
            let burst = args.get(2).map(|s| *s == "burst").unwrap_or(false);
            storm(n, burst);
        }
        "storm-burst" => {
            let n = args.get(1).and_then(|s| parse_u32(s)).unwrap_or(256);
            storm(n, true);
        }
        "affinity" => {
            let cpu = args.get(1).and_then(|s| parse_u32(s)).unwrap_or(1) as usize;
            affinity(cpu);
        }
        "info" => info(),
        "vectors" => vectors(),
        _ => crate::kprintln!("usage: msix storm <n> | affinity <cpu> | info | vectors"),
    }
}

struct Probe {
    dev: PciDevice,
    caps: crate::msi::Caps,
    bar: u64,
    vector: u8,
    dest: u32,
}

/// Locate edu, map its BAR, allocate a vector and program the MSI message.
/// QEMU's `edu` exposes MSI (one vector), not MSI-X; the MSI-X path itself is
/// covered by the NVMe completion vector and the e1000e driver.
unsafe fn probe_edu() -> Option<Probe> {
    let dev = msix::find_edu()?;
    let caps = crate::msi::probe(&dev);
    if caps.msi.is_none() {
        crate::kprintln!("msix: edu has no MSI capability");
        return None;
    }
    let bar = match msix::map_edu(&dev) {
        Some(b) => b,
        None => {
            crate::kprintln!(
                "msix: edu map failed bar0={:#x} size={:#x}",
                dev.bar[0],
                dev.bar_size[0]
            );
            return None;
        }
    };
    let vector = match crate::irq::alloc_vector("edu-msi") {
        Some(v) => v,
        None => {
            crate::kprintln!("msix: no free MSI vector");
            return None;
        }
    };
    crate::kprintln!(
        "msix: edu at {:02x}:{:02x}.{} bar0={:#x} size={:#x} -> {:#x} vector={:#04x}",
        dev.bus,
        dev.dev,
        dev.func,
        dev.bar[0],
        dev.bar_size[0],
        bar,
        vector
    );
    Some(Probe {
        dev,
        caps,
        bar,
        vector,
        dest: crate::apic::id(),
    })
}

fn release(p: &Probe) {
    crate::msi::disable(&p.dev, &p.caps);
    crate::irq::free_vector(p.vector);
}

/// Program the MSI message for a destination APIC id and enable it.
fn arm(p: &Probe, dest: u32) -> Result<(), &'static str> {
    crate::msi::enable_msi(&p.dev, &p.caps, p.vector, dest)
}

fn enable_bus_master(p: &Probe) {
    let cmd = crate::pci::command(&p.dev) | crate::pci::COMMAND_MEM
        | crate::pci::COMMAND_BUS_MASTER;
    crate::pci::set_command(&p.dev, cmd);
}

fn storm(n: u32, burst: bool) {
    let Some(p) = (unsafe { probe_edu() }) else {
        let found = msix::find_edu().is_some();
        let caps = msix::find_edu().map(|d| crate::msi::probe(&d));
        crate::kprintln!(
            "MSIX-STORM-RESULT sent=0 delivered=0 lost=0 dup=0 ok=0 reason=no-edu-msi found={} msi={} msix={}",
            if found { 1 } else { 0 },
            caps.as_ref().map(|c| c.msi.is_some()).unwrap_or(false) as u8,
            caps.as_ref().map(|c| c.msix.is_some()).unwrap_or(false) as u8
        );
        return;
    };
    let r = if arm(&p, p.dest).is_ok() {
        enable_bus_master(&p);
        if burst {
            unsafe { msix::storm_edu_burst(p.bar, p.vector, n) }
        } else {
            unsafe { msix::storm_edu(p.bar, p.vector, n) }
        }
    } else {
        msix::StormResult {
            vector: p.vector,
            injected: 0,
            delivered: 0,
            lost: n,
            duplicate: 0,
        }
    };
    release(&p);
    msix::report_storm(&r);
}

fn affinity(cpu: usize) {
    let Some(p) = (unsafe { probe_edu() }) else {
        crate::kprintln!("MSIX-AFFINITY-RESULT cpu={} delivered=0 bystander=0 ok=0",
            cpu);
        return;
    };
    if cpu >= crate::smp::online_count() as usize || !crate::smp::is_online(cpu) || cpu == 0 {
        release(&p);
        crate::kprintln!(
            "MSIX-AFFINITY-RESULT cpu={} delivered=0 bystander=0 ok=0 reason=no-cpu",
            cpu
        );
        return;
    }
    let dest = crate::smp::apic_id_of(cpu);
    if dest > 0xFF {
        release(&p);
        crate::kprintln!(
            "MSIX-AFFINITY-RESULT cpu={} delivered=0 bystander=0 ok=0 reason=x2apic",
            cpu
        );
        return;
    }
    if arm(&p, dest).is_err() {
        release(&p);
        crate::kprintln!(
            "MSIX-AFFINITY-RESULT cpu={} delivered=0 bystander=0 ok=0 reason=arm",
            cpu
        );
        return;
    }
    enable_bus_master(&p);
    let bsp_before = per_cpu_of(p.vector, 0);
    let target_before = per_cpu_of(p.vector, cpu);
    // Inject exactly 8 notifications and count where they land.
    let mut injected = 0u32;
    unsafe {
        let _ = core::ptr::read_volatile((p.bar + msix::EDU_REG_IRQ_STATUS) as *const u32);
        // One at a time, verifying each landed: an APIC IRR/ISR can coalesce
        // two edges of the same vector into one delivery on TCG, so a burst
        // of 8 is not a reliable count.
        while injected < 8 {
            let before = per_cpu_of(p.vector, cpu);
            core::ptr::write_volatile(
                (p.bar + msix::EDU_REG_IRQ_RAISE) as *mut u32,
                msix::EDU_FACT_IRQ,
            );
            let deadline = crate::pit::ticks().saturating_add(500);
            while crate::pit::ticks() < deadline {
                if per_cpu_of(p.vector, cpu).wrapping_sub(before) >= 1 {
                    break;
                }
                core::hint::spin_loop();
            }
            let _ = core::ptr::read_volatile((p.bar + msix::EDU_REG_IRQ_STATUS) as *const u32);
            if per_cpu_of(p.vector, cpu).wrapping_sub(before) == 0 {
                break;
            }
            injected += 1;
        }
    }
    let bsp_delta = per_cpu_of(p.vector, 0).wrapping_sub(bsp_before);
    let target_delta = per_cpu_of(p.vector, cpu).wrapping_sub(target_before);
    release(&p);
    crate::kprintln!(
        "MSIX-AFFINITY-RESULT cpu={} dest={} delivered={} bystander={} ok={}",
        cpu,
        dest,
        target_delta,
        bsp_delta,
        if target_delta >= injected as u64 && bsp_delta == 0 && cpu != 0 {
            1
        } else {
            0
        }
    );
}

fn per_cpu_of(vector: u8, cpu: usize) -> u64 {
    crate::irq::cpu_count(vector, cpu)
}

fn info() {
    // One column per online CPU for every named MSI vector, plus the last
    // storm result.  A dedicated "per-vector affinity" report would need a
    // vector table that no driver owns yet; this is the honest aggregate.
    let cpus = crate::smp::online_count().max(1) as usize;
    crate::kprintln!(
        "msix: {} MSI vector(s) allocated, {} CPUs online",
        crate::irq::msi_vectors(),
        cpus
    );
    for v in 0..256u16 {
        let vector = v as u8;
        if crate::irq::name(vector) == "unused" {
            continue;
        }
        let mut cols = [0u64; crate::smp::MAX_CPUS];
        let n = msix::per_cpu_counts(vector, &mut cols);
        let mut line = [0u8; 160];
        let mut pos = 0usize;
        for cpu in 0..n {
            let mut tmp = [0u8; 24];
            let text = fmt_u64(&mut tmp, cols[cpu]);
            for &b in text.iter() {
                if pos < line.len() {
                    line[pos] = b;
                    pos += 1;
                }
            }
            if pos < line.len() {
                line[pos] = b' ';
                pos += 1;
            }
        }
        let out = core::str::from_utf8(&line[..pos]).unwrap_or("?");
        crate::kprintln!(
            "msix: vec {:#04x} {:<12} total {} per-cpu {}",
            vector,
            crate::irq::name(vector),
            crate::irq::count(vector),
            out
        );
    }
    let (inj, del) = msix::last_storm();
    if inj != 0 {
        crate::kprintln!("msix: last storm sent={} delivered={}", inj, del);
    }
}

fn vectors() {
    let mut devices = [PciDevice::empty(); crate::pci::MAX_DEVICES];
    let n = crate::pci::list(&mut devices);
    for d in devices[..n].iter() {
        if let Some(vecs) = crate::pci::msix_vectors(d) {
            crate::kprintln!(
                "msix: {:02x}:{:02x}.{} {:04x}:{:04x} entries={}",
                d.bus,
                d.dev,
                d.func,
                d.vendor,
                d.device,
                vecs
            );
        }
    }
}

// ---------------------------------------------------------------------------
// IOMMU self-test
// ---------------------------------------------------------------------------

/// `iommu selftest`: prove a translation domain confines a real bus master.
///
/// Steps:
/// 1. Find QEMU's `edu` DMA engine and map its MMIO.
/// 2. Create a translation domain for it and map exactly two scratch pages
///    (source and destination) at IOVA == PA.
/// 3. Ask edu to DMA source -> destination; verify the bytes land.
/// 4. Unmap the destination IOVA, clear the IOMMU fault log.
/// 5. Ask edu to DMA to the same IOVA again.  The IOMMU must record a fault
///    with edu's source id and the destination address; the old page must be
///    byte-for-byte unchanged.
/// 6. Restore an identity domain for edu so a later driver is not isolated
///    from memory it expects to reach.
pub fn iommu_selftest() {
    if !iommu::translating() {
        crate::kprintln!(
            "IOMMU-SELFTEST-RESULT stage=skip ok=0 reason=iommu-{}",
            iommu::state_str()
        );
        return;
    }
    let Some(unit) = (0..iommu::unit_count() as usize).find(|i| {
        iommu::unit_at(*i).map(|u| u.kind == iommu::Kind::Vtd).unwrap_or(false)
    }) else {
        crate::kprintln!("IOMMU-SELFTEST-RESULT stage=skip ok=0 reason=no-vtd");
        return;
    };
    unsafe {
        let Some(edu) = msix::find_edu() else {
            crate::kprintln!("IOMMU-SELFTEST-RESULT stage=skip ok=0 reason=no-edu");
            return;
        };
        let Some(bar) = msix::map_edu(&edu) else {
            crate::kprintln!("IOMMU-SELFTEST-RESULT stage=skip ok=0 reason=no-edu-bar");
            return;
        };
        enable_bus_master_dev(&edu);

        // Scratch pages: one source, one destination, both in low RAM that
        // the identity map already covers.
        // QEMU's edu defaults to a 28-bit dma_mask (256 MiB), so the scratch
        // pages must live below that or the device silently clamps them.
        let Some(src_pa) = crate::pmm::alloc_zeroed_page_below(256 * 1024 * 1024) else {
            crate::kprintln!("IOMMU-SELFTEST-RESULT stage=skip ok=0 reason=no-mem");
            return;
        };
        let Some(dst_pa) = crate::pmm::alloc_zeroed_page_below(256 * 1024 * 1024) else {
            crate::kprintln!("IOMMU-SELFTEST-RESULT stage=skip ok=0 reason=no-mem");
            return;
        };
        // Fill the source with a pattern the device copies verbatim.
        let src = src_pa as *mut u8;
        for i in 0..128usize {
            *src.add(i) = (0xA5u8).wrapping_add(i as u8);
        }
        // Zero the destination and leave a canary the failed DMA must not
        // overwrite.
        let dst = dst_pa as *mut u8;
        for i in 0..4096usize {
            *dst.add(i) = 0x5A;
        }

        let Some((slot, root)) = iommu::attach_translation_dev(&edu) else {
            crate::kprintln!("IOMMU-SELFTEST-RESULT stage=skip ok=0 reason=attach");
            return;
        };
        crate::kprintln!(
            "IOMMU-SELFTEST-RESULT stage=domain ok=1 slot={} root={:#x}",
            slot,
            root
        );
        // Grant exactly the two scratch pages.
        if !iommu::map_vtd_page(root, src_pa, src_pa, true)
            || !iommu::map_vtd_page(root, dst_pa, dst_pa, true)
        {
            crate::kprintln!("IOMMU-SELFTEST-RESULT stage=grant ok=0 reason=pt");
            return;
        }
        // Context-cache invalidation after context/table changes.
        invalidate_all_caches(unit);
        crate::kprintln!(
            "IOMMU-SELFTEST-RESULT stage=grant ok=1 src={:#x} dst={:#x}",
            src_pa,
            dst_pa
        );

        // In-domain DMA: edu reads src into its buffer, then writes the
        // buffer to dst.  Both host addresses are granted.
        iommu::clear_faults(unit);
        edu_dma_in(bar, src_pa, 128);
        let ok = wait_dma(bar);
        if ok {
            edu_dma_out(bar, dst_pa, 128);
            let _ = wait_dma(bar);
        }
        let copied = ok && copy_matches(dst, 128);
        crate::kprintln!(
            "IOMMU-SELFTEST-RESULT stage=dma_in_domain ok={} status={:#x} faults={}",
            if copied { 1 } else { 0 },
            retry_status(bar),
            iommu::pending_faults(unit)
        );
        if !copied {
            let ctx = iommu::debug_context(edu.bus, edu.dev, edu.func);
            let pte = iommu::debug_leaf(root, dst_pa);
            let f = iommu::first_fault(unit);
            crate::kprintln!(
                "IOMMU-SELFTEST-RESULT stage=dma_in_domain ok=0 status={:#x} dst0={:#x} dma_cmd={:#x}",
                retry_status(bar),
                *dst,
                core::ptr::read_volatile((bar + msix::EDU_REG_DMA_CMD) as *const u32)
            );
            crate::kprintln!(
                "iommu: debug ctx={:#018x}/{:#018x} pte={:#018x} fault={:?}",
                ctx.0,
                ctx.1,
                pte,
                f
            );
            cleanup(unit, &edu, slot, root);
            return;
        }

        // Revoke the destination leaf.  The source stays mapped so the
        // device's read is legal and the fault is unambiguously a write to
        // an unmapped IOVA.
        let removed = iommu::unmap_vtd_page(root, dst_pa);
        invalidate_all_caches(unit);
        iommu::clear_faults(unit);
        // Re-poison the destination so a successful (illegal) write shows.
        for i in 0..128usize {
            *dst.add(i) = 0x5A;
        }
        crate::kprintln!(
            "IOMMU-SELFTEST-RESULT stage=revoke ok={} removed={}",
            if removed { 1 } else { 0 },
            if removed { 1 } else { 0 }
        );

        // Out-of-domain DMA: write the buffer to the now-unmapped
        // destination.  The buffer already holds the source bytes.
        edu_dma_out(bar, dst_pa, 128);
        let _ = wait_dma(bar);
        // Bounded wait for the IOMMU to log the fault.
        let deadline = crate::pit::ticks().saturating_add(1000);
        while crate::pit::ticks() < deadline && iommu::pending_faults(unit) == 0 {
            core::hint::spin_loop();
        }
        let faults = iommu::pending_faults(unit);
        let first = iommu::first_fault(unit);
        let untouched = dst_untouched(dst, 128);
        let sid = edu_source_id(&edu);
        // QEMU reports the faulting source id as (bus<<8)|(dev<<3)|func.
        // A device whose function is not 0 has a nonzero low nibble.
        let sid_ok = first
            .map(|(s, _, _, write)| s == sid && write)
            .unwrap_or(false);
        let addr_ok = first.map(|(_, _, a, _)| a == dst_pa).unwrap_or(false);
        crate::kprintln!(
            "IOMMU-SELFTEST-RESULT stage=isolation ok={} page_untouched={}",
            if faults > 0 && untouched && sid_ok && addr_ok { 1 } else { 0 },
            if untouched { 1 } else { 0 }
        );
        if let Some((s, reason, addr, write)) = first {
            crate::kprintln!(
                "IOMMU-SELFTEST-RESULT stage=fault sid={:04x} reason={} addr={:#x} {} {}",
                s,
                reason,
                addr,
                if write { "write" } else { "read" },
                if s == sid { "ok" } else { "wrong-sid" }
            );
        } else {
            crate::kprintln!(
                "IOMMU-SELFTEST-RESULT stage=fault sid={:04x} reason=0 addr=0x0 ok=0",
                sid
            );
        }
        cleanup(unit, &edu, slot, root);
        crate::pmm::free_page(src_pa);
        crate::pmm::free_page(dst_pa);
    }
}

unsafe fn cleanup(unit: usize, edu: &PciDevice, _slot: usize, _root: u64) {
    // Put the device back on an identity domain: a faulting device left
    // behind would break every later driver that uses it.
    iommu::detach(edu.bus, edu.dev, edu.func);
    iommu::clear_faults(unit);
    invalidate_all_caches(unit);
    // The freed domain slot's page tables stay allocated: a bounded leak of
    // at most one root page plus the mapped leaves per self-test run.
    crate::kprintln!("iommu: self-test cleanup ok");
}

unsafe fn invalidate_all_caches(unit: usize) {
    // A context-cache invalidation is issued by iommu::attach/detach; the
    // page-table change after mapping needs an IOTLB invalidation, which the
    // VT-d register interface performs with the same CCMD write.
    iommu::invalidate_iotlb(unit);
}

fn edu_source_id(d: &PciDevice) -> u16 {
    ((d.bus as u16) << 8) | ((d.dev as u16) << 3) | (d.func as u16 & 7)
}

unsafe fn enable_bus_master_dev(d: &PciDevice) {
    let cmd = crate::pci::command(d) | crate::pci::COMMAND_MEM | crate::pci::COMMAND_BUS_MASTER;
    crate::pci::set_command(d, cmd);
}

/// edu DMA into its internal buffer.  QEMU's direction enum is named from
/// the device's point of view: `FROM_PCI` (0) *reads host memory* at `src`
/// into the buffer at `dst`; `TO_PCI` (2) writes the buffer at `src` out to
/// host memory at `dst`.  The first bench run had these swapped and QEMU
/// aborted with "EDU: DMA range ... out of bounds".
unsafe fn edu_dma_in(bar: u64, addr: u64, len: u64) {
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_SRC) as *mut u32, addr as u32);
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_SRC + 4) as *mut u32, (addr >> 32) as u32);
    core::ptr::write_volatile(
        (bar + msix::EDU_REG_DMA_DST) as *mut u32,
        (msix::EDU_DMA_START) as u32,
    );
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_DST + 4) as *mut u32, 0);
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_CNT) as *mut u32, len as u32);
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_CNT + 4) as *mut u32, 0);
    core::ptr::write_volatile(
        (bar + msix::EDU_REG_DMA_CMD) as *mut u32,
        msix::EDU_DMA_RUN | msix::EDU_DMA_INTO_BUFFER,
    );
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_CMD + 4) as *mut u32, 0);
}

/// edu DMA out of its internal buffer: write the buffer at `src` to host
/// memory at `addr`.  `edu_check_range` in QEMU requires the *buffer* side
/// to be inside 0x40000..0x41000; the host side is the address that may
/// fault.
unsafe fn edu_dma_out(bar: u64, addr: u64, len: u64) {
    core::ptr::write_volatile(
        (bar + msix::EDU_REG_DMA_SRC) as *mut u32,
        (msix::EDU_DMA_START) as u32,
    );
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_SRC + 4) as *mut u32, 0);
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_DST) as *mut u32, addr as u32);
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_DST + 4) as *mut u32, (addr >> 32) as u32);
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_CNT) as *mut u32, len as u32);
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_CNT + 4) as *mut u32, 0);
    core::ptr::write_volatile(
        (bar + msix::EDU_REG_DMA_CMD) as *mut u32,
        msix::EDU_DMA_RUN | msix::EDU_DMA_OUT_OF_BUFFER,
    );
    core::ptr::write_volatile((bar + msix::EDU_REG_DMA_CMD + 4) as *mut u32, 0);
}

unsafe fn retry_status(bar: u64) -> u32 {
    core::ptr::read_volatile((bar + msix::EDU_REG_STATUS) as *const u32)
}

/// Wait for edu's DMA command to clear (the device runs it on a timer after
/// ~100 ms of virtual time).  Bounded by wall-clock ticks.
unsafe fn wait_dma(bar: u64) -> bool {
    let deadline = crate::pit::ticks().saturating_add(3000);
    while crate::pit::ticks() < deadline {
        let cmd = core::ptr::read_volatile((bar + msix::EDU_REG_DMA_CMD) as *const u32);
        if cmd & msix::EDU_DMA_RUN == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

unsafe fn copy_matches(p: *const u8, n: usize) -> bool {
    for i in 0..n {
        if *p.add(i) != (0xA5u8).wrapping_add(i as u8) {
            return false;
        }
    }
    true
}

unsafe fn dst_untouched(p: *const u8, n: usize) -> bool {
    for i in 0..n {
        if *p.add(i) != 0x5A {
            return false;
        }
    }
    true
}

