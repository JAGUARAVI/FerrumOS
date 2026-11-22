// Block / inline layout for the browser.
//
// Layout runs once per page and produces a flat list of clipped drawing
// commands plus a total page height.  Scrolling is then just an offset applied
// while rendering, so wheel/scrollbar/page-key redraws are cheap.

use crate::gfx;
use crate::html::{self, Node, NONE};
use crate::image;
use crate::style::{Style, DISPLAY_INLINE_BLOCK};
use crate::util::parse_dec;

pub const C_FILL: u8 = 0;
pub const C_ROUND: u8 = 1;
pub const C_TEXT: u8 = 2;
pub const C_OUTLINE: u8 = 3;
pub const C_ROUND_OUTLINE: u8 = 4;
pub const C_IMG: u8 = 5;

pub const F_BOLD: u8 = 1;
pub const F_ITALIC: u8 = 2;
pub const F_UNDERLINE: u8 = 4;

#[derive(Clone, Copy)]
pub struct Cmd {
    pub kind: u8,
    pub flags: u8,
    pub scale: u8,
    pub radius: u8,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub color: u32,
    pub off: u32,
    pub len: u32,
    pub link: u16,
    pub _pad: u16,
}

impl Cmd {
    const fn empty() -> Self {
        Cmd {
            kind: C_FILL,
            flags: 0,
            scale: 1,
            radius: 0,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            color: 0,
            off: 0,
            len: 0,
            link: 0,
            _pad: 0,
        }
    }
}

const MAX_CMDS: usize = 9000;
static mut CMDS: [Cmd; MAX_CMDS] = [Cmd::empty(); MAX_CMDS];
static mut CMD_N: usize = 0;

pub fn cmds() -> &'static [Cmd] {
    unsafe { &CMDS[..CMD_N] }
}

pub fn cmd_count() -> usize {
    unsafe { CMD_N }
}

/// Resolve each C_IMG command's node binding to the image cache id.  Commands
/// store the node index in `link` (text commands use that field for anchors);
/// the decoded cache id goes into `_pad` so drawing does not walk the DOM.
pub fn bind_images() {
    unsafe {
        let mut i = 0usize;
        while i < CMD_N {
            let c = &mut CMDS[i];
            if c.kind == C_IMG {
                c._pad = image::node_image(c.link);
            }
            i += 1;
        }
    }
}

pub fn image_count() -> usize {
    unsafe {
        let mut n = 0usize;
        let mut i = 0usize;
        while i < CMD_N {
            if CMDS[i].kind == C_IMG {
                n += 1;
            }
            i += 1;
        }
        n
    }
}

struct B<'a> {
    nodes: &'a [Node],
    text: &'a [u8],
    html: &'a [u8],
    n: usize,
    page_w: i32,
}

impl<'a> B<'a> {
    fn push(&mut self, c: Cmd) -> usize {
        if self.n < MAX_CMDS {
            unsafe {
                CMDS[self.n] = c;
            }
            self.n += 1;
            self.n - 1
        } else {
            MAX_CMDS
        }
    }

    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32, radius: i16, link: u16) {
        if w <= 0 || h <= 0 {
            return;
        }
        let kind = if radius > 0 { C_ROUND } else { C_FILL };
        self.push(Cmd {
            kind,
            flags: 0,
            scale: 1,
            radius: radius.clamp(0, 60) as u8,
            x,
            y,
            w,
            h,
            color,
            off: 0,
            len: 0,
            link,
            _pad: 0,
        });
    }

    fn outline(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32, radius: i16, t: i32) -> usize {
        let kind = if radius > 0 {
            C_ROUND_OUTLINE
        } else {
            C_OUTLINE
        };
        self.push(Cmd {
            kind,
            flags: t.clamp(1, 8) as u8,
            scale: 1,
            radius: radius.clamp(0, 60) as u8,
            x,
            y,
            w,
            h,
            color,
            off: 0,
            len: 0,
            link: 0,
            _pad: 0,
        })
    }

    fn text_cmd(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        off: u32,
        len: u32,
        st: &Style,
        link: u16,
    ) {
        if len == 0 {
            return;
        }
        let mut flags = 0u8;
        if st.is_bold() {
            flags |= F_BOLD;
        }
        if st.is_italic() {
            flags |= F_ITALIC;
        }
        if !st.bg_set && (st.is_underline() || link != 0) {
            flags |= F_UNDERLINE;
        }
        self.push(Cmd {
            kind: C_TEXT,
            flags,
            scale: st.scale.max(1),
            radius: 0,
            x,
            y,
            w,
            h: 16 * st.scale.max(1) as i32,
            color: st.color,
            off,
            len,
            link,
            _pad: 0,
        });
    }
}

#[inline]
fn adv(st: &Style) -> i32 {
    8 * st.scale.max(1) as i32
}

#[inline]
fn text_w(st: &Style, len: usize) -> i32 {
    len as i32 * adv(st) + if st.is_bold() { 1 } else { 0 }
}

#[inline]
fn line_gap(st: &Style) -> i32 {
    if st.line_h > 0 {
        st.line_h as i32
    } else {
        16 * st.scale.max(1) as i32 + 5
    }
}

fn is_block_child(n: &Node) -> bool {
    if n.kind == html::KIND_TEXT {
        return false;
    }
    !n.style.is_inline() && !n.style.is_none()
}

struct InlineCtx<'a, 'b> {
    b: &'a mut B<'b>,
    start_x: i32,
    max_x: i32,
    y: i32,
    cur_x: i32,
    line_h: i32,
    line_started: bool,
    pending_space: bool,
    align: u8,
    line_cmd_start: usize,
}

impl<'a, 'b> InlineCtx<'a, 'b> {
    fn finish_line(&mut self) {
        if !self.line_started {
            return;
        }
        let used = self.cur_x - self.start_x;
        if self.align == 2 || self.align == 3 {
            let avail = self.max_x - self.start_x;
            let mut delta = avail - used;
            if delta < 0 {
                delta = 0;
            }
            if self.align == 2 {
                delta /= 2;
            }
            if delta > 0 {
                unsafe {
                    let mut i = self.line_cmd_start;
                    while i < self.b.n && i < MAX_CMDS {
                        CMDS[i].x += delta;
                        i += 1;
                    }
                }
            }
        }
        let h = if self.line_h > 0 {
            self.line_h
        } else {
            21
        };
        self.y += h;
        self.cur_x = self.start_x;
        self.line_h = 0;
        self.line_started = false;
        self.pending_space = false;
        self.line_cmd_start = self.b.n;
    }

    fn ensure_line(&mut self) {
        if !self.line_started {
            self.line_started = true;
            self.line_cmd_start = self.b.n;
            self.cur_x = self.start_x;
        }
    }

    fn newline(&mut self) {
        self.finish_line();
    }

    fn note_height(&mut self, h: i32) {
        if h > self.line_h {
            self.line_h = h;
        }
    }

    fn add_word(&mut self, word: &[u8], st: &Style, link: u16) {
        if word.is_empty() {
            return;
        }
        let a = adv(st);
        let pad_l = st.pl as i32;
        let pad_r = st.pr as i32;
        let chip = st.bg_set || st.border > 0;
        let word_w = word.len() as i32 * a + if st.is_bold() { 1 } else { 0 };
        let box_w = word_w + if chip { pad_l + pad_r } else { 0 };
        let space = a;

        if self.line_started && self.cur_x + space + box_w > self.max_x {
            self.finish_line();
        }
        self.ensure_line();
        if self.pending_space && self.cur_x > self.start_x {
            self.cur_x += space;
        }
        self.pending_space = false;

        // Chips get a background/outline behind the text.
        if chip {
            let h = 16 * st.scale.max(1) as i32 + 6;
            let bx = self.cur_x - pad_l;
            let by = self.y;
            if st.bg_set {
                self.b.fill(bx, by, box_w, h, st.bg, st.radius, link);
                self.note_height(h + 2);
            }
            if st.border > 0 {
                let bc = if st.border_color_set {
                    st.border_color
                } else {
                    st.color
                };
                self.b
                    .outline(bx, by, box_w, h, bc, st.radius, st.border as i32);
            }
        }

        let word_off = word.as_ptr() as usize - self.b.text.as_ptr() as usize;
        let mut consumed = 0usize;
        while consumed < word.len() {
            let room = self.max_x - self.cur_x;
            if room < a {
                self.finish_line();
                self.ensure_line();
            }
            let avail = self.max_x - self.cur_x;
            let maxc = (avail / a).max(1) as usize;
            let take = (word.len() - consumed).min(maxc);
            let w = text_w(st, take);
            let ty = self.y + if chip { 3 } else { 0 };
            self.b.text_cmd(
                self.cur_x,
                ty,
                w,
                (word_off + consumed) as u32,
                take as u32,
                st,
                link,
            );
            self.note_height(16 * st.scale.max(1) as i32 + 5);
            self.cur_x += w;
            consumed += take;
            if consumed < word.len() {
                self.finish_line();
                self.ensure_line();
            }
        }
        if chip {
            self.cur_x += pad_r;
        }
    }

    fn add_text(&mut self, text: &[u8], st: &Style, link: u16) {
        let mut i = 0usize;
        while i < text.len() {
            let b = text[i];
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pending_space = true;
                i += 1;
                continue;
            }
            let start = i;
            while i < text.len() && !matches!(text[i], b' ' | b'\t' | b'\r' | b'\n') {
                i += 1;
            }
            self.add_word(&text[start..i], st, link);
        }
    }
}

fn inline_node(ctx: &mut InlineCtx<'_, '_>, idx: u16, inherited_link: u16, deco: Option<Style>) {
    if idx == NONE {
        return;
    }
    let node = &ctx.b.nodes[idx as usize];
    if node.style.is_none() {
        return;
    }
    if node.kind == html::KIND_TEXT {
        let off = node.text_off as usize;
        let len = node.text_len as usize;
        if off < ctx.b.text.len() {
            let end = (off + len).min(ctx.b.text.len());
            let slice = &ctx.b.text[off..end];
            let mut st = node.style;
            if let Some(d) = deco {
                st.bg = d.bg;
                st.bg_set = d.bg_set;
                st.border = d.border;
                st.border_color = d.border_color;
                st.border_color_set = d.border_color_set;
                st.radius = d.radius;
                st.pl = d.pl;
                st.pr = d.pr;
            }
            ctx.add_text(slice, &st, inherited_link);
        }
        return;
    }
    match node.tag {
        html::T_BR => {
            ctx.newline();
            return;
        }
        html::T_IMG => {
            inline_image(ctx, idx);
            return;
        }
        _ => {}
    }
    let link = if node.tag == html::T_A && node.href_len > 0 {
        idx
    } else {
        inherited_link
    };
    let next_deco = if node.style.bg_set || node.style.border > 0 {
        Some(node.style)
    } else {
        deco
    };
    let mut cur = node.first;
    while cur != NONE {
        let next = ctx.b.nodes[cur as usize].next;
        inline_node(ctx, cur, link, next_deco);
        cur = next;
    }
}

fn image_spec_w(st: &Style, node: &Node, avail: i32) -> Option<i32> {
    if st.w_px > 0 {
        Some(st.w_px as i32)
    } else if st.w_pct > 0 {
        Some((avail * st.w_pct as i32 / 100).max(1))
    } else if node.aw > 0 {
        Some(node.aw as i32)
    } else if node.aw_pct > 0 {
        Some((avail * node.aw_pct as i32 / 100).max(1))
    } else {
        None
    }
}

fn image_spec_h(st: &Style, node: &Node, avail: i32) -> Option<i32> {
    if st.h_px > 0 {
        Some(st.h_px as i32)
    } else if st.h_pct > 0 {
        Some((avail * st.h_pct as i32 / 100).max(1))
    } else if node.ah > 0 {
        Some(node.ah as i32)
    } else if node.ah_pct > 0 {
        Some((avail * node.ah_pct as i32 / 100).max(1))
    } else {
        None
    }
}

/// Resolve an image box.  CSS wins over the HTML width/height attributes;
/// with only one axis given the intrinsic ratio is preserved.  The width is
/// capped to the available content width (scaling the height with it) so an
/// image can never overflow the page column.
fn image_box(
    node: &Node,
    st: &Style,
    idx: u16,
    avail: i32,
    fallback_w: i32,
    fallback_h: i32,
) -> (i32, i32) {
    let (iw, ih) = image::info(image::node_image(idx)).unwrap_or((0, 0));
    let (base_w, base_h) = if iw > 0 && ih > 0 {
        (iw, ih)
    } else {
        (fallback_w.max(1), fallback_h.max(1))
    };
    let avail = avail.max(16);
    let ws = image_spec_w(st, node, avail);
    let hs = image_spec_h(st, node, avail);
    let (mut w, mut h) = match (ws, hs) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, (base_h * w + base_w / 2) / base_w),
        (None, Some(h)) => ((base_w * h + base_h / 2) / base_h, h),
        (None, None) => (base_w, base_h),
    };
    w = w.max(1);
    h = h.max(1);
    if w > avail {
        h = (h * avail / w).max(1);
        w = avail;
    }
    if h > 4096 {
        h = 4096;
    }
    (w, h)
}

fn inline_image(ctx: &mut InlineCtx<'_, '_>, idx: u16) {
    let node = &ctx.b.nodes[idx as usize];
    let st = node.style;
    let avail = (ctx.max_x - ctx.start_x).max(16);
    let (w, h) = image_box(node, &st, idx, avail, 132, 56);
    if ctx.line_started && ctx.cur_x + w > ctx.max_x {
        ctx.finish_line();
    }
    ctx.ensure_line();
    if ctx.pending_space && ctx.cur_x > ctx.start_x {
        ctx.cur_x += adv(&st);
    }
    ctx.pending_space = false;
    ctx.b.push(Cmd {
        kind: C_IMG,
        flags: 1, // inline image (diagnostics; block image uses flags=0)
        scale: 1,
        radius: st.radius.clamp(0, 60) as u8,
        x: ctx.cur_x,
        y: ctx.y,
        w,
        h,
        color: st.bg,
        off: node.alt_off,
        len: node.alt_len as u32,
        link: idx,
        _pad: 0,
    });
    ctx.note_height(h + 4);
    ctx.cur_x += w + 6;
}

fn inline_run(
    b: &mut B<'_>,
    start: u16,
    stop: u16,
    x: i32,
    y: i32,
    w: i32,
    align: u8,
) -> i32 {
    let mut ctx = InlineCtx {
        b,
        start_x: x,
        max_x: x + w,
        y,
        cur_x: x,
        line_h: 0,
        line_started: false,
        pending_space: false,
        align,
        line_cmd_start: 0,
    };
    ctx.line_cmd_start = ctx.b.n;
    let mut cur = start;
    while cur != NONE && cur != stop {
        let next = ctx.b.nodes[cur as usize].next;
        inline_node(&mut ctx, cur, 0, None);
        cur = next;
    }
    ctx.finish_line();
    ctx.y
}

fn content_children(b: &mut B<'_>, idx: u16, x: i32, y: i32, w: i32) -> i32 {
    let parent = &b.nodes[idx as usize];
    let align = parent.style.align;
    let mut cy = y;
    let mut run_start = NONE;
    let mut cur = parent.first;
    let mut li_num = 0i32;
    while cur != NONE {
        let n = b.nodes[cur as usize];
        let next = n.next;
        if n.style.is_none() {
            cur = next;
            continue;
        }
        if is_block_child(&n) {
            if run_start != NONE {
                let end = cur;
                cy = inline_run(b, run_start, end, x, cy, w, align);
                run_start = NONE;
            }
            let mut marker = 0i32;
            if n.tag == html::T_LI {
                li_num += 1;
                if parent.tag == html::T_OL {
                    marker = li_num;
                } else if parent.tag == html::T_UL {
                    marker = -1;
                }
            } else if n.tag != html::T_LI {
                li_num = 0;
            }
            cy += block(b, cur, x, cy, w, marker);
        } else if run_start == NONE {
            run_start = cur;
        }
        cur = next;
    }
    if run_start != NONE {
        cy = inline_run(b, run_start, NONE, x, cy, w, align);
    }
    cy
}

fn outer_width(st: &Style, avail: i32) -> i32 {
    let mut w = avail - st.ml as i32 - st.mr as i32;
    if w < 8 {
        w = 8;
    }
    if st.w_px > 0 {
        w = w.min(st.w_px as i32);
    }
    if st.w_pct > 0 {
        w = w * st.w_pct as i32 / 100;
    }
    w.max(8)
}

fn block(b: &mut B<'_>, idx: u16, x: i32, y: i32, parent_w: i32, marker: i32) -> i32 {
    let node = b.nodes[idx as usize];
    let st = node.style;
    if st.is_none() {
        return 0;
    }
    match node.tag {
        html::T_HR => return block_hr(b, &st, x, y, parent_w),
        html::T_IMG => return block_image(b, idx, &node, &st, x, y, parent_w),
        html::T_TABLE => return table_block(b, idx, x, y, parent_w),
        html::T_PRE => return pre_block(b, idx, &st, x, y, parent_w),
        _ => {}
    }

    let mt = st.mt as i32;
    let ml = st.ml as i32;
    let outer_w = outer_width(&st, parent_w);
    let bx = x + ml;
    let by = y + mt;
    let bw = st.border as i32;
    let blw = st.border_left as i32;
    let pt = st.pt as i32;
    let pb = st.pb as i32;
    let pl = st.pl as i32;
    let pr = st.pr as i32;
    let inner_x = bx + bw + blw + pl;
    let inner_w = (outer_w - 2 * bw - blw - pl - pr).max(8);
    let content_y = by + bw + pt;

    let is_root = node.tag == html::T_BODY || node.tag == html::T_HTML;
    let bg_idx = if st.bg_set && !is_root {
        let kind = if st.radius > 0 { C_ROUND } else { C_FILL };
        b.push(Cmd {
            kind,
            flags: 0,
            scale: 1,
            radius: st.radius.clamp(0, 60) as u8,
            x: bx,
            y: by,
            w: outer_w,
            h: 1,
            color: st.bg,
            off: 0,
            len: 0,
            link: 0,
            _pad: 0,
        })
    } else {
        usize::MAX
    };

    let mut cy = content_y;
    if marker != 0 {
        if marker < 0 {
            b.fill(inner_x - 15, cy + 6, 5, 5, crate::css::AMBER, 1, 0);
        } else {
            // Ordered-list marker: a small amber bar.  (The 8x16 font has no
            // convenient right-aligned numeral primitive here and markers are
            // decorative; the rendered list text remains fully readable.)
            b.fill(inner_x - 18, cy + 5, 8, 3, crate::css::AMBER, 1, 0);
        }
    }

    cy = content_children(b, idx, inner_x, cy, inner_w);
    let content_h = (cy - content_y).max(0);
    let mut total_h = bw + pt + content_h + pb + bw;
    if st.h_px > 0 && total_h < st.h_px as i32 {
        total_h = st.h_px as i32;
    }
    if st.h_pct > 0 && total_h < (parent_w * st.h_pct as i32 / 100) {
        total_h = parent_w * st.h_pct as i32 / 100;
    }

    if bg_idx != MAX_CMDS && bg_idx < MAX_CMDS {
        unsafe {
            CMDS[bg_idx].h = total_h;
            CMDS[bg_idx].w = outer_w;
        }
    }
    if bw > 0 {
        let bc = if st.border_color_set {
            st.border_color
        } else {
            0x333b4c
        };
        b.outline(bx, by, outer_w, total_h, bc, st.radius, bw);
    }
    if blw > 0 {
        let bc = if st.border_color_set {
            st.border_color
        } else {
            crate::css::AMBER
        };
        b.fill(bx, by, blw, total_h, bc, 0, 0);
    }
    (by + total_h + st.mb as i32) - y
}

fn block_hr(b: &mut B<'_>, st: &Style, x: i32, y: i32, parent_w: i32) -> i32 {
    let mt = st.mt as i32;
    let h = if st.h_px > 0 { st.h_px as i32 } else { 1 };
    let w = (parent_w - st.ml as i32 - st.mr as i32).max(1);
    let color = if st.bg_set {
        st.bg
    } else if st.border_color_set {
        st.border_color
    } else {
        crate::css::LINE
    };
    b.fill(x + st.ml as i32, y + mt, w, h, color, 0, 0);
    mt + h + st.mb as i32
}

fn block_image(
    b: &mut B<'_>,
    idx: u16,
    node: &Node,
    st: &Style,
    x: i32,
    y: i32,
    parent_w: i32,
) -> i32 {
    let mt = st.mt as i32;
    let avail = (parent_w - st.ml as i32 - st.mr as i32).max(32);
    let (w, h) = image_box(node, st, idx, avail, 320, 120);
    let bx = x + st.ml as i32;
    let by = y + mt;
    b.push(Cmd {
        kind: C_IMG,
        flags: 0,
        scale: 1,
        radius: if st.radius > 0 {
            st.radius.clamp(0, 60) as u8
        } else {
            8
        },
        x: bx,
        y: by,
        w,
        h,
        color: st.bg,
        off: node.alt_off,
        len: node.alt_len as u32,
        link: idx,
        _pad: 0,
    });
    (by + h + st.mb as i32) - y
}

fn count_cells(b: &B<'_>, tr: u16) -> i32 {
    let mut n = 0i32;
    let mut cur = b.nodes[tr as usize].first;
    while cur != NONE {
        let node = &b.nodes[cur as usize];
        if node.kind == html::KIND_ELEM && (node.tag == html::T_TD || node.tag == html::T_TH) {
            n += 1;
        }
        cur = node.next;
    }
    n.max(1).min(8)
}

fn table_block(b: &mut B<'_>, idx: u16, x: i32, y: i32, parent_w: i32) -> i32 {
    let node = b.nodes[idx as usize];
    let st = node.style;
    let mt = st.mt as i32;
    let outer_w = outer_width(&st, parent_w);
    let bx = x + st.ml as i32;
    let by = y + mt;
    let bw = st.border as i32;
    let pt = st.pt as i32;
    let pb = st.pb as i32;
    let pl = st.pl as i32;
    let pr = st.pr as i32;
    let inner_x = bx + bw + pl;
    let inner_w = (outer_w - 2 * bw - pl - pr).max(16);
    let content_y = by + bw + pt;
    let bg_idx = if st.bg_set {
        let kind = if st.radius > 0 { C_ROUND } else { C_FILL };
        b.push(Cmd {
            kind,
            flags: 0,
            scale: 1,
            radius: st.radius.clamp(0, 60) as u8,
            x: bx,
            y: by,
            w: outer_w,
            h: 1,
            color: st.bg,
            off: 0,
            len: 0,
            link: 0,
            _pad: 0,
        })
    } else {
        usize::MAX
    };

    let mut cy = content_y;
    let mut group = node.first;
    while group != NONE {
        let g = b.nodes[group as usize];
        let gnext = g.next;
        if g.tag == html::T_TR {
            cy += table_row(b, group, inner_x, cy, inner_w);
        } else if g.tag == html::T_THEAD || g.tag == html::T_TBODY {
            let mut tr = g.first;
            while tr != NONE {
                let trn = b.nodes[tr as usize];
                let next = trn.next;
                if trn.tag == html::T_TR {
                    cy += table_row(b, tr, inner_x, cy, inner_w);
                }
                tr = next;
            }
        }
        group = gnext;
    }
    let total_h = bw + pt + (cy - content_y).max(1) + pb + bw;
    if bg_idx != MAX_CMDS && bg_idx < MAX_CMDS {
        unsafe {
            CMDS[bg_idx].h = total_h;
        }
    }
    if bw > 0 {
        let bc = if st.border_color_set {
            st.border_color
        } else {
            crate::css::LINE
        };
        b.outline(bx, by, outer_w, total_h, bc, st.radius, bw);
    }
    (by + total_h + st.mb as i32) - y
}

fn table_row(b: &mut B<'_>, tr: u16, x: i32, y: i32, w: i32) -> i32 {
    let cols = count_cells(b, tr);
    let cw = (w / cols).max(16);
    let mut row_h = 0i32;
    let mut col = 0i32;
    let mut cur = b.nodes[tr as usize].first;
    while cur != NONE {
        let node = b.nodes[cur as usize];
        let next = node.next;
        if node.kind == html::KIND_ELEM && (node.tag == html::T_TD || node.tag == html::T_TH) {
            let h = block(b, cur, x + col * cw, y, cw, 0);
            if h > row_h {
                row_h = h;
            }
            col += 1;
        }
        cur = next;
    }
    if row_h == 0 {
        row_h = 1;
    }
    // faint row rule
    b.fill(x, y + row_h - 1, w, 1, 0x1e2836, 0, 0);
    row_h
}

fn pre_emit(
    b: &mut B<'_>,
    idx: u16,
    x0: i32,
    tx: &mut i32,
    ty: &mut i32,
    line_h: i32,
    default_st: &Style,
) {
    let node = b.nodes[idx as usize];
    if node.style.is_none() {
        return;
    }
    if node.kind == html::KIND_TEXT {
        let off = node.text_off as usize;
        let len = node.text_len as usize;
        if off >= b.text.len() {
            return;
        }
        let end = (off + len).min(b.text.len());
        let slice = &b.text[off..end];
        let st = node.style;
        let mut start = 0usize;
        let mut i = 0usize;
        while i <= slice.len() {
            if i == slice.len() || slice[i] == b'\n' {
                if i > start {
                    let seg = &slice[start..i];
                    let seg_off = seg.as_ptr() as usize - b.text.as_ptr() as usize;
                    b.text_cmd(*tx, *ty, text_w(&st, seg.len()), seg_off as u32, seg.len() as u32, &st, 0);
                    *tx += text_w(&st, seg.len());
                }
                if i < slice.len() {
                    *ty += line_h;
                    *tx = x0;
                }
                start = i + 1;
            }
            i += 1;
        }
        return;
    }
    if node.tag == html::T_BR {
        *ty += line_h;
        *tx = x0;
        return;
    }
    let _ = default_st;
    let mut cur = node.first;
    while cur != NONE {
        let next = b.nodes[cur as usize].next;
        pre_emit(b, cur, x0, tx, ty, line_h, default_st);
        cur = next;
    }
}

fn pre_block(b: &mut B<'_>, idx: u16, st: &Style, x: i32, y: i32, parent_w: i32) -> i32 {
    let mt = st.mt as i32;
    let outer_w = outer_width(st, parent_w);
    let bx = x + st.ml as i32;
    let by = y + mt;
    let bw = st.border as i32;
    let blw = st.border_left as i32;
    let pt = st.pt as i32;
    let pb = st.pb as i32;
    let pl = st.pl as i32;
    let pr = st.pr as i32;
    let inner_x = bx + bw + blw + pl;
    let inner_w = (outer_w - 2 * bw - blw - pl - pr).max(16);
    let content_y = by + bw + pt;
    let bg_idx = if st.bg_set {
        let kind = if st.radius > 0 { C_ROUND } else { C_FILL };
        b.push(Cmd {
            kind,
            flags: 0,
            scale: 1,
            radius: st.radius.clamp(0, 60) as u8,
            x: bx,
            y: by,
            w: outer_w,
            h: 1,
            color: st.bg,
            off: 0,
            len: 0,
            link: 0,
            _pad: 0,
        })
    } else {
        usize::MAX
    };

    let line_h = if st.line_h > 0 {
        st.line_h as i32
    } else {
        16 * st.scale.max(1) as i32 + 5
    };
    let mut tx = inner_x;
    let mut ty = content_y;
    let mut cur = b.nodes[idx as usize].first;
    while cur != NONE {
        let next = b.nodes[cur as usize].next;
        pre_emit(b, cur, inner_x, &mut tx, &mut ty, line_h, st);
        cur = next;
    }
    if tx > inner_x {
        ty += line_h;
    }
    let content_h = (ty - content_y).max(line_h);
    let total_h = bw + pt + content_h + pb + bw;
    if bg_idx != MAX_CMDS && bg_idx < MAX_CMDS {
        unsafe {
            CMDS[bg_idx].h = total_h;
        }
    }
    if bw > 0 {
        let bc = if st.border_color_set {
            st.border_color
        } else {
            crate::css::LINE
        };
        b.outline(bx, by, outer_w, total_h, bc, st.radius, bw);
    }
    let _ = inner_w;
    (by + total_h + st.mb as i32) - y
}

pub fn run(nodes: &[Node], text: &[u8], html_src: &[u8], body: u16, left: i32, width: i32) -> i32 {
    unsafe {
        CMD_N = 0;
    }
    let mut b = B {
        nodes,
        text,
        html: html_src,
        n: 0,
        page_w: width,
    };
    let st = b.nodes[body as usize].style;
    let mt = st.mt as i32;
    let ml = st.ml as i32;
    let x = left + ml;
    let y = mt;
    let w = (width - st.ml as i32 - st.mr as i32).max(32);
    let h = block(&mut b, body, x, y, w + st.ml as i32 + st.mr as i32, 0);
    unsafe {
        CMD_N = b.n;
    }
    let _ = b.page_w;
    h.max(1)
}

/// Parse an optional pixel dimension from a small attribute value.
pub fn attr_len(v: &[u8]) -> i32 {
    parse_dec(v).unwrap_or(0).clamp(0, 4000)
}

// Keep gfx linked in builds where the layout module is used alone (the app
// always uses it, but the import documents the coupling and avoids warnings).
#[allow(dead_code)]
fn _touch_gfx() -> i32 {
    gfx::width()
}

// Refer to the inline-block display constant so the import is meaningful for
// readers looking for how buttons are modelled.
#[allow(dead_code)]
const _INLINE_BLOCK: u8 = DISPLAY_INLINE_BLOCK;
