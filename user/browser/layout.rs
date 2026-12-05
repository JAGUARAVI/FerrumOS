// Block / inline / bounded-flex layout for the native browser engine.
//
// DOM-created nodes are flattened into `html::Node` records by `dom::flatten`;
// this module never allocates and never walks heap strings.  It produces a
// flat list of clipped drawing commands, each carrying both the flat node
// index (for links/images) and the originating DOM id (for event dispatch).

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
pub const F_UPPER: u8 = 8;
pub const F_LOWER: u8 = 16;
pub const F_STRIKE: u8 = 32;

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
    pub dom: u32,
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
            dom: u32::MAX,
            _pad: 0,
        }
    }
}

const MAX_CMDS: usize = 12000;
static mut CMDS: [Cmd; MAX_CMDS] = [Cmd::empty(); MAX_CMDS];
static mut CMD_N: usize = 0;

pub fn cmds() -> &'static [Cmd] {
    unsafe { &CMDS[..CMD_N] }
}

pub fn cmd_count() -> usize {
    unsafe { CMD_N }
}

/// Resolve each C_IMG command's node binding to the image cache id.  Commands
/// store the flat node index in `link` (text commands use that field for
/// anchors); the decoded cache id goes into `_pad` so drawing does not walk the
/// DOM.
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
    attrs: &'a [u8],
    n: usize,
}

impl<'a> B<'a> {
    fn push(&mut self, mut c: Cmd) -> usize {
        if self.n < MAX_CMDS {
            if c.dom == u32::MAX {
                c.dom = u32::MAX;
            }
            unsafe {
                CMDS[self.n] = c;
            }
            self.n += 1;
            self.n - 1
        } else {
            MAX_CMDS
        }
    }

    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32, radius: i16, link: u16, dom: u32) {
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
            dom,
            _pad: 0,
        });
    }

    fn outline(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        color: u32,
        radius: i16,
        t: i32,
        dom: u32,
    ) -> usize {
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
            dom,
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
        dom: u32,
    ) {
        if len == 0 || off as usize >= self.text.len() {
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
        if st.is_strike() {
            flags |= F_STRIKE;
        }
        // `text-transform` is applied to the painted glyphs, so the stored
        // DOM text (and every string API a page sees) stays unchanged.
        if st.text_case == 1 {
            flags |= F_UPPER;
        } else if st.text_case == 2 {
            flags |= F_LOWER;
        }
        self.push(Cmd {
            kind: C_TEXT,
            flags,
            scale: st.scale.clamp(1, 4),
            radius: 0,
            x,
            y,
            w,
            h: 16 * st.scale.max(1) as i32,
            color: with_alpha(st.color, st.alpha),
            off,
            len,
            link,
            dom,
            _pad: 0,
        });
    }
}

#[inline]
fn adv(st: &Style) -> i32 {
    8 * st.scale.max(1) as i32 + st.spacing_px()
}

#[inline]
fn text_w(st: &Style, len: usize) -> i32 {
    len as i32 * adv(st) + if st.is_bold() { 1 } else { 0 }
}

/// Carry a style's CSS opacity in the top byte of the 0xRRGGBB colour that
/// `gfx::pack` blends at paint time.  An opaque style keeps the plain colour.
#[inline]
fn with_alpha(color: u32, alpha: u8) -> u32 {
    if alpha >= 255 {
        color & 0x00ff_ffff
    } else {
        (color & 0x00ff_ffff) | ((alpha as u32) << 24)
    }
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
    n.style.is_block() && !n.style.is_none()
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
        let h = if self.line_h > 0 { self.line_h } else { 21 };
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

    fn add_word(&mut self, word: &[u8], st: &Style, link: u16, dom: u32) {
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

        if !st.is_nowrap() && self.line_started && self.cur_x + space + box_w > self.max_x {
            self.finish_line();
        }
        self.ensure_line();
        if self.pending_space && self.cur_x > self.start_x {
            self.cur_x += space;
        }
        self.pending_space = false;

        if chip {
            let h = 16 * st.scale.max(1) as i32 + 6;
            let bx = self.cur_x - pad_l;
            let by = self.y;
            if st.bg_set {
                self.b.fill(bx, by, box_w, h, with_alpha(st.bg, st.alpha), st.radius, link, dom);
                self.note_height(h + 2);
            }
            if st.border > 0 {
                let bc = if st.border_color_set {
                    st.border_color
                } else {
                    st.color
                };
                self.b
                    .outline(bx, by, box_w, h, bc, st.radius, st.border as i32, dom);
            }
        }

        let word_off = word.as_ptr() as usize - self.b.text.as_ptr() as usize;
        let mut consumed = 0usize;
        while consumed < word.len() {
            let room = self.max_x - self.cur_x;
            if !st.is_nowrap() && room < a {
                self.finish_line();
                self.ensure_line();
            }
            let avail = self.max_x - self.cur_x;
            let maxc = if st.is_nowrap() {
                word.len() - consumed
            } else {
                (avail / a.max(1)).max(1) as usize
            };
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
                dom,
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

    fn add_text(&mut self, text: &[u8], st: &Style, link: u16, dom: u32) {
        let mut i = 0usize;
        while i < text.len() {
            let b = text[i];
            if st.is_pre() {
                // `white-space: pre`: spaces advance the line, newlines break
                // it, and nothing is collapsed or dropped at line start.
                if b == b'\n' {
                    self.finish_line();
                    self.pending_space = false;
                    i += 1;
                    continue;
                }
                if matches!(b, b' ' | b'\t' | b'\r' | 0x0c) {
                    let n = if b == b'\t' { 4 } else { 1 };
                    self.ensure_line();
                    for _ in 0..n {
                        self.cur_x += adv(st);
                    }
                    i += 1;
                    continue;
                }
                let start = i;
                while i < text.len()
                    && !matches!(text[i], b' ' | b'\t' | b'\r' | b'\n' | 0x0c)
                {
                    i += 1;
                }
                self.add_word(&text[start..i], st, link, dom);
                continue;
            }
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c) {
                self.pending_space = true;
                i += 1;
                continue;
            }
            let start = i;
            while i < text.len() && !matches!(text[i], b' ' | b'\t' | b'\r' | b'\n' | 0x0c) {
                i += 1;
            }
            self.add_word(&text[start..i], st, link, dom);
        }
    }
}

fn inline_node(ctx: &mut InlineCtx<'_, '_>, idx: u16, inherited_link: u16, deco: Option<Style>) {
    if idx == NONE {
        return;
    }
    let node = match ctx.b.nodes.get(idx as usize) {
        Some(n) => *n,
        None => return,
    };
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
                st.pt = d.pt;
                st.pb = d.pb;
            }
            ctx.add_text(slice, &st, inherited_link, node.dom_id);
        }
        return;
    }
    match node.tag {
        html::T_BR => {
            ctx.newline();
            return;
        }
        html::T_IMG => {
            inline_image(ctx, idx, &node);
            return;
        }
        html::T_INPUT | html::T_SELECT | html::T_TEXTAREA | html::T_BUTTON => {
            inline_control(ctx, idx, &node);
            return;
        }
        _ => {}
    }
    let link = if node.tag == html::T_A && node.href_len > 0 {
        idx
    } else {
        inherited_link
    };
    let next_deco = if node.style.bg_set
        || node.style.border > 0
        || node.style.border_left > 0
        || node.style.radius > 0
    {
        Some(node.style)
    } else {
        deco
    };
    let mut cur = node.first;
    let mut guard = 0usize;
    while cur != NONE && guard < 9000 {
        let next = ctx.b.nodes.get(cur as usize).map(|n| n.next).unwrap_or(NONE);
        inline_node(ctx, cur, link, next_deco);
        cur = next;
        guard += 1;
    }
}

fn image_spec_w(st: &Style, node: &Node, avail: i32) -> Option<i32> {
    if st.w_px >= 0 {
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
    if st.h_px >= 0 {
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

fn inline_image(ctx: &mut InlineCtx<'_, '_>, idx: u16, node: &Node) {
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
        flags: 1,
        scale: 1,
        radius: st.radius.clamp(0, 60) as u8,
        x: ctx.cur_x,
        y: ctx.y,
        w,
        h,
        color: with_alpha(st.bg, st.alpha),
        off: node.alt_off,
        len: node.alt_len as u32,
        link: idx,
        dom: node.dom_id,
        _pad: 0,
    });
    ctx.note_height(h + 4);
    ctx.cur_x += w + 6;
}

fn inline_control(ctx: &mut InlineCtx<'_, '_>, _idx: u16, node: &Node) {
    let st = node.style;
    let mut w = if st.w_px >= 0 { st.w_px as i32 } else { 160 };
    let mut h = if st.h_px >= 0 {
        st.h_px as i32
    } else if node.tag == html::T_TEXTAREA {
        80
    } else {
        24
    };
    w += st.pl as i32 + st.pr as i32 + st.border as i32 * 2;
    h += st.pt as i32 + st.pb as i32 + st.border as i32 * 2;
    w = w.clamp(16, 1200);
    h = h.clamp(16, 4000);
    if ctx.line_started && ctx.cur_x + w > ctx.max_x {
        ctx.finish_line();
    }
    ctx.ensure_line();
    if ctx.pending_space && ctx.cur_x > ctx.start_x {
        ctx.cur_x += 8;
    }
    ctx.pending_space = false;
    let x = ctx.cur_x;
    let y = ctx.y;
    if st.bg_set {
        ctx.b.fill(x, y, w, h, with_alpha(st.bg, st.alpha), st.radius, 0, node.dom_id);
    }
    if st.border > 0 {
        let bc = if st.border_color_set {
            st.border_color
        } else {
            crate::css::LINE
        };
        ctx.b
            .outline(x, y, w, h, bc, st.radius, st.border as i32, node.dom_id);
    }
    if node.tag == html::T_INPUT && node.flags & html::F_CHECKED != 0 {
        ctx.b
            .fill(x + 4, y + h / 2 - 3, 6, 6, crate::css::AMBER, 1, 0, node.dom_id);
    }
    let (off, len) = if node.tag == html::T_BUTTON {
        // A button paints as one box; its visible label lives in the first
        // text child and must not be laid out as a separate inline run.
        let mut c = node.first;
        let mut found = (0u32, 0u32);
        let mut guard = 0usize;
        while c != html::NONE && guard < 64 {
            let cn = match ctx.b.nodes.get(c as usize) {
                Some(n) => *n,
                None => break,
            };
            if cn.kind == html::KIND_TEXT && cn.text_len > 0 {
                found = (cn.text_off, cn.text_len as u32);
                break;
            }
            c = cn.next;
            guard += 1;
        }
        found
    } else if node.value_len > 0 {
        (node.value_off, node.value_len as u32)
    } else if node.placeholder_len > 0 {
        (node.placeholder_off, node.placeholder_len as u32)
    } else {
        (0, 0)
    };
    if len > 0 {
        let mut tst = st;
        if node.value_len == 0 && node.tag != html::T_BUTTON {
            tst.color = crate::css::MUTED;
            tst.color_set = true;
        }
        let avail = (w - st.pl as i32 - st.pr as i32 - 4).max(8);
        let maxc = (avail / adv(&tst)).max(1) as u32;
        let use_len = len.min(maxc);
        ctx.b.text_cmd(
            x + st.border as i32 + st.pl as i32 + 2,
            y + st.border as i32 + st.pt as i32 + 2,
            text_w(&tst, use_len as usize),
            off,
            use_len,
            &tst,
            0,
            node.dom_id,
        );
    }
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
    let mut guard = 0usize;
    while cur != NONE && cur != stop && guard < 9000 {
        let next = ctx.b.nodes.get(cur as usize).map(|n| n.next).unwrap_or(NONE);
        inline_node(&mut ctx, cur, 0, None);
        cur = next;
        guard += 1;
    }
    ctx.finish_line();
    ctx.y
}

fn border_left(st: &Style) -> i32 {
    st.border as i32 + st.border_left as i32
}

fn content_width(st: &Style, parent_w: i32) -> i32 {
    let avail = (parent_w - st.ml as i32 - st.mr as i32).max(1);
    // A border-box width includes the padding and border; the content box is
    // what remains.  content-box (the default) is the width itself.
    let box_extra = if st.border_box == 1 {
        border_left(st) + st.border as i32 + st.pl as i32 + st.pr as i32
    } else {
        0
    };
    let mut cw = if st.w_px >= 0 {
        (st.w_px as i32 - box_extra).max(1)
    } else if st.w_pct > 0 {
        ((avail * st.w_pct as i32 / 100).max(1) - box_extra).max(1)
    } else {
        (avail - border_left(st) - st.border as i32 - st.pl as i32 - st.pr as i32).max(1)
    };
    if st.min_w > 0 {
        cw = cw.max(st.min_w as i32);
    }
    if st.max_w > 0 {
        cw = cw.min(st.max_w as i32);
    }
    cw.max(1)
}

fn outer_width(st: &Style, parent_w: i32) -> i32 {
    content_width(st, parent_w)
        + border_left(st)
        + st.border as i32
        + st.pl as i32
        + st.pr as i32
}

fn content_children(b: &mut B<'_>, idx: u16, x: i32, y: i32, w: i32) -> i32 {
    let parent = match b.nodes.get(idx as usize) {
        Some(n) => *n,
        None => return y,
    };
    let align = parent.style.align;
    let mut cy = y;
    let mut run_start = NONE;
    let mut cur = parent.first;
    let mut li_num = 0i32;
    let mut guard = 0usize;
    while cur != NONE && guard < 9000 {
        let n = match b.nodes.get(cur as usize) {
            Some(n) => *n,
            None => break,
        };
        let next = n.next;
        if n.style.is_none() {
            cur = next;
            guard += 1;
            continue;
        }
        if is_block_child(&n) {
            if run_start != NONE {
                cy = inline_run(b, run_start, cur, x, cy, w, align);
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
        guard += 1;
    }
    if run_start != NONE {
        cy = inline_run(b, run_start, NONE, x, cy, w, align);
    }
    cy
}

fn block(b: &mut B<'_>, idx: u16, x: i32, y: i32, parent_w: i32, marker: i32) -> i32 {
    let node = match b.nodes.get(idx as usize) {
        Some(n) => *n,
        None => return 0,
    };
    let st = node.style;
    if st.is_none() {
        return 0;
    }
    if st.is_flex() {
        return flex_block(b, idx, &node, &st, x, y, parent_w);
    }
    match node.tag {
        html::T_HR => return block_hr(b, &node, &st, x, y, parent_w),
        html::T_IMG => return block_image(b, idx, &node, &st, x, y, parent_w),
        html::T_TABLE => return table_block(b, idx, x, y, parent_w),
        html::T_PRE => return pre_block(b, idx, &st, x, y, parent_w),
        _ => {}
    }

    let mt = st.mt as i32;
    let ml = st.ml as i32;
    let bx = x + ml;
    let by = y + mt;
    let bl = border_left(&st);
    let br = st.border as i32;
    let bt = st.border as i32;
    let bb = st.border as i32;
    let pt = st.pt as i32;
    let pb = st.pb as i32;
    let pl = st.pl as i32;
    let pr = st.pr as i32;
    let cw = content_width(&st, parent_w);
    let ow = cw + bl + br + pl + pr;
    let inner_x = bx + bl + pl;
    let content_y = by + bt + pt;

    let bg_idx = if st.bg_set {
        let kind = if st.radius > 0 { C_ROUND } else { C_FILL };
        b.push(Cmd {
            kind,
            flags: 0,
            scale: 1,
            radius: st.radius.clamp(0, 60) as u8,
            x: bx,
            y: by,
            w: ow,
            h: 1,
            color: with_alpha(st.bg, st.alpha),
            off: 0,
            len: 0,
            link: 0,
            dom: node.dom_id,
            _pad: 0,
        })
    } else {
        usize::MAX
    };

    let mut cy = content_y;
    if marker != 0 {
        if marker < 0 {
            b.fill(inner_x - 15, cy + 6, 5, 5, crate::css::AMBER, 1, 0, node.dom_id);
        } else {
            b.fill(inner_x - 18, cy + 5, 8, 3, crate::css::AMBER, 1, 0, node.dom_id);
        }
    }

    cy = content_children(b, idx, inner_x, cy, cw);
    let content_h = (cy - content_y).max(0);
    let mut total_h = bt + pt + content_h + pb + bb;
    // `box-sizing: border-box` makes the specified height include the
    // padding and border; with content-box (the default) they are added.
    let box_extra_h = if st.border_box == 1 {
        0
    } else {
        bt + pt + pb + bb
    };
    if st.h_px >= 0 {
        total_h = total_h.max(st.h_px as i32 + box_extra_h);
    }
    if st.h_pct > 0 {
        let target = (parent_w * st.h_pct as i32 / 100).max(0);
        total_h = total_h.max(target + box_extra_h);
    }
    if st.min_h > 0 {
        total_h = total_h.max(st.min_h as i32 + bt + pt + pb + bb);
    }
    if st.max_h > 0 {
        total_h = total_h.min(st.max_h as i32 + bt + pt + pb + bb);
    }

    if bg_idx != MAX_CMDS && bg_idx < MAX_CMDS {
        unsafe {
            CMDS[bg_idx].h = total_h.max(1);
            CMDS[bg_idx].w = ow;
        }
    }
    if st.border > 0 {
        let bc = if st.border_color_set {
            st.border_color
        } else {
            0x333b4c
        };
        b.outline(bx, by, ow, total_h.max(1), bc, st.radius, st.border as i32, node.dom_id);
    }
    if st.border_left > 0 {
        let bc = if st.border_color_set {
            st.border_color
        } else {
            crate::css::AMBER
        };
        b.fill(bx, by, st.border_left as i32, total_h.max(1), bc, 0, 0, node.dom_id);
    }
    (by + total_h.max(1) + st.mb as i32) - y
}

fn flex_block(
    b: &mut B<'_>,
    idx: u16,
    node: &Node,
    st: &Style,
    x: i32,
    y: i32,
    parent_w: i32,
) -> i32 {
    let mt = st.mt as i32;
    let ml = st.ml as i32;
    let bx = x + ml;
    let by = y + mt;
    let bl = border_left(st);
    let br = st.border as i32;
    let bt = st.border as i32;
    let bb = st.border as i32;
    let pt = st.pt as i32;
    let pb = st.pb as i32;
    let pl = st.pl as i32;
    let pr = st.pr as i32;
    let cw = content_width(st, parent_w);
    let ow = cw + bl + br + pl + pr;
    let inner_x = bx + bl + pl;
    let content_y = by + bt + pt;
    let bg_idx = if st.bg_set {
        let kind = if st.radius > 0 { C_ROUND } else { C_FILL };
        b.push(Cmd {
            kind,
            flags: 0,
            scale: 1,
            radius: st.radius.clamp(0, 60) as u8,
            x: bx,
            y: by,
            w: ow,
            h: 1,
            color: with_alpha(st.bg, st.alpha),
            off: 0,
            len: 0,
            link: 0,
            dom: node.dom_id,
            _pad: 0,
        })
    } else {
        usize::MAX
    };

    // Flex items are element children.  Anonymous text runs are not flex
    // items in this bounded implementation (documented gap).
    let mut items: [u16; 64] = [NONE; 64];
    let mut n = 0usize;
    let mut c = node.first;
    let mut guard = 0usize;
    while c != NONE && guard < 9000 && n < items.len() {
        if let Some(cn) = b.nodes.get(c as usize) {
            if cn.kind != html::KIND_TEXT && !cn.style.is_none() {
                items[n] = c;
                n += 1;
            }
            c = cn.next;
        } else {
            break;
        }
        guard += 1;
    }

    let gap = st.gap as i32;
    let mut max_h = 0i32;
    if st.flex_dir == crate::style::FLEX_COLUMN {
        let mut cy = content_y;
        for &it in items.iter().take(n) {
            let h = block(b, it, inner_x, cy, cw, 0);
            if h > 0 {
                cy += h + gap;
            }
        }
        if cy > content_y {
            cy -= gap;
        }
        max_h = (cy - content_y).max(0);
    } else {
        let fixed: i32 = items
            .iter()
            .take(n)
            .filter_map(|&it| b.nodes.get(it as usize))
            .map(|cn| {
                let s = cn.style;
                let mut w = outer_width(&s, cw);
                if s.w_px >= 0 || s.w_pct > 0 {
                    w + s.ml as i32 + s.mr as i32
                } else {
                    0
                }
            })
            .sum();
        let mut autos = 0i32;
        for &it in items.iter().take(n) {
            if let Some(cn) = b.nodes.get(it as usize) {
                let s = cn.style;
                if s.w_px < 0 && s.w_pct == 0 {
                    autos += 1;
                }
            }
        }
        let gaps = gap * (n.saturating_sub(1)) as i32;
        let leftover = (cw - fixed - gaps).max(0);
        let auto_w = if autos > 0 { (leftover / autos).max(1) } else { 0 };
        let mut slots: [i32; 64] = [0; 64];
        let mut total = gaps;
        for (i, &it) in items.iter().take(n).enumerate() {
            let s = b.nodes.get(it as usize).map(|cn| cn.style).unwrap_or(Style::blank());
            let w = if s.w_px >= 0 || s.w_pct > 0 {
                outer_width(&s, cw) + s.ml as i32 + s.mr as i32
            } else {
                auto_w
            };
            slots[i] = w.max(1);
            total += slots[i];
        }
        let mut cursor = inner_x;
        match st.justify {
            2 => cursor += ((cw - total) / 2).max(0),
            3 => cursor += (cw - total).max(0),
            _ => {}
        }
        let mut between = gap;
        if st.justify == 4 && n > 1 {
            between = gap + ((cw - total) / (n as i32 - 1)).max(0);
        }
        let mut spans: [(usize, usize, i32); 64] = [(0, 0, 0); 64];
        for (i, &it) in items.iter().take(n).enumerate() {
            let start_cmd = b.n;
            let h = block(b, it, cursor, content_y, slots[i], 0);
            spans[i] = (start_cmd, b.n, h);
            if h > max_h {
                max_h = h;
            }
            cursor += slots[i] + between;
        }
        if st.align_items == 2 || st.align_items == 3 {
            for &(start, end, h) in spans.iter().take(n) {
                let mut delta = max_h - h;
                if delta > 0 {
                    if st.align_items == 2 {
                        delta /= 2;
                    }
                    unsafe {
                        let mut k = start;
                        while k < end && k < MAX_CMDS {
                            CMDS[k].y += delta;
                            k += 1;
                        }
                    }
                }
            }
        }
    }

    let mut total_h = bt + pt + max_h + pb + bb;
    if st.h_px >= 0 {
        total_h = total_h.max(st.h_px as i32 + bt + pt + pb + bb);
    }
    if st.min_h > 0 {
        total_h = total_h.max(st.min_h as i32 + bt + pt + pb + bb);
    }
    if st.max_h > 0 {
        total_h = total_h.min(st.max_h as i32 + bt + pt + pb + bb);
    }
    if bg_idx != MAX_CMDS && bg_idx < MAX_CMDS {
        unsafe {
            CMDS[bg_idx].h = total_h.max(1);
            CMDS[bg_idx].w = ow;
        }
    }
    if st.border > 0 {
        let bc = if st.border_color_set {
            st.border_color
        } else {
            0x333b4c
        };
        b.outline(bx, by, ow, total_h.max(1), bc, st.radius, st.border as i32, node.dom_id);
    }
    (by + total_h.max(1) + st.mb as i32) - y
}

fn block_hr(b: &mut B<'_>, node: &Node, st: &Style, x: i32, y: i32, parent_w: i32) -> i32 {
    let mt = st.mt as i32;
    let h = if st.h_px >= 0 { st.h_px as i32 } else { 1 };
    let w = (parent_w - st.ml as i32 - st.mr as i32).max(1);
    let color = if st.bg_set {
        with_alpha(st.bg, st.alpha)
    } else if st.border_color_set {
        st.border_color
    } else {
        crate::css::LINE
    };
    b.fill(x + st.ml as i32, y + mt, w, h, color, 0, 0, node.dom_id);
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
        color: with_alpha(st.bg, st.alpha),
        off: node.alt_off,
        len: node.alt_len as u32,
        link: idx,
        dom: node.dom_id,
        _pad: 0,
    });
    (by + h + st.mb as i32) - y
}

fn count_cells(b: &B<'_>, tr: u16) -> i32 {
    let mut n = 0i32;
    let mut cur = b.nodes.get(tr as usize).map(|x| x.first).unwrap_or(NONE);
    let mut guard = 0usize;
    while cur != NONE && guard < 9000 {
        let node = match b.nodes.get(cur as usize) {
            Some(n) => *n,
            None => break,
        };
        if node.kind == html::KIND_ELEM && (node.tag == html::T_TD || node.tag == html::T_TH) {
            n += 1;
        }
        cur = node.next;
        guard += 1;
    }
    n.max(1).min(8)
}

fn table_block(b: &mut B<'_>, idx: u16, x: i32, y: i32, parent_w: i32) -> i32 {
    let node = match b.nodes.get(idx as usize) {
        Some(n) => *n,
        None => return 0,
    };
    let st = node.style;
    let mt = st.mt as i32;
    let ow = outer_width(&st, parent_w);
    let bx = x + st.ml as i32;
    let by = y + mt;
    let bl = border_left(&st);
    let br = st.border as i32;
    let bt = st.border as i32;
    let bb = st.border as i32;
    let pt = st.pt as i32;
    let pb = st.pb as i32;
    let pl = st.pl as i32;
    let pr = st.pr as i32;
    let inner_x = bx + bl + pl;
    let inner_w = (ow - bl - br - pl - pr).max(16);
    let content_y = by + bt + pt;
    let bg_idx = if st.bg_set {
        let kind = if st.radius > 0 { C_ROUND } else { C_FILL };
        b.push(Cmd {
            kind,
            flags: 0,
            scale: 1,
            radius: st.radius.clamp(0, 60) as u8,
            x: bx,
            y: by,
            w: ow,
            h: 1,
            color: with_alpha(st.bg, st.alpha),
            off: 0,
            len: 0,
            link: 0,
            dom: node.dom_id,
            _pad: 0,
        })
    } else {
        usize::MAX
    };

    let mut cy = content_y;
    let mut group = node.first;
    let mut guard = 0usize;
    while group != NONE && guard < 9000 {
        let g = match b.nodes.get(group as usize) {
            Some(n) => *n,
            None => break,
        };
        let gnext = g.next;
        if g.tag == html::T_TR {
            cy += table_row(b, group, inner_x, cy, inner_w);
        } else if g.tag == html::T_THEAD || g.tag == html::T_TBODY || g.tag == html::T_TFOOT {
            let mut tr = g.first;
            let mut g2 = 0usize;
            while tr != NONE && g2 < 9000 {
                let trn = match b.nodes.get(tr as usize) {
                    Some(n) => *n,
                    None => break,
                };
                let next = trn.next;
                if trn.tag == html::T_TR {
                    cy += table_row(b, tr, inner_x, cy, inner_w);
                }
                tr = next;
                g2 += 1;
            }
        }
        group = gnext;
        guard += 1;
    }
    let total_h = bt + pt + (cy - content_y).max(1) + pb + bb;
    if bg_idx != MAX_CMDS && bg_idx < MAX_CMDS {
        unsafe {
            CMDS[bg_idx].h = total_h;
        }
    }
    if st.border > 0 {
        let bc = if st.border_color_set {
            st.border_color
        } else {
            crate::css::LINE
        };
        b.outline(bx, by, ow, total_h, bc, st.radius, st.border as i32, node.dom_id);
    }
    (by + total_h + st.mb as i32) - y
}

fn table_row(b: &mut B<'_>, tr: u16, x: i32, y: i32, w: i32) -> i32 {
    let cols = count_cells(b, tr);
    let cw = (w / cols).max(16);
    let mut row_h = 0i32;
    let mut col = 0i32;
    let mut cur = b.nodes.get(tr as usize).map(|n| n.first).unwrap_or(NONE);
    let mut guard = 0usize;
    while cur != NONE && guard < 9000 {
        let node = match b.nodes.get(cur as usize) {
            Some(n) => *n,
            None => break,
        };
        let next = node.next;
        if node.kind == html::KIND_ELEM && (node.tag == html::T_TD || node.tag == html::T_TH) {
            let h = block(b, cur, x + col * cw, y, cw, 0);
            if h > row_h {
                row_h = h;
            }
            col += 1;
        }
        cur = next;
        guard += 1;
    }
    if row_h == 0 {
        row_h = 1;
    }
    b.fill(x, y + row_h - 1, w, 1, 0x1e2836, 0, 0, u32::MAX);
    row_h
}

fn pre_emit(
    b: &mut B<'_>,
    idx: u16,
    x0: i32,
    tx: &mut i32,
    ty: &mut i32,
    line_h: i32,
) {
    let node = match b.nodes.get(idx as usize) {
        Some(n) => *n,
        None => return,
    };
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
                    b.text_cmd(
                        *tx,
                        *ty,
                        text_w(&st, seg.len()),
                        seg_off as u32,
                        seg.len() as u32,
                        &st,
                        0,
                        node.dom_id,
                    );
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
    let mut cur = node.first;
    let mut guard = 0usize;
    while cur != NONE && guard < 9000 {
        let next = b.nodes.get(cur as usize).map(|n| n.next).unwrap_or(NONE);
        pre_emit(b, cur, x0, tx, ty, line_h);
        cur = next;
        guard += 1;
    }
}

fn pre_block(b: &mut B<'_>, idx: u16, st: &Style, x: i32, y: i32, parent_w: i32) -> i32 {
    let node = match b.nodes.get(idx as usize) {
        Some(n) => *n,
        None => return 0,
    };
    let mt = st.mt as i32;
    let ow = outer_width(st, parent_w);
    let bx = x + st.ml as i32;
    let by = y + mt;
    let bl = border_left(st);
    let br = st.border as i32;
    let bt = st.border as i32;
    let bb = st.border as i32;
    let pt = st.pt as i32;
    let pb = st.pb as i32;
    let pl = st.pl as i32;
    let pr = st.pr as i32;
    let inner_x = bx + bl + pl;
    let content_y = by + bt + pt;
    let bg_idx = if st.bg_set {
        let kind = if st.radius > 0 { C_ROUND } else { C_FILL };
        b.push(Cmd {
            kind,
            flags: 0,
            scale: 1,
            radius: st.radius.clamp(0, 60) as u8,
            x: bx,
            y: by,
            w: ow,
            h: 1,
            color: with_alpha(st.bg, st.alpha),
            off: 0,
            len: 0,
            link: 0,
            dom: node.dom_id,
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
    let mut cur = node.first;
    let mut guard = 0usize;
    while cur != NONE && guard < 9000 {
        let next = b.nodes.get(cur as usize).map(|n| n.next).unwrap_or(NONE);
        pre_emit(b, cur, inner_x, &mut tx, &mut ty, line_h);
        cur = next;
        guard += 1;
    }
    if tx > inner_x {
        ty += line_h;
    }
    let content_h = (ty - content_y).max(line_h);
    let mut total_h = bt + pt + content_h + pb + bb;
    if st.h_px >= 0 {
        total_h = total_h.max(st.h_px as i32 + bt + pt + pb + bb);
    }
    if bg_idx != MAX_CMDS && bg_idx < MAX_CMDS {
        unsafe {
            CMDS[bg_idx].h = total_h;
        }
    }
    if st.border > 0 {
        let bc = if st.border_color_set {
            st.border_color
        } else {
            crate::css::LINE
        };
        b.outline(bx, by, ow, total_h, bc, st.radius, st.border as i32, node.dom_id);
    }
    let _ = (inner_x, pr);
    (by + total_h + st.mb as i32) - y
}

pub fn run(nodes: &[Node], text: &[u8], attrs: &[u8], body: u16, left: i32, width: i32) -> i32 {
    unsafe {
        CMD_N = 0;
    }
    if body as usize >= nodes.len() {
        return 1;
    }
    let mut b = B {
        nodes,
        text,
        attrs,
        n: 0,
    };
    let w = width.max(32);
    let h = block(&mut b, body, left, 0, w, 0);
    unsafe {
        CMD_N = b.n;
    }
    let _ = b.attrs;
    h.max(1)
}

/// Parse an optional pixel dimension from a small attribute value.
pub fn attr_len(v: &[u8]) -> i32 {
    parse_dec(v).unwrap_or(0).clamp(0, 4000)
}

#[allow(dead_code)]
const _INLINE_BLOCK: u8 = DISPLAY_INLINE_BLOCK;

#[allow(dead_code)]
fn _touch_gfx() -> i32 {
    gfx::width()
}
