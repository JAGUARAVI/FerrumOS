// CSS subset: <style> rules and inline `style="..."` declarations.
//
// Supported: tag / .class / #id selectors (compound selectors included),
// colour, background-color, font-size (1x/2x), font-weight, font-style,
// text-align, margin/padding shorthands and longhands, border/border-left,
// border-radius, display none/block/inline/inline-block, width/height and
// line-height.  Unknown declarations are ignored.

use crate::html::{self, Node, T_A, T_ARTICLE, T_ASIDE, T_B, T_BIG, T_BLOCKQUOTE, T_BODY, T_BR, T_BUTTON, T_CENTER, T_CODE, T_DIV, T_EM, T_FIGCAPTION, T_FIGURE, T_FOOTER, T_FORM, T_H1, T_H2, T_H3, T_H4, T_H5, T_H6, T_HEAD, T_HEADER, T_HR, T_HTML, T_I, T_IMG, T_INPUT, T_LABEL, T_LI, T_LINK, T_MAIN, T_META, T_NAV, T_OL, T_P, T_PRE, T_ROOT, T_SCRIPT, T_SECTION, T_SMALL, T_SPAN, T_STRONG, T_STYLE, T_TABLE, T_TBODY, T_TD, T_THEAD, T_TH, T_TITLE, T_TR, T_TT, T_UL};
use crate::style::{
    Style, DISPLAY_BLOCK, DISPLAY_INLINE, DISPLAY_INLINE_BLOCK, DISPLAY_NONE, I_UNSET,
};
use crate::util::{eq_ci, parse_dec, parse_hex, trim};

pub const INK: u32 = 0xdbe4f0;
pub const MUTED: u32 = 0x9aa8bd;
pub const AMBER: u32 = 0xe8a33d;
pub const BLUE: u32 = 0x5aa9e6;
pub const PAGE_BG: u32 = 0x0d1117;
pub const PRE_BG: u32 = 0x0e141e;
pub const LINE: u32 = 0x2a3648;

#[derive(Clone, Copy)]
pub struct Rule {
    pub sel_off: u32,
    pub sel_len: u16,
    pub spec: u16,
    pub style: Style,
}

const MAX_RULES: usize = 160;
static mut RULES: [Rule; MAX_RULES] = [Rule {
    sel_off: 0,
    sel_len: 0,
    spec: 0,
    style: Style::blank(),
}; MAX_RULES];
static mut RULE_N: usize = 0;

pub fn reset_rules() {
    unsafe {
        RULE_N = 0;
    }
}

pub fn rule_count() -> usize {
    unsafe { RULE_N }
}

pub fn parse_style_blocks(html: &[u8]) {
    for &(off, len) in html::style_blocks() {
        let css = &html[off as usize..off as usize + len as usize];
        parse_css(html, css);
    }
}

fn specificity(sel: &[u8]) -> u16 {
    let sel = trim(sel);
    let mut spec = 0u16;
    let mut i = 0usize;
    let mut in_pseudo = false;
    while i < sel.len() {
        match sel[i] {
            b'#' => {
                spec = spec.saturating_add(100);
                in_pseudo = false;
                i += 1;
                while i < sel.len()
                    && (sel[i].is_ascii_alphanumeric() || sel[i] == b'-' || sel[i] == b'_')
                {
                    i += 1;
                }
                continue;
            }
            b'.' => {
                spec = spec.saturating_add(10);
                in_pseudo = false;
                i += 1;
                while i < sel.len()
                    && (sel[i].is_ascii_alphanumeric() || sel[i] == b'-' || sel[i] == b'_')
                {
                    i += 1;
                }
                continue;
            }
            b':' => {
                in_pseudo = true;
            }
            c if c.is_ascii_alphabetic() && !in_pseudo => {
                spec = spec.saturating_add(1);
                while i < sel.len()
                    && (sel[i].is_ascii_alphanumeric() || sel[i] == b'-' || sel[i] == b'_')
                {
                    i += 1;
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    spec
}

fn add_rule(html: &[u8], sel: &[u8], style: &Style) {
    let sel = trim(sel);
    if sel.is_empty() {
        return;
    }
    // Split comma selectors; each becomes its own rule.
    let mut start = 0usize;
    let mut i = 0usize;
    while i <= sel.len() {
        if i == sel.len() || sel[i] == b',' {
            let part = trim(&sel[start..i]);
            if !part.is_empty() {
                unsafe {
                    if RULE_N < MAX_RULES {
                        let base = sel.as_ptr() as usize - html.as_ptr() as usize;
                        let poff = part.as_ptr() as usize - sel.as_ptr() as usize + base;
                        RULES[RULE_N] = Rule {
                            sel_off: poff as u32,
                            sel_len: part.len().min(u16::MAX as usize) as u16,
                            spec: specificity(part),
                            style: *style,
                        };
                        RULE_N += 1;
                    }
                }
            }
            start = i + 1;
        }
        i += 1;
    }
}

fn parse_css(html: &[u8], css: &[u8]) {
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < css.len() {
        // comments
        if i + 1 < css.len() && css[i] == b'/' && css[i + 1] == b'*' {
            if let Some(rel) = crate::util::find(&css[i + 2..], b"*/") {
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
        if css[i] == b'@' {
            // Skip at-rule: to ';' or a balanced block.
            while i < css.len() && css[i] != b';' && css[i] != b'{' {
                i += 1;
            }
            if i < css.len() && css[i] == b'{' {
                depth = 1;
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
        while i < css.len() && css[i] != b'{' {
            i += 1;
        }
        if i >= css.len() {
            break;
        }
        let selector = &css[sstart..i];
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
        let mut st = Style::blank();
        apply_decls(&mut st, &css[dstart..dend]);
        add_rule(html, selector, &st);
    }
}

fn whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

pub fn apply_decls(style: &mut Style, text: &[u8]) {
    let mut i = 0usize;
    while i < text.len() {
        while i < text.len() && (whitespace(text[i]) || text[i] == b';') {
            i += 1;
        }
        if i >= text.len() {
            break;
        }
        let ps = i;
        while i < text.len() && text[i] != b':' && text[i] != b';' {
            i += 1;
        }
        if i >= text.len() || text[i] != b':' {
            while i < text.len() && text[i] != b';' {
                i += 1;
            }
            continue;
        }
        let prop = trim(&text[ps..i]);
        i += 1;
        let vs = i;
        while i < text.len() && text[i] != b';' {
            i += 1;
        }
        let value = trim(&text[vs..i]);
        apply_prop(style, prop, value);
        if i < text.len() {
            i += 1;
        }
    }
}

fn apply_prop(s: &mut Style, prop: &[u8], value: &[u8]) {
    if value.is_empty() {
        return;
    }
    if eq_ci(prop, b"color") {
        if let Some(c) = parse_color(value) {
            s.color = c;
            s.color_set = true;
        }
    } else if eq_ci(prop, b"background") || eq_ci(prop, b"background-color") {
        if eq_ci(trim(value), b"transparent") {
            return;
        }
        if let Some(c) = parse_color(value) {
            s.bg = c;
            s.bg_set = true;
        }
    } else if eq_ci(prop, b"font-size") {
        s.scale = parse_font_scale(value);
    } else if eq_ci(prop, b"font-weight") {
        if eq_ci(value, b"bold") || eq_ci(value, b"bolder") {
            s.bold = 1;
        } else if eq_ci(value, b"normal") || eq_ci(value, b"lighter") {
            s.bold = 2;
        } else if let Some(n) = parse_dec(value) {
            s.bold = if n >= 600 { 1 } else { 2 };
        }
    } else if eq_ci(prop, b"font-style") {
        s.italic = if eq_ci(value, b"italic") || eq_ci(value, b"oblique") {
            1
        } else {
            2
        };
    } else if eq_ci(prop, b"text-decoration") || eq_ci(prop, b"text-decoration-line") {
        s.underline = if crate::util::find_ci(value, b"underline").is_some() {
            1
        } else {
            2
        };
    } else if eq_ci(prop, b"text-align") {
        s.align = if eq_ci(value, b"center") {
            2
        } else if eq_ci(value, b"right") {
            3
        } else {
            1
        };
    } else if eq_ci(prop, b"display") {
        s.display = if eq_ci(value, b"none") {
            DISPLAY_NONE
        } else if eq_ci(value, b"inline") {
            DISPLAY_INLINE
        } else if eq_ci(value, b"inline-block") {
            DISPLAY_INLINE_BLOCK
        } else {
            DISPLAY_BLOCK
        };
    } else if eq_ci(prop, b"margin") {
        shorthand(&mut s.mt, &mut s.mb, &mut s.ml, &mut s.mr, value);
    } else if eq_ci(prop, b"margin-top") {
        if let Some(v) = parse_len(value) {
            s.mt = v;
        }
    } else if eq_ci(prop, b"margin-bottom") {
        if let Some(v) = parse_len(value) {
            s.mb = v;
        }
    } else if eq_ci(prop, b"margin-left") {
        if let Some(v) = parse_len(value) {
            s.ml = v;
        }
    } else if eq_ci(prop, b"margin-right") {
        if let Some(v) = parse_len(value) {
            s.mr = v;
        }
    } else if eq_ci(prop, b"padding") {
        shorthand(&mut s.pt, &mut s.pb, &mut s.pl, &mut s.pr, value);
    } else if eq_ci(prop, b"padding-top") {
        if let Some(v) = parse_len(value) {
            s.pt = v;
        }
    } else if eq_ci(prop, b"padding-bottom") {
        if let Some(v) = parse_len(value) {
            s.pb = v;
        }
    } else if eq_ci(prop, b"padding-left") {
        if let Some(v) = parse_len(value) {
            s.pl = v;
        }
    } else if eq_ci(prop, b"padding-right") {
        if let Some(v) = parse_len(value) {
            s.pr = v;
        }
    } else if eq_ci(prop, b"border") || eq_ci(prop, b"border-top") || eq_ci(prop, b"border-bottom")
        || eq_ci(prop, b"border-left") || eq_ci(prop, b"border-right")
    {
        let mut w = 1i16;
        let mut col = 0u32;
        let mut has_col = false;
        let mut any = false;
        for tok in tokens(value) {
            if eq_ci(tok, b"none") || eq_ci(tok, b"hidden") {
                w = 0;
                any = true;
            } else if let Some(v) = parse_px(tok) {
                w = v.max(0);
                any = true;
            } else if let Some(c) = parse_color(tok) {
                col = c;
                has_col = true;
                any = true;
            } else if eq_ci(tok, b"solid") || eq_ci(tok, b"dashed") || eq_ci(tok, b"dotted") {
                any = true;
            }
        }
        if any {
            if eq_ci(prop, b"border-left") {
                s.border_left = w;
            } else {
                s.border = w;
            }
            if has_col {
                s.border_color = col;
                s.border_color_set = true;
            }
        }
    } else if eq_ci(prop, b"border-color") {
        if let Some(c) = parse_color(value) {
            s.border_color = c;
            s.border_color_set = true;
        }
    } else if eq_ci(prop, b"border-radius") {
        if let Some(v) = parse_px(value) {
            s.radius = v.max(0);
        }
    } else if eq_ci(prop, b"width") {
        if let Some(v) = parse_px(value) {
            s.w_px = v.max(0);
        } else if let Some(v) = parse_pct(value) {
            s.w_pct = v;
        }
    } else if eq_ci(prop, b"height") {
        if let Some(v) = parse_px(value) {
            s.h_px = v.max(0);
        } else if let Some(v) = parse_pct(value) {
            s.h_pct = v;
        }
    } else if eq_ci(prop, b"line-height") {
        if let Some(v) = parse_px(value) {
            s.line_h = v.max(0);
        } else if let Some(v) = parse_dec(value) {
            // unitless multiplier: approximate against the 8x16 cell
            s.line_h = (v.max(0) as i16).saturating_mul(16);
        }
    }
}

fn shorthand(mt: &mut i16, mb: &mut i16, ml: &mut i16, mr: &mut i16, value: &[u8]) {
    let mut v = [I_UNSET; 4];
    let mut n = 0usize;
    for tok in tokens(value) {
        if n >= 4 {
            break;
        }
        if let Some(x) = parse_len(tok) {
            v[n] = x;
            n += 1;
        }
    }
    if n == 0 {
        return;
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
}

fn tokens(value: &[u8]) -> TokenIter<'_> {
    TokenIter { s: value, i: 0 }
}

struct TokenIter<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> Iterator for TokenIter<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        while self.i < self.s.len() && whitespace(self.s[self.i]) {
            self.i += 1;
        }
        if self.i >= self.s.len() {
            return None;
        }
        let start = self.i;
        while self.i < self.s.len() && !whitespace(self.s[self.i]) {
            self.i += 1;
        }
        Some(&self.s[start..self.i])
    }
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
    let digits = if v.ends_with(b"px") {
        &v[..v.len() - 2]
    } else if v.ends_with(b"em") || v.ends_with(b"rem") {
        // approximate em as 16px
        let n = parse_dec(&v[..v.len() - if v.ends_with(b"rem") { 3 } else { 2 }])?;
        return Some((n.saturating_mul(16)).clamp(0, 2000) as i16);
    } else {
        v
    };
    parse_dec(trim(digits)).map(|n| n.clamp(0, 4000) as i16)
}

fn parse_pct(v: &[u8]) -> Option<i16> {
    let v = trim(v);
    if !v.ends_with(b"%") {
        return None;
    }
    parse_dec(&v[..v.len() - 1]).map(|n| n.clamp(0, 100) as i16)
}

fn parse_font_scale(v: &[u8]) -> u8 {
    let v = trim(v);
    if eq_ci(v, b"large") || eq_ci(v, b"larger") || eq_ci(v, b"x-large") {
        return 2;
    }
    if eq_ci(v, b"small") || eq_ci(v, b"smaller") || eq_ci(v, b"x-small") {
        return 1;
    }
    if let Some(p) = parse_pct(v) {
        return if p >= 140 { 2 } else { 1 };
    }
    if let Some(n) = parse_px(v) {
        return if n >= 22 { 2 } else { 1 };
    }
    if let Some(mult) = parse_dec(v) {
        return if mult >= 2 { 2 } else { 1 };
    }
    1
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
        return None;
    }
    if v.len() > 4 && eq_ci(&v[..4], b"rgb(") && v.ends_with(b")") {
        let inner = &v[4..v.len() - 1];
        let mut vals = [0u32; 3];
        let mut n = 0usize;
        for tok in inner.split(|&b| b == b',') {
            if n >= 3 {
                break;
            }
            vals[n] = parse_dec(trim(tok))?.clamp(0, 255) as u32;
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
    } else {
        return None;
    };
    Some(c)
}

fn class_has(html: &[u8], off: u32, len: u16, name: &[u8]) -> bool {
    let s = &html[off as usize..off as usize + len as usize];
    let mut i = 0usize;
    while i < s.len() {
        while i < s.len() && whitespace(s[i]) {
            i += 1;
        }
        let start = i;
        while i < s.len() && !whitespace(s[i]) {
            i += 1;
        }
        if i > start && &s[start..i] == name {
            return true;
        }
    }
    false
}

fn selector_matches(sel: &[u8], node: &Node, html: &[u8]) -> bool {
    let mut sel = trim(sel);
    if sel.is_empty() {
        return false;
    }
    // Drop pseudo-classes and unsupported combinators by keeping the last
    // compound selector after whitespace.
    let mut last = 0usize;
    let mut i = 0usize;
    while i < sel.len() {
        if whitespace(sel[i]) {
            last = i + 1;
        }
        i += 1;
    }
    if last > 0 {
        sel = trim(&sel[last..]);
    }
    if let Some(pos) = sel.iter().position(|&b| b == b':') {
        sel = &sel[..pos];
    }
    if sel.is_empty() {
        return false;
    }
    if sel == b"*" {
        return true;
    }
    let mut i = 0usize;
    let ts = i;
    while i < sel.len() && (sel[i].is_ascii_alphanumeric() || sel[i] == b'-' || sel[i] == b'_') {
        i += 1;
    }
    if i > ts {
        let tag = html::tag_from_name(&sel[ts..i]);
        if tag == html::T_UNKNOWN || tag != node.tag {
            return false;
        }
    }
    while i < sel.len() {
        let kind = sel[i];
        if kind != b'.' && kind != b'#' {
            return false;
        }
        i += 1;
        let ns = i;
        while i < sel.len() && (sel[i].is_ascii_alphanumeric() || sel[i] == b'-' || sel[i] == b'_') {
            i += 1;
        }
        let name = &sel[ns..i];
        if name.is_empty() {
            return false;
        }
        if kind == b'.' {
            if node.class_len == 0 || !class_has(html, node.class_off, node.class_len, name) {
                return false;
            }
        } else {
            if node.id_len == 0
                || node.id_len as usize != name.len()
                || &html[node.id_off as usize..node.id_off as usize + node.id_len as usize] != name
            {
                return false;
            }
        }
    }
    true
}

fn defaults(tag: u8, s: &mut Style) {
    s.display = DISPLAY_BLOCK;
    match tag {
        T_ROOT | T_HTML | T_BODY => {
            s.display = DISPLAY_BLOCK;
        }
        T_HEAD | T_TITLE | T_STYLE | T_SCRIPT | T_META | T_LINK => {
            s.display = DISPLAY_NONE;
        }
        T_H1 => {
            s.scale = 2;
            s.bold = 1;
            s.color = 0xf5f7fb;
            s.color_set = true;
            s.mt = 14;
            s.mb = 8;
        }
        T_H2 => {
            s.scale = 2;
            s.bold = 1;
            s.color = 0xf2c879;
            s.color_set = true;
            s.mt = 18;
            s.mb = 8;
        }
        T_H3 => {
            s.bold = 1;
            s.color = 0x8ec7ff;
            s.color_set = true;
            s.mt = 12;
            s.mb = 5;
        }
        T_H4 | T_H5 | T_H6 => {
            s.bold = 1;
            s.color = 0xa8c7e8;
            s.color_set = true;
            s.mt = 10;
            s.mb = 4;
        }
        T_P => {
            s.mt = 4;
            s.mb = 10;
        }
        T_DIV | T_SECTION | T_HEADER | T_FOOTER | T_NAV | T_MAIN | T_ARTICLE | T_ASIDE
        | T_FIGURE | T_FORM | T_CENTER => {
            s.display = DISPLAY_BLOCK;
        }
        T_SPAN => {
            s.display = DISPLAY_INLINE;
        }
        T_A => {
            s.display = DISPLAY_INLINE;
            s.color = BLUE;
            s.color_set = true;
            s.underline = 1;
        }
        T_STRONG | T_B => {
            s.display = DISPLAY_INLINE;
            s.bold = 1;
        }
        T_EM | T_I => {
            s.display = DISPLAY_INLINE;
            s.italic = 1;
        }
        T_UL | T_OL => {
            s.mt = 6;
            s.mb = 10;
            s.pl = 24;
        }
        T_LI => {
            s.mt = 2;
            s.mb = 2;
        }
        T_BR => {
            s.display = DISPLAY_INLINE;
        }
        T_HR => {
            s.mt = 12;
            s.mb = 12;
            s.bg = LINE;
            s.bg_set = true;
        }
        T_PRE => {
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
        T_CODE => {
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
        T_BLOCKQUOTE => {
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
        T_TABLE => {
            s.mt = 12;
            s.mb = 14;
        }
        T_THEAD | T_TBODY | T_TR => {
            s.display = DISPLAY_BLOCK;
        }
        T_TD | T_TH => {
            s.display = DISPLAY_BLOCK;
            s.border = 1;
            s.border_color = LINE;
            s.border_color_set = true;
            s.pt = 8;
            s.pb = 8;
            s.pl = 9;
            s.pr = 9;
            if tag == T_TH {
                s.bold = 1;
                s.bg = 0x18202e;
                s.bg_set = true;
            }
        }
        T_IMG => {
            s.display = DISPLAY_BLOCK;
            s.mt = 8;
            s.mb = 12;
        }
        T_BUTTON => {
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
        T_BIG => {
            s.display = DISPLAY_INLINE;
            s.scale = 2;
        }
        T_SMALL => {
            s.display = DISPLAY_INLINE;
            s.color = 0x8b98ad;
            s.color_set = true;
        }
        T_TT | T_LABEL => {
            s.display = DISPLAY_INLINE;
        }
        T_INPUT => {
            s.display = DISPLAY_INLINE_BLOCK;
            s.w_px = 180;
            s.h_px = 24;
            s.bg = 0x0b0f16;
            s.bg_set = true;
            s.border = 1;
            s.border_color = 0x36455c;
            s.border_color_set = true;
            s.radius = 4;
        }
        T_FIGCAPTION => {
            s.color = MUTED;
            s.color_set = true;
            s.mt = 4;
            s.mb = 8;
        }
        _ => {}
    }
}

pub fn resolve(nodes: &mut [Node], html: &[u8]) {
    let rules = unsafe { &RULES[..RULE_N] };
    for i in 0..nodes.len() {
        let parent = nodes[i].parent;
        let mut s = if parent != html::NONE && (parent as usize) < nodes.len() {
            nodes[parent as usize].style.inherit()
        } else {
            let mut root = Style::blank();
            root.color = INK;
            root.color_set = true;
            root.scale = 1;
            root.bold = 2;
            root.italic = 2;
            root.underline = 2;
            root.align = 1;
            root.inherit()
        };
        if nodes[i].kind == html::KIND_TEXT {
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
        } else {
            defaults(nodes[i].tag, &mut s);
            let mut level = 0u16;
            while level <= 120 {
                for r in rules {
                    if r.spec != level {
                        continue;
                    }
                    let sel = &html[r.sel_off as usize..r.sel_off as usize + r.sel_len as usize];
                    if selector_matches(sel, &nodes[i], html) {
                        s.apply(&r.style);
                    }
                }
                level += 1;
            }
            if nodes[i].style_len > 0 {
                let off = nodes[i].style_off as usize;
                let len = nodes[i].style_len as usize;
                if off + len <= html.len() {
                    let mut partial = Style::blank();
                    apply_decls(&mut partial, &html[off..off + len]);
                    s.apply(&partial);
                }
            }
        }
        s.finalize();
        nodes[i].style = s;
    }
}
