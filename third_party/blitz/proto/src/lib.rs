//! Headless Blitz HTML/CSS renderer used by the FerrumOS Blitz prototype.
//!
//! This is deliberately *not* a browser: it parses local HTML, resolves CSS
//! with Blitz's Stylo integration, lays out with Taffy/Parley, paints with the
//! CPU Vello backend, and writes a binary PPM.  There is no window, GPU,
//! network, JavaScript or system-font discovery.
//!
//! The same code is compiled twice:
//!   * `blitz-ferrum` (host reference renderer)
//!   * `libblitz_ferrum.so` (`blitz_render_file` C ABI) which a tiny dynamic
//!     glibc launcher `dlopen`s inside FerrumOS through the Linux ABI.

use anyrender::{render_to_buffer, AntiAliasing, PaintScene as _};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{build_single_font_ctx, util::Color, DocumentConfig};
use blitz_html::HtmlDocument;
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use peniko::kurbo::Rect;
use peniko::Fill;
use std::ffi::c_char;
use std::io::Write;

/// One font face, embedded so the guest image never needs fontconfig or a
/// host font directory.  DejaVu Sans is a Bitstream Vera derivative; the
/// licence is next to the file.
static FONT: &[u8] = include_bytes!("../../fonts/DejaVuSans.ttf");

pub const MAX_DIMENSION: u32 = 4096;

/// Render `html_path` into a binary P6 PPM at `out_path`.
///
/// The viewport is `width` x `height` CSS pixels at scale 1.0; the output is
/// made tall enough for the document's root box, capped at 4000 pixels.
pub fn render_html_file(
    html_path: &str,
    out_path: &str,
    width: u32,
    height: u32,
) -> Result<(u32, u32), String> {
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
    {
        return Err(format!(
            "bad viewport {width}x{height} (must be 1..={MAX_DIMENSION})"
        ));
    }

    let html = std::fs::read_to_string(html_path)
        .map_err(|e| format!("read {html_path}: {e}"))?;

    let mut document = HtmlDocument::from_html(
        &html,
        DocumentConfig {
            font_ctx: Some(build_single_font_ctx(FONT)),
            viewport: Some(Viewport::new(width, height, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );

    // No net provider is installed, so there are no asynchronous sub-resource
    // fetches to await; one resolve performs style + layout for this tree.
    document.as_mut().resolve(0.0);

    let root_height = document
        .as_ref()
        .root_element()
        .final_layout()
        .size
        .height;
    let render_height = root_height.max(height as f32).min(4000.0) as u32;

    let buffer = render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| {
            // Blitz paints onto the caller's scene; make the page background
            // opaque white first so dropping alpha is lossless.
            scene.fill(
                Fill::NonZero,
                Default::default(),
                Color::WHITE,
                Default::default(),
                &Rect::new(0.0, 0.0, width as f64, render_height as f64),
                AntiAliasing::Enabled,
            );
            paint_scene(
                scene,
                document.as_mut(),
                1.0,
                width,
                render_height,
                0,
                0,
            );
        },
        width,
        render_height,
    );

    let mut body = Vec::with_capacity(width as usize * render_height as usize * 3);
    body.extend_from_slice(format!("P6\n{width} {render_height}\n255\n").as_bytes());
    for px in buffer.chunks_exact(4) {
        body.extend_from_slice(&px[..3]);
    }

    let mut f = std::fs::File::create(out_path)
        .map_err(|e| format!("create {out_path}: {e}"))?;
    f.write_all(&body)
        .map_err(|e| format!("write {out_path}: {e}"))?;
    f.flush().map_err(|e| format!("flush {out_path}: {e}"))?;

    println!("BLITZ-STAGE painted {width}x{render_height} bytes={}", buffer.len());
    Ok((width, render_height))
}

/// C ABI entry point for the FerrumOS Linux-ABI launcher.
///
/// Returns 0 on success, -1 on an I/O/render error, -2 on a bad argument and
/// -3 if Rust panicked (caught so it cannot unwind across the C boundary).
///
/// # Safety
/// `html_path` and `out_path` must be valid NUL-terminated C strings.
#[no_mangle]
pub unsafe extern "C" fn blitz_render_file(
    html_path: *const c_char,
    out_path: *const c_char,
    width: u32,
    height: u32,
) -> i32 {
    if html_path.is_null() || out_path.is_null() {
        return -2;
    }
    let html_path = match std::ffi::CStr::from_ptr(html_path).to_str() {
        Ok(s) => s,
        Err(_) => return -2,
    };
    let out_path = match std::ffi::CStr::from_ptr(out_path).to_str() {
        Ok(s) => s,
        Err(_) => return -2,
    };

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        render_html_file(html_path, out_path, width, height)
    }));
    match result {
        Ok(Ok((w, h))) => {
            println!("BLITZ-RENDER-OK {w}x{h} {out_path}");
            0
        }
        Ok(Err(e)) => {
            eprintln!("BLITZ-RENDER-ERR {e}");
            -1
        }
        Err(_) => {
            eprintln!("BLITZ-RENDER-PANIC");
            -3
        }
    }
}
