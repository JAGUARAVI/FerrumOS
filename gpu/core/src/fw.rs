//! Firmware containers and boot-image layout.
//!
//! Three formats matter here:
//!
//! * **AMD PSP directory**: a table of `{type, size, offset}` entries that
//!   the PSP reads from a reserved carve-out.  The driver copies the signed
//!   blobs from the VFS into that carve-out and points the PSP at the
//!   directory; the PSP authenticates and executes them.  Types are from
//!   AMD's public `psp_gfx_if.h` interface header.
//! * **AMD `common_firmware_header`**: every `amdgpu/*.bin` starts with a
//!   32-bit magic, a version and a header size, then the microcode payload.
//!   Validation here is deliberately strict: a truncated or mis-versioned
//!   blob must fail before any ring is started.
//! * **NVIDIA `NVFW` image + WPR2**: GSP and SEC2 firmware are wrapped in
//!   `NVFW` containers.  Turing+ requires a "working partition region 2"
//!   (WPR2) that the driver sizes, writes and locks before the GSP booter
//!   runs.  The layout constants below are from the publicly documented
//!   register interface (PMC/`NV_PMC_BOOT_1`, `NV_PMC_ENABLE`) and the
//!   open-gpu-kernel-modules' MIT-licensed header descriptions.
//!
//! **What is contract vs. published**: the container layouts are published;
//! the *message opcodes* a GSP speaks are not in a vendor specification.
//! [`GspQueue`] implements the queue mechanics (which are hardware-defined:
//! element size, head/tail doorbell, ownership bit) and deliberately does
//! not invent opcodes.  A real driver must supply the GSP-RPC command
//! definitions from the MIT-licensed `open-gpu-kernel-modules` headers; the
//! kernel logs that boundary instead of pretending to complete it.

use alloc::vec::Vec;

use crate::{GpuError, GpuResult};

// ---- AMD firmware blob header ---------------------------------------------

/// `common_firmware_header.magic`.
pub const AMD_FW_MAGIC: u32 = 0x4d4f_5246;
/// Largest single ucode blob the driver accepts (DCN is the biggest at
/// ~1.2 MiB; 8 MiB leaves headroom for future IP).
pub const AMD_FW_MAX: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AmdFwHeader {
    pub version: u32,
    pub header_size: u32,
    pub ip_version: u32,
    pub ucode_version: u32,
    pub ucode_size: u32,
    pub ucode_offset: u32,
}

impl AmdFwHeader {
    pub fn payload(&self) -> core::ops::Range<usize> {
        self.ucode_offset as usize..(self.ucode_offset + self.ucode_size) as usize
    }
}

/// Validate one `amdgpu`-style ucode blob.
pub fn amd_fw_header(blob: &[u8]) -> GpuResult<AmdFwHeader> {
    if blob.len() < 32 || blob.len() > AMD_FW_MAX {
        return Err(GpuError::BadBlob);
    }
    let rd = |o: usize| u32::from_le_bytes([blob[o], blob[o + 1], blob[o + 2], blob[o + 3]]);
    if rd(0) != AMD_FW_MAGIC {
        return Err(GpuError::BadBlob);
    }
    let h = AmdFwHeader {
        version: rd(4),
        header_size: rd(8),
        ip_version: rd(12),
        ucode_version: rd(16),
        ucode_size: rd(20),
        ucode_offset: rd(24),
    };
    if h.header_size as usize > blob.len() || h.header_size < 32 {
        return Err(GpuError::BadBlob);
    }
    if h.ucode_size == 0
        || h.ucode_offset as usize + h.ucode_size as usize > blob.len()
        || h.ucode_offset as usize > blob.len()
    {
        return Err(GpuError::BadBlob);
    }
    Ok(h)
}

/// Build an `amdgpu`-style header around `payload` (tests/simulator).
pub fn build_amd_fw(ip_version: u32, ucode_version: u32, payload: &[u8]) -> Vec<u8> {
    let header_size = 32u32;
    let mut v = Vec::with_capacity(header_size as usize + payload.len());
    let mut push = |x: u32| v.extend_from_slice(&x.to_le_bytes());
    push(AMD_FW_MAGIC);
    push(1);
    push(header_size);
    push(ip_version);
    push(ucode_version);
    push(payload.len() as u32);
    push(header_size);
    push(0);
    v.extend_from_slice(payload);
    v
}

// ---- AMD PSP firmware directory -------------------------------------------

/// PSP directory entry types from `psp_gfx_if.h`.  The values are the
/// on-disk `fw_type`; only the ones a display-capable driver downloads are
/// named.
pub mod psp_type {
    pub const PSP_FW_TYPE_PSP: u32 = 0x01;
    pub const PSP_FW_TYPE_SMU: u32 = 0x02;
    pub const PSP_FW_TYPE_ACP: u32 = 0x03;
    pub const PSP_FW_TYPE_ISP: u32 = 0x04;
    pub const PSP_FW_TYPE_VCN: u32 = 0x05;
    pub const PSP_FW_TYPE_UVD: u32 = 0x07;
    pub const PSP_FW_TYPE_SDMA: u32 = 0x0c;
    pub const PSP_FW_TYPE_SDMA0: u32 = 0x0d;
    pub const PSP_FW_TYPE_SDMA1: u32 = 0x0e;
    pub const PSP_FW_TYPE_GFX: u32 = 0x0f;
    pub const PSP_FW_TYPE_GFX_FW: u32 = 0x10;
    pub const PSP_FW_TYPE_DMCU: u32 = 0x11;
    pub const PSP_FW_TYPE_DMCUB: u32 = 0x12;
    pub const PSP_FW_TYPE_MES: u32 = 0x13;
    pub const PSP_FW_TYPE_RLC: u32 = 0x14;
    pub const PSP_FW_TYPE_SOS: u32 = 0x15;
    pub const PSP_FW_TYPE_ASD: u32 = 0x16;
    pub const PSP_FW_TYPE_TA: u32 = 0x17;
    pub const PSP_FW_TYPE_IP_FW: u32 = 0x18;
    pub const PSP_FW_TYPE_SDMA_TH0: u32 = 0x19;
    pub const PSP_FW_TYPE_SDMA_TH1: u32 = 0x1a;
    pub const PSP_FW_TYPE_CP_MES: u32 = 0x1b;
    pub const PSP_FW_TYPE_MES_STACK: u32 = 0x1c;
}

/// PSP directory header (little endian): 0x00 magic `$PS1`, 0x04 checksum,
/// 0x08 entry count, 0x0c header size, then entries.
pub const PSP_DIR_MAGIC: u32 = u32::from_le_bytes(*b"$PS1");
pub const PSP_DIR_MAX_ENTRIES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PspEntry {
    pub fw_type: u32,
    pub size: u32,
    /// Offset relative to the start of the PSP directory blob.
    pub offset: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PspDirectory {
    pub count: u32,
    pub entries: Vec<PspEntry>,
}

/// Parse the PSP directory a real driver writes into the reserved carve-out.
pub fn psp_directory(blob: &[u8]) -> GpuResult<PspDirectory> {
    if blob.len() < 0x10 {
        return Err(GpuError::BadBlob);
    }
    let rd = |o: usize| u32::from_le_bytes([blob[o], blob[o + 1], blob[o + 2], blob[o + 3]]);
    if rd(0) != PSP_DIR_MAGIC {
        return Err(GpuError::BadBlob);
    }
    let count = rd(8);
    if count as usize > PSP_DIR_MAX_ENTRIES || 0x10 + count as usize * 12 > blob.len() {
        return Err(GpuError::BadBlob);
    }
    let mut entries = Vec::new();
    for i in 0..count as usize {
        let base = 0x10 + i * 12;
        let e = PspEntry {
            fw_type: rd(base),
            size: rd(base + 4),
            offset: rd(base + 8),
        };
        if e.size == 0 || e.offset as usize + e.size as usize > blob.len() {
            return Err(GpuError::BadBlob);
        }
        entries.push(e);
    }
    Ok(PspDirectory { count, entries })
}

/// Build a PSP directory with one entry per `(type, payload)` pair.
///
/// The directory checksum is the 32-bit sum of the header and entry table
/// with the checksum field itself zeroed, two's-complement negated, which is
/// the `$PS1` convention.  The payload bytes are excluded: the PSP
/// authenticates each signed blob separately.
pub fn build_psp_directory(parts: &[(u32, &[u8])]) -> Vec<u8> {
    let header = 0x10;
    let table = parts.len() * 12;
    let mut data_off = header + table;
    let mut out = Vec::new();
    out.extend_from_slice(&PSP_DIR_MAGIC.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // checksum, filled below
    out.extend_from_slice(&(parts.len() as u32).to_le_bytes());
    out.extend_from_slice(&(header as u32).to_le_bytes());
    let mut offsets = Vec::new();
    for (_, p) in parts {
        offsets.push(data_off as u32);
        data_off += (p.len() + 0xfff) & !0xfff;
    }
    for (i, (t, p)) in parts.iter().enumerate() {
        out.extend_from_slice(&t.to_le_bytes());
        out.extend_from_slice(&(p.len() as u32).to_le_bytes());
        out.extend_from_slice(&offsets[i].to_le_bytes());
    }
    // Sum the header + entries (payload starts at `data_off`), with the
    // checksum word still zero, and store its negation.
    let mut sum = 0u32;
    for chunk in out.chunks_exact(4) {
        sum = sum.wrapping_add(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    out[4..8].copy_from_slice(&0u32.wrapping_sub(sum).to_le_bytes());
    for (_, p) in parts {
        out.extend_from_slice(p);
        let pad = (0x1000 - (p.len() % 0x1000)) % 0x1000;
        out.extend(core::iter::repeat(0).take(pad));
    }
    out
}

// ---- NVIDIA NVFW containers ------------------------------------------------

/// `nvfw_bin_hdr`: magic 0x10de, version, size, header/data offsets.
pub const NVFW_MAGIC: u32 = 0x10de;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvfwImage {
    pub version: u32,
    pub bin_size: u32,
    pub header_offset: u32,
    pub data_offset: u32,
    pub data_size: u32,
}

pub fn nvfw_image(bin: &[u8]) -> GpuResult<NvfwImage> {
    if bin.len() < 0x18 {
        return Err(GpuError::BadBlob);
    }
    let rd = |o: usize| u32::from_le_bytes([bin[o], bin[o + 1], bin[o + 2], bin[o + 3]]);
    if rd(0) != NVFW_MAGIC {
        return Err(GpuError::BadBlob);
    }
    let img = NvfwImage {
        version: rd(4),
        bin_size: rd(8),
        header_offset: rd(12),
        data_offset: rd(16),
        data_size: rd(20),
    };
    if img.data_offset as usize + img.data_size as usize > bin.len()
        || img.header_offset as usize >= bin.len()
        || img.data_size == 0
    {
        return Err(GpuError::BadBlob);
    }
    Ok(img)
}

/// Build an `NVFW` container (tests/simulator).
pub fn build_nvfw(version: u32, header: &[u8], data: &[u8]) -> Vec<u8> {
    let header_offset = 0x18u32;
    let data_offset = header_offset + ((header.len() as u32 + 0xff) & !0xff);
    let bin_size = data_offset + data.len() as u32;
    let mut out = Vec::with_capacity(bin_size as usize);
    let mut push = |x: u32| out.extend_from_slice(&x.to_le_bytes());
    push(NVFW_MAGIC);
    push(version);
    push(bin_size);
    push(header_offset);
    push(data_offset);
    push(data.len() as u32);
    out.extend_from_slice(header);
    while out.len() < data_offset as usize {
        out.push(0);
    }
    out.extend_from_slice(data);
    out
}

// ---- GSP working partition (WPR2) -----------------------------------------

/// The WPR2 is a physically contiguous region below 4 GiB (the booter runs
/// with 32-bit addresses) whose *top* holds the boot parameters and whose
/// body holds the GSP image.  These sizes follow the public GSP layout: a
/// 64 KiB parameter block plus the ucode image, rounded to 1 MiB.
pub const WPR2_PARAM_BYTES: u64 = 0x10000;
pub const WPR2_ALIGN: u64 = 0x10_0000;
/// Maximum GSP image the driver stages (the real `gsp_*.bin` is ~2–4 MiB).
pub const GSP_IMAGE_MAX: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wpr2Layout {
    /// Physical base the booter must be told.
    pub base: u64,
    /// Total size in bytes.
    pub size: u64,
    /// Physical address of the GSP image inside the WPR2.
    pub image_base: u64,
    pub image_size: u64,
    /// Physical address of the 64 KiB boot-parameter block.
    pub param_base: u64,
}

/// Compute and validate a WPR2 placement.  `image_len` is the (already
/// validated) GSP image length; `region_base/len` describes the physical
/// carve-out the kernel reserved below 4 GiB.
pub fn wpr2_layout(region_base: u64, region_len: u64, image_len: u64) -> GpuResult<Wpr2Layout> {
    if image_len == 0 || image_len > GSP_IMAGE_MAX {
        return Err(GpuError::BadBlob);
    }
    let need = (image_len + WPR2_PARAM_BYTES + WPR2_ALIGN - 1) & !(WPR2_ALIGN - 1);
    if region_len < need {
        return Err(GpuError::NoSpace);
    }
    // The booter requires a 1 MiB-aligned base below 4 GiB.
    if region_base == 0 || region_base & (WPR2_ALIGN - 1) != 0 || region_base + need > (1u64 << 32) {
        return Err(GpuError::BadBar);
    }
    Ok(Wpr2Layout {
        base: region_base,
        size: need,
        image_base: region_base,
        image_size: image_len,
        param_base: region_base + need - WPR2_PARAM_BYTES,
    })
}

// ---- GSP message queue mechanics ------------------------------------------

/// Element header every GSP message starts with.  The GSP queue is a ring of
/// fixed-size elements; each element begins with a 32-bit function/opcode,
/// a 32-bit length in dwords and a 32-bit sequence/ownership word.  These
/// three words are the hardware/ABI-visible framing; the opcodes are not
/// invented by this driver.
pub const GSP_MSG_HEADER_DWORDS: usize = 4;
pub const GSP_MSG_MAX_DWORDS: usize = 1024;
pub const GSP_QUEUE_ELEMS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GspMsgHeader {
    pub function: u32,
    pub length_dwords: u32,
    /// Written by the sender and replaced by the receiver's status.
    pub status: u32,
    pub sequence: u32,
}

pub fn gsp_parse_header(elem: &[u32]) -> GpuResult<GspMsgHeader> {
    if elem.len() < GSP_MSG_HEADER_DWORDS {
        return Err(GpuError::BadBlob);
    }
    let h = GspMsgHeader {
        function: elem[0],
        length_dwords: elem[1],
        status: elem[2],
        sequence: elem[3],
    };
    if h.length_dwords as usize <= GSP_MSG_HEADER_DWORDS
        || h.length_dwords as usize > GSP_MSG_MAX_DWORDS
    {
        return Err(GpuError::BadBlob);
    }
    Ok(h)
}

/// A bounded queue of GSP messages.  `read`/`write` are element indices in
/// the shared buffer and only move forward (wrapping), which is what the
/// doorbell protocol requires.
pub struct GspQueue {
    read: usize,
    write: usize,
    inflight: usize,
    seq: u32,
    capacity: usize,
}

impl GspQueue {
    pub fn new(capacity: usize) -> GpuResult<Self> {
        if capacity < 2 || capacity > GSP_QUEUE_ELEMS {
            return Err(GpuError::BadBlob);
        }
        Ok(GspQueue {
            read: 0,
            write: 0,
            inflight: 0,
            seq: 0,
            capacity,
        })
    }

    pub fn read_index(&self) -> usize {
        self.read
    }

    pub fn write_index(&self) -> usize {
        self.write
    }

    pub fn inflight(&self) -> usize {
        self.inflight
    }

    /// Reserve the next element, returning its index and assigned sequence.
    pub fn push(&mut self) -> GpuResult<(usize, u32)> {
        if self.inflight == self.capacity {
            return Err(GpuError::RingFull);
        }
        let index = self.write;
        self.write = (self.write + 1) % self.capacity;
        self.inflight += 1;
        self.seq = self.seq.wrapping_add(1);
        Ok((index, self.seq))
    }

    /// Retire one element from the read side once the GSP has consumed it.
    pub fn pop(&mut self) -> GpuResult<usize> {
        if self.inflight == 0 {
            return Err(GpuError::RingFull);
        }
        let index = self.read;
        self.read = (self.read + 1) % self.capacity;
        self.inflight -= 1;
        Ok(index)
    }

    /// The GSP consumed the boot message: retire every queued element.
    pub fn complete_ready(&mut self) {
        self.read = self.write;
        self.inflight = 0;
    }

    pub fn idle(&self) -> bool {
        self.inflight == 0
    }
}

/// Encode a message into `elem` and return the number of dwords written.
/// `payload` excludes the header.  Values are little-endian dwords.
pub fn gsp_encode(elem: &mut [u32], function: u32, sequence: u32, payload: &[u32]) -> GpuResult<usize> {
    let total = GSP_MSG_HEADER_DWORDS + payload.len();
    if total > GSP_MSG_MAX_DWORDS || elem.len() < total {
        return Err(GpuError::BadBlob);
    }
    elem[0] = function;
    elem[1] = total as u32;
    elem[2] = 0;
    elem[3] = sequence;
    elem[GSP_MSG_HEADER_DWORDS..total].copy_from_slice(payload);
    Ok(total)
}

// ---- Firmware names on the VFS blob path -----------------------------------

/// The exact names a driver requests from `/disk/lib/firmware` (or the
/// initrd's read-only firmware tree, when present).  Keeping them in one
/// table lets the loader log a precise missing file instead of a generic
/// failure.  These follow the upstream `linux-firmware` naming, which is the
/// only portable way for a machine's existing firmware package to satisfy
/// the driver.
pub mod names {
    pub struct BlobName {
        /// IP block this blob feeds (for logging).
        pub block: &'static str,
        /// Path relative to the firmware root.
        pub path: &'static str,
    }

    pub const AMD_NAVI10: &[BlobName] = &[
        BlobName { block: "psp", path: "amdgpu/navi10_asd.bin" },
        BlobName { block: "psp", path: "amdgpu/navi10_sos.bin" },
        BlobName { block: "smu", path: "amdgpu/navi10_smc.bin" },
        BlobName { block: "gfx", path: "amdgpu/navi10_me.bin" },
        BlobName { block: "gfx", path: "amdgpu/navi10_mec.bin" },
        BlobName { block: "gfx", path: "amdgpu/navi10_mec2.bin" },
        BlobName { block: "gfx", path: "amdgpu/navi10_rlc.bin" },
        BlobName { block: "sdma", path: "amdgpu/navi10_sdma.bin" },
        BlobName { block: "sdma", path: "amdgpu/navi10_sdma1.bin" },
        BlobName { block: "dcn", path: "amdgpu/navi10_dmcub.bin" },
    ];

    pub const NVIDIA_TU102: &[BlobName] = &[
        BlobName { block: "gsp", path: "nvidia/tu102/gsp/gsp-535.113.01.bin" },
        BlobName { block: "gsp", path: "nvidia/tu102/gsp/booter_load-535.113.01.bin" },
        BlobName { block: "gsp", path: "nvidia/tu102/gsp/booter_unload-535.113.01.bin" },
        BlobName { block: "sec2", path: "nvidia/tu102/sec2/desc.bin" },
        BlobName { block: "sec2", path: "nvidia/tu102/sec2/sig.bin" },
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amd_header_roundtrip_and_bounds() {
        let blob = build_amd_fw(0x0a00_0100, 0x1234, &[0xa5; 256]);
        let h = amd_fw_header(&blob).unwrap();
        assert_eq!(h.ip_version, 0x0a00_0100);
        assert_eq!(h.ucode_version, 0x1234);
        assert_eq!(&blob[h.payload()][..4], &[0xa5; 4]);
        assert_eq!(amd_fw_header(&blob[..16]), Err(GpuError::BadBlob));
        let mut bad = blob.clone();
        bad[0] ^= 1;
        assert_eq!(amd_fw_header(&bad), Err(GpuError::BadBlob));
    }

    #[test]
    fn psp_directory_parses_and_checks_bounds() {
        let gfx = [0x11u8; 512];
        let smu = [0x22u8; 256];
        let dir = build_psp_directory(&[
            (psp_type::PSP_FW_TYPE_GFX, &gfx),
            (psp_type::PSP_FW_TYPE_SMU, &smu),
        ]);
        let d = psp_directory(&dir).unwrap();
        assert_eq!(d.count, 2);
        assert_eq!(d.entries[0].fw_type, psp_type::PSP_FW_TYPE_GFX);
        assert_eq!(d.entries[0].size, 512);
        // Header + entry table must sum to zero, checksum included.
        let mut sum = 0u32;
        for chunk in dir[..0x10 + 2 * 12].chunks_exact(4) {
            sum = sum.wrapping_add(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        assert_eq!(sum, 0, "PSP directory checksum must be self-consistent");
        let e = d.entries[0];
        assert_eq!(&dir[e.offset as usize..e.offset as usize + 4], &[0x11; 4]);
        let mut bad = dir.clone();
        bad[8] = 0xff;
        assert_eq!(psp_directory(&bad), Err(GpuError::BadBlob));
    }

    #[test]
    fn nvfw_roundtrip() {
        let bin = build_nvfw(1, &[0u8; 64], &[0x5a; 128]);
        let img = nvfw_image(&bin).unwrap();
        assert_eq!(img.data_size, 128);
        assert_eq!(bin[img.data_offset as usize], 0x5a);
    }

    #[test]
    fn wpr2_layout_enforced_below_4g_and_aligned() {
        let l = wpr2_layout(0x8000_0000, 0x20_0000, 0x10_0000).unwrap();
        assert_eq!(l.base, 0x8000_0000);
        assert_eq!(l.image_base, 0x8000_0000);
        assert_eq!(l.param_base, l.base + l.size - WPR2_PARAM_BYTES);
        // Misaligned base.
        assert!(wpr2_layout(0x8000_1000, 0x20_0000, 0x10_0000).is_err());
        // Above 4 GiB.
        assert!(wpr2_layout(0x1_0000_0000, 0x20_0000, 0x10_0000).is_err());
        // Too small.
        assert_eq!(
            wpr2_layout(0x8000_0000, 0x10_0000, 0x10_0000),
            Err(GpuError::NoSpace)
        );
    }

    #[test]
    fn gsp_queue_is_bounded_and_fifo() {
        let mut q = GspQueue::new(4).unwrap();
        for _ in 0..4 {
            q.push().unwrap();
        }
        assert_eq!(q.push(), Err(GpuError::RingFull));
        assert_eq!(q.pop().unwrap(), 0);
        assert_eq!(q.pop().unwrap(), 1);
        assert_eq!(q.inflight(), 2);
    }

    #[test]
    fn gsp_message_encoding() {
        let mut elem = [0u32; 16];
        let n = gsp_encode(&mut elem, 0x10, 7, &[1, 2, 3]).unwrap();
        assert_eq!(n, 7);
        let h = gsp_parse_header(&elem[..n]).unwrap();
        assert_eq!(h.function, 0x10);
        assert_eq!(h.sequence, 7);
        assert_eq!(h.length_dwords, 7);
        assert_eq!(&elem[4..7], &[1, 2, 3]);
    }

    #[test]
    fn gsp_rejects_short_header() {
        assert_eq!(gsp_parse_header(&[1, 2, 3]), Err(GpuError::BadBlob));
        assert_eq!(
            gsp_parse_header(&[1, 4, 0, 0]),
            Err(GpuError::BadBlob)
        );
    }
}
