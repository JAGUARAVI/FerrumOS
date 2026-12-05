// CSS parsing, selector matching and the cascade for the native browser.
//
// Supported selectors: tag, *, .class, #id, [attr], [attr=v], [attr~=v],
// [attr|=v], [attr^=v], [attr$=v], [attr*=v], descendant (` `), child (`>`),
// adjacent (`+`) and general-sibling (`~`) combinators, plus :first-child,
// :last-child, :only-child, :nth-child(), :first-of-type, :last-of-type,
// :empty and :root.
//
// Supported declaration groups: colour/background, font size/weight/style,
// text decoration/alignment, line-height, display block/inline/inline-block/
// none/flex, margin/padding (longhand and shorthand), border width/colour,
// border-radius, width/height/min/max, flex-direction, justify-content,
// align-items, flex-grow and gap.  Unknown properties and values are ignored.

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::dom::{Dom, NodeId, Selector, KIND_COMMENT, KIND_DOCTYPE, KIND_DOCUMENT, KIND_ELEMENT, KIND_TEXT, NONE_ID};
use crate::html;
use crate::style::{
    Style, DISPLAY_BLOCK, DISPLAY_FLEX, DISPLAY_INLINE, DISPLAY_INLINE_BLOCK, DISPLAY_NONE,
    FLEX_COLUMN, FLEX_ROW, I_UNSET, W_AUTO,
};
use crate::util::{eq_ci, find, parse_dec, parse_hex, trim};

pub const INK: u32 = 0xdbe4f0;
pub const MUTED: u32 = 0x9aa8bd;
pub const AMBER: u32 = 0xe8a33d;
pub const BLUE: u32 = 0x5aa9e6;
pub const PAGE_BG: u32 = 0x0d1117;
pub const PRE_BG: u32 = 0x0e141e;
pub const LINE: u32 = 0x2a3648;

pub const ORIGIN_UA: u8 = 0;
pub const ORIGIN_AUTHOR: u8 = 1;
pub const ORIGIN_INLINE: u8 = 2;

const MAX_RULES: usize = 2048;
const MAX_DECLS: usize = 8192;
const MAX_MATCHED: usize = 4096;

#[derive(Clone, Copy)]
pub struct Decl {
    pub style: Style,
    pub important: bool,
}

#[derive(Clone)]
pub struct Rule {
    pub selector: Selector,
    pub decls: Vec<Decl>,
    pub origin: u8,
    pub order: u32,
}

pub struct Sheet {
    pub rules: Vec<Rule>,
    order: u32,
    decls: usize,
}

impl Sheet {
    pub fn new() -> Self {
        Sheet {
            rules: Vec::new(),
            order: 0,
            decls: 0,
        }
    }

    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    pub fn add_css(&mut self, css: &[u8], origin: u8) {
        parse_css(self, css, origin);
    }

    pub fn add_inline(&mut self, text: &[u8], origin: u8) -> Vec<Decl> {
        let mut out = Vec::new();
        parse_decls(text, &mut out);
        for d in &mut out {
            d.important = d.important;
        }
        let _ = origin;
        out
    }

    fn push_rule(&mut self, selector: Selector, decls: Vec<Decl>, origin: u8) {
        if self.rules.len() >= MAX_RULES || decls.is_empty() || self.decls >= MAX_DECLS {
            return;
        }
        self.decls += decls.len();
        self.order = self.order.saturating_add(1);
        self.rules.push(Rule {
            selector,
            decls,
            origin,
            order: self.order,
        });
    }

    /// Resolve computed styles for the whole document.  Layout and paint read
    /// `DomNode::style`; scripts never see partial/unset values.
    pub fn resolve(&self, dom: &mut Dom) {
        let doc = dom.document_id();
        let mut base = Style::blank();
        base.color = INK;
        base.color_set = true;
        base.scale = 1;
        base.bold = 2;
        base.italic = 2;
        base.underline = 2;
        base.align = 1;
        base.display = DISPLAY_BLOCK;
        base.finalize();
        if let Some(n) = dom.node_mut(doc) {
            n.style = base;
        }
        let mut stack: Vec<(NodeId, Style)> = Vec::new();
        let mut kids = Vec::new();
        let mut c = dom.node(doc).map(|n| n.first).unwrap_or(NONE_ID);
        let mut guard = 0usize;
        while c != NONE_ID && guard < 9000 {
            kids.push(c);
            c = dom.node(c).map(|n| n.next).unwrap_or(NONE_ID);
            guard += 1;
        }
        for &k in kids.iter().rev() {
            stack.push((k, base));
        }

        let mut matched: Vec<(u8, u8, u32, u32, Style)> = Vec::new();
        while let Some((id, parent)) = stack.pop() {
            let kind = dom.node(id).map(|n| n.kind).unwrap_or(KIND_ELEMENT);
            let mut s = parent.inherit();
            if kind == KIND_TEXT {
                s.display = DISPLAY_INLINE;
                s.mt = 0;
                s.mb = 0;
                s.ml = 0;
                s.mr = 0;
                s.pt = 0;
                s.pb = 0;
                s.pl = 0;
                s.pr = 0;
                s.border = 0;
                s.border_left = 0;
                s.finalize();
            } else if kind == KIND_COMMENT || kind == KIND_DOCTYPE || kind == KIND_DOCUMENT {
                s.display = DISPLAY_NONE;
                s.finalize();
            } else {
                let (tag, name) = dom
                    .node(id)
                    .map(|n| (n.tag, n.name.clone()))
                    .unwrap_or((html::T_UNKNOWN, String::new()));
                defaults(tag, &name, &mut s);
                matched.clear();
                for r in &self.rules {
                    if r.selector.matches(dom, id) {
                        for d in &r.decls {
                            if matched.len() < MAX_MATCHED {
                                matched.push((
                                    d.important as u8,
                                    r.origin,
                                    r.selector.specificity,
                                    r.order,
                                    d.style,
                                ));
                            }
                        }
                    }
                }
                if let Some(text) = dom.attr(id, "style") {
                    let mut decs = Vec::new();
                    parse_decls(text.as_bytes(), &mut decs);
                    for (i, d) in decs.iter().enumerate() {
                        if matched.len() < MAX_MATCHED {
                            matched.push((
                                d.important as u8,
                                ORIGIN_INLINE,
                                1_000_000,
                                self.order.saturating_add(i as u32 + 1),
                                d.style,
                            ));
                        }
                    }
                }
                matched.sort_by_key(|m| (m.0, m.1, m.2, m.3));
                for m in matched.iter() {
                    s.apply(&m.4);
                }
                s.finalize();
            }
            if let Some(n) = dom.node_mut(id) {
                n.style = s;
            }
            let mut kids = Vec::new();
            let mut c = dom.node(id).map(|n| n.first).unwrap_or(NONE_ID);
            let mut guard = 0usize;
            while c != NONE_ID && guard < 9000 {
                kids.push(c);
                c = dom.node(c).map(|n| n.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            for &k in kids.iter().rev() {
                stack.push((k, s));
            }
        }
    }
}

pub fn parse_style_blocks(dom: &Dom) -> Sheet {
    let mut sheet = Sheet::new();
    for css in dom.style_sources() {
        sheet.add_css(css.as_bytes(), ORIGIN_AUTHOR);
    }
    sheet
}

fn whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c)
}

fn parse_css(sheet: &mut Sheet, css: &[u8], origin: u8) {
    let mut i = 0usize;
    while i < css.len() {
        if i + 1 < css.len() && css[i] == b'/' && css[i + 1] == b'*' {
            if let Some(rel) = find(&css[i + 2..], b"*/") {
                i = i + 2 + rel + 2;
            } else {
                break;
            }
            continue;
        }
        while i < css.len() && whitespace(css[i]) {
            i += 1;
        }
        if i >= css.len() {
            break;
        }
        if css[i] == b'}' {
            i += 1;
            continue;
        }
        if css[i] == b'@' {
            // At-rules are skipped honestly: no @media/@font-face support yet.
            while i < css.len() && css[i] != b';' && css[i] != b'{' {
                i += 1;
            }
            if i < css.len() && css[i] == b'{' {
                let mut depth = 1usize;
                i += 1;
                while i < css.len() && depth > 0 {
                    if css[i] == b'{' {
                        depth += 1;
                    } else if css[i] == b'}' {
                        depth -= 1;
                    }
                    i += 1;
                }
            } else if i < css.len() {
                i += 1;
            }
            continue;
        }
        let sstart = i;
        while i < css.len() && css[i] != b'{' && css[i] != b'}' {
            i += 1;
        }
        if i >= css.len() || css[i] != b'{' {
            if i < css.len() {
                i += 1;
            }
            continue;
        }
        let selector_text = trim(&css[sstart..i]);
        i += 1;
        let dstart = i;
        let mut nest = 1usize;
        while i < css.len() && nest > 0 {
            if css[i] == b'{' {
                nest += 1;
            } else if css[i] == b'}' {
                nest -= 1;
            }
            i += 1;
        }
        let dend = if nest == 0 { i - 1 } else { css.len() };
        let mut decls = Vec::new();
        parse_decls(&css[dstart..dend], &mut decls);
        if decls.is_empty() || selector_text.is_empty() {
            continue;
        }
        for sel in Selector::parse_list(selector_text) {
            sheet.push_rule(sel, decls.clone(), origin);
        }
    }
}

pub fn parse_decls(text: &[u8], out: &mut Vec<Decl>) {
    let mut i = 0usize;
    while i < text.len() {
        while i < text.len() && (whitespace(text[i]) || text[i] == b';') {
            i += 1;
        }
        if i >= text.len() {
            break;
        }
        if text[i] == b'/' && i + 1 < text.len() && text[i + 1] == b'*' {
            if let Some(rel) = find(&text[i + 2..], b"*/") {
                i = i + 2 + rel + 2;
                continue;
            }
            break;
        }
        let ps = i;
        while i < text.len() && text[i] != b':' && text[i] != b';' && text[i] != b'}' {
            i += 1;
        }
        if i >= text.len() || text[i] != b':' {
            while i < text.len() && text[i] != b';' && text[i] != b'}' {
                i += 1;
            }
            continue;
        }
        let prop = trim(&text[ps..i]);
        i += 1;
        let vs = i;
        // Values may contain semicolons inside strings (rare); the subset has
        // no string-valued properties, so a plain scan is sufficient.
        while i < text.len() && text[i] != b';' && text[i] != b'}' {
            i += 1;
        }
        let mut value = trim(&text[vs..i]);
        let mut important = false;
        if let Some(p) = find_ci_rev(value, b"important") {
            let before = trim(&value[..p]);
            if before.ends_with(b"!") {
                important = true;
                value = trim(&before[..before.len() - 1]);
            }
        }
        let mut st = Style::blank();
        if apply_prop(&mut st, prop, value) {
            out.push(Decl {
                style: st,
                important,
            });
        }
        if i < text.len() {
            i += 1;
        }
    }
}

fn find_ci_rev(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if haystack.len() < needle.len() {
        return None;
    }
    let mut i = haystack.len() - needle.len();
    loop {
        if eq_ci(&haystack[i..i + needle.len()], needle) {
            return Some(i);
        }
        if i == 0 {
            break;
        }
        i -= 1;
    }
    None
}

fn tokens(value: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < value.len() {
        while i < value.len() && whitespace(value[i]) {
            i += 1;
        }
        if i >= value.len() {
            break;
        }
        let st = i;
        while i < value.len() && !whitespace(value[i]) {
            i += 1;
        }
        out.push(&value[st..i]);
    }
    out
}

fn apply_prop(s: &mut Style, prop: &[u8], value: &[u8]) -> bool {
    if value.is_empty() {
        return false;
    }
    if eq_ci(prop, b"color") {
        if let Some(c) = parse_color(value) {
            s.color = c;
            s.color_set = true;
            return true;
        }
    } else if eq_ci(prop, b"background-color") {
        if eq_ci(trim(value), b"transparent") {
            return true;
        }
        if let Some(c) = parse_color(value) {
            s.bg = c;
            s.bg_set = true;
            return true;
        }
    } else if eq_ci(prop, b"background") {
        if eq_ci(trim(value), b"transparent") {
            return true;
        }
        for t in tokens(value) {
            if let Some(c) = parse_color(t) {
                s.bg = c;
                s.bg_set = true;
                return true;
            }
        }
    } else if eq_ci(prop, b"font-size") {
        if let Some(scale) = parse_font_scale(value) {
            s.scale = scale;
            return true;
        }
    } else if eq_ci(prop, b"font-weight") {
        if eq_ci(value, b"bold") || eq_ci(value, b"bolder") {
            s.bold = 1;
            return true;
        }
        if eq_ci(value, b"normal") || eq_ci(value, b"lighter") {
            s.bold = 2;
            return true;
        }
        if let Some(n) = parse_dec(value) {
            s.bold = if n >= 600 { 1 } else { 2 };
            return true;
        }
    } else if eq_ci(prop, b"font-style") {
        s.italic = if eq_ci(value, b"italic") || eq_ci(value, b"oblique") {
            1
        } else if eq_ci(value, b"normal") {
            2
        } else {
            return false;
        };
        return true;
    } else if eq_ci(prop, b"text-decoration") || eq_ci(prop, b"text-decoration-line") {
        // `none` clears both decorations; otherwise each keyword is
        // independent, so `underline line-through` draws both lines.
        if eq_ci(trim(value), b"none") {
            s.underline = 2;
            s.strike = 2;
            return true;
        }
        let has_u = crate::util::find_ci(value, b"underline").is_some();
        let has_s = crate::util::find_ci(value, b"line-through").is_some();
        if has_u {
            s.underline = 1;
        } else if crate::util::find_ci(value, b"overline").is_none() {
            s.underline = 2;
        }
        if has_s {
            s.strike = 1;
        }
        return has_u || has_s || eq_ci(trim(value), b"overline");
    } else if eq_ci(prop, b"text-align") {
        s.align = if eq_ci(value, b"center") {
            2
        } else if eq_ci(value, b"right") || eq_ci(value, b"end") {
            3
        } else if eq_ci(value, b"left") || eq_ci(value, b"start") || eq_ci(value, b"justify") {
            1
        } else {
            return false;
        };
        return true;
    } else if eq_ci(prop, b"display") {
        if eq_ci(value, b"none") {
            s.display = DISPLAY_NONE;
        } else if eq_ci(value, b"inline") {
            s.display = DISPLAY_INLINE;
        } else if eq_ci(value, b"inline-block") {
            s.display = DISPLAY_INLINE_BLOCK;
        } else if eq_ci(value, b"flex") {
            s.display = DISPLAY_FLEX;
        } else if eq_ci(value, b"block") || eq_ci(value, b"list-item") || eq_ci(value, b"table") {
            s.display = DISPLAY_BLOCK;
        } else if eq_ci(value, b"inline-flex") {
            s.display = DISPLAY_INLINE_BLOCK;
        } else {
            return false;
        }
        return true;
    } else if eq_ci(prop, b"margin") {
        return shorthand(&mut s.mt, &mut s.mb, &mut s.ml, &mut s.mr, value);
    } else if eq_ci(prop, b"margin-top") {
        if let Some(v) = parse_len(value) {
            s.mt = v;
            return true;
        }
    } else if eq_ci(prop, b"margin-bottom") {
        if let Some(v) = parse_len(value) {
            s.mb = v;
            return true;
        }
    } else if eq_ci(prop, b"margin-left") {
        if let Some(v) = parse_len(value) {
            s.ml = v;
            return true;
        }
    } else if eq_ci(prop, b"margin-right") {
        if let Some(v) = parse_len(value) {
            s.mr = v;
            return true;
        }
    } else if eq_ci(prop, b"padding") {
        return shorthand(&mut s.pt, &mut s.pb, &mut s.pl, &mut s.pr, value);
    } else if eq_ci(prop, b"padding-top") {
        if let Some(v) = parse_len(value) {
            s.pt = v;
            return true;
        }
    } else if eq_ci(prop, b"padding-bottom") {
        if let Some(v) = parse_len(value) {
            s.pb = v;
            return true;
        }
    } else if eq_ci(prop, b"padding-left") {
        if let Some(v) = parse_len(value) {
            s.pl = v;
            return true;
        }
    } else if eq_ci(prop, b"padding-right") {
        if let Some(v) = parse_len(value) {
            s.pr = v;
            return true;
        }
    } else if eq_ci(prop, b"border")
        || eq_ci(prop, b"border-top")
        || eq_ci(prop, b"border-bottom")
        || eq_ci(prop, b"border-left")
        || eq_ci(prop, b"border-right")
    {
        let mut w = 0i16;
        let mut col = 0u32;
        let mut has_col = false;
        let mut any = false;
        for t in tokens(value) {
            if eq_ci(t, b"none") || eq_ci(t, b"hidden") {
                w = 0;
                any = true;
            } else if let Some(v) = parse_px(t) {
                w = v.max(0);
                any = true;
            } else if let Some(c) = parse_color(t) {
                col = c;
                has_col = true;
                any = true;
            } else if eq_ci(t, b"solid")
                || eq_ci(t, b"dashed")
                || eq_ci(t, b"dotted")
                || eq_ci(t, b"double")
            {
                any = true;
            }
        }
        if any {
            if eq_ci(prop, b"border-left") {
                s.border_left = w;
            } else if eq_ci(prop, b"border-right") {
                // right border shares the uniform field in this subset
                s.border = w;
            } else {
                s.border = w;
            }
            if has_col {
                s.border_color = col;
                s.border_color_set = true;
            }
            return true;
        }
    } else if eq_ci(prop, b"border-color") {
        if let Some(c) = parse_color(value) {
            s.border_color = c;
            s.border_color_set = true;
            return true;
        }
    } else if eq_ci(prop, b"border-width") {
        if let Some(v) = parse_px(value) {
            s.border = v.max(0);
            return true;
        }
    } else if eq_ci(prop, b"border-radius") {
        if let Some(v) = parse_px(value) {
            s.radius = v.max(0);
            return true;
        }
    } else if eq_ci(prop, b"width") {
        if eq_ci(value, b"auto") {
            s.w_px = W_AUTO;
            s.w_pct = 0;
            return true;
        }
        if let Some(v) = parse_px(value) {
            s.w_px = v.max(0);
            return true;
        }
        if let Some(v) = parse_pct(value) {
            s.w_pct = v;
            return true;
        }
    } else if eq_ci(prop, b"height") {
        if eq_ci(value, b"auto") {
            s.h_px = W_AUTO;
            s.h_pct = 0;
            return true;
        }
        if let Some(v) = parse_px(value) {
            s.h_px = v.max(0);
            return true;
        }
        if let Some(v) = parse_pct(value) {
            s.h_pct = v;
            return true;
        }
    } else if eq_ci(prop, b"min-width") {
        if let Some(v) = parse_px(value) {
            s.min_w = v.max(0);
            return true;
        }
    } else if eq_ci(prop, b"max-width") {
        if eq_ci(value, b"none") {
            s.max_w = 0;
            return true;
        }
        if let Some(v) = parse_px(value) {
            s.max_w = v.max(0);
            return true;
        }
        if let Some(v) = parse_pct(value) {
            s.max_w = v;
            return true;
        }
    } else if eq_ci(prop, b"min-height") {
        if let Some(v) = parse_px(value) {
            s.min_h = v.max(0);
            return true;
        }
    } else if eq_ci(prop, b"max-height") {
        if eq_ci(value, b"none") {
            s.max_h = 0;
            return true;
        }
        if let Some(v) = parse_px(value) {
            s.max_h = v.max(0);
            return true;
        }
    } else if eq_ci(prop, b"line-height") {
        if eq_ci(value, b"normal") {
            s.line_h = 0;
            return true;
        }
        if let Some(v) = parse_px(value) {
            s.line_h = v.max(0);
            return true;
        }
        if let Some(p) = parse_pct(value) {
            s.line_h = (p as i32 * 16 / 100).clamp(0, 4000) as i16;
            return true;
        }
        if let Some(n) = parse_dec(value) {
            s.line_h = (n.max(1) * 16).clamp(0, 4000) as i16;
            return true;
        }
    } else if eq_ci(prop, b"flex-direction") {
        if eq_ci(value, b"column") || eq_ci(value, b"column-reverse") {
            s.flex_dir = FLEX_COLUMN;
        } else if eq_ci(value, b"row") || eq_ci(value, b"row-reverse") {
            s.flex_dir = FLEX_ROW;
        } else {
            return false;
        }
        return true;
    } else if eq_ci(prop, b"justify-content") {
        s.justify = if eq_ci(value, b"center") {
            2
        } else if eq_ci(value, b"flex-end") || eq_ci(value, b"end") {
            3
        } else if eq_ci(value, b"space-between") {
            4
        } else if eq_ci(value, b"flex-start") || eq_ci(value, b"start") {
            1
        } else {
            return false;
        };
        return true;
    } else if eq_ci(prop, b"align-items") {
        s.align_items = if eq_ci(value, b"center") {
            2
        } else if eq_ci(value, b"flex-end") || eq_ci(value, b"end") {
            3
        } else if eq_ci(value, b"stretch") {
            4
        } else if eq_ci(value, b"flex-start") || eq_ci(value, b"start") {
            1
        } else {
            return false;
        };
        return true;
    } else if eq_ci(prop, b"flex-grow") {
        if let Some(n) = parse_dec(value) {
            s.flex_grow = n.clamp(0, 8) as u8;
            return true;
        }
    } else if eq_ci(prop, b"gap") || eq_ci(prop, b"column-gap") || eq_ci(prop, b"row-gap") {
        if let Some(v) = parse_px(value) {
            s.gap = v.max(0);
            return true;
        }
    } else if eq_ci(prop, b"white-space") {
        // normal/nowrap/pre/pre-wrap/pre-line; pre-wrap and pre-line keep
        // the collapse rules closest to `pre`, which is the visible half.
        s.white_space = if eq_ci(value, b"nowrap") {
            2
        } else if eq_ci(value, b"pre") || eq_ci(value, b"pre-wrap")
            || eq_ci(value, b"pre-line")
        {
            3
        } else if eq_ci(value, b"normal") {
            1
        } else {
            return false;
        };
        return true;
    } else if eq_ci(prop, b"text-transform") {
        s.text_case = if eq_ci(value, b"uppercase") {
            1
        } else if eq_ci(value, b"lowercase") {
            2
        } else if eq_ci(value, b"none") {
            3
        } else {
            return false;
        };
        return true;
    } else if eq_ci(prop, b"letter-spacing") {
        if eq_ci(value, b"normal") {
            s.letter_spacing = 1; // a non-zero "explicitly normal" marker
            return true;
        }
        // Store 1/16 px so 0.5px is representable; a whole number of pixels
        // is `n * 16`.  Negative tracking is legal in CSS, and `parse_px`
        // clamps to >= 0, so the sign is read here directly.
        let v = trim(value);
        let (val, unit) = if v.ends_with(b"px") {
            (&v[..v.len() - 2], 16i32)
        } else if v.ends_with(b"em") || v.ends_with(b"rem") {
            let n = if v.ends_with(b"rem") {
                &v[..v.len() - 3]
            } else {
                &v[..v.len() - 2]
            };
            (n, 16 * 16)
        } else {
            (v, 16i32)
        };
        if let Some(n) = parse_num_thousandths(val) {
            // n is thousandths of the unit; unit is already x16 for px.
            s.letter_spacing = ((n.saturating_mul(unit)) / 1000)
                .clamp(-4000, 4000) as i16;
            return true;
        }
    } else if eq_ci(prop, b"opacity") {
        // Store percent 0..=100; -1 stays "not specified" so an explicit
        // `opacity: 0` is representable and inheritance works.
        if let Some(p) = parse_pct(value) {
            s.opacity = p.clamp(0, 100);
            return true;
        }
        if let Some(dec) = parse_num_thousandths(value) {
            s.opacity = (dec.clamp(0, 1000) / 10) as i16;
            return true;
        }
    } else if eq_ci(prop, b"box-sizing") {
        s.border_box = if eq_ci(value, b"border-box") {
            1
        } else if eq_ci(value, b"content-box") {
            2
        } else {
            return false;
        };
        return true;
    } else if eq_ci(prop, b"font") {
        for t in tokens(value) {
            if let Some(scale) = parse_font_scale(t) {
                s.scale = scale;
                return true;
            }
        }
    }
    false
}

fn shorthand(mt: &mut i16, mb: &mut i16, ml: &mut i16, mr: &mut i16, value: &[u8]) -> bool {
    let mut v = [I_UNSET; 4];
    let mut n = 0usize;
    for tok in tokens(value) {
        if n >= 4 {
            break;
        }
        if eq_ci(tok, b"auto") {
            v[n] = 0;
            n += 1;
        } else if let Some(x) = parse_len(tok) {
            v[n] = x;
            n += 1;
        }
    }
    if n == 0 {
        return false;
    }
    let (t, r, b, l) = match n {
        1 => (v[0], v[0], v[0], v[0]),
        2 => (v[0], v[1], v[0], v[1]),
        3 => (v[0], v[1], v[2], v[1]),
        _ => (v[0], v[1], v[2], v[3]),
    };
    *mt = t;
    *mr = r;
    *mb = b;
    *ml = l;
    true
}

fn parse_len(v: &[u8]) -> Option<i16> {
    let v = trim(v);
    if v == b"0" {
        return Some(0);
    }
    parse_px(v)
}

fn parse_px(v: &[u8]) -> Option<i16> {
    let v = trim(v);
    if v.is_empty() {
        return None;
    }
    let digits = if v.ends_with(b"px") {
        &v[..v.len() - 2]
    } else if v.ends_with(b"rem") {
        let n = parse_dec(&v[..v.len() - 3])?;
        return Some((n.saturating_mul(16)).clamp(0, 4000) as i16);
    } else if v.ends_with(b"em") {
        let n = parse_dec(&v[..v.len() - 2])?;
        return Some((n.saturating_mul(16)).clamp(0, 4000) as i16);
    } else if v.ends_with(b"pt") {
        let n = parse_dec(&v[..v.len() - 2])?;
        return Some((n.saturating_mul(4) / 3).clamp(0, 4000) as i16);
    } else {
        v
    };
    parse_dec(trim(digits)).map(|n| n.clamp(0, 4000) as i16)
}

/// Parse a CSS number with an optional fraction (`0.5`, `.25`, `2`), returning
/// thousandths.  `parse_dec` is integer-only, which silently turned a valid
/// `opacity: 0.5` into a parse failure.
fn parse_num_thousandths(v: &[u8]) -> Option<i32> {
    let v = trim(v);
    if v.is_empty() {
        return None;
    }
    let mut i = 0;
    let mut neg = false;
    if v[0] == b'-' || v[0] == b'+' {
        neg = v[0] == b'-';
        i = 1;
    }
    let mut whole: i32 = 0;
    let mut frac: i32 = 0;
    let mut scale: i32 = 1;
    let mut any = false;
    while i < v.len() && v[i].is_ascii_digit() {
        whole = whole.saturating_mul(10).saturating_add((v[i] - b'0') as i32);
        any = true;
        i += 1;
    }
    if i < v.len() && v[i] == b'.' {
        i += 1;
        while i < v.len() && v[i].is_ascii_digit() {
            if scale < 1000 {
                frac = frac * 10 + (v[i] - b'0') as i32;
                scale *= 10;
            }
            any = true;
            i += 1;
        }
    }
    if !any || i != v.len() {
        return None;
    }
    let mut out = whole.saturating_mul(1000).saturating_add(frac * 1000 / scale);
    if neg {
        out = -out;
    }
    Some(out)
}

fn parse_pct(v: &[u8]) -> Option<i16> {
    let v = trim(v);
    if !v.ends_with(b"%") {
        return None;
    }
    parse_dec(&v[..v.len() - 1]).map(|n| n.clamp(0, 1000) as i16)
}

fn parse_font_scale(v: &[u8]) -> Option<u8> {
    let v = trim(v);
    let px = if eq_ci(v, b"xx-small") || eq_ci(v, b"x-small") || eq_ci(v, b"small") {
        12.0
    } else if eq_ci(v, b"medium") {
        16.0
    } else if eq_ci(v, b"large") {
        20.0
    } else if eq_ci(v, b"x-large") || eq_ci(v, b"larger") {
        28.0
    } else if eq_ci(v, b"xx-large") {
        36.0
    } else if let Some(p) = parse_pct(v) {
        16.0 * p as f64 / 100.0
    } else if let Some(n) = parse_px(v) {
        n as f64
    } else if let Some(n) = parse_dec(v) {
        16.0 * n as f64
    } else {
        return None;
    };
    Some(if px >= 46.0 {
        4
    } else if px >= 30.0 {
        3
    } else if px >= 20.0 {
        2
    } else {
        1
    })
}

pub fn parse_color(v: &[u8]) -> Option<u32> {
    let v = trim(v);
    if v.is_empty() {
        return None;
    }
    if v[0] == b'#' {
        let h = &v[1..];
        if h.len() == 3 {
            let r = parse_hex(&h[0..1])?;
            let g = parse_hex(&h[1..2])?;
            let b = parse_hex(&h[2..3])?;
            return Some((r * 17) << 16 | (g * 17) << 8 | (b * 17));
        }
        if h.len() == 6 {
            return parse_hex(h);
        }
        if h.len() == 8 {
            return parse_hex(&h[..6]);
        }
        return None;
    }
    if v.len() > 4
        && (eq_ci(&v[..4], b"rgb(") || (v.len() > 5 && eq_ci(&v[..5], b"rgba(")))
        && v.ends_with(b")")
    {
        let start = v.iter().position(|&b| b == b'(')? + 1;
        let inner = &v[start..v.len() - 1];
        let mut vals = [0u32; 3];
        let mut n = 0usize;
        for tok in inner.split(|&b| b == b',') {
            if n >= 3 {
                break;
            }
            let t = trim(tok);
            let parsed = if let Some(p) = parse_pct(t) {
                ((p as u32 * 255) / 100).min(255)
            } else {
                parse_dec(t)? as u32
            };
            vals[n] = parsed.clamp(0, 255);
            n += 1;
        }
        if n == 3 {
            return Some((vals[0] << 16) | (vals[1] << 8) | vals[2]);
        }
    }
    let c = if eq_ci(v, b"black") {
        0x000000
    } else if eq_ci(v, b"white") {
        0xffffff
    } else if eq_ci(v, b"red") {
        0xe0685f
    } else if eq_ci(v, b"green") {
        0x7ec699
    } else if eq_ci(v, b"blue") {
        0x5aa9e6
    } else if eq_ci(v, b"gray") || eq_ci(v, b"grey") {
        0x808a9d
    } else if eq_ci(v, b"silver") {
        0xb8c2d4
    } else if eq_ci(v, b"orange") {
        0xf0a050
    } else if eq_ci(v, b"yellow") {
        0xf2d06b
    } else if eq_ci(v, b"purple") {
        0xb18cff
    } else if eq_ci(v, b"pink") {
        0xf29ac2
    } else if eq_ci(v, b"cyan") || eq_ci(v, b"aqua") {
        0x76d6e8
    } else if eq_ci(v, b"teal") {
        0x3aa6a6
    } else if eq_ci(v, b"navy") {
        0x1b3a6b
    } else if eq_ci(v, b"maroon") {
        0x7a2f3a
    } else if eq_ci(v, b"olive") {
        0x8a8a3f
    } else if eq_ci(v, b"lime") {
        0xa8e05f
    } else if eq_ci(v, b"amber") {
        AMBER
    } else if eq_ci(v, b"muted") {
        MUTED
    } else if eq_ci(v, b"transparent") {
        return None;
    } else if eq_ci(v, b"currentcolor") {
        return None;
    } else {
        return None;
    };
    Some(c)
}

fn defaults(tag: u8, _name: &str, s: &mut Style) {
    // Most elements are block by default in this subset; known phrasing
    // content and custom elements are inline.  A shadow/UA sheet is not
    // exposed to pages, but author rules always win over these defaults.
    s.display = DISPLAY_BLOCK;
    match tag {
        html::T_ROOT | html::T_HTML | html::T_BODY => {
            s.display = DISPLAY_BLOCK;
            s.mt = 8;
            s.mb = 8;
            s.ml = 8;
            s.mr = 8;
        }
        html::T_HEAD | html::T_TITLE | html::T_STYLE | html::T_SCRIPT | html::T_META
        | html::T_LINK | html::T_BASE | html::T_NOSCRIPT | html::T_TEMPLATE => {
            s.display = DISPLAY_NONE;
        }
        html::T_H1 => {
            s.scale = 2;
            s.bold = 1;
            s.color = 0xf5f7fb;
            s.color_set = true;
            s.mt = 14;
            s.mb = 8;
        }
        html::T_H2 => {
            s.scale = 2;
            s.bold = 1;
            s.color = 0xf2c879;
            s.color_set = true;
            s.mt = 18;
            s.mb = 8;
        }
        html::T_H3 => {
            s.bold = 1;
            s.color = 0x8ec7ff;
            s.color_set = true;
            s.mt = 12;
            s.mb = 5;
        }
        html::T_H4 | html::T_H5 | html::T_H6 => {
            s.bold = 1;
            s.color = 0xa8c7e8;
            s.color_set = true;
            s.mt = 10;
            s.mb = 4;
        }
        html::T_P => {
            s.mt = 4;
            s.mb = 10;
        }
        html::T_DIV | html::T_SECTION | html::T_HEADER | html::T_FOOTER | html::T_NAV
        | html::T_MAIN | html::T_ARTICLE | html::T_ASIDE | html::T_FIGURE | html::T_FORM
        | html::T_CENTER | html::T_DL | html::T_DETAILS | html::T_SUMMARY => {
            s.display = DISPLAY_BLOCK;
        }
        html::T_SPAN | html::T_TT | html::T_LABEL
        | html::T_MARK | html::T_U | html::T_S | html::T_SUB | html::T_SUP | html::T_INS
        | html::T_DEL | html::T_BR | html::T_WBR | html::T_UNKNOWN => {
            s.display = DISPLAY_INLINE;
        }
        html::T_A => {
            s.display = DISPLAY_INLINE;
            s.color = BLUE;
            s.color_set = true;
            s.underline = 1;
        }
        html::T_STRONG | html::T_B => {
            s.display = DISPLAY_INLINE;
            s.bold = 1;
        }
        html::T_EM | html::T_I => {
            s.display = DISPLAY_INLINE;
            s.italic = 1;
        }
        html::T_UL | html::T_OL => {
            s.mt = 6;
            s.mb = 10;
            s.pl = 24;
        }
        html::T_LI => {
            s.mt = 2;
            s.mb = 2;
        }
        html::T_HR => {
            s.mt = 12;
            s.mb = 12;
            s.bg = LINE;
            s.bg_set = true;
        }
        html::T_PRE => {
            s.bg = PRE_BG;
            s.bg_set = true;
            s.border = 1;
            s.border_color = LINE;
            s.border_color_set = true;
            s.radius = 8;
            s.pt = 12;
            s.pb = 12;
            s.pl = 14;
            s.pr = 14;
            s.mt = 10;
            s.mb = 14;
            s.color = 0xbfe3c8;
            s.color_set = true;
        }
        html::T_CODE => {
            s.display = DISPLAY_INLINE;
            s.bg = 0x1a2432;
            s.bg_set = true;
            s.color = 0xe5c07b;
            s.color_set = true;
            s.pt = 1;
            s.pb = 1;
            s.pl = 3;
            s.pr = 3;
            s.radius = 3;
        }
        html::T_BLOCKQUOTE => {
            s.pl = 14;
            s.border_left = 3;
            s.border_color = AMBER;
            s.border_color_set = true;
            s.mt = 12;
            s.mb = 12;
            s.color = 0xa9b6c9;
            s.color_set = true;
            s.italic = 1;
        }
        html::T_TABLE => {
            s.mt = 12;
            s.mb = 14;
        }
        html::T_THEAD | html::T_TBODY | html::T_TFOOT | html::T_TR => {
            s.display = DISPLAY_BLOCK;
        }
        html::T_TD | html::T_TH => {
            s.display = DISPLAY_BLOCK;
            s.border = 1;
            s.border_color = LINE;
            s.border_color_set = true;
            s.pt = 8;
            s.pb = 8;
            s.pl = 9;
            s.pr = 9;
            if tag == html::T_TH {
                s.bold = 1;
                s.bg = 0x18202e;
                s.bg_set = true;
            }
        }
        html::T_IMG => {
            s.display = DISPLAY_BLOCK;
            s.mt = 8;
            s.mb = 12;
        }
        html::T_BUTTON => {
            s.display = DISPLAY_INLINE_BLOCK;
            s.bg = 0x1c2636;
            s.bg_set = true;
            s.border = 1;
            s.border_color = 0x36455c;
            s.border_color_set = true;
            s.pt = 5;
            s.pb = 5;
            s.pl = 10;
            s.pr = 10;
            s.radius = 5;
            s.bold = 1;
            s.color = 0xcfe6ff;
            s.color_set = true;
        }
        html::T_BIG => {
            s.display = DISPLAY_INLINE;
            s.scale = 2;
        }
        html::T_SMALL => {
            s.display = DISPLAY_INLINE;
            s.color = 0x8b98ad;
            s.color_set = true;
        }
        html::T_INPUT => {
            s.display = DISPLAY_INLINE_BLOCK;
            s.w_px = 180;
            s.h_px = 24;
            s.pl = 6;
            s.pr = 6;
            s.pt = 3;
            s.pb = 3;
            s.bg = 0x0b0f16;
            s.bg_set = true;
            s.border = 1;
            s.border_color = 0x36455c;
            s.border_color_set = true;
            s.radius = 4;
        }
        html::T_TEXTAREA => {
            s.display = DISPLAY_INLINE_BLOCK;
            s.w_px = 260;
            s.h_px = 80;
            s.pl = 6;
            s.pr = 6;
            s.pt = 4;
            s.pb = 4;
            s.bg = 0x0b0f16;
            s.bg_set = true;
            s.border = 1;
            s.border_color = 0x36455c;
            s.border_color_set = true;
            s.radius = 4;
        }
        html::T_SELECT => {
            s.display = DISPLAY_INLINE_BLOCK;
            s.w_px = 160;
            s.h_px = 24;
            s.bg = 0x0b0f16;
            s.bg_set = true;
            s.border = 1;
            s.border_color = 0x36455c;
            s.border_color_set = true;
            s.radius = 4;
        }
        html::T_OPTION => {
            s.display = DISPLAY_BLOCK;
        }
        html::T_FIGCAPTION => {
            s.color = MUTED;
            s.color_set = true;
            s.mt = 4;
            s.mb = 8;
        }
        html::T_CAPTION => {
            s.color = MUTED;
            s.color_set = true;
            s.mt = 4;
            s.mb = 4;
        }
        html::T_DT => {
            s.bold = 1;
            s.mt = 4;
        }
        html::T_DD => {
            s.ml = 24;
            s.mb = 4;
        }
        html::T_IFRAME | html::T_VIDEO | html::T_AUDIO | html::T_CANVAS => {
            s.display = DISPLAY_BLOCK;
        }
        _ => {}
    }
}

#[allow(dead_code)]
fn _unused(_: u8) {
    let _ = ORIGIN_UA;
}
