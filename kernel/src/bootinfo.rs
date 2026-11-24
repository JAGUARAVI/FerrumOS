//! Boot ABI structures shared with the BIOS and UEFI loaders.
//! See docs/ARCHITECTURE.md.

pub const BOOT_MAGIC: u64 = 0x534F_4D55_5252_4546; // "FERRUMOS"

/// Physical load address of the flat kernel image.  It sits immediately above
/// the 4..16 MiB Linux low user window; both loaders jump here after entering
/// long mode.
pub const KERNEL_PHYS_BASE: u64 = 0x0100_0000;
/// Physical bytes reserved for the kernel image, BSS and 512 KiB boot stack.
/// The linker permits up to 64 MiB of growth from `KERNEL_PHYS_BASE`.
pub const KERNEL_RESERVE: u64 = 0x0400_0000;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BootInfo {
    pub magic: u64,
    pub boot_type: u32,
    pub version: u32,
    pub kernel_phys: u64,
    pub kernel_size: u64,
    pub memmap_ptr: u64,
    pub memmap_count: u32,
    pub memmap_stride: u32,
    pub fb_addr: u64,
    pub fb_width: u32,
    pub fb_height: u32,
    pub fb_pitch: u32,
    pub fb_bpp: u32,
    pub fb_red_mask: u32,
    pub fb_green_mask: u32,
    pub fb_blue_mask: u32,
    pub fb_present: u32,
    pub rsdp: u64,
    pub tsc_hz: u64,
    pub reserved: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MemMapEntry {
    pub base: u64,
    pub len: u64,
    pub kind: u32,
    pub attr: u32,
}

pub const MEM_USABLE: u32 = 1;
pub const MEM_RESERVED: u32 = 2;
pub const MEM_ACPI_RECLAIM: u32 = 3;
pub const MEM_ACPI_NVS: u32 = 4;
pub const MEM_BAD: u32 = 5;

impl BootInfo {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.magic != BOOT_MAGIC {
            return Err("bad BootInfo magic");
        }
        if self.version != 1 {
            return Err("unsupported BootInfo version");
        }
        if self.memmap_stride != core::mem::size_of::<MemMapEntry>() as u32 {
            return Err("bad memory map stride");
        }
        if self.memmap_count == 0 || self.memmap_count > 256 {
            return Err("bad memory map count");
        }
        if self.memmap_ptr == 0 {
            return Err("null memory map");
        }
        if self.kernel_phys != KERNEL_PHYS_BASE {
            return Err("bad kernel placement");
        }
        if self.kernel_size < 0x10_0000 {
            return Err("bad kernel size");
        }
        if self.kernel_phys.saturating_add(self.kernel_size) <= self.kernel_phys {
            return Err("kernel size overflows physical memory");
        }
        Ok(())
    }

    pub unsafe fn memmap(&self) -> &'static [MemMapEntry] {
        core::slice::from_raw_parts(
            self.memmap_ptr as *const MemMapEntry,
            self.memmap_count as usize,
        )
    }
}
