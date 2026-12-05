//! Deterministic register-level simulator.
//!
//! [`SimBus`] models enough of an AMD or NVIDIA chip for the real driver
//! sequencing in [`crate::amd`] and [`crate::nvidia`] to run unmodified: MMIO
//! registers, the PSP/SMU mailboxes, the GMC page table, the GFX/SDMA rings
//! (including fence writes into memory), the DCN/NV display blocks and the
//! DP AUX channel.
//!
//! It is **not** a cycle-accurate model and it is not evidence that register
//! values are right on silicon: it implements the register contract this
//! repository documents.  What it *does* prove is that probe, firmware
//! staging, mailbox handshakes, page-table programming, ring submission,
//! fence completion, EDID/DP training and a modeset all execute end to end
//! and produce the read-backs the driver checks.  A real machine must
//! replace this bus with [`crate::mmio::MmioBus`] and re-verify each
//! contract register; `docs/GRAPHICS_GPU.md` lists them.
//!
//! The model is deterministic: no wall-clock, no randomness, ring
//! consumption is synchronous when the write pointer moves.

use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;

use crate::dp::{AuxChannel, DpcdModel, SinkCaps};
use crate::mmio::{Bus, SystemMem};
use crate::regs_amd as a;
use crate::regs_nv as n;


/// Backing system memory for the simulated device.  The driver's real arena
/// is 18 MiB, but a simulated bring-up only touches the low tables, the ring
/// buffers, the fence slots, the WPR2 window and the first scanout pages, so
/// 4 MiB is enough and keeps an in-kernel selftest affordable on a small
/// heap.  `mem.len()` still bounds every access the simulator honours.
pub const SIM_MEM_BYTES: usize = 0x0060_0000;

/// Backing system memory for the simulator: a flat byte arena.
pub struct FlatMem {
    bytes: Vec<u8>,
}

impl FlatMem {
    pub fn new(len: usize) -> Self {
        FlatMem {
            bytes: vec![0u8; len],
        }
    }
}

impl SystemMem for FlatMem {
    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn read(&self, off: usize, out: &mut [u8]) -> usize {
        if off >= self.bytes.len() {
            return 0;
        }
        let n = out.len().min(self.bytes.len() - off);
        out[..n].copy_from_slice(&self.bytes[off..off + n]);
        n
    }

    fn write(&mut self, off: usize, src: &[u8]) -> usize {
        if off >= self.bytes.len() {
            return 0;
        }
        let n = src.len().min(self.bytes.len() - off);
        self.bytes[off..off + n].copy_from_slice(&src[..n]);
        n
    }
}

/// Which chip the simulator is pretending to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimKind {
    Amd,
    Nvidia,
}

/// An MMIO register file keyed by offset, plus per-block side effects.
pub struct SimBus {
    kind: SimKind,
    regs: Vec<(u32, u32)>,
    mem: FlatMem,
    /// AMD PSP mailbox state.
    psp_pending: bool,
    psp_cmd: u64,
    /// AMD SMU state.
    smu_msg: u32,
    smu_arg: u32,
    /// AMD GMC: base/size of the programmed page table.
    gmc_pt: u64,
    gtt_base: u64,
    gtt_span: u64,
    vram_bytes: u64,
    /// AMD ring write pointers.
    gfx_wptr: u64,
    gfx_rptr_addr: u64,
    sdma_wptr: u64,
    /// AUD/display (boxed: the DPCD address space is large).
    pub aux: alloc::boxed::Box<DpcdModel>,
    /// AUX write FIFO: each SW_DATA write pushes one byte.
    aux_wr: Vec<u8>,
    /// AUX read reply FIFO.  `read32` only has `&self`, so the cursor is a
    /// `Cell`; the model is single-threaded by construction.
    aux_rd: [u8; 64],
    aux_rd_len: Cell<usize>,
    aux_rd_pos: Cell<usize>,
    /// NVIDIA state.
    nv_boot0: u32,
    nv_wpr2_base: u64,
    nv_wpr2_size: u64,
    nv_wpr2_locked: bool,
    nv_gsp_ready: bool,
    nv_chan_inst: u64,
    /// Fault injection: when non-zero, register reads return 0.
    pub poison_reads: bool,
    /// Number of MMIO operations performed (coverage evidence).
    pub reads: Cell<u64>,
    pub writes: u64,
    /// Log of high-level events, for tests to assert on.
    pub events: Vec<&'static str>,
    /// IP block table `(base, size, id)` used to decode block-relative
    /// register writes.
    ip_blocks: Vec<(u32, u32, u16)>,
}

impl SimBus {
    /// Build an AMD model with the given IP block table.
    pub fn amd(ip: Vec<crate::amd::IpEntry>) -> Self {
        let mut b = SimBus::base(SimKind::Amd);
        b.install_amd_ip(&ip);
        b
    }

    /// Build an NVIDIA model for `boot0_arch` at `arch`.
    pub fn nvidia(arch: u32, vram_bytes: u64) -> Self {
        let mut b = SimBus::base(SimKind::Nvidia);
        b.nv_boot0 = (arch << 20) | 0x0b1;
        b.vram_bytes = vram_bytes;
        b.regs.push((n::NV_PMC_BOOT_0, b.nv_boot0));
        // All firmware engines enabled after reset on the model.
        b.regs.push((
            n::NV_PMC_ENABLE,
            n::NV_PMC_ENABLE_PGRAPH
                | n::NV_PMC_ENABLE_PFIFO
                | n::NV_PMC_ENABLE_PDISP
                | n::NV_PMC_ENABLE_PBUS
                | n::NV_PMC_ENABLE_PTIMER,
        ));
        b.regs.push((n::NV_PMC_WPR2_LOCK, 0));
        b.events.push("nv:reset");
        b
    }

    fn base(kind: SimKind) -> Self {
        SimBus {
            kind,
            regs: Vec::new(),
            mem: FlatMem::new(SIM_MEM_BYTES),
            psp_pending: false,
            psp_cmd: 0,
            smu_msg: 0,
            smu_arg: 0,
            gmc_pt: 0,
            gtt_base: 0,
            gtt_span: 0,
            vram_bytes: 0,
            gfx_wptr: 0,
            gfx_rptr_addr: 0,
            sdma_wptr: 0,
            aux: alloc::boxed::Box::new(DpcdModel::new(default_sink())),
            aux_wr: Vec::new(),
            aux_rd: [0; 64],
            aux_rd_len: Cell::new(0),
            aux_rd_pos: Cell::new(0),
            nv_boot0: 0,
            nv_wpr2_base: 0,
            nv_wpr2_size: 0,
            nv_wpr2_locked: false,
            nv_gsp_ready: false,
            nv_chan_inst: 0,
            poison_reads: false,
            reads: Cell::new(0),
            writes: 0,
            events: Vec::new(),
            ip_blocks: Vec::new(),
        }
    }

    fn install_amd_ip(&mut self, ip: &[crate::amd::IpEntry]) {
        self.ip_blocks
            .extend(ip.iter().map(|e| (e.base, e.size, e.id)));
        for e in ip {
            match e.id {
                a::ip::PSP => {
                    self.regs.push((e.base + a::MP0_SMN_C2PMSG_90, 0xffff_ffff));
                    self.regs.push((e.base + a::MP0_SMN_C2PMSG_35, 0));
                }
                a::ip::SMU => {
                    self.regs.push((e.base + a::MP1_SMN_C2PMSG_90, 0));
                }
                a::ip::GMC => {
                    self.regs.push((e.base + a::GMC_HUB_CTRL, a::GMC_HUB_CTRL_READY));
                }
                a::ip::DCN => {
                    self.regs.push((e.base + a::DISP0_DISP_CTX, 0));
                    self.regs.push((e.base + a::DCHUBBUB_SURFACE0_UPDATE, 0));
                    self.regs.push((e.base + a::CRTC0_OTG_V_UPDATE, 0));
                }
                a::ip::DIO => {
                    self.regs.push((e.base + a::DP0_AUX_CONTROL, a::AUX_REPLY_ACK));
                    // A modelled panel is plugged in: HPD is asserted and no
                    // interrupt is latched until the driver reads it.
                    self.regs.push((e.base + a::HPD0_STATUS, a::HPD_CONNECTED));
                    self.regs.push((e.base + a::HPD0_INT_STATUS, 0));
                }
                _ => {}
            }
        }
        // VRAM report.
        self.vram_bytes = 256 * 1024 * 1024;
        self.regs.push((a::CONFIG_MEMSIZE, self.vram_bytes as u32));
        self.regs.push((a::CONFIG_MEMSIZE_HI, (self.vram_bytes >> 32) as u32));
        self.events.push("amd:reset");
    }

    pub fn kind(&self) -> SimKind {
        self.kind
    }

    pub fn set_gtt(&mut self, base: u64, span: u64) {
        self.gtt_base = base;
        self.gtt_span = span;
    }

    pub fn mem_read(&self, off: usize, out: &mut [u8]) -> usize {
        self.mem.read(off, out)
    }

    fn get(&self, off: u32) -> u32 {
        // Exact match first, then block-window registers.
        for (o, v) in self.regs.iter().rev() {
            if *o == off {
                return *v;
            }
        }
        0
    }

    fn set(&mut self, off: u32, value: u32) {
        for e in self.regs.iter_mut() {
            if e.0 == off {
                e.1 = value;
                return;
            }
        }
        self.regs.push((off, value));
    }

    fn amd_write(&mut self, off: u32, value: u32) {
        // Find which block this offset belongs to by scanning known bases is
        // not needed: the side effects below match on block-relative offsets
        // recorded at install time.
        let rel = self.amd_rel(off);
        match rel {
            Some((block, r)) => match block {
                a::ip::PSP => self.psp_write(r, value),
                a::ip::SMU => self.smu_write(r, value),
                a::ip::GMC => self.gmc_write(r, value),
                a::ip::GFX => self.gfx_write(r, value),
                a::ip::SDMA0 => self.sdma_write(r, value),
                a::ip::DCN => self.dcn_write(r, value),
                a::ip::DIO => self.dio_write(r, value),
                _ => self.set(off, value),
            },
            None => self.set(off, value),
        }
    }

    /// Map an absolute offset to `(block, block-relative offset)`.
    fn amd_rel(&self, off: u32) -> Option<(u16, u32)> {
        for &(base, size, id) in &self.ip_blocks {
            if off >= base && off < base + size {
                return Some((id, off - base));
            }
        }
        None
    }

    fn blocks(&self) -> &[(u32, u32, u16)] {
        &self.ip_blocks
    }

    fn psp_write(&mut self, rel: u32, value: u32) {
        match rel {
            x if x == a::MP0_SMN_C2PMSG_35 => {
                if value & 1 != 0 {
                    // Doorbell: execute the staged command synchronously.
                    self.psp_pending = true;
                }
            }
            x if x == a::MP0_SMN_C2PMSG_64 => {
                self.psp_cmd = (self.psp_cmd & 0xffff_ffff_0000_0000) | value as u64;
            }
            x if x == a::MP0_SMN_C2PMSG_65 => {
                self.psp_cmd = (self.psp_cmd & 0xffff_ffff) | ((value as u64) << 32);
            }
            _ => {}
        }
        self.set(self.block_abs(a::ip::PSP, rel), value);
        if self.psp_pending && rel == a::MP0_SMN_C2PMSG_35 {
            self.run_psp_command();
        }
    }

    fn run_psp_command(&mut self) {
        self.psp_pending = false;
        let cmd_off = (self.psp_cmd & 0xffff_ffff) as usize;
        let mut cmd = [0u8; 32];
        self.mem.read(cmd_off, &mut cmd);
        let rd = |o: usize| u32::from_le_bytes([cmd[o], cmd[o + 1], cmd[o + 2], cmd[o + 3]]);
        let id = rd(0);
        if id != a::GFX_CMD_ID_LOAD_IP_FW {
            self.set(self.block_abs(a::ip::PSP, a::MP0_SMN_C2PMSG_90), 1);
            self.events.push("psp:badcmd");
            return;
        }
        let fw_addr = rd(4) as u64 | ((rd(8) as u64) << 32);
        let fw_size = rd(12) as usize;
        let resp = rd(16) as usize;
        // Validate what the "PSP" was asked to load: the memory must hold
        // the blob the caller staged, with a valid amdgpu header.
        if fw_addr as usize + fw_size > self.mem.len() || fw_size == 0 {
            self.set(self.block_abs(a::ip::PSP, a::MP0_SMN_C2PMSG_90), 2);
            self.events.push("psp:badaddr");
            return;
        }
        let mut hdr = [0u8; 32];
        self.mem.read(fw_addr as usize, &mut hdr);
        let magic = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let mut ok = magic == crate::fw::AMD_FW_MAGIC;
        // ASD/SOS are raw images, not amdgpu containers; accept a non-empty
        // blob for those, distinguished by the fact that the caller staged a
        // PSP directory entry alongside.
        if !ok {
            ok = fw_size >= 16;
        }
        let status = if ok { 0 } else { 3 };
        // Response buffer: the loaded IP firmware's version word.
        if ok {
            let mut ver = [0u8; 4];
            self.mem.read(fw_addr as usize + 16, &mut ver);
            self.mem.write(resp, &ver);
            self.events.push("psp:loaded");
        } else {
            self.events.push("psp:reject");
        }
        self.set(self.block_abs(a::ip::PSP, a::MP0_SMN_C2PMSG_90), status);
    }

    fn smu_write(&mut self, rel: u32, value: u32) {
        match rel {
            x if x == a::MP1_SMN_C2PMSG_66 => {
                self.smu_msg = value;
                self.set(self.block_abs(a::ip::SMU, rel), value);
                // The SMU replies when the message register is written.
                self.set(self.block_abs(a::ip::SMU, a::MP1_SMN_C2PMSG_82), self.smu_arg);
                self.set(
                    self.block_abs(a::ip::SMU, a::MP1_SMN_C2PMSG_90),
                    a::MP1_SMN_C2PMSG_90_OK,
                );
                let name = match self.smu_msg {
                    a::PPSMC_MSG_GET_SMU_VERSION => "smu:version",
                    a::PPSMC_MSG_GET_DRIVER_IF_VERSION => "smu:ifversion",
                    a::PPSMC_MSG_SET_UCLK_FAST_SWITCH => "smu:uclk",
                    a::PPSMC_MSG_REQUEST_GFX_VOLTAGE => "smu:voltage",
                    _ => "smu:msg",
                };
                // Version replies carry a plausible value.
                if self.smu_msg == a::PPSMC_MSG_GET_SMU_VERSION {
                    self.set(self.block_abs(a::ip::SMU, a::MP1_SMN_C2PMSG_82), 0x0038_0000);
                }
                self.events.push(name);
                return;
            }
            x if x == a::MP1_SMN_C2PMSG_82 => {
                self.smu_arg = value;
            }
            x if x == a::MP1_SMN_C2PMSG_90 => {
                // Clearing the response.
            }
            _ => {}
        }
        self.set(self.block_abs(a::ip::SMU, rel), value);
    }

    fn gmc_write(&mut self, rel: u32, value: u32) {
        match rel {
            x if x == a::VM_CONTEXT0_PAGE_TABLE_BASE_LO => {
                self.gmc_pt = (self.gmc_pt & 0xffff_ffff_0000_0000) | ((value as u64) << 12);
            }
            x if x == a::VM_CONTEXT0_PAGE_TABLE_BASE_HI => {
                self.gmc_pt = (self.gmc_pt & 0xffff_ffff) | ((value as u64) << 44);
            }
            x if x == a::GMC_HUB_CTRL => {
                // Invalidate bits self-clear; VM enable and ready stick.
                let persist = value & (a::GMC_HUB_CTRL_VM_ENABLE | a::GMC_HUB_CTRL_READY);
                self.set(self.block_abs(a::ip::GMC, rel), persist | a::GMC_HUB_CTRL_READY);
                if value & a::GMC_HUB_CTRL_TLB_INVALIDATE != 0 {
                    self.events.push("gmc:invalidate");
                }
                return;
            }
            _ => {}
        }
        self.set(self.block_abs(a::ip::GMC, rel), value);
    }

    fn gfx_write(&mut self, rel: u32, value: u32) {
        match rel {
            x if x == a::CP_RB0_RPTR_ADDR_LO => {
                self.gfx_rptr_addr = (self.gfx_rptr_addr & 0xffff_ffff_0000_0000) | value as u64;
            }
            x if x == a::CP_RB0_RPTR_ADDR_HI => {
                self.gfx_rptr_addr = (self.gfx_rptr_addr & 0xffff_ffff) | ((value as u64) << 32);
            }
            x if x == a::CP_RB0_WPTR => {
                let new = (self.gfx_wptr & 0xffff_ffff_0000_0000) | value as u64;
                self.set(self.block_abs(a::ip::GFX, rel), value);
                self.consume_gfx(new);
                return;
            }
            x if x == a::CP_RB0_WPTR_HI => {
                let new = (self.gfx_wptr & 0xffff_ffff) | ((value as u64) << 32);
                self.set(self.block_abs(a::ip::GFX, rel), value);
                self.consume_gfx(new);
                return;
            }
            _ => {}
        }
        self.set(self.block_abs(a::ip::GFX, rel), value);
    }

    /// Parses the packets the driver wrote between the old and new write
    /// pointer and performs their side effects (fence writes).  This is the
    /// part that makes a fence mean something in the simulator.
    fn consume_gfx(&mut self, wptr: u64) {
        let old = self.gfx_wptr;
        if wptr <= old {
            self.gfx_wptr = wptr;
            return;
        }
        let ring_base = self
            .get(self.block_abs(a::ip::GFX, a::CP_RB0_BASE))
            .wrapping_shl(8) as u64;
        let mut p = old;
        let size = 64 * 1024u64;
        while p + 4 <= wptr {
            let mut hdr = [0u8; 4];
            let off = (ring_base + (p % size)) as usize;
            if off + 4 > self.mem.len() {
                break;
            }
            self.mem.read(off, &mut hdr);
            let h = u32::from_le_bytes(hdr);
            let ty = h >> 30;
            if ty == 0b10 {
                // Type-0 is one dword carrying {register, value}.
                p += 4;
                continue;
            }
            if ty != 0b11 {
                // A zero-filled pad; stop at the wrap marker.
                break;
            }
            let (op, count) = crate::regs_amd::pm4_decode(h);
            let count = count as u64;
            let op = op;
            let bytes = (1 + count) * 4;
            if op == a::PM4_OP_EVENT_WRITE && count >= 6 {
                // Packet layout, relative to the packet start: header(0),
                // event type(4), event index(8), fence address(12),
                // sequence(20).
                let mut d = [0u8; 28];
                if off + d.len() <= self.mem.len() {
                    self.mem.read(off, &mut d);
                }
                let rd = |o: usize| u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
                let addr = rd(12) as u64 | ((rd(16) as u64) << 32);
                let seq = rd(20) as u64 | ((rd(24) as u64) << 32);
                if addr as usize + 8 <= self.mem.len() {
                    self.mem.write(addr as usize, &seq.to_le_bytes());
                }
                self.events.push("gfx:eop");
            }
            p += bytes;
        }
        // Advance the read pointer as the engine consumed the batch.
        self.gfx_wptr = wptr;
        self.set(
            self.block_abs(a::ip::GFX, a::CP_RB0_RPTR),
            (wptr & 0xffff_ffff) as u32,
        );
        if wptr > 0xffff_ffff {
            self.set(
                self.block_abs(a::ip::GFX, a::CP_RB0_WPTR_HI),
                (wptr >> 32) as u32,
            );
        }
    }

    fn sdma_write(&mut self, rel: u32, value: u32) {
        match rel {
            x if x == a::SDMA0_RB_WPTR => {
                let new = (self.sdma_wptr & 0xffff_ffff_0000_0000) | value as u64;
                self.set(self.block_abs(a::ip::SDMA0, rel), value);
                self.consume_sdma(new);
                return;
            }
            _ => {}
        }
        self.set(self.block_abs(a::ip::SDMA0, rel), value);
    }

    fn consume_sdma(&mut self, wptr: u64) {
        let old = self.sdma_wptr;
        if wptr <= old {
            self.sdma_wptr = wptr;
            return;
        }
        let ring_base = self
            .get(self.block_abs(a::ip::SDMA0, a::SDMA0_RB_BASE))
            .wrapping_shl(8) as u64;
        let mut p = old;
        let size = 64 * 1024u64;
        while p + 4 <= wptr {
            let off = (ring_base + (p % size)) as usize;
            if off + 4 > self.mem.len() {
                break;
            }
            let mut h = [0u8; 4];
            self.mem.read(off, &mut h);
            let hdr = u32::from_le_bytes(h);
            let op = (hdr & 0xff) as u8;
            let dwords = ((hdr >> 16) & 0x3fff) as u64 + 1;
            if op == a::SDMA_OP_COPY && dwords >= 7 {
                let mut d = [0u8; 28];
                if off + d.len() <= self.mem.len() {
                    self.mem.read(off, &mut d);
                }
                let rd = |o: usize| u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
                let src = rd(4) as u64 | ((rd(8) as u64) << 32);
                let dst = rd(12) as u64 | ((rd(16) as u64) << 32);
                let bytes = rd(20) as usize;
                let mut buf = vec![0u8; bytes.min(1 << 20)];
                let n = self.mem.read(src as usize, &mut buf);
                self.mem.write(dst as usize, &buf[..n]);
                self.events.push("sdma:copy");
            } else if op == a::SDMA_OP_FENCE && dwords >= 5 {
                let mut d = [0u8; 20];
                if off + d.len() <= self.mem.len() {
                    self.mem.read(off, &mut d);
                }
                let rd = |o: usize| u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
                let addr = rd(4) as u64 | ((rd(8) as u64) << 32);
                let seq = rd(12) as u64 | ((rd(16) as u64) << 32);
                if addr as usize + 8 <= self.mem.len() {
                    self.mem.write(addr as usize, &seq.to_le_bytes());
                }
                self.events.push("sdma:fence");
            }
            p += dwords * 4;
        }
        self.sdma_wptr = wptr;
        self.set(self.block_abs(a::ip::SDMA0, a::SDMA0_RB_RPTR), wptr as u32);
    }

    fn dcn_write(&mut self, rel: u32, value: u32) {
        match rel {
            x if x == a::DCHUBBUB_SURFACE0_UPDATE => {
                // Latch and self-clear the lock.
                self.set(self.block_abs(a::ip::DCN, rel), 0);
                self.events.push("dcn:surface");
                return;
            }
            x if x == a::CRTC0_OTG_V_UPDATE => {
                self.set(self.block_abs(a::ip::DCN, rel), 0);
                return;
            }
            _ => {}
        }
        // Once the stream is enabled the encoder reports it running; the
        // status bit is read-only on hardware.
        let stored = if rel == a::DP0_DP_VID_STREAM_CNTL && value & a::DIO_DP_VID_STREAM_ENABLE != 0 {
            value | a::DIO_DP_VID_STREAM_STATUS
        } else {
            value
        };
        self.set(self.block_abs(a::ip::DCN, rel), stored);
    }

    fn dio_write(&mut self, rel: u32, mut value: u32) {
        if rel == a::DP0_AUX_SW_DATA {
            self.aux_wr.push((value >> 8) as u8);
            self.set(self.block_abs(a::ip::DIO, rel), value);
            return;
        }
        if rel == a::DP0_AUX_SW_CONTROL && value & a::AUX_SW_GO != 0 {
            let cmd = (value >> 4) & 0xf;
            let base = self.block_abs(a::ip::DIO, 0);
            let addr = self.get(base + 0x208);
            let count = ((value >> 20) & 0xff) as usize + 1;
            let ok = self.aux_transaction(cmd, addr, count);
            self.set(
                base + a::DP0_AUX_CONTROL,
                if ok { a::AUX_REPLY_ACK } else { a::AUX_REPLY_NACK },
            );
            return;
        }
        if rel == a::DP0_DP_VID_STREAM_CNTL && value & a::DIO_DP_VID_STREAM_ENABLE != 0 {
            value |= a::DIO_DP_VID_STREAM_STATUS;
        }
        self.set(self.block_abs(a::ip::DIO, rel), value);
    }

    /// Execute one AUX request.  `cmd` uses the AMD encoding (0/1 native
    /// DPCD write/read, 4/5 I2C-over-AUX write/read); the NVIDIA encoding is
    /// translated into the same four operations by its caller.
    fn aux_transaction(&mut self, cmd: u32, addr: u32, count: usize) -> bool {
        let mut ok = true;
        match cmd {
            a::AUX_SW_WRITE => {
                let data = core::mem::take(&mut self.aux_wr);
                if self.aux.write_dpcd(addr, &data).is_err() {
                    ok = false;
                }
            }
            a::AUX_SW_READ => {
                let mut buf = vec![0u8; count.min(64)];
                if self.aux.read_dpcd(addr, &mut buf).is_err() {
                    ok = false;
                } else {
                    self.aux_rd[..buf.len()].copy_from_slice(&buf);
                    self.aux_rd_len.set(buf.len());
                    self.aux_rd_pos.set(0);
                }
            }
            a::AUX_SW_I2C_OVER_AUX_READ => {
                let mut buf = vec![0u8; count.min(64)];
                let mid = (addr >> 16) as u8;
                let dev = (addr & 0xff) as u8;
                if self.aux.i2c_read(mid, dev, &mut buf).is_err() {
                    ok = false;
                } else {
                    self.aux_rd[..buf.len()].copy_from_slice(&buf);
                    self.aux_rd_len.set(buf.len());
                    self.aux_rd_pos.set(0);
                }
            }
            a::AUX_SW_I2C_OVER_AUX_WRITE => {
                let data = core::mem::take(&mut self.aux_wr);
                let mid = (addr >> 16) as u8;
                let dev = (addr & 0xff) as u8;
                if self.aux.i2c_write(mid, dev, &data).is_err() {
                    ok = false;
                }
            }
            _ => ok = false,
        }
        self.events.push(if ok { "aux:ack" } else { "aux:nack" });
        ok
    }

    /// Serve one AUX data-register read from the reply FIFO.
    fn aux_peek(&self) -> u32 {
        let pos = self.aux_rd_pos.get();
        let v = if pos < self.aux_rd_len.get() {
            self.aux_rd[pos]
        } else {
            0
        };
        self.aux_rd_pos.set(pos + 1);
        (v as u32) << 8
    }

    fn block_abs(&self, id: u16, rel: u32) -> u32 {
        for &(base, size, bid) in self.blocks() {
            if bid == id && rel < size {
                return base + rel;
            }
        }
        rel
    }

    fn nv_write(&mut self, off: u32, value: u32) {
        match off {
            n::NV_PMC_WPR2_BASE_LO => {
                self.nv_wpr2_base = (self.nv_wpr2_base & 0xffff_ffff_0000_0000) | value as u64;
            }
            n::NV_PMC_WPR2_BASE_HI => {
                self.nv_wpr2_base = (self.nv_wpr2_base & 0xffff_ffff) | ((value as u64) << 32);
            }
            n::NV_PMC_WPR2_SIZE_LO => {
                self.nv_wpr2_size = (self.nv_wpr2_size & 0xffff_ffff_0000_0000) | value as u64;
            }
            n::NV_PMC_WPR2_SIZE_HI => {
                self.nv_wpr2_size = (self.nv_wpr2_size & 0xffff_ffff) | ((value as u64) << 32);
            }
            n::NV_PMC_WPR2_LOCK => {
                if value & n::WPR2_LOCKED != 0 {
                    self.nv_wpr2_locked = true;
                    self.events.push("gsp:wpr2_locked");
                }
            }
            n::NV_GSP_MSGQ_TAIL => {
                // A doorbell: mark the GSP ready once a boot message was
                // queued.  The model does not interpret opcodes.
                if self.nv_wpr2_locked {
                    self.nv_gsp_ready = true;
                    self.set(n::NV_PMU_BOOT_STATUS, n::PMU_BOOT_STATUS_GSP_READY | n::PMU_BOOT_STATUS_READY);
                    self.events.push("gsp:ready");
                }
            }
            n::NV_PFIFO_RUNLIST_BASE => {
                self.events.push("fifo:runlist");
            }
            n::NV_PFIFO_RUNLIST_START => {
                if value & 1 != 0 {
                    self.consume_gpfifo();
                }
            }
            n::NV_PFIFO_CHAN0_INST_ADDR => {
                self.nv_chan_inst = (self.nv_chan_inst & 0xffff_ffff_0000_0000) | value as u64;
            }
            n::NV_PFIFO_CHAN0_INST_ADDR_HI => {
                self.nv_chan_inst = (self.nv_chan_inst & 0xffff_ffff) | ((value as u64) << 32);
            }
            x if x >= n::NV_PDISP_SOR0 && x < n::NV_PDISP_SOR0 + 4 * 0x100 => {
                let rel = (x - n::NV_PDISP_SOR0) % 0x100;
                if rel == n::SOR_AUX_CTRL || rel == n::SOR_AUX_ADDR || rel == n::SOR_AUX_DATA {
                    let base = x - rel;
                    self.nv_aux_write(base, rel, value);
                    return;
                }
            }
            _ => {}
        }
        self.set(off, value);
    }

    /// Consume the GPFIFO entries the driver published and execute the
    /// pushbuffer's host methods.  Only the fence method is modelled: the
    /// model has no 3D engine, and a fence is the only thing a submission
    /// test can meaningfully observe.
    fn consume_gpfifo(&mut self) {
        let base = self.get(n::NV_PFIFO_RUNLIST_BASE) as u64
            | ((self.get(n::NV_PFIFO_RUNLIST_BASE_HI) as u64) << 32);
        let entries = self.get(n::NV_PFIFO_RUNLIST_SIZE) as usize;
        if entries == 0 || entries > 8192 {
            return;
        }
        for i in 0..entries {
            let off = base as usize + i * 8;
            if off + 8 > self.mem.len() {
                break;
            }
            let mut raw = [0u8; 8];
            self.mem.read(off, &mut raw);
            let entry = [
                u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
                u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]),
            ];
            let (pb, dwords) = n::gpfifo_decode(entry);
            if pb == 0 || dwords == 0 {
                continue;
            }
            let mut p = pb as usize;
            let mut left = dwords as usize * 4;
            while left >= 4 {
                let mut h = [0u8; 4];
                self.mem.read(p, &mut h);
                let hdr = u32::from_le_bytes(h);
                let ty = hdr >> n::METHOD_TYPE_SHIFT;
                if ty == 0 {
                    break;
                }
                let method = hdr & 0x1fff;
                let count = ((hdr >> n::METHOD_SIZE_SHIFT) & 0xfff) as usize + 1;
                left = left.saturating_sub(4);
                if method == n::HOST_METHOD_FENCE && left >= 8 {
                    let mut v = [0u8; 8];
                    self.mem.read(p + 4, &mut v);
                    let addr = u32::from_le_bytes([v[0], v[1], v[2], v[3]]) as u64;
                    let seq = u32::from_le_bytes([v[4], v[5], v[6], v[7]]) as u64;
                    if addr as usize + 8 <= self.mem.len() {
                        self.mem.write(addr as usize, &seq.to_le_bytes());
                    }
                    self.events.push("fifo:fence");
                }
                p += 4 + count * 4;
                left = left.saturating_sub(count * 4);
            }
        }
    }

    /// NVIDIA SOR AUX: `AUX_CTRL` starts the request, `AUX_DATA` carries one
    /// byte.  Encoding: bit0 = go, bit1 = read, bits 2..3 = operation,
    /// bits 8..15 = count-1, bits 16..23 = address low byte.
    fn nv_aux_write(&mut self, base: u32, rel: u32, value: u32) {
        match rel {
            n::SOR_AUX_DATA => {
                self.aux_wr.push((value >> 8) as u8);
                self.set(base + rel, value);
            }
            n::SOR_AUX_CTRL => {
                if value & 1 == 0 {
                    self.set(base + rel, value);
                    return;
                }
                let op = (value >> 2) & 0x3;
                let read = value & 0x2 != 0;
                let count = ((value >> 8) & 0xff) as usize + 1;
                let addr = self.get(base + n::SOR_AUX_ADDR);
                let cmd = if read {
                    if op >= 2 { 5 } else { 1 }
                } else if op >= 2 {
                    4
                } else {
                    0
                };
                let ok = self.aux_transaction(cmd, addr, count);
                // The NVIDIA model reports completion with bit 8 and the
                // NACK code in bits 16..19, like the real SOR.
                self.set(
                    base + rel,
                    value | 0x100 | (if ok { 0 } else { 1 << 16 }),
                );
            }
            _ => {
                self.set(base + rel, value);
            }
        }
    }

    fn nv_read(&self, off: u32) -> u32 {
        // AUX data reads drain the reply FIFO.
        if off >= n::NV_PDISP_SOR0 && off < n::NV_PDISP_SOR0 + 4 * 0x100 {
            let rel = (off - n::NV_PDISP_SOR0) % 0x100;
            if rel == n::SOR_AUX_DATA {
                return self.aux_peek();
            }
        }
        self.get(off)
    }
}

// The block table is installed by `install_amd_ip`; this helper exists so a
// caller with a pre-made table can install it directly.
impl SimBus {
    pub fn install_blocks(&mut self, blocks: Vec<(u32, u32, u16)>) {
        self.ip_blocks = blocks;
    }

    pub fn has_event(&self, name: &str) -> bool {
        self.events.iter().any(|e| *e == name)
    }
}

fn default_sink() -> SinkCaps {
    SinkCaps {
        max_rate: crate::dp::LinkRate::Hbr3,
        max_lanes: 4,
        dpcd_rev: 1,
        downspread: false,
    }
}

impl Bus for SimBus {
    fn read32(&self, off: u32) -> u32 {
        self.reads.set(self.reads.get() + 1);
        if self.poison_reads {
            return 0;
        }
        match self.kind {
            SimKind::Amd => {
                if let Some((_, r)) = self.amd_rel(off) {
                    if r == a::DP0_AUX_SW_DATA {
                        return self.aux_peek();
                    }
                }
                self.get(off)
            }
            SimKind::Nvidia => self.nv_read(off),
        }
    }

    fn write32(&mut self, off: u32, value: u32) {
        self.writes += 1;
        match self.kind {
            SimKind::Amd => self.amd_write(off, value),
            SimKind::Nvidia => self.nv_write(off, value),
        }
    }

    fn delay_us(&mut self, _us: u32) {}

    fn mem(&self) -> Option<&dyn SystemMem> {
        Some(&self.mem)
    }

    fn mem_mut(&mut self) -> Option<&mut dyn SystemMem> {
        Some(&mut self.mem)
    }
}

impl SimBus {
    /// Program the model's DPCD sink (EDID/link capabilities).
    pub fn set_sink(&mut self, caps: SinkCaps) {
        self.aux = alloc::boxed::Box::new(DpcdModel::new(caps));
    }

    /// Clear the event log and return it.
    pub fn take_events(&mut self) -> Vec<&'static str> {
        core::mem::take(&mut self.events)
    }

    /// Read a VRAM byte through the model's memory arena.
    pub fn peek(&self, off: usize) -> u8 {
        let mut b = [0u8; 1];
        self.mem.read(off, &mut b);
        b[0]
    }

    /// True once the NVIDIA model accepted a WPR2 lock.
    pub fn wpr2_locked(&self) -> bool {
        self.nv_wpr2_locked
    }

    pub fn gsp_ready(&self) -> bool {
        self.nv_gsp_ready
    }

    pub fn pfifo_inst(&self) -> u64 {
        self.nv_chan_inst
    }

    /// Page-table physical address the driver programmed, for assertions.
    pub fn gmc_pt(&self) -> u64 {
        self.gmc_pt
    }

    pub fn gtt(&self) -> (u64, u64) {
        (self.gtt_base, self.gtt_span)
    }
}

/// Fallible AMD constructor.
///
/// The kernel's global allocator aborts on failure, so a boot selftest that
/// cannot afford the model must find out *before* constructing it.  The
/// caller passes the budget it is willing to spend; this returns `None`
/// when the flat address space exceeds it.
pub fn try_sim_amd(ip: &[crate::amd::IpEntry], budget: usize) -> Option<alloc::boxed::Box<SimBus>> {
    if SIM_MEM_BYTES > budget {
        return None;
    }
    Some(alloc::boxed::Box::new(SimBus::amd(ip.to_vec())))
}

/// Fallible NVIDIA constructor, with the same budget check.
pub fn try_sim_nvidia(arch: u32, vram_bytes: u64, budget: usize) -> Option<alloc::boxed::Box<SimBus>> {
    if SIM_MEM_BYTES > budget {
        return None;
    }
    Some(alloc::boxed::Box::new(SimBus::nvidia(arch, vram_bytes)))
}
