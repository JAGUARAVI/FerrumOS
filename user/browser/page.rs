// Built-in pages and the text/plain wrapper.
//
// All output is written into the caller's page buffer; every writer is
// bounded and returns the number of bytes produced.

use crate::util::Buf;

struct W<'a> {
    d: &'a mut [u8],
    n: usize,
}

impl<'a> W<'a> {
    fn new(d: &'a mut [u8]) -> Self {
        W { d, n: 0 }
    }
    fn push(&mut self, b: u8) {
        if self.n < self.d.len() {
            self.d[self.n] = b;
            self.n += 1;
        }
    }
    fn bytes(&mut self, s: &[u8]) {
        for &b in s {
            self.push(b);
        }
    }
    fn esc(&mut self, s: &[u8]) {
        for &b in s {
            match b {
                b'&' => self.bytes(b"&amp;"),
                b'<' => self.bytes(b"&lt;"),
                b'>' => self.bytes(b"&gt;"),
                b'"' => self.bytes(b"&quot;"),
                _ => self.push(b),
            }
        }
    }
    fn num(&mut self, v: usize) {
        let mut b = Buf::<24>::new();
        b.u64(v as u64);
        self.bytes(b.as_bytes());
    }
    fn len(&self) -> usize {
        self.n
    }
}

const PAGE_CSS: &[u8] = br#"
body { background-color:#0d1117; color:#dbe4f0; margin:0; padding:0; }
.hero { background-color:#141c2a; border:1px solid #2b3a52; border-radius:12px; padding:22px; margin:16px 0 14px 0; }
.kicker { color:#e8a33d; font-weight:bold; margin:0 0 4px 0; }
h1 { color:#f6f8fc; margin:4px 0 8px 0; }
.lead { color:#aab7ca; margin:0 0 14px 0; }
h2 { color:#f2c879; margin:16px 0 7px 0; }
h3 { color:#8ec7ff; margin:0 0 6px 0; }
.card { background-color:#131a26; border:1px solid #2a3648; border-radius:10px; padding:13px; margin:0; }
.muted { color:#8b98ad; }
.small { color:#75839a; font-size:12px; }
a { color:#5aa9e6; }
.btn { background-color:#22304a; border:1px solid #3d567a; border-radius:6px; padding:6px 10px; color:#d6ebff; font-weight:bold; }
pre { background-color:#0b111a; border:1px solid #2a3648; border-radius:8px; padding:12px; color:#b9e3c4; }
code { background-color:#1a2432; color:#e5c07b; }
blockquote { border-left:3px solid #e8a33d; color:#a9b6c9; padding-left:12px; margin:10px 0; }
table { width:100%; border:0; margin:4px 0 10px 0; }
td { border:0; padding:6px; }
ul { margin:6px 0 8px 0; }
li { margin:3px 0; }
hr { margin:14px 0; }
.shot { background-color:#0a0f17; border:1px solid #2a3648; border-radius:8px; width:100%; padding:0; }
.pill { background-color:#1b2534; border:1px solid #31405a; border-radius:10px; padding:2px 7px; color:#9fc7f5; font-size:12px; }
"#;

pub const ABOUT_HTML: &[u8] = br#"<!doctype html>
<html>
<head>
<title>FerrumOS Browser</title>
<style>
body { background-color:#0d1117; color:#dbe4f0; margin:0; padding:0; }
.hero { background-color:#141c2a; border:1px solid #2b3a52; border-radius:12px; padding:22px; margin:16px 0 14px 0; }
.kicker { color:#e8a33d; font-weight:bold; margin:0 0 4px 0; }
h1 { color:#f6f8fc; margin:4px 0 8px 0; }
.lead { color:#aab7ca; margin:0 0 14px 0; }
h2 { color:#f2c879; margin:16px 0 7px 0; }
h3 { color:#8ec7ff; margin:0 0 6px 0; }
.card { background-color:#131a26; border:1px solid #2a3648; border-radius:10px; padding:13px; margin:0; }
.muted { color:#8b98ad; }
.small { color:#75839a; font-size:12px; }
a { color:#5aa9e6; }
.btn { background-color:#22304a; border:1px solid #3d567a; border-radius:6px; padding:6px 10px; color:#d6ebff; font-weight:bold; }
pre { background-color:#0b111a; border:1px solid #2a3648; border-radius:8px; padding:12px; color:#b9e3c4; }
code { background-color:#1a2432; color:#e5c07b; }
blockquote { border-left:3px solid #e8a33d; color:#a9b6c9; padding-left:12px; margin:10px 0; }
table { width:100%; border:0; margin:4px 0 10px 0; }
td { border:0; padding:6px; }
ul { margin:6px 0 8px 0; }
li { margin:3px 0; }
hr { margin:14px 0; }
.shot { background-color:#0a0f17; border:1px solid #2a3648; border-radius:8px; width:100%; padding:0; }
.pill { background-color:#1b2534; border:1px solid #31405a; border-radius:10px; padding:2px 7px; color:#9fc7f5; font-size:12px; }
</style>
</head>
<body>
<div class="hero">
<p class="kicker">FERRUMOS &middot; RING 3 &middot; 32BPP</p>
<h1>Ferrum Browser</h1>
<p class="lead">A complete software-rendered web page viewer written from scratch in <strong>no_std Rust</strong>. It owns the framebuffer or a native Wayland toplevel, parses HTML, applies a small CSS cascade, wraps words, lays out tables and lists, runs page scripts in the vendored <strong>Boa 0.21.1</strong> engine, and follows links &mdash; all without libc, a Linux ABI or an external browser engine.</p>
<p><a class="btn" href="about:ferrum">Home</a> <a class="btn" href="file:///etc/motd">motd</a> <a class="btn" href="https://example.com/">TLS</a></p>
</div>

<h2>Rendered by this page</h2>
<table><tr>
<td class="card"><h3>HTML</h3><p>Headings, paragraphs, links, bold and <em>italic</em> text, lists, block quotes, code, tables and image placeholders. Comments and malformed tags are tolerated.</p></td>
<td class="card"><h3>CSS</h3><p>Inline styles and <code>&lt;style&gt;</code> rules select by tag, <code>.class</code> and <code>#id</code>. Colours, 1x/2x type, borders, rounding, alignment, spacing and display are honoured.</p></td>
</tr></table>

<h2>JavaScript, honestly</h2>
<p class="muted">Page scripts run in the vendored no_std <strong>Boa 0.21.1</strong> engine: classes, closures, prototypes, timers and events, plus <code>document.write()</code>, <code>document.title</code>, DOM mutation and computed-style queries. External <code>&lt;script src&gt;</code> is fetched synchronously; there is no asynchronous event loop or worker model. Boa is not SpiderMonkey or V8.</p>

<h2>What you can try</h2>
<ul>
<li>Click <a href="file:///etc/motd">/etc/motd</a> to render a real VFS file with the <strong>file://</strong> scheme.</li>
<li>Press <code>Ctrl+L</code>, type an address and press Enter.</li>
<li>Use the toolbar for <strong>Back</strong>, <strong>Forward</strong> and <strong>Reload</strong>; the scroll bar and PageUp/PageDown scroll long pages.</li>
<li>Open <a href="https://example.com/">https://example.com/</a> to see the honest TLS-unsupported page, or <a href="about:blank">about:blank</a>.</li>
</ul>

<h2>Network path</h2>
<pre>GET / HTTP/1.1
Host: example
Connection: close

  socket -&gt; resolve -&gt; connect -&gt; send
  recv   -&gt; status  -&gt; headers -&gt; body
  Content-Length / chunked / 5 redirects</pre>
<p class="muted">The client caps a response at 1 MiB and always closes its socket. A missing NIC, refused connection or silent peer becomes a readable error page instead of a hung window.</p>

<blockquote>Everything drawn here is a clipped rectangle or an 8x16 glyph from the kernel's console font. No GPU, no compositor, no text shaping library.</blockquote>

<img class="shot" alt="FerrumOS architecture: kernel, VFS, sockets, browser" width="900" height="130">

<h2>At a glance</h2>
<table>
<tr><th>Subsystem</th><th>Implementation</th><th>Status</th></tr>
<tr><td>Framebuffer</td><td>SYS_FB_INFO + FB_MAP + mmap backbuffer</td><td><strong>live</strong></td></tr>
<tr><td>Input</td><td>PS/2 mouse, keyboard, serial mirror</td><td><strong>live</strong></td></tr>
<tr><td>HTML/CSS</td><td>bounded arena parser + cascade</td><td><strong>live</strong></td></tr>
<tr><td>HTTP</td><td>e1000 + TCP sockets</td><td><strong>live</strong></td></tr>
<tr><td>JavaScript</td><td>in-tree ES5-subset interpreter (fixed arenas)</td><td><strong>live</strong></td></tr>
<tr><td>TLS</td><td>deliberately unsupported</td><td class="muted">clear error</td></tr>
</table>

<p class="small">Ferrum Browser &copy; 2026 FerrumOS. Built as a ring-3 ELF in build/user/browser.elf. Press Ctrl+Q to return to the shell.</p>
</body>
</html>
"#;

pub fn put_about(dst: &mut [u8]) -> usize {
    let n = ABOUT_HTML.len().min(dst.len());
    dst[..n].copy_from_slice(&ABOUT_HTML[..n]);
    n
}

pub fn put_error(
    dst: &mut [u8],
    title: &[u8],
    heading: &[u8],
    detail: &[u8],
    hint: &[u8],
    url: &[u8],
) -> usize {
    put_app_error(dst, b"FERRUM BROWSER", title, heading, detail, hint, url)
}

/// The same bounded error document with an application-supplied kicker.  The
/// native browser and the embeddable webview share the engine's error page
/// rather than each inventing a second HTML writer.
pub fn put_app_error(
    dst: &mut [u8],
    brand: &[u8],
    title: &[u8],
    heading: &[u8],
    detail: &[u8],
    hint: &[u8],
    url: &[u8],
) -> usize {
    let mut w = W::new(dst);
    w.bytes(b"<!doctype html><html><head><title>");
    w.esc(title);
    w.bytes(b"</title><style>");
    w.bytes(PAGE_CSS);
    w.bytes(b"</style></head><body><div class=\"hero\"><p class=\"kicker\">");
    w.esc(brand);
    w.bytes(b"</p><h1>");
    w.esc(heading);
    w.bytes(b"</h1><p class=\"lead\">");
    w.esc(detail);
    w.bytes(b"</p><p class=\"muted\">");
    w.esc(url);
    w.bytes(b"</p></div><p>");
    w.esc(hint);
    w.bytes(b"</p><p class=\"small\">This page was rendered locally by the in-tree HTML/CSS engine. Use a link or the application's back control to continue.</p></body></html>");
    w.len()
}

/// Wrap a plain-text payload already sitting at dst[0..n] in a dark <pre>.
pub fn wrap_plain(dst: &mut [u8], n: usize, title: &[u8], width_hint: usize) -> usize {
    let mut prefix = Buf::<4096>::new();
    prefix.push_str("<!doctype html><html><head><title>");
    for &b in title {
        match b {
            b'&' => prefix.push_str("&amp;"),
            b'<' => prefix.push_str("&lt;"),
            b'>' => prefix.push_str("&gt;"),
            b'"' => prefix.push_str("&quot;"),
            _ => prefix.push(b),
        }
    }
    prefix.push_str("</title><style>");
    prefix.push_bytes(PAGE_CSS);
    prefix.push_str("</style></head><body><div class=\"hero\"><p class=\"kicker\">PLAIN TEXT</p><h1>");
    for &b in title {
        match b {
            b'&' => prefix.push_str("&amp;"),
            b'<' => prefix.push_str("&lt;"),
            b'>' => prefix.push_str("&gt;"),
            b'"' => prefix.push_str("&quot;"),
            _ => prefix.push(b),
        }
    }
    prefix.push_str("</h1><p class=\"small\">");
    let mut wb = Buf::<24>::new();
    wb.u64((width_hint as u64).min(999999));
    prefix.push_bytes(wb.as_bytes());
    prefix.push_str(" bytes &middot; rendered as preformatted text</p></div><pre>");

    let suffix = b"</pre></body></html>";
    let plen = prefix.n;
    let room = dst.len().saturating_sub(plen + suffix.len());
    let body_n = n.min(room);
    if plen + body_n > dst.len() {
        return 0;
    }
    dst.copy_within(0..body_n, plen);
    dst[..plen].copy_from_slice(prefix.as_bytes());
    let end = plen + body_n;
    let sn = suffix.len().min(dst.len() - end);
    dst[end..end + sn].copy_from_slice(&suffix[..sn]);
    end + sn
}
