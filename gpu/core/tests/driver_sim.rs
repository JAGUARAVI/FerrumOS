//! End-to-end driver bring-up tests against the register simulator.
//!
//! These run the **real** `amd`/`nvidia` sequencing functions against
//! [`SimBus`].  They prove that probe, firmware staging, mailbox handshakes,
//! GMC/FIFO programming, ring submission, fence completion, EDID/DP training
//! and modeset execute and read back what the driver expects.  They are
//! simulated evidence: they do not prove register values are correct on
//! silicon, and every hardware-dependent constant is marked in
//! `docs/GRAPHICS_GPU.md`.

use gpu_core::amd::{self, arena as aarena};
use gpu_core::dp::LinkRate;
use gpu_core::fw;
use gpu_core::mmio::{Bus, SystemMem};
use gpu_core::nvidia::{self, GspBootState};
use gpu_core::pci::NvFamily;
use gpu_core::sim::SimBus;
use gpu_core::vbios;
use gpu_core::GpuError;

fn amd_ip() -> Vec<amd::IpEntry> {
    // IP bases are register-aperture offsets and each block owns a 64 KiB
    // window, which is what the largest block-relative register (CP_RB0_* at
    // 0xc100) needs.  Windows must not overlap.
    use gpu_core::regs_amd::ip;
    let mk = |id: u16, base: u32| amd::IpEntry { id, instance: 0, base, size: 0x1_0000 };
    vec![
        mk(ip::MP0, 0x0010_0000),
        mk(ip::MP1, 0x0011_0000),
        mk(ip::GMC, 0x0012_0000),
        mk(ip::GFX, 0x0013_0000),
        mk(ip::SDMA0, 0x0014_0000),
        mk(ip::SDMA1, 0x0015_0000),
        mk(ip::DCN, 0x0016_0000),
        mk(ip::PSP, 0x0017_0000),
        mk(ip::SMU, 0x0018_0000),
        mk(ip::DIO, 0x0019_0000),
    ]
}

/// A VBIOS with ATOM master data plus IP discovery appended after the ROM.
fn amd_vbios() -> Vec<u8> {
    let mut rom = vbios::build_atom_rom(0x7310);
    let disc = amd::build_ip_discovery(&amd_ip());
    rom.extend_from_slice(&disc);
    let units = ((rom.len() + 511) / 512) as u16;
    rom[2..4].copy_from_slice(&units.to_le_bytes());
    rom
}

fn amd_fw_parts() -> Vec<(u32, Vec<u8>)> {
    use gpu_core::fw::psp_type;
    vec![
        (psp_type::PSP_FW_TYPE_ASD, vec![0xa5u8; 256]),
        (psp_type::PSP_FW_TYPE_SOS, vec![0x5au8; 256]),
        (psp_type::PSP_FW_TYPE_GFX, fw::build_amd_fw(0x0a00_0100, 0x1234, &[0x11; 4096])),
        (psp_type::PSP_FW_TYPE_SMU, fw::build_amd_fw(0x0b00_0100, 0x5678, &[0x22; 2048])),
        (psp_type::PSP_FW_TYPE_SDMA, fw::build_amd_fw(0x0c00_0100, 0x9abc, &[0x33; 1024])),
        (psp_type::PSP_FW_TYPE_RLC, fw::build_amd_fw(0x0d00_0100, 0xdef0, &[0x44; 1024])),
        (psp_type::PSP_FW_TYPE_DMCUB, fw::build_amd_fw(0x0e00_0100, 0x0f0f, &[0x55; 2048])),
    ]
}

fn amd_bus() -> Box<SimBus> {
    let mut bus = Box::new(SimBus::amd(amd_ip()));
    bus.set_gtt(0x2_0000_0000, 0x4000_0000);
    bus
}

#[test]
fn amd_full_bringup_against_register_model() {
    let mut bus = amd_bus();
    let vbios = amd_vbios();
    let parts = amd_fw_parts();
    let refs: Vec<(u32, &[u8])> = parts.iter().map(|(t, b)| (*t, b.as_slice())).collect();
    let (mut dev, summary) =
        amd::bring_up(bus.as_mut(), &vbios, &refs, 0x2_0000_0000, 0x4000_0000, None)
            .expect("AMD bring-up must complete against the model");
    assert_eq!(summary.vram_bytes, 256 * 1024 * 1024);
    assert!(summary.ip.complete(), "all IP blocks must resolve");
    assert!(summary.edid_ok, "EDID must be read and parsed over AUX");
    assert!(summary.modes > 0);
    assert_eq!(dev.width, 1920);
    assert_eq!(dev.height, 1080);
    assert_eq!(dev.pitch, 7680);
    let link = dev.link.expect("link trained");
    assert_eq!(link.rate, LinkRate::Hbr3);
    assert_eq!(link.lanes, 4);
    // PSP really staged and "loaded" each signed blob; SMU answered; AUX and
    // the DCN surface update latched.
    assert!(bus.has_event("psp:loaded"));
    assert!(bus.has_event("smu:version"));
    assert!(bus.has_event("aux:ack"));
    assert!(bus.has_event("dcn:surface"));
    assert_eq!(bus.gmc_pt(), aarena::PAGE_TABLE as u64);
    // GFX submission: the ring fence must complete.
    let seq = amd::submit_gfx(&mut dev, bus.as_mut()).expect("gfx fence retires");
    assert_eq!(seq, 1);
    assert!(bus.has_event("gfx:eop"));
}

#[test]
fn amd_sdma_copy_moves_bytes_and_fences() {
    let mut bus = amd_bus();
    let vbios = amd_vbios();
    let parts = amd_fw_parts();
    let refs: Vec<(u32, &[u8])> = parts.iter().map(|(t, b)| (*t, b.as_slice())).collect();
    let (mut dev, _) = amd::bring_up(bus.as_mut(), &vbios, &refs, 0x2_0000_0000, 0x4000_0000, None).unwrap();
    // Use the arena's real VRAM region, which sits above the driver's fixed
    // rings/page tables.
    let src = aarena::VRAM_BASE as u64;
    let dst = aarena::VRAM_BASE as u64 + 0x10000;
    let mut seed = vec![0u8; 4096];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = (i & 0xff) as u8;
    }
    bus.mem_mut().unwrap().write(aarena::VRAM_BASE, &seed);
    let s = amd::submit_sdma(&mut dev, bus.as_mut(), src, dst, 4096).expect("sdma fence retires");
    assert_eq!(s, 1);
    assert!(bus.has_event("sdma:copy"));
    let mut got = [0u8; 16];
    bus.mem_read(dst as usize, &mut got);
    assert_eq!(got, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
}

#[test]
fn amd_flip_latches_and_fences() {
    let mut bus = amd_bus();
    let vbios = amd_vbios();
    let parts = amd_fw_parts();
    let refs: Vec<(u32, &[u8])> = parts.iter().map(|(t, b)| (*t, b.as_slice())).collect();
    let (mut dev, _) = amd::bring_up(bus.as_mut(), &vbios, &refs, 0x2_0000_0000, 0x4000_0000, None).unwrap();
    let seq = amd::flip(&mut dev, bus.as_mut(), 0x3000_0000).expect("flip completes");
    assert!(seq >= 1);
    assert_eq!(dev.scanout_addr, 0x3000_0000);
    let reg = bus.read32(dev.ip.dcn + gpu_core::regs_amd::DCHUBBUB_SURFACE0_ADDR_LO);
    assert_eq!(reg, 0x3000_0000);
}

#[test]
fn amd_probe_rejects_unknown_ip_and_bad_vbios() {
    let bus = amd_bus();
    let mut rom = vbios::build_atom_rom(0x7310);
    // No IP discovery at all.
    assert_eq!(amd::probe(bus.as_ref(), &rom).map(|_| ()), Err(GpuError::NotSupported));
    // Discovery with a missing display block is incomplete.
    let partial = amd::build_ip_discovery(&amd_ip()[..3]);
    rom.extend_from_slice(&partial);
    let units = ((rom.len() + 511) / 512) as u16;
    rom[2..4].copy_from_slice(&units.to_le_bytes());
    assert_eq!(amd::probe(bus.as_ref(), &rom).map(|_| ()), Err(GpuError::NotSupported));
}

#[test]
fn amd_rejects_bad_firmware_blob() {
    let mut bus = amd_bus();
    let vbios = amd_vbios();
    let bad = vec![0u8; 64];
    let parts: Vec<(u32, &[u8])> = vec![(fw::psp_type::PSP_FW_TYPE_GFX, bad.as_slice())];
    assert_eq!(
        amd::bring_up(bus.as_mut(), &vbios, &parts, 0x2_0000_0000, 0x4000_0000, None).map(|_| ()),
        Err(GpuError::BadBlob)
    );
}

#[test]
fn amd_gmc_rejects_misconfigured_model() {
    // A model without a GMC block cannot be programmed.
    let ip = vec![amd::IpEntry {
        id: gpu_core::regs_amd::ip::GFX,
        instance: 0,
        base: 0x1000,
        size: 0x1000,
    }];
    let mut bus = Box::new(SimBus::amd(ip));
    let blocks = amd::IpBlocks { gfx: 0x1000, count: 1, ..Default::default() };
    assert_eq!(
        amd::gmc_init(bus.as_mut(), &blocks, 1 << 28, 0, 1 << 28, 0x1000),
        Err(GpuError::NotSupported)
    );
}

#[test]
fn nvidia_turing_full_bringup_with_gsp() {
    use gpu_core::regs_nv::arch;
    let mut bus = Box::new(SimBus::nvidia(arch::TURING, 512 * 1024 * 1024));
    let vbios = vbios::build_nv_rom(4);
    let gsp = fw::build_nvfw(1, &[0u8; 64], &[0x5a; 8192]);
    let booter = fw::build_nvfw(1, &[0u8; 32], &[0xa5; 512]);
    let (mut dev, summary) = nvidia::bring_up(
        bus.as_mut(),
        &vbios,
        NvFamily::Turing,
        0x2_0000_0000,
        0x4000_0000,
        512 * 1024 * 1024,
        Some((&gsp, &booter)),
        Some((0x8000_0000, 0x20_0000)),
    )
    .expect("Turing bring-up must complete against the model");
    assert_eq!(summary.heads, 4);
    assert_eq!(summary.gsp.state, GspBootState::AwaitingRpcDefinitions);
    assert!(summary.gsp.wpr2_locked);
    assert!(bus.wpr2_locked());
    assert!(bus.gsp_ready());
    assert!(summary.edid_ok);
    assert_eq!(dev.width, 1920);
    assert_eq!(dev.height, 1080);
    let link = dev.link.expect("DP link trained");
    assert_eq!(link.lanes, 4);
    let seq = nvidia::submit_gpfifo(&mut dev, bus.as_mut()).expect("fence retires");
    assert_eq!(seq, 1);
}

#[test]
fn nvidia_pre_gsp_families_skip_wpr2() {
    use gpu_core::regs_nv::arch;
    for (family, arch_id) in [
        (NvFamily::Kepler, arch::KEPLER),
        (NvFamily::Pascal, arch::PASCAL),
    ] {
        let mut bus = Box::new(SimBus::nvidia(arch_id, 256 * 1024 * 1024));
        let vbios = vbios::build_nv_rom(2);
        let (dev, summary) = nvidia::bring_up(
            bus.as_mut(),
            &vbios,
            family,
            0x2_0000_0000,
            0x2000_0000,
            256 * 1024 * 1024,
            None,
            None,
        )
        .expect("pre-GSP bring-up");
        assert_eq!(summary.gsp.state, GspBootState::NotRequired);
        assert!(!summary.gsp.wpr2_locked);
        assert_eq!(dev.heads, 2);
        assert!(summary.edid_ok);
    }
}

#[test]
fn nvidia_gsp_requires_firmware_and_region() {
    use gpu_core::regs_nv::arch;
    let mut bus = Box::new(SimBus::nvidia(arch::TURING, 256 * 1024 * 1024));
    let vbios = vbios::build_nv_rom(4);
    assert_eq!(
        nvidia::bring_up(
            bus.as_mut(),
            &vbios,
            NvFamily::Turing,
            0,
            1 << 28,
            1 << 28,
            None,
            Some((0x8000_0000, 0x20_0000))
        )
        .map(|_| ()),
        Err(GpuError::FirmwareMissing)
    );
}

#[test]
fn nvidia_arch_mismatch_is_rejected() {
    use gpu_core::regs_nv::arch;
    let bus = Box::new(SimBus::nvidia(arch::PASCAL, 1 << 28));
    let vbios = vbios::build_nv_rom(4);
    assert_eq!(
        nvidia::probe(bus.as_ref(), &vbios, NvFamily::Turing).map(|_| ()),
        Err(GpuError::NotSupported)
    );
}

#[test]
fn nvidia_wpr2_must_fit_and_be_aligned() {
    use gpu_core::regs_nv::arch;
    let mut bus = Box::new(SimBus::nvidia(arch::TURING, 1 << 28));
    let vbios = vbios::build_nv_rom(4);
    let gsp = fw::build_nvfw(1, &[0u8; 16], &[0x5a; 8192]);
    let booter = fw::build_nvfw(1, &[0u8; 16], &[0xa5; 128]);
    assert_eq!(
        nvidia::bring_up(
            bus.as_mut(),
            &vbios,
            NvFamily::Turing,
            0,
            1 << 28,
            1 << 28,
            Some((&gsp, &booter)),
            Some((0x8000_0000, 0x2_0000))
        )
        .map(|_| ()),
        Err(GpuError::NoSpace)
    );
    assert_eq!(
        nvidia::bring_up(
            bus.as_mut(),
            &vbios,
            NvFamily::Turing,
            0,
            1 << 28,
            1 << 28,
            Some((&gsp, &booter)),
            Some((0x8000_1000, 0x20_0000))
        )
        .map(|_| ()),
        Err(GpuError::BadBar)
    );
}

// ---- KMS atomic validation (the rules ioctl_atomic relies on) -------------

fn topology_with(mode: gpu_core::edid::Mode) -> gpu_core::kms::Topology {
    gpu_core::kms::Topology {
        crtcs: vec![gpu_core::kms::Crtc {
            id: 1,
            index: 0,
            possible_encoders: 1,
            max_clock_khz: 600_000,
        }],
        encoders: vec![gpu_core::kms::Encoder {
            id: 2,
            kind: gpu_core::kms::EncoderKind::DisplayPort,
            possible_crtcs: 1,
            possible_clones: 1,
        }],
        connectors: vec![gpu_core::kms::Connector {
            id: 3,
            kind: gpu_core::kms::ConnectorKind::DisplayPort,
            index: 0,
            encoders: [2, 0],
            encoder_count: 1,
            connection: gpu_core::kms::Connection::Connected,
            modes: vec![mode],
        }],
        planes: vec![gpu_core::kms::Plane {
            id: 4,
            kind: gpu_core::kms::PlaneType::Primary,
            possible_crtcs: 1,
            formats: [0x3432_5258, 0, 0, 0],
            format_count: 1,
        }],
    }
}

fn hd_mode() -> gpu_core::edid::Mode {
    let e = gpu_core::edid::parse(&gpu_core::edid::fixtures::sample_edid()).unwrap();
    *e.modes.iter().find(|m| m.hactive == 1920).unwrap()
}

#[test]
fn kms_atomic_accepts_the_live_timing() {
    let m = hd_mode();
    let t = topology_with(m);
    let crtc = gpu_core::kms::CrtcState { crtc: 1, fb: 9, active: true, mode: m };
    let plane = gpu_core::kms::PlaneState {
        plane: 4,
        crtc: 1,
        fb: 9,
        src: gpu_core::kms::Rect { x: 0, y: 0, w: 1920, h: 1080 },
        dst: gpu_core::kms::Rect { x: 0, y: 0, w: 1920, h: 1080 },
        visible: true,
    };
    let conn = gpu_core::kms::ConnectorState { connector: 3, crtc: 1 };
    assert_eq!(
        gpu_core::kms::validate(&t, &[crtc], &[plane], &[conn]),
        Ok(())
    );
}

#[test]
fn kms_atomic_rejects_out_of_range_destination() {
    let m = hd_mode();
    let t = topology_with(m);
    let crtc = gpu_core::kms::CrtcState { crtc: 1, fb: 9, active: true, mode: m };
    let plane = gpu_core::kms::PlaneState {
        plane: 4,
        crtc: 1,
        fb: 9,
        src: gpu_core::kms::Rect { x: 0, y: 0, w: 1920, h: 1080 },
        dst: gpu_core::kms::Rect { x: 0, y: 0, w: 65535, h: 1080 },
        visible: true,
    };
    let conn = gpu_core::kms::ConnectorState { connector: 3, crtc: 1 };
    assert_eq!(
        gpu_core::kms::validate(&t, &[crtc], &[plane], &[conn]),
        Err(gpu_core::GpuError::InvalidMode)
    );
}

#[test]
fn kms_atomic_rejects_a_disconnected_connector() {
    let m = hd_mode();
    let mut t = topology_with(m);
    t.connectors[0].connection = gpu_core::kms::Connection::Disconnected;
    let crtc = gpu_core::kms::CrtcState { crtc: 1, fb: 9, active: true, mode: m };
    let conn = gpu_core::kms::ConnectorState { connector: 3, crtc: 1 };
    assert!(gpu_core::kms::validate(&t, &[crtc], &[], &[conn]).is_err());
}

#[test]
fn kms_atomic_rejects_plane_on_wrong_crtc() {
    let m = hd_mode();
    let mut t = topology_with(m);
    t.planes[0].possible_crtcs = 0;
    let crtc = gpu_core::kms::CrtcState { crtc: 1, fb: 9, active: true, mode: m };
    let plane = gpu_core::kms::PlaneState {
        plane: 4,
        crtc: 1,
        fb: 9,
        src: gpu_core::kms::Rect { x: 0, y: 0, w: 1920, h: 1080 },
        dst: gpu_core::kms::Rect { x: 0, y: 0, w: 1920, h: 1080 },
        visible: true,
    };
    let conn = gpu_core::kms::ConnectorState { connector: 3, crtc: 1 };
    assert!(gpu_core::kms::validate(&t, &[crtc], &[plane], &[conn]).is_err());
}

// ---- Arena partition invariants ------------------------------------------
//
// The driver's fixed state (rings, PSP directory, page tables, WPR2) and the
// VRAM allocator share one contiguous DMA arena.  If their ranges overlap, a
// scanout buffer silently overwrites a ring.  These assertions pin the split.

#[test]
fn amd_arena_state_precedes_vram() {
    let a = gpu_core::amd::arena::ARENA_BYTES;
    let v = gpu_core::amd::arena::VRAM_BASE;
    assert!(v < a);
    // Every fixed structure must end before VRAM starts.
    for (name, end) in [
        // The firmware staging window is PSP_DIR..PSP_CLOBBER; the loader
        // rejects a blob that would cross it.
        ("PSP dir", gpu_core::amd::arena::PSP_CLOBBER),
        ("GFX ring", gpu_core::amd::arena::GFX_RING + gpu_core::amd::arena::GFX_RING_BYTES),
        ("SDMA ring", gpu_core::amd::arena::SDMA_RING + gpu_core::amd::arena::SDMA_RING_BYTES),
        ("fence slots", gpu_core::amd::arena::FENCE_BASE + 0x1000),
        ("page table", gpu_core::amd::arena::PAGE_TABLE + 0x1000),
        ("EDID", gpu_core::amd::arena::EDID_BUF + 0x1000),
    ] {
        assert!(end <= v, "{name} ends at {end:#x}, past VRAM base {v:#x}");
    }
    assert_eq!(
        gpu_core::amd::vram_backing_offset(0),
        Some(gpu_core::amd::arena::VRAM_BASE)
    );
    assert_eq!(gpu_core::amd::vram_backing_offset(u64::MAX), None);
}

#[test]
fn nvidia_arena_state_precedes_vram() {
    use gpu_core::nvidia::arena;
    assert!(arena::VRAM_BASE < arena::ARENA_BYTES);
    for (name, end) in [
        ("GPFIFO", arena::GPFIFO + arena::GPFIFO_BYTES),
        ("pushbuffer", arena::PUSHBUF + arena::PUSHBUF_BYTES),
        ("channel instance", arena::CHAN_INST + 0x1000),
        ("semaphore", arena::SEMAPHORE + 0x1000),
        ("WPR2 queue", arena::WPR2_QUEUE + 0x1000),
    ] {
        assert!(end <= arena::VRAM_BASE, "{name} ends at {end:#x}");
    }
    assert_eq!(
        gpu_core::nvidia::vram_backing_offset(0),
        Some(arena::VRAM_BASE)
    );
    assert_eq!(gpu_core::nvidia::vram_backing_offset(u64::MAX), None);
}

#[test]
fn amd_hotplug_reports_the_modelled_panel() {
    let mut bus = amd_bus();
    let vbios = amd_vbios();
    let parts = amd_fw_parts();
    let refs: Vec<(u32, &[u8])> = parts.iter().map(|(t, b)| (*t, b.as_slice())).collect();
    let (dev, _) = amd::bring_up(bus.as_mut(), &vbios, &refs, 0x2_0000_0000, 0x4000_0000, None).unwrap();
    assert!(amd::hpd_connected(bus.as_ref(), &dev.ip));
    // No interrupt is latched in the model, and acking is a no-op.
    assert!(!amd::hpd_ack(bus.as_mut(), &dev.ip));
    // Removing the panel clears the bit.
    let dio = dev.ip.dio;
    bus.write32(dio + gpu_core::regs_amd::HPD0_STATUS, 0);
    assert!(!amd::hpd_connected(bus.as_ref(), &dev.ip));
}

#[test]
fn nvidia_hotplug_follows_sor_attach() {
    use gpu_core::regs_nv::arch;
    let mut bus = Box::new(SimBus::nvidia(arch::TURING, 1 << 28));
    let vbios = vbios::build_nv_rom(4);
    let gsp = fw::build_nvfw(1, &[0u8; 16], &[0x5a; 8192]);
    let booter = fw::build_nvfw(1, &[0u8; 16], &[0xa5; 128]);
    nvidia::bring_up(
        bus.as_mut(),
        &vbios,
        NvFamily::Turing,
        0,
        1 << 28,
        1 << 28,
        Some((&gsp, &booter)),
        Some((0x8000_0000, 0x20_0000)),
    )
    .unwrap();
    assert!(nvidia::hpd_connected(bus.as_ref(), 0));
    bus.write32(gpu_core::regs_nv::NV_PDISP_HPD_STATUS, 0);
    bus.write32(gpu_core::regs_nv::sor_reg(0, gpu_core::regs_nv::SOR_STATE), 0);
    assert!(!nvidia::hpd_connected(bus.as_ref(), 0));
}
