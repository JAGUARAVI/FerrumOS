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
}

const PALETTE: [u32; 16] = [
    0x101014, 0xd75f5f, 0x7fa650, 0xd7af5f, 0x5f87d7, 0xaf5fd7, 0x5fafaf, 0xd0d0d0,
    0x555560, 0xff8787, 0xafd787, 0xffd787, 0x87afff, 0xd787ff, 0x87d7d7, 0xffffff,
];

static CONSOLE_LOCK: IrqSpinLock = IrqSpinLock::new();
static mut CONSOLE: Console = Console::new();
static mut READY: bool = false;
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

    fn draw_cell(&self, ch: u8, x: usize, y: usize, fg: u8, bg: u8) {
        if x >= self.cols || y >= self.rows {
            return;
        }
        if !self.fb_mode {
            let attr = ((bg & 0x0f) << 4) | (fg & 0x0f);
            let cell = (ch as u16) | ((attr as u16) << 8);
            unsafe {
                ptr::write_volatile((VGA_BASE + ((y * VGA_COLS + x) * 2) as u64) as *mut u16, cell)
            };
            return;
        }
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

    fn clear(&mut self) {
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
        if !self.fb_mode {
            self.vga_cursor();
        }
    }

    fn scroll(&mut self) {
        if self.fb_mode {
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
            b'\r' | b'\t' | 0x08 | 0x20..=0x7e => crate::serial::write_byte(b),
            _ => {}
        }
    }

    fn write_byte(&mut self, b: u8) {
        if self.state == State::Ground {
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
                b'\n' => self.newline(),
                b'\r' => {
                    self.x = 0;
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

    fn write_str(&mut self, s: &str) {
        for &b in s.as_bytes() {
            self.write_byte(b);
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

pub fn _print(args: fmt::Arguments) {
    if !ready() {
        crate::serial::_print(args);
        return;
    }
    let _flags = unsafe { cpu::save_and_disable() };
    let _g = CONSOLE_LOCK.lock();
    let mut w = Writer {
        console: core::ptr::addr_of_mut!(CONSOLE),
    };
    let _ = w.write_fmt(args);
    unsafe { cpu::restore_flags(_flags) };
}

pub fn write_str(s: &str) {
    if !ready() {
        crate::serial::write_str(s);
        return;
    }
    let _g = CONSOLE_LOCK.lock();
    unsafe { (*core::ptr::addr_of_mut!(CONSOLE)).write_str(s) };
}

pub fn write_byte(b: u8) {
    if !ready() {
        crate::serial::write_byte(b);
        return;
    }
    let _g = CONSOLE_LOCK.lock();
    unsafe { (*core::ptr::addr_of_mut!(CONSOLE)).write_byte(b) };
}

pub fn clear() {
    if !ready() {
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
    }
}
