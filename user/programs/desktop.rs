// FerrumOS graphical desktop.
//
// A software-rendered desktop entirely in user space: wallpaper, top bar,
// dock, draggable windows and four applications (terminal, files, monitor,
// about).  No heap allocation: the backbuffer and wallpaper come from
// SYS_MMAP, all application state lives in .bss.
#![no_std]
#![no_main]
#![allow(static_mut_refs)]

include!("../userlib.rs");

mod font {
    include!("../../kernel/src/font.rs");
}

#[path = "../gui/gfx.rs"]
mod gfx;
#[path = "../gui/theme.rs"]
mod theme;
#[path = "../gui/util.rs"]
mod util;
#[path = "../gui/sys.rs"]
mod sys;
#[path = "../gui/icons.rs"]
mod icons;
#[path = "../gui/terminal.rs"]
mod terminal;
#[path = "../gui/filesapp.rs"]
mod filesapp;
#[path = "../gui/monitor.rs"]
mod monitor;
#[path = "../gui/about.rs"]
mod about;
#[path = "../gui/wm.rs"]
mod wm;

use wm::Desktop;

static mut DESKTOP: Desktop = Desktop::new();

fn quit_desktop(code: usize) -> ! {
    crate::gui(false);
    // Paint one last clean frame so the shell's console starts from a sane
    // framebuffer rather than a half-torn desktop.
    exit(code)
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    if !gfx::init() {
        println!("desktop: no usable framebuffer (need 32bpp linear FB + SYS_FB_MAP)");
        return -1i32;
    }

    crate::gui(true);

    let d = unsafe { &mut *core::ptr::addr_of_mut!(DESKTOP) };
    d.start();
    d.draw();

    // Report geometry once on the serial console: the test harness uses this
    // to drive the mouse to exact hit targets.
    {
        let mut line = util::Buf::<512>::new();
        line.push_str("[guigeom] ");
        line.u64(gfx::width() as u64);
        line.push(b'x');
        line.u64(gfx::height() as u64);
        line.push_str(" terminal@");
        let (tx, ty, tw, th) = d.term_rect();
        push_rect(&mut line, tx, ty, tw, th);
        let (fx, fy, fw, fh) = d.files_rect();
        line.push_str(" files@");
        push_rect(&mut line, fx, fy, fw, fh);
        let (dx, dy, dw, dh) = wm::taskbar_rect();
        line.push_str(" dock@");
        push_rect(&mut line, dx, dy, dw, dh);
        let (lax, lay, law, lah) = wm::launch_rect();
        line.push_str(" launch@");
        push_rect(&mut line, lax, lay, law, lah);
        let (tax, tay, taw, tah) = wm::task_item_rect(0);
        line.push_str(" tasks@");
        push_rect(&mut line, tax, tay, taw, tah);
        line.push_str(" pitch=");
        line.u64(wm::task_item_pitch() as u64);
        let (ex, ey, ew, eh) = wm::exit_rect();
        line.push_str(" exit@");
        push_rect(&mut line, ex, ey, ew, eh);
        let (wx, wy, ww, wh) = wm::workspace_rect(0);
        line.push_str(" ws@");
        push_rect(&mut line, wx, wy, ww, wh);
        line.push_str(" wspitch=");
        line.u64((wm::workspace_rect(1).0 - wx) as u64);
        let (close_off, max_off, min_off, btn_y, btn_s) = wm::window_control_layout();
        line.push_str(" chrome@");
        line.u64(close_off as u64);
        line.push(b',');
        line.u64(max_off as u64);
        line.push(b',');
        line.u64(min_off as u64);
        line.push(b',');
        line.u64(btn_y as u64);
        line.push(b',');
        line.u64(btn_s as u64);
        line.push_str(" grip=");
        line.u64(16);
        line.push(b'\n');
        write_all(1, line.as_bytes());
    }
    d.draw();

    let mut events = [InputEvent {
        kind: 0,
        code: 0,
        scancode: 0,
        pressed: 0,
        buttons: 0,
        _pad: 0,
        dx: 0,
        dy: 0,
    }; 48];

    loop {
        let n = crate::input(&mut events, 60);
        if n > 0 {
            for ev in events.iter().take(n as usize) {
                d.handle(ev);
            }
        }
        if d.quit {
            quit_desktop(0);
        }
        if d.tick() {
            d.draw();
        } else {
            sched_yield();
        }
    }
}

fn push_rect(line: &mut util::Buf<512>, x: i32, y: i32, w: i32, h: i32) {
    line.i64(x as i64);
    line.push(b',');
    line.i64(y as i64);
    line.push(b',');
    line.i64(w as i64);
    line.push(b',');
    line.i64(h as i64);
}
