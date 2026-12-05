//! Framebuffer / VGA text console with a small ANSI terminal.
//! Mirrors clean text to COM1 so the test harness can drive and assert the OS.

use crate::bootinfo::BootInfo;
use crate::cpu;
use crate::font::{FONT, FONT_HEIGHT, FONT_WIDTH};
use crate::io::{inb, outb};
use crate::sync::IrqSpinLock;
use crate::vmm;
use core::fmt::{self, Write};
use core::ptr;

const VGA_BASE: u64 = 0xB8000;
const VGA_COLS: usize = 80;
const VGA_ROWS: usize = 25;
const LOG_SIZE: usize = 16 * 1024;
// Text-cell shadow used for dirty-row blitting.  It covers up to 2048x1536
// (256x96 cells); larger framebuffers fall back to immediate rendering.
const GRID_MAX_COLS: usize = 256;
const GRID_MAX_ROWS: usize = 96;
const GRID_CELLS: usize = GRID_MAX_COLS * GRID_MAX_ROWS;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Ground,
    Escape,
    Csi,
    Osc,
}

pub struct Console {
    fb: u64,
    width: u32,
    height: u32,
    pitch: u32,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
    fb_mode: bool,
    cols: usize,
    rows: usize,
    x: usize,
    y: usize,
    fg: u8,
    bg: u8,
    bold: bool,
    state: State,
    params: [u16; 8],
    nparams: usize,
    cur_param: u16,
    has_param: bool,
    log: [u8; LOG_SIZE],
    log_head: usize,
    log_len: usize,
    // Packed 16-colour palette for the current framebuffer format.
    pal: [u32; 16],
    grid_ok: bool,
    // Number of text rows scrolled since the framebuffer was last shifted.
    scroll_pending: usize,
    // Benchmark-only switch: render through the pre-optimisation path.
    legacy: bool,
    // Benchmark-only switch: do not mirror to COM1 or the dmesg ring.
    quiet: bool,
    /// True while the current line has non-prompt output on it.  The shell's
    /// prompt is printed without a trailing newline, so an asynchronous kernel
    /// message (`netd` link change, a driver notice) would otherwise appear on
    /// the same line as the prompt and break line-oriented serial harnesses.
    /// Cleared by a newline and by a carriage return to column 0.
    line_dirty: bool,
    /// This console renders into a DRM dumb buffer instead of firmware VGA.
    /// `fb` then points at the resource's attached backing pages, so every
    /// glyph store is already in the memory the device reads; the scanout
    /// only needs a TRANSFER_TO_HOST_2D + RESOURCE_FLUSH for the rows that
    /// changed (see `drm::text_console_flush`).
    drm_text: bool,
    /// Pixel-row range [drm_lo, drm_hi) awaiting a virtio transfer.  A single
    /// coalesced range keeps a scrolling boot log to one transfer per flush.
    drm_dirty_rows: u8,
    drm_lo: u32,
    drm_hi: u32,
}

const PALETTE: [u32; 16] = [
    0x101014, 0xd75f5f, 0x7fa650, 0xd7af5f, 0x5f87d7, 0xaf5fd7, 0x5fafaf, 0xd0d0d0,
    0x555560, 0xff8787, 0xafd787, 0xffd787, 0x87afff, 0xd787ff, 0x87d7d7, 0xffffff,
];

static CONSOLE_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut CONSOLE: Console = Console::new();
// The text shadow lives in .bss rather than in the Console initialiser so it
// does not enlarge the loaded kernel image.  It is only touched under
// CONSOLE_LOCK, like CONSOLE itself.
static mut GRID: [u16; GRID_CELLS] = [0; GRID_CELLS];
static mut DIRTY_LO: [u16; GRID_MAX_ROWS] = [0; GRID_MAX_ROWS];
static mut DIRTY_HI: [u16; GRID_MAX_ROWS] = [0; GRID_MAX_ROWS];
static mut READY: bool = false;

#[inline]
fn grid_ptr() -> *mut u16 {
    core::ptr::addr_of_mut!(GRID) as *mut u16
}

#[inline]
fn dirty_lo_ptr() -> *mut u16 {
    core::ptr::addr_of_mut!(DIRTY_LO) as *mut u16
}

#[inline]
fn dirty_hi_ptr() -> *mut u16 {
    core::ptr::addr_of_mut!(DIRTY_HI) as *mut u16
}
static mut FB_DATA: (u64, u32, u32, u32, u32, u32, u32, u32, u32) = (0, 0, 0, 0, 0, 0, 0, 0, 0);

/// Validate firmware-supplied framebuffer dimensions.  Kept separate from
/// the address/memmap checks so the kernel self-test can exercise it with
/// hostile values without constructing a BootInfo.
pub fn fb_dimensions_ok(width: u32, height: u32, pitch: u32, bpp: u32) -> bool {
    if bpp != 32 || width == 0 || height == 0 || pitch == 0 {
        return false;
    }
    if width > 16384 || height > 16384 {
        return false;
    }
    let Some(row) = width.checked_mul(4) else {
        return false;
    };
    if pitch < row || pitch > 65536 {
        return false;
    }
    let Some(size) = (pitch as u64).checked_mul(height as u64) else {
        return false;
    };
    size > 0 && size <= 256 * 1024 * 1024
}

impl Console {
    pub const fn new() -> Self {
        Console {
            fb: 0,
            width: 0,
            height: 0,
            pitch: 0,
            red_mask: 0,
            green_mask: 0,
            blue_mask: 0,
            fb_mode: false,
            cols: VGA_COLS,
            rows: VGA_ROWS,
            x: 0,
            y: 0,
            fg: 7,
            bg: 0,
            bold: false,
            state: State::Ground,
            params: [0; 8],
            nparams: 0,
            cur_param: 0,
            has_param: false,
            log: [0; LOG_SIZE],
            log_head: 0,
            log_len: 0,
            pal: [0; 16],
            grid_ok: false,
            scroll_pending: 0,
            legacy: false,
            quiet: false,
            line_dirty: false,
            drm_text: false,
            drm_dirty_rows: 0,
            drm_lo: 0,
            drm_hi: 0,
        }
    }

    fn init_fb(&mut self, bi: &BootInfo) {
        // Treat BootInfo as untrusted firmware input.  A framebuffer that
        // overlaps usable RAM (for example fb_addr = 0x100000) would let the
        // boot console overwrite the kernel; absurd geometry can overflow the
        // address arithmetic or exhaust the PMM while mapping.
        if !fb_dimensions_ok(bi.fb_width, bi.fb_height, bi.fb_pitch, bi.fb_bpp) {
            self.fb_mode = false;
            return;
        }
        let Some(size) = (bi.fb_pitch as u64).checked_mul(bi.fb_height as u64) else {
            self.fb_mode = false;
            return;
        };
        let Some(end) = bi.fb_addr.checked_add(size) else {
            self.fb_mode = false;
            return;
        };
        // Physical addresses are 52-bit; also require the framebuffer not to
        // alias the low 4 KiB or the kernel image window.
        if bi.fb_addr < 0x10_0000 || end > (1u64 << 52) || end <= bi.fb_addr {
            self.fb_mode = false;
            return;
        }
        unsafe {
            for e in bi.memmap() {
                if e.kind != crate::bootinfo::MEM_USABLE {
                    continue;
                }
                let Some(ee) = e.base.checked_add(e.len) else {
                    self.fb_mode = false;
                    return;
                };
                if bi.fb_addr < ee && end > e.base {
                    self.fb_mode = false;
                    return;
                }
            }
        }
        self.fb = bi.fb_addr;
        self.width = bi.fb_width;
        self.height = bi.fb_height;
        self.pitch = bi.fb_pitch;
        self.red_mask = bi.fb_red_mask;
        self.green_mask = bi.fb_green_mask;
        self.blue_mask = bi.fb_blue_mask;
        // Map the framebuffer if it is above the 8 GiB identity window.
        if end > vmm::PHYS_MAX {
            let mut pa = self.fb & !0xfff;
            let mut pages = 0u32;
            while pa < end {
                if pages >= 65_536 {
                    self.fb_mode = false;
                    return;
                }
                let mapped = unsafe {
                    vmm::map_page(
                        vmm::kernel_pml4_phys(),
                        pa,
                        pa,
                        vmm::PRESENT | vmm::WRITE | vmm::PCD | vmm::NX,
                        || crate::pmm::alloc_zeroed_page(),
                    )
                };
                if !mapped {
                    self.fb_mode = false;
                    return;
                }
                pa += 4096;
                pages += 1;
            }
            unsafe { vmm::flush_tlb() };
        }
        self.cols = (self.width as usize) / FONT_WIDTH;
        self.rows = (self.height as usize) / FONT_HEIGHT;
        if self.cols == 0 || self.rows == 0 {
            self.fb_mode = false;
            return;
        }
        for i in 0..PALETTE.len() {
            self.pal[i] = self.pack(PALETTE[i]);
        }
        self.grid_ok = self.cols <= GRID_MAX_COLS && self.rows <= GRID_MAX_ROWS;
        self.fb_mode = true;
    }

    /// Adopt a DRM dumb-buffer backing page as the drawing surface.  The
    /// buffer is XRGB8888 with `pitch == width * 4`, the same layout the
    /// firmware framebuffer path already assumes, so all the glyph code is
    /// shared; only the commit step differs (a virtio transfer instead of a
    /// CPU-visible scanout).
    fn init_drm_text(&mut self, pa: u64, width: u32, height: u32, pitch: u32) {
        if pa == 0 || width == 0 || height == 0 || pitch < width * 4 {
            self.fb_mode = false;
            return;
        }
        self.fb = pa;
        self.width = width;
        self.height = height;
        self.pitch = pitch;
        // XRGB8888: blue in the low byte, then green, then red.
        self.red_mask = 0x00ff_0000;
        self.green_mask = 0x0000_ff00;
        self.blue_mask = 0x0000_00ff;
        self.cols = (width as usize) / FONT_WIDTH;
        self.rows = (height as usize) / FONT_HEIGHT;
        if self.cols == 0 || self.rows == 0 {
            self.fb_mode = false;
            return;
        }
        for i in 0..PALETTE.len() {
            self.pal[i] = self.pack(PALETTE[i]);
        }
        self.grid_ok = self.cols <= GRID_MAX_COLS && self.rows <= GRID_MAX_ROWS;
        self.drm_text = true;
        self.fb_mode = true;
    }

    fn pack(&self, rgb: u32) -> u32 {
        let r = (rgb >> 16) & 0xff;
        let g = (rgb >> 8) & 0xff;
        let b = rgb & 0xff;
        pack_channel(r, self.red_mask)
            | pack_channel(g, self.green_mask)
            | pack_channel(b, self.blue_mask)
    }

    #[inline]
    fn put_pixel(&self, x: usize, y: usize, pixel: u32) {
        if x >= self.width as usize || y >= self.height as usize {
            return;
        }
        let offset = y * self.pitch as usize + x * 4;
        unsafe { ptr::write_unaligned((self.fb + offset as u64) as *mut u32, pixel) };
    }

    #[inline]
    fn cell_attr(fg: u8, bg: u8) -> u8 {
        ((bg & 0x0f) << 4) | (fg & 0x0f)
    }

    fn draw_cell(&mut self, ch: u8, x: usize, y: usize, fg: u8, bg: u8) {
        if x >= self.cols || y >= self.rows {
            return;
        }
        let attr = Self::cell_attr(fg, bg);
        if !self.fb_mode {
            let cell = (ch as u16) | ((attr as u16) << 8);
            unsafe {
                ptr::write_volatile((VGA_BASE + ((y * VGA_COLS + x) * 2) as u64) as *mut u16, cell)
            };
            return;
        }
        if self.grid_ok {
            // Record the cell and defer the framebuffer work to flush().  A
            // whole write_str/_print batch then turns into one dirty-row pass
            // instead of one 8x16 pixel glyph at a time.
            unsafe {
                *grid_ptr().add(y * GRID_MAX_COLS + x) =
                    (ch as u16) | ((attr as u16) << 8);
            }
            self.mark_dirty(x, y);
        } else if self.legacy {
            self.render_cell_legacy(ch, x, y, fg, bg);
        } else {
            self.render_cell_fast(ch, x, y, fg, bg);
        }
    }

    #[inline]
    fn mark_dirty(&mut self, x: usize, y: usize) {
        unsafe {
            let lo = dirty_lo_ptr().add(y);
            let hi = dirty_hi_ptr().add(y);
            if x < *lo as usize {
                *lo = x as u16;
            }
            if x + 1 > *hi as usize {
                *hi = (x + 1) as u16;
            }
        }
    }

    fn mark_row_dirty(&mut self, y: usize) {
        unsafe {
            *dirty_lo_ptr().add(y) = 0;
            *dirty_hi_ptr().add(y) = self.cols as u16;
        }
    }

    fn clear_dirty(&mut self, y: usize) {
        unsafe {
            *dirty_lo_ptr().add(y) = 0;
            *dirty_hi_ptr().add(y) = 0;
        }
    }

    /// Render one 8x16 glyph with two 16-byte stores per row.  The row's eight
    /// font bits are split into four two-pixel pairs; each pair is one of four
    /// pre-blended 64-bit values, so no per-pixel branch or font-bit decode
    /// happens in the store loop.
    fn render_cell_fast(&self, ch: u8, x: usize, y: usize, fg: u8, bg: u8) {
        let fg_px = self.pal[(fg & 0x0f) as usize];
        let bg_px = self.pal[(bg & 0x0f) as usize];
        let stride = self.pitch as usize;
        let base = (self.fb + (y * FONT_HEIGHT * stride + x * FONT_WIDTH * 4) as u64) as *mut u8;

        if ch == b' ' {
            let pat64 = (bg_px as u64) | ((bg_px as u64) << 32);
            let pat = (pat64 as u128) | ((pat64 as u128) << 64);
            for row in 0..FONT_HEIGHT {
                let dst = unsafe { base.add(row * stride) } as *mut u128;
                unsafe {
                    ptr::write_unaligned(dst, pat);
                    ptr::write_unaligned(dst.add(1), pat);
                }
            }
            return;
        }

        // pair[0bxy]: pixel even = x (bit 1), pixel odd = y (bit 0).
        let pair = [
            (bg_px as u64) | ((bg_px as u64) << 32),
            (bg_px as u64) | ((fg_px as u64) << 32),
            (fg_px as u64) | ((bg_px as u64) << 32),
            (fg_px as u64) | ((fg_px as u64) << 32),
        ];
        let glyph = &FONT[(ch as usize) & 0xff];
        for row in 0..FONT_HEIGHT {
            let bits = glyph[row];
            let lo = pair[((bits >> 6) & 3) as usize] as u128
                | ((pair[((bits >> 4) & 3) as usize] as u128) << 64);
            let hi = pair[((bits >> 2) & 3) as usize] as u128
                | ((pair[(bits & 3) as usize] as u128) << 64);
            let dst = unsafe { base.add(row * stride) } as *mut u128;
            unsafe {
                ptr::write_unaligned(dst, lo);
                ptr::write_unaligned(dst.add(1), hi);
            }
        }
    }

    /// The pre-optimisation renderer, kept for the same-boot benchmark.
    fn render_cell_legacy(&self, ch: u8, x: usize, y: usize, fg: u8, bg: u8) {
        let fg_px = self.pack(PALETTE[(fg & 0x0f) as usize]);
        let bg_px = self.pack(PALETTE[(bg & 0x0f) as usize]);
        let glyph = &FONT[(ch as usize) & 0xff];
        let px = x * FONT_WIDTH;
        let py = y * FONT_HEIGHT;
        for row in 0..FONT_HEIGHT {
            let bits = glyph[row];
            for col in 0..FONT_WIDTH {
                let color = if bits & (0x80 >> col) != 0 { fg_px } else { bg_px };
                self.put_pixel(px + col, py + row, color);
            }
        }
    }

    fn bench_prepare(&mut self, legacy: bool) {
        let grid_capable =
            self.fb_mode && self.cols <= GRID_MAX_COLS && self.rows <= GRID_MAX_ROWS;
        self.legacy = legacy;
        self.grid_ok = grid_capable && !legacy;
        self.x = 0;
        self.y = 0;
        if legacy {
            self.clear_legacy();
        } else {
            self.clear();
        }
    }

    fn bench_write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_byte(b);
        }
        self.flush();
    }

    /// Render every dirty span recorded since the previous flush.
    fn flush(&mut self) {
        if !self.fb_mode || !self.grid_ok {
            return;
        }
        if fb_owned() {
            // A GUI program owns the scanout.  The text grid must stay
            // consistent (the next console-mode flush blits it), but no pixels
            // may be written.  Apply the pending scroll to the grid only, then
            // drop the dirty spans instead of rendering them.
            let pending = self.scroll_pending.min(self.rows);
            self.scroll_pending = 0;
            if pending > 0 {
                if pending >= self.rows {
                    let cell =
                        (b' ' as u16) | ((Self::cell_attr(self.fg, self.bg) as u16) << 8);
                    for y in 0..self.rows {
                        let base = y * GRID_MAX_COLS;
                        for x in 0..self.cols {
                            unsafe { *grid_ptr().add(base + x) = cell };
                        }
                    }
                } else {
                    for y in pending..self.rows {
                        let src = y * GRID_MAX_COLS;
                        let dst = (y - pending) * GRID_MAX_COLS;
                        unsafe {
                            ptr::copy_nonoverlapping(
                                grid_ptr().add(src),
                                grid_ptr().add(dst),
                                self.cols,
                            );
                        }
                    }
                    let cell =
                        (b' ' as u16) | ((Self::cell_attr(self.fg, self.bg) as u16) << 8);
                    for y in self.rows - pending..self.rows {
                        let base = y * GRID_MAX_COLS;
                        for x in 0..self.cols {
                            unsafe { *grid_ptr().add(base + x) = cell };
                        }
                    }
                }
            }
            for y in 0..self.rows {
                self.clear_dirty(y);
            }
            return;
        }
        // A DRM text surface has no CPU-visible scanout: retry a range that a
        // previous flush could not push (the DRM lock was busy, or the
        // device transiently failed) before drawing anything new.
        if self.drm_text {
            self.drm_retry_pending();
        }
        let pending = self.scroll_pending.min(self.rows);
        if pending > 0 {
            self.scroll_pending = 0;
            if pending >= self.rows {
                // At least one full screen scrolled: the cheapest repair is
                // to repaint the whole text grid once.
                for y in 0..self.rows {
                    self.mark_row_dirty(y);
                }
            } else {
                // Move the framebuffer up by exactly the accumulated text
                // rows in one row-wise pass, then repaint only the newly
                // exposed bottom rows.  Line-by-line output therefore pays
                // one copy per flush, while a large batch collapses into the
                // single full repaint above.
                let shift = pending * FONT_HEIGHT;
                let height = self.height as usize;
                let stride = self.pitch as usize;
                let row_bytes = self.width as usize * 4;
                for y in shift..height {
                    unsafe {
                        ptr::copy_nonoverlapping(
                            (self.fb + (y * stride) as u64) as *const u8,
                            (self.fb + ((y - shift) * stride) as u64) as *mut u8,
                            row_bytes,
                        )
                    };
                }
                let bg = self.pal[(self.bg & 0x0f) as usize];
                for y in height - shift..height {
                    fill_pixels((self.fb + (y * stride) as u64) as *mut u8, row_bytes, bg);
                }
                for y in self.rows - pending..self.rows {
                    self.mark_row_dirty(y);
                }
                if self.drm_text {
                    // The blit moved real pixels, not just text cells.
                    self.drm_mark_px(0, self.height as usize);
                }
            }
        }
        for y in 0..self.rows {
            let (lo, hi) = unsafe {
                (
                    *dirty_lo_ptr().add(y) as usize,
                    *dirty_hi_ptr().add(y) as usize,
                )
            };
            let hi = hi.min(self.cols);
            if lo >= hi {
                continue;
            }
            let base = y * GRID_MAX_COLS;
            for x in lo..hi {
                let cell = unsafe { *grid_ptr().add(base + x) };
                let attr = (cell >> 8) as u8;
                self.render_cell_fast(cell as u8, x, y, attr & 0x0f, attr >> 4);
            }
            self.clear_dirty(y);
            if self.drm_text {
                self.drm_mark_px(
                    y * FONT_HEIGHT,
                    (y + 1) * FONT_HEIGHT,
                );
            }
        }
        if self.drm_text {
            self.drm_push_pending();
        }
    }

    /// Pixel rows the DRM text surface still owes the device.
    fn drm_mark_px(&mut self, lo: usize, hi: usize) {
        let lo = lo.min(self.height as usize) as u32;
        let hi = hi.min(self.height as usize) as u32;
        if lo >= hi {
            return;
        }
        if self.drm_dirty_rows == 0 {
            self.drm_lo = lo;
            self.drm_hi = hi;
        } else {
            self.drm_lo = self.drm_lo.min(lo);
            self.drm_hi = self.drm_hi.max(hi);
        }
        self.drm_dirty_rows = 1;
    }

    fn drm_push_pending(&mut self) {
        if self.drm_dirty_rows == 0 {
            return;
        }
        let lo = self.drm_lo;
        let hi = self.drm_hi;
        if crate::drm::text_console_flush(lo, hi - lo) {
            self.drm_dirty_rows = 0;
        }
        // Otherwise the range stays pending; the next flush retries it.
    }

    fn drm_retry_pending(&mut self) {
        if self.drm_dirty_rows == 0 {
            return;
        }
        // Do not spin: a DRM ioctl holder may itself be printing.  One
        // non-blocking attempt per flush is enough.
        let lo = self.drm_lo;
        let hi = self.drm_hi;
        if crate::drm::text_console_flush(lo, hi - lo) {
            self.drm_dirty_rows = 0;
        }
    }

    fn clear(&mut self) {
        if self.fb_mode {
            let bg = self.pal[(self.bg & 0x0f) as usize];
            let row_bytes = self.width as usize * 4;
            let stride = self.pitch as usize;
            for y in 0..self.height as usize {
                fill_pixels((self.fb + (y * stride) as u64) as *mut u8, row_bytes, bg);
            }
            if self.grid_ok {
                let cell = (b' ' as u16) | ((Self::cell_attr(self.fg, self.bg) as u16) << 8);
                for y in 0..self.rows {
                    let base = y * GRID_MAX_COLS;
                    for x in 0..self.cols {
                        unsafe { *grid_ptr().add(base + x) = cell };
                    }
                    self.clear_dirty(y);
                }
            }
            if self.drm_text {
                self.drm_mark_px(0, self.height as usize);
                self.drm_push_pending();
            }
        } else {
            let attr = ((self.bg & 0x0f) << 4) | (self.fg & 0x0f);
            let cell = (b' ' as u16) | ((attr as u16) << 8);
            for i in 0..VGA_COLS * VGA_ROWS {
                unsafe { ptr::write_volatile((VGA_BASE + (i * 2) as u64) as *mut u16, cell) };
            }
        }
        self.x = 0;
        self.y = 0;
        self.scroll_pending = 0;
        if !self.fb_mode {
            self.vga_cursor();
        }
    }

    /// The pre-optimisation clear (one store per pixel), for the benchmark.
    fn clear_legacy(&mut self) {
        if self.fb_mode {
            let bg = self.pack(PALETTE[(self.bg & 0x0f) as usize]);
            let pixels = self.width as usize * 4;
            for y in 0..self.height as usize {
                let row = (self.fb + (y * self.pitch as usize) as u64) as *mut u32;
                for x in 0..(pixels / 4) {
                    unsafe { ptr::write_unaligned(row.add(x), bg) };
                }
            }
        } else {
            let attr = ((self.bg & 0x0f) << 4) | (self.fg & 0x0f);
            let cell = (b' ' as u16) | ((attr as u16) << 8);
            for i in 0..VGA_COLS * VGA_ROWS {
                unsafe { ptr::write_volatile((VGA_BASE + (i * 2) as u64) as *mut u16, cell) };
            }
        }
        self.x = 0;
        self.y = 0;
        self.scroll_pending = 0;
        if !self.fb_mode {
            self.vga_cursor();
        }
    }

    fn scroll(&mut self) {
        if self.fb_mode {
            if self.grid_ok {
                // Scroll the small text grid and let flush() repaint the
                // affected rows once.  A 1000-line burst therefore costs one
                // screen repaint instead of 1000 full-framebuffer row copies.
                for y in 1..self.rows {
                    let src = y * GRID_MAX_COLS;
                    let dst = (y - 1) * GRID_MAX_COLS;
                    unsafe {
                        let grid = grid_ptr();
                        ptr::copy_nonoverlapping(grid.add(src), grid.add(dst), self.cols);
                    }
                }
                let cell = (b' ' as u16) | ((Self::cell_attr(self.fg, self.bg) as u16) << 8);
                let base = (self.rows - 1) * GRID_MAX_COLS;
                for x in 0..self.cols {
                    unsafe { *grid_ptr().add(base + x) = cell };
                }
                // Pending dirty spans move up with the text too, so a later
                // flush can repair them at their new position.  The last
                // row is the freshly exposed blank row.
                unsafe {
                    for y in 1..self.rows {
                        *dirty_lo_ptr().add(y - 1) = *dirty_lo_ptr().add(y);
                        *dirty_hi_ptr().add(y - 1) = *dirty_hi_ptr().add(y);
                    }
                    *dirty_lo_ptr().add(self.rows - 1) = 0;
                    *dirty_hi_ptr().add(self.rows - 1) = 0;
                }
                self.scroll_pending = (self.scroll_pending + 1).min(self.rows);
            } else if self.legacy {
                self.scroll_legacy();
            } else {
                self.scroll_fast();
            }
        } else {
            unsafe {
                ptr::copy(
                    (VGA_BASE + VGA_COLS as u64 * 2) as *const u16,
                    VGA_BASE as *mut u16,
                    VGA_COLS * (VGA_ROWS - 1),
                )
            };
            let attr = ((self.bg & 0x0f) << 4) | (self.fg & 0x0f);
            let cell = (b' ' as u16) | ((attr as u16) << 8);
            for x in 0..VGA_COLS {
                unsafe {
                    ptr::write_volatile(
                        (VGA_BASE + (((VGA_ROWS - 1) * VGA_COLS + x) * 2) as u64) as *mut u16,
                        cell,
                    )
                };
            }
        }
    }

    fn scroll_fast(&mut self) {
        let row_bytes = self.width as usize * 4;
        let stride = self.pitch as usize;
        let height = self.height as usize;
        let keep = height.saturating_sub(FONT_HEIGHT);
        // Shift by one text row (16 pixel rows), not one pixel row: glyphs
        // must stay on the 8x16 grid or scrolling smears them vertically.
        for y in FONT_HEIGHT..height {
            unsafe {
                ptr::copy_nonoverlapping(
                    (self.fb + (y * stride) as u64) as *const u8,
                    (self.fb + ((y - FONT_HEIGHT) * stride) as u64) as *mut u8,
                    row_bytes,
                )
            };
        }
        let bg = self.pal[(self.bg & 0x0f) as usize];
        for y in keep..height {
            fill_pixels((self.fb + (y * stride) as u64) as *mut u8, row_bytes, bg);
        }
    }

    /// The pre-optimisation scroll, kept verbatim for the same-boot
    /// benchmark.  Note that it shifts the framebuffer by one *pixel* row
    /// per text-row scroll, which smears glyphs off the 8x16 grid; the grid
    /// and `scroll_fast` paths move by FONT_HEIGHT rows instead.
    fn scroll_legacy(&mut self) {
        let row_bytes = self.width as usize * 4;
        let stride = self.pitch as usize;
        for y in 1..self.height as usize {
            unsafe {
                ptr::copy(
                    (self.fb + (y * stride) as u64) as *const u8,
                    (self.fb + ((y - 1) * stride) as u64) as *mut u8,
                    row_bytes,
                )
            };
        }
        let bg = self.pack(PALETTE[(self.bg & 0x0f) as usize]);
        let start = (self.height as usize - FONT_HEIGHT) * stride;
        for y in 0..FONT_HEIGHT {
            let row = (self.fb + (start + y * stride) as u64) as *mut u32;
            for x in 0..(self.width as usize) {
                unsafe { ptr::write_unaligned(row.add(x), bg) };
            }
        }
    }

    fn vga_cursor(&self) {
        if self.fb_mode {
            return;
        }
        let pos = (self.y * VGA_COLS + self.x) as u16;
        unsafe {
            outb(0x3d4, 0x0f);
            outb(0x3d5, (pos >> 8) as u8);
            outb(0x3d4, 0x0e);
            outb(0x3d5, pos as u8);
        }
    }

    fn newline(&mut self) {
        self.x = 0;
        self.y += 1;
        if self.y >= self.rows {
            self.scroll();
            self.y = self.rows - 1;
        }
        self.vga_cursor();
    }

    fn log_push(&mut self, b: u8) {
        if b == b'\n' || (0x20..=0x7e).contains(&b) || b == b'\t' {
            self.log[self.log_head] = b;
            self.log_head = (self.log_head + 1) % LOG_SIZE;
            if self.log_len < LOG_SIZE {
                self.log_len += 1;
            }
        }
    }

    fn log_str(&mut self, s: &str) {
        for &b in s.as_bytes() {
            self.log_push(b);
        }
    }

    fn mirror_serial(&self, b: u8) {
        match b {
            b'\n' => {
                crate::serial::write_byte(b'\r');
                crate::serial::write_byte(b'\n');
            }
            // Pass UTF-8 continuation/lead bytes through to the serial
            // console.  The VGA text path has no glyphs for them and ignores
            // them, but a serial transcript must keep NTFS/FAT UTF-8 names
            // intact instead of silently deleting the non-ASCII bytes.
            b'\r' | b'\t' | 0x08 | 0x20..=0x7e | 0x80..=0xff => {
                crate::serial::write_byte(b)
            }
            _ => {}
        }
    }

    fn write_byte(&mut self, b: u8) {
        if self.state == State::Ground && !self.quiet {
            self.mirror_serial(b);
            if b != 0x1b {
                self.log_push(b);
            }
        }
        match self.state {
            State::Ground => match b {
                0x1b => {
                    self.state = State::Escape;
                }
                b'\n' => {
                    self.newline();
                    self.line_dirty = false;
                }
                b'\r' => {
                    self.x = 0;
                    self.line_dirty = false;
                    self.vga_cursor();
                }
                b'\t' => {
                    self.x = (self.x + 8) & !7;
                    if self.x >= self.cols {
                        self.x = self.cols - 1;
                    }
                    self.vga_cursor();
                }
                0x08 => {
                    if self.x > 0 {
                        self.x -= 1;
                    } else if self.y > 0 {
                        self.y -= 1;
                        self.x = self.cols - 1;
                    }
                    self.draw_cell(b' ', self.x, self.y, self.fg, self.bg);
                    self.vga_cursor();
                }
                0x20..=0x7e => {
                    self.line_dirty = true;
                    self.draw_cell(b, self.x, self.y, self.fg, self.bg);
                    self.x += 1;
                    if self.x >= self.cols {
                        self.newline();
                    } else {
                        self.vga_cursor();
                    }
                }
                _ => {}
            },
            State::Escape => {
                if b == b'[' {
                    self.state = State::Csi;
                    self.nparams = 0;
                    self.cur_param = 0;
                    self.has_param = false;
                } else if b == b']' {
                    self.state = State::Osc;
                } else {
                    self.state = State::Ground;
                }
            }
            State::Osc => {
                if b == 0x07 {
                    self.state = State::Ground;
                }
            }
            State::Csi => {
                if b.is_ascii_digit() {
                    self.cur_param = self
                        .cur_param
                        .saturating_mul(10)
                        .saturating_add((b - b'0') as u16);
                    self.has_param = true;
                } else if b == b';' {
                    if self.nparams < self.params.len() {
                        self.params[self.nparams] = if self.has_param {
                            self.cur_param
                        } else {
                            0
                        };
                        self.nparams += 1;
                    }
                    self.cur_param = 0;
                    self.has_param = false;
                } else if (0x40..=0x7e).contains(&b) {
                    if self.nparams < self.params.len() {
                        self.params[self.nparams] = if self.has_param {
                            self.cur_param
                        } else {
                            0
                        };
                        self.nparams += 1;
                    }
                    self.csi_dispatch(b);
                    self.state = State::Ground;
                } else if b == b'?' {
                    // private mode selector; ignore until final
                } else {
                    self.state = State::Ground;
                }
            }
        }
    }

    fn csi_dispatch(&mut self, final_byte: u8) {
        let p0 = self.params[0] as usize;
        let p1 = if self.nparams > 1 {
            self.params[1] as usize
        } else {
            0
        };
        match final_byte {
            b'm' => {
                if self.nparams == 0 {
                    self.reset_attr();
                } else {
                    for i in 0..self.nparams {
                        self.sgr(self.params[i]);
                    }
                }
            }
            b'H' | b'f' => {
                let row = p0.max(1).min(self.rows);
                let col = p1.max(1).min(self.cols);
                self.y = row - 1;
                self.x = col - 1;
                self.vga_cursor();
            }
            b'A' => {
                self.y = self.y.saturating_sub(p0.max(1).min(self.rows));
                self.vga_cursor();
            }
            b'B' => {
                self.y = (self.y + p0.max(1)).min(self.rows - 1);
                self.vga_cursor();
            }
            b'C' => {
                self.x = (self.x + p0.max(1)).min(self.cols - 1);
                self.vga_cursor();
            }
            b'D' => {
                self.x = self.x.saturating_sub(p0.max(1).min(self.cols));
                self.vga_cursor();
            }
            b'J' => {
                if p0 == 2 || p0 == 3 || self.nparams == 0 {
                    self.clear();
                } else if p0 == 0 {
                    self.clear_to_end();
                }
            }
            b'K' => {
                if p0 == 0 || self.nparams == 0 {
                    self.clear_line_to_end();
                } else if p0 == 2 {
                    for x in 0..self.cols {
                        self.draw_cell(b' ', x, self.y, self.fg, self.bg);
                    }
                }
            }
            _ => {}
        }
    }

    fn reset_attr(&mut self) {
        self.fg = 7;
        self.bg = 0;
        self.bold = false;
    }

    fn sgr(&mut self, p: u16) {
        match p {
            0 => self.reset_attr(),
            1 => {
                self.bold = true;
                if self.fg < 8 {
                    self.fg += 8;
                }
            }
            22 => {
                self.bold = false;
                if self.fg >= 8 {
                    self.fg -= 8;
                }
            }
            30..=37 => self.fg = (p - 30) as u8,
            90..=97 => self.fg = (p - 90 + 8) as u8,
            39 => self.fg = 7,
            40..=47 => self.bg = (p - 40) as u8,
            100..=107 => self.bg = (p - 100 + 8) as u8,
            49 => self.bg = 0,
            _ => {}
        }
    }

    fn clear_to_end(&mut self) {
        for x in self.x..self.cols {
            self.draw_cell(b' ', x, self.y, self.fg, self.bg);
        }
        for y in self.y + 1..self.rows {
            for x in 0..self.cols {
                self.draw_cell(b' ', x, y, self.fg, self.bg);
            }
        }
        self.vga_cursor();
    }

    fn clear_line_to_end(&mut self) {
        for x in self.x..self.cols {
            self.draw_cell(b' ', x, self.y, self.fg, self.bg);
        }
    }

    /// Reset the cursor and the text shadow without touching the framebuffer.
    ///
    /// Used while a GUI program owns the scanout: the next console-mode
    /// command must start at the top-left of a blank grid, but it must not
    /// erase the desktop.  The grid is filled with spaces so the first
    /// framebuffer repaint after GUI exit has no stale cells.
    fn reset_text_state(&mut self) {
        self.x = 0;
        self.y = 0;
        self.scroll_pending = 0;
        if self.fb_mode && self.grid_ok {
            let cell = (b' ' as u16) | ((Self::cell_attr(self.fg, self.bg) as u16) << 8);
            for y in 0..self.rows {
                let base = y * GRID_MAX_COLS;
                for x in 0..self.cols {
                    unsafe { *grid_ptr().add(base + x) = cell };
                }
                self.clear_dirty(y);
            }
        }
    }

    fn write_str(&mut self, s: &str) {
        for &b in s.as_bytes() {
            self.write_byte(b);
        }
    }
}

/// Fill `len` bytes with a repeated 32-bit pixel using 16-byte stores.
/// Framebuffer rows are always a multiple of four bytes.
fn fill_pixels(dst: *mut u8, len: usize, pixel: u32) {
    let pat64 = (pixel as u64) | ((pixel as u64) << 32);
    let pat128 = (pat64 as u128) | ((pat64 as u128) << 64);
    let mut off = 0;
    unsafe {
        while off + 16 <= len {
            ptr::write_unaligned(dst.add(off) as *mut u128, pat128);
            off += 16;
        }
        while off + 8 <= len {
            ptr::write_unaligned(dst.add(off) as *mut u64, pat64);
            off += 8;
        }
        while off + 4 <= len {
            ptr::write_unaligned(dst.add(off) as *mut u32, pixel);
            off += 4;
        }
    }
}

fn pack_channel(value: u32, mask: u32) -> u32 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    let scaled = if max == 0 {
        0
    } else {
        (value * max + 127) / 255
    };
    (scaled << shift) & mask
}

struct Writer {
    console: *mut Console,
}

impl Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        unsafe { (*self.console).write_str(s) };
        Ok(())
    }
}

pub fn init(bi: &BootInfo) {
    let mut c = Console::new();
    if bi.fb_present != 0 && bi.fb_addr != 0 && bi.fb_bpp == 32 {
        c.init_fb(bi);
    }
    if !c.fb_mode {
        c.cols = VGA_COLS;
        c.rows = VGA_ROWS;
        c.fb_mode = false;
        // Enable the VGA hardware cursor.
        unsafe {
            outb(0x3d4, 0x0a);
            let v = inb(0x3d5) & 0xc0 | 0x0e;
            outb(0x3d5, v);
        }
    }
    c.clear();
    let _g = CONSOLE_LOCK.lock();
    unsafe {
        FB_DATA = (
            bi.fb_addr,
            bi.fb_width,
            bi.fb_height,
            bi.fb_pitch,
            bi.fb_bpp,
            bi.fb_red_mask,
            bi.fb_green_mask,
            bi.fb_blue_mask,
            if c.fb_mode { 1 } else { 0 },
        );
        CONSOLE = c;
        READY = true;
    }
}

pub fn ready() -> bool {
    unsafe { READY }
}

/// Re-render the kernel text console into the DRM scanout surface the DRM
/// layer just allocated, replaying the buffered boot log so the screen is not
/// blank.  Called from `drm::init` after the device is usable and only when
/// firmware supplied no linear framebuffer.
pub fn adopt_drm_text(pa: u64, width: u32, height: u32, pitch: u32) {
    if !ready() {
        return;
    }
    let flags = unsafe { cpu::save_and_disable() };
    {
        let _g = CONSOLE_LOCK.lock();
        unsafe {
            let c = &mut *core::ptr::addr_of_mut!(CONSOLE);
            c.init_drm_text(pa, width, height, pitch);
            if c.drm_text {
                // Replay the ring so the boot log is on the display, then
                // paint the grid.  The log is plain text; CR/LF/tab are
                // enough.  Reads stay inside the ring, so no 16 KiB stack
                // copy is needed.
                c.clear();
                let n = c.log_len;
                let start = if n == LOG_SIZE { c.log_head } else { 0 };
                for i in 0..n {
                    let b = c.log[(start + i) % LOG_SIZE];
                    match b {
                        b'\n' => c.newline(),
                        b'\r' => {
                            c.x = 0;
                        }
                        0x09 => {
                            c.x = ((c.x / 8) + 1) * 8;
                            if c.x >= c.cols {
                                c.x = c.cols - 1;
                            }
                        }
                        0x20..=0x7e => {
                            c.draw_cell(b, c.x, c.y, c.fg, c.bg);
                            c.x += 1;
                            if c.x >= c.cols {
                                c.newline();
                            }
                        }
                        _ => {}
                    }
                }
                c.flush();
            }
        }
    }
    unsafe { cpu::restore_flags(flags) };
}

/// Re-take the DRM scanout for the text console after the desktop exits and
/// repaint the current text grid.  No-op when the console was never on DRM.
///
/// The DRM lock is taken *before* the console lock: `kprintln!` may run while
/// `drm::init`/`setup` holds `DRM_LOCK`, and the console's own transfers only
/// ever `try_lock` it, so this direction cannot deadlock.
pub fn resume_drm_text() {
    if !ready() {
        return;
    }
    if !crate::drm::text_console_resume() {
        return;
    }
    let flags = unsafe { cpu::save_and_disable() };
    {
        let _g = CONSOLE_LOCK.lock();
        unsafe {
            let c = &mut *core::ptr::addr_of_mut!(CONSOLE);
            if !c.drm_text {
                return;
            }
            // The text grid survived the desktop session, so repainting it
            // does not need a replay of the ring.
            for y in 0..c.rows {
                c.mark_row_dirty(y);
            }
            c.flush();
        }
    }
    unsafe { cpu::restore_flags(flags) };
}

pub fn _print(args: fmt::Arguments) {
    if !ready() {
        crate::serial::_print(args);
        return;
    }
    // The lock guard restores the flags captured *inside* this critical
    // section (IF=0), so restore the caller's original state only after the
    // guard has been dropped.  Previously the explicit restore ran first and
    // the guard then left interrupts disabled for the caller, which silently
    // turned every shell command after a print into a polled context.
    let flags = unsafe { cpu::save_and_disable() };
    {
        let _g = CONSOLE_LOCK.lock();
        let mut w = Writer {
            console: core::ptr::addr_of_mut!(CONSOLE),
        };
        let _ = w.write_fmt(args);
        unsafe { (*core::ptr::addr_of_mut!(CONSOLE)).flush() };
    }
    unsafe { cpu::restore_flags(flags) };
}

/// Begin a kernel message on a fresh line.
///
/// The interactive shell prints its prompt without a trailing newline.  An
/// asynchronous `kprintln!` (the `netd` link-change notice, a driver message)
/// must not append to that prompt: the serial harness reads a prompt as a
/// complete line, and a line such as `ferrum:/#   net: link down ...` is not a
/// prompt at all.  If the console cursor is mid-line this writes one newline
/// first, so the message starts at column 0; on a clean line it is a no-op.
pub fn ensure_line_start() {
    if !ready() {
        return;
    }
    let _g = CONSOLE_LOCK.lock();
    unsafe {
        let c = &mut *core::ptr::addr_of_mut!(CONSOLE);
        if c.line_dirty {
            c.write_byte(b'\n');
            c.line_dirty = false;
        }
        c.flush();
    }
}

pub fn write_str(s: &str) {
    if !ready() {
        crate::serial::write_str(s);
        return;
    }
    let _g = CONSOLE_LOCK.lock();
    unsafe {
        let c = &mut *core::ptr::addr_of_mut!(CONSOLE);
        c.write_str(s);
        c.flush();
    }
}

pub fn write_byte(b: u8) {
    if !ready() {
        crate::serial::write_byte(b);
        return;
    }
    let _g = CONSOLE_LOCK.lock();
    unsafe {
        let c = &mut *core::ptr::addr_of_mut!(CONSOLE);
        c.write_byte(b);
        c.flush();
    }
}

/// Quiesce the text console while a GUI program owns the framebuffer.
///
/// The compositor draws the desktop into the same linear framebuffer the text
/// console uses.  Any kernel `kprintln!` after that point (the compositor's
/// own `WAYLAND-*` log lines, a shell message, a driver notice) would paint
/// glyphs over the desktop and corrupt the frame.  While this is set the
/// console keeps mirroring to COM1 and the dmesg ring -- the serial transcript
/// used by the tests is unchanged -- but leaves the framebuffer alone.
///
/// The flag is a plain atomic rather than part of `Console` because it is
/// written from `SYS_GUI` and read from the console under `CONSOLE_LOCK`; the
/// ordering that matters is only that a subsequent `console::clear()` observes
/// it.
static FB_OWNED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

pub fn set_fb_owned(owned: bool) {
    FB_OWNED.store(owned, core::sync::atomic::Ordering::Relaxed);
}

pub fn fb_owned() -> bool {
    FB_OWNED.load(core::sync::atomic::Ordering::Relaxed)
}

/// Clear the framebuffer and the text grid, ignoring GUI ownership.
///
/// `gui` uses this *before* starting the compositor so a previous session's
/// pixels cannot leak into the new one.
pub fn clear_force() {
    if !ready() {
        return;
    }
    let _g = CONSOLE_LOCK.lock();
    unsafe { (*core::ptr::addr_of_mut!(CONSOLE)).clear() };
}

pub fn clear() {
    if !ready() {
        return;
    }
    if fb_owned() {
        // A GUI program owns the pixels.  Reset the text cursor/grid so a
        // later console-mode command starts clean, but do not paint.
        let _g = CONSOLE_LOCK.lock();
        unsafe {
            let c = &mut *core::ptr::addr_of_mut!(CONSOLE);
            c.reset_text_state();
        }
        return;
    }
    let _g = CONSOLE_LOCK.lock();
    unsafe { (*core::ptr::addr_of_mut!(CONSOLE)).clear() };
}

pub fn fb_geometry() -> (u64, u32, u32, u32, u32, u32, u32, u32, u32) {
    unsafe { FB_DATA }
}

pub fn dims() -> (usize, usize) {
    if !ready() {
        return (VGA_COLS, VGA_ROWS);
    }
    let _g = CONSOLE_LOCK.lock();
    unsafe {
        let c = &*core::ptr::addr_of!(CONSOLE);
        (c.cols, c.rows)
    }
}

pub fn log_copy(out: &mut [u8]) -> usize {
    if !ready() {
        return 0;
    }
    let _g = CONSOLE_LOCK.lock();
    unsafe {
        let c = &*core::ptr::addr_of!(CONSOLE);
        let n = c.log_len.min(out.len());
        let start = (c.log_head + LOG_SIZE - n) % LOG_SIZE;
        for i in 0..n {
            out[i] = c.log[(start + i) % LOG_SIZE];
        }
        n
    }
}

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => { $crate::console::_print(format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! kprintln {
    () => { $crate::console::write_str("\n") };
    ($($arg:tt)*) => {{
        // Kernel messages are line-oriented: never append one to a partially
        // written line (in particular the shell prompt, which has no trailing
        // newline).  Doing so would produce `ferrum:/#   net: link down ...`,
        // which is not a prompt and breaks line-oriented serial harnesses.
        $crate::console::ensure_line_start();
        $crate::console::_print(format_args!($($arg)*));
        $crate::console::write_str("\n");
    }};
}

pub fn write_bytes(bytes: &[u8]) {
    if !ready() {
        crate::serial::write_bytes(bytes);
        return;
    }
    let _g = CONSOLE_LOCK.lock();
    unsafe {
        let c = &mut *core::ptr::addr_of_mut!(CONSOLE);
        for &b in bytes {
            c.write_byte(b);
        }
        c.flush();
    }
}

// ---- console benchmark ----------------------------------------------------
//
// The pre-optimisation renderer (one store per pixel) and the settled
// renderer are both in the kernel, so a single boot can measure before and
// after on the same machine.  Serial mirroring and the dmesg ring are
// suppressed inside the timed regions: this measures console drawing, not
// the UART.

pub const CONSOLE_BENCH_RUNS: usize = 3;
pub const CONSOLE_BENCH_CASES: usize = 5;
pub const CONSOLE_BENCH_PRINT16K: usize = 0;
pub const CONSOLE_BENCH_LINES1000: usize = 1;
pub const CONSOLE_BENCH_CLEAR: usize = 2;
pub const CONSOLE_BENCH_SCROLL1000: usize = 3;
pub const CONSOLE_BENCH_SCROLL1000_LINE: usize = 4;

pub struct ConsoleBench {
    pub legacy: [[u64; CONSOLE_BENCH_RUNS]; CONSOLE_BENCH_CASES],
    pub fast: [[u64; CONSOLE_BENCH_RUNS]; CONSOLE_BENCH_CASES],
}

#[inline]
fn bench_measure<F: FnMut()>(mut f: F) -> u64 {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    let t0 = crate::pit::tsc();
    f();
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    crate::pit::tsc().wrapping_sub(t0)
}

fn bench_fill_stream(buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = b'!' + (i % 90) as u8;
    }
}

fn bench_fill_lines(buf: &mut [u8]) {
    let mut i = 0;
    let mut line = 0;
    while i < buf.len() {
        for j in 0..16 {
            if i >= buf.len() {
                break;
            }
            buf[i] = b'a' + ((line + j) % 26) as u8;
            i += 1;
        }
        if i < buf.len() {
            buf[i] = b'\n';
            i += 1;
        }
        line += 1;
    }
}

pub fn console_bench() -> ConsoleBench {
    let mut out = ConsoleBench {
        legacy: [[0; CONSOLE_BENCH_RUNS]; CONSOLE_BENCH_CASES],
        fast: [[0; CONSOLE_BENCH_RUNS]; CONSOLE_BENCH_CASES],
    };
    if !ready() {
        return out;
    }
    let _g = CONSOLE_LOCK.lock();
    let c = unsafe { &mut *core::ptr::addr_of_mut!(CONSOLE) };
    if !c.fb_mode {
        return out;
    }
    let saved = (c.fg, c.bg, c.bold, c.legacy, c.grid_ok, c.quiet);
    c.fg = 7;
    c.bg = 0;
    c.bold = false;
    c.quiet = true;
    c.legacy = false;

    // 1000 lines x (16 chars + newline) = 17000 bytes; the 16 KiB case is
    // the same buffer without newlines and wraps at the column count.  This
    // is benchmark data, not live state: it lives on the heap so `bench`
    // does not reserve 17 KiB of the task stack for a frame that is only
    // used while PIT timing is running anyway.
    let mut buf = alloc::vec![0u8; 17000];

    for run in 0..CONSOLE_BENCH_RUNS {
        bench_fill_stream(&mut buf[..16384]);
        c.bench_prepare(true);
        out.legacy[CONSOLE_BENCH_PRINT16K][run] =
            bench_measure(|| c.bench_write(&buf[..16384]));
        c.bench_prepare(false);
        out.fast[CONSOLE_BENCH_PRINT16K][run] =
            bench_measure(|| c.bench_write(&buf[..16384]));

        bench_fill_lines(&mut buf);
        c.bench_prepare(true);
        out.legacy[CONSOLE_BENCH_LINES1000][run] =
            bench_measure(|| c.bench_write(&buf));
        c.bench_prepare(false);
        out.fast[CONSOLE_BENCH_LINES1000][run] =
            bench_measure(|| c.bench_write(&buf));

        c.bench_prepare(true);
        out.legacy[CONSOLE_BENCH_CLEAR][run] = bench_measure(|| {
            for _ in 0..10 {
                c.clear_legacy();
            }
        });
        c.bench_prepare(false);
        out.fast[CONSOLE_BENCH_CLEAR][run] = bench_measure(|| {
            for _ in 0..10 {
                c.clear();
            }
        });

        c.bench_prepare(true);
        out.legacy[CONSOLE_BENCH_SCROLL1000][run] = bench_measure(|| {
            for _ in 0..1000 {
                c.scroll_legacy();
            }
        });
        c.bench_prepare(false);
        out.fast[CONSOLE_BENCH_SCROLL1000][run] = bench_measure(|| {
            for _ in 0..1000 {
                c.scroll();
            }
            c.flush();
        });

        // Worst case for the dirty-row scheme: every scroll is followed by a
        // flush, as with a line-by-line `kprintln!` stream.  The legacy path
        // has no deferred state, so its line-by-line loop is exactly the
        // batched `scroll_legacy` loop above and is not measured twice.
        out.legacy[CONSOLE_BENCH_SCROLL1000_LINE][run] =
            out.legacy[CONSOLE_BENCH_SCROLL1000][run];
        c.bench_prepare(false);
        out.fast[CONSOLE_BENCH_SCROLL1000_LINE][run] = bench_measure(|| {
            for _ in 0..1000 {
                c.scroll();
                c.flush();
            }
        });
    }

    c.fg = saved.0;
    c.bg = saved.1;
    c.bold = saved.2;
    c.legacy = saved.3;
    c.grid_ok = saved.4;
    c.quiet = saved.5;
    c.clear();
    out
}
