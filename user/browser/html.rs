// A small, forgiving HTML tokenizer and tree builder.
//
// The parser never allocates: nodes live in a fixed arena, decoded text in a
// fixed byte arena, and attribute values are ranges into the original page
// source.  It accepts malformed input (unclosed tags, stray '<', truncated
// attributes) and always returns a usable document tree.

use crate::style::Style;
use crate::util::{eq_ci, find_ci, parse_dec, trim};

pub const NONE: u16 = u16::MAX;

pub const KIND_ELEM: u8 = 0;
pub const KIND_TEXT: u8 = 1;

// tag ids
pub const T_ROOT: u8 = 0;
pub const T_HTML: u8 = 1;
pub const T_HEAD: u8 = 2;
pub const T_BODY: u8 = 3;
pub const T_TITLE: u8 = 4;
pub const T_STYLE: u8 = 5;
pub const T_SCRIPT: u8 = 6;
pub const T_H1: u8 = 7;
pub const T_H2: u8 = 8;
pub const T_H3: u8 = 9;
pub const T_H4: u8 = 10;
pub const T_H5: u8 = 11;
pub const T_H6: u8 = 12;
pub const T_P: u8 = 13;
pub const T_DIV: u8 = 14;
pub const T_SPAN: u8 = 15;
pub const T_A: u8 = 16;
pub const T_STRONG: u8 = 17;
pub const T_B: u8 = 18;
pub const T_EM: u8 = 19;
pub const T_I: u8 = 20;
pub const T_UL: u8 = 21;
pub const T_OL: u8 = 22;
pub const T_LI: u8 = 23;
pub const T_BR: u8 = 24;
pub const T_HR: u8 = 25;
pub const T_PRE: u8 = 26;
pub const T_CODE: u8 = 27;
pub const T_BLOCKQUOTE: u8 = 28;
pub const T_TABLE: u8 = 29;
pub const T_THEAD: u8 = 30;
pub const T_TBODY: u8 = 31;
pub const T_TR: u8 = 32;
pub const T_TD: u8 = 33;
pub const T_TH: u8 = 34;
pub const T_IMG: u8 = 35;
pub const T_META: u8 = 36;
pub const T_LINK: u8 = 37;
pub const T_SECTION: u8 = 38;
pub const T_HEADER: u8 = 39;
pub const T_FOOTER: u8 = 40;
pub const T_NAV: u8 = 41;
pub const T_MAIN: u8 = 42;
pub const T_ARTICLE: u8 = 43;
pub const T_ASIDE: u8 = 44;
pub const T_BUTTON: u8 = 45;
pub const T_BIG: u8 = 46;
pub const T_SMALL: u8 = 47;
pub const T_CENTER: u8 = 48;
pub const T_FIGURE: u8 = 49;
pub const T_FIGCAPTION: u8 = 50;
pub const T_FORM: u8 = 51;
pub const T_INPUT: u8 = 52;
pub const T_LABEL: u8 = 53;
pub const T_TT: u8 = 54;
pub const T_UNKNOWN: u8 = 55;

#[derive(Clone, Copy)]
pub struct Node {
    pub kind: u8,
    pub tag: u8,
    pub _pad0: u8,
    pub _pad1: u8,
    pub parent: u16,
    pub first: u16,
    pub last: u16,
    pub next: u16,
    pub text_off: u32,
    pub text_len: u32,
    pub class_off: u32,
    pub class_len: u16,
    pub id_off: u32,
    pub id_len: u16,
    pub href_off: u32,
    pub href_len: u16,
    pub src_off: u32,
    pub src_len: u16,
    pub alt_off: u32,
    pub alt_len: u16,
    pub aw: u16,
    pub ah: u16,
    pub aw_pct: u16,
    pub ah_pct: u16,
    pub style_off: u32,
    pub style_len: u16,
    pub style: Style,
}

impl Node {
    pub const fn empty() -> Self {
        Node {
            kind: KIND_ELEM,
            tag: T_UNKNOWN,
            _pad0: 0,
            _pad1: 0,
            parent: NONE,
            first: NONE,
            last: NONE,
            next: NONE,
            text_off: 0,
            text_len: 0,
            class_off: 0,
            class_len: 0,
            id_off: 0,
            id_len: 0,
            href_off: 0,
            href_len: 0,
            src_off: 0,
            src_len: 0,
            alt_off: 0,
            alt_len: 0,
            aw: 0,
            ah: 0,
            aw_pct: 0,
            ah_pct: 0,
            style_off: 0,
            style_len: 0,
            style: Style::blank(),
        }
    }
}

pub const MAX_STYLE_BLOCKS: usize = 8;
static mut STYLE_BLOCKS: [(u32, u32); MAX_STYLE_BLOCKS] = [(0, 0); MAX_STYLE_BLOCKS];
static mut STYLE_BLOCK_N: usize = 0;
static mut TITLE_BUF: [u8; 256] = [0; 256];
static mut TITLE_LEN: usize = 0;

pub fn style_blocks() -> &'static [(u32, u32)] {
    unsafe { &STYLE_BLOCKS[..STYLE_BLOCK_N] }
}

pub fn title() -> &'static [u8] {
    unsafe { &TITLE_BUF[..TITLE_LEN] }
}

fn lower(b: u8) -> u8 {
    b.to_ascii_lowercase()
}

pub fn tag_from_name(name: &[u8]) -> u8 {
    let n = name.len();
    match n {
        1 => match lower(name[0]) {
            b'a' => T_A,
            b'b' => T_B,
            b'i' => T_I,
            b'p' => T_P,
            _ => T_UNKNOWN,
        },
        2 => {
            let a = lower(name[0]);
            let b = lower(name[1]);
            match (a, b) {
                (b'h', b'r') => T_HR,
                (b'u', b'l') => T_UL,
                (b'o', b'l') => T_OL,
                (b'l', b'i') => T_LI,
                (b'b', b'r') => T_BR,
                (b't', b'd') => T_TD,
                (b't', b'h') => T_TH,
                (b't', b'r') => T_TR,
                (b'e', b'm') => T_EM,
                (b'h', b'1') => T_H1,
                (b'h', b'2') => T_H2,
                (b'h', b'3') => T_H3,
                (b'h', b'4') => T_H4,
                (b'h', b'5') => T_H5,
                (b'h', b'6') => T_H6,
                (b't', b't') => T_TT,
                _ => T_UNKNOWN,
            }
        }
        3 => match (lower(name[0]), lower(name[1]), lower(name[2])) {
            (b'd', b'i', b'v') => T_DIV,
            (b'p', b'r', b'e') => T_PRE,
            (b'i', b'm', b'g') => T_IMG,
            (b'n', b'a', b'v') => T_NAV,
            (b'b', b'i', b'g') => T_BIG,
            _ => T_UNKNOWN,
        },
        4 => match (lower(name[0]), lower(name[1]), lower(name[2]), lower(name[3])) {
            (b'h', b't', b'm', b'l') => T_HTML,
            (b'h', b'e', b'a', b'd') => T_HEAD,
            (b'b', b'o', b'd', b'y') => T_BODY,
            (b's', b'p', b'a', b'n') => T_SPAN,
            (b'c', b'o', b'd', b'e') => T_CODE,
            (b'l', b'i', b'n', b'k') => T_LINK,
            (b'm', b'e', b't', b'a') => T_META,
            (b'm', b'a', b'i', b'n') => T_MAIN,
            (b'f', b'o', b'r', b'm') => T_FORM,
            _ => T_UNKNOWN,
        },
        5 => match name {
            b"title" => T_TITLE,
            b"style" => T_STYLE,
            b"table" => T_TABLE,
            b"tbody" => T_TBODY,
            b"thead" => T_THEAD,
            b"small" => T_SMALL,
            b"label" => T_LABEL,
            b"input" => T_INPUT,
            _ => T_UNKNOWN,
        },
        6 => match name {
            b"script" => T_SCRIPT,
            b"strong" => T_STRONG,
            b"header" => T_HEADER,
            b"footer" => T_FOOTER,
            b"button" => T_BUTTON,
            b"center" => T_CENTER,
            b"figure" => T_FIGURE,
            b"aside" => T_ASIDE,
            _ => {
                if eq_ci(name, b"h1") {
                    T_H1
                } else {
                    T_UNKNOWN
                }
            }
        },
        7 => match name {
            b"section" => T_SECTION,
            b"article" => T_ARTICLE,
            _ => T_UNKNOWN,
        },
        10 => match name {
            b"blockquote" => T_BLOCKQUOTE,
            _ => T_UNKNOWN,
        },
        11 => match name {
            b"figcaption" => T_FIGCAPTION,
            _ => T_UNKNOWN,
        },
        _ => T_UNKNOWN,
    }
}

pub fn is_void(tag: u8) -> bool {
    matches!(tag, T_BR | T_HR | T_IMG | T_META | T_LINK | T_INPUT)
}

/// Tags that open a block box for the parser's implicit-close rules.
///
/// `T_IMG` is deliberately absent: an image is void phrasing content and must
/// not close an open `<p>`, otherwise an inline image cannot share its text
/// line.  (The default CSS still gives a bare `<img>` `display:block`.)
pub fn is_block_tag(tag: u8) -> bool {
    matches!(
        tag,
        T_HTML
            | T_BODY
            | T_DIV
            | T_P
            | T_H1
            | T_H2
            | T_H3
            | T_H4
            | T_H5
            | T_H6
            | T_UL
            | T_OL
            | T_LI
            | T_PRE
            | T_BLOCKQUOTE
            | T_TABLE
            | T_THEAD
            | T_TBODY
            | T_TR
            | T_TD
            | T_TH
            | T_HR
            | T_SECTION
            | T_HEADER
            | T_FOOTER
            | T_NAV
            | T_MAIN
            | T_ARTICLE
            | T_ASIDE
            | T_FIGURE
            | T_FIGCAPTION
            | T_FORM
            | T_CENTER
    )
}

fn is_heading(tag: u8) -> bool {
    (T_H1..=T_H6).contains(&tag)
}

#[derive(Clone, Copy)]
struct Attr {
    name_off: u32,
    name_len: u16,
    val_off: u32,
    val_len: u16,
}

impl Attr {
    const fn empty() -> Self {
        Attr {
            name_off: 0,
            name_len: 0,
            val_off: 0,
            val_len: 0,
        }
    }
}

pub struct ParseResult {
    pub count: usize,
    pub body: u16,
    pub root: u16,
}

struct Parser<'a> {
    src: &'a [u8],
    nodes: &'a mut [Node],
    n: usize,
    text: &'a mut [u8],
    text_n: usize,
    current: u16,
}

pub fn parse(
    src: &[u8],
    nodes: &mut [Node],
    text: &mut [u8],
) -> ParseResult {
    unsafe {
        STYLE_BLOCK_N = 0;
        TITLE_LEN = 0;
    }
    for node in nodes.iter_mut() {
        *node = Node::empty();
    }
    nodes[0].kind = KIND_ELEM;
    nodes[0].tag = T_ROOT;
    let mut p = Parser {
        src,
        nodes,
        n: 1,
        text,
        text_n: 0,
        current: 0,
    };
    p.run();
    let mut body = NONE;
    let mut i = 0usize;
    while i < p.n {
        if p.nodes[i].tag == T_BODY {
            body = i as u16;
            break;
        }
        i += 1;
    }
    if body == NONE {
        // No <body>: use <html>, else the root.
        i = 0;
        while i < p.n {
            if p.nodes[i].tag == T_HTML {
                body = i as u16;
                break;
            }
            i += 1;
        }
        if body == NONE {
            body = 0;
        }
    }
    ParseResult {
        count: p.n,
        body,
        root: 0,
    }
}

impl<'a> Parser<'a> {
    fn add_node(&mut self, kind: u8, tag: u8) -> Option<u16> {
        if self.n >= self.nodes.len() {
            return None;
        }
        let idx = self.n as u16;
        let parent = self.current;
        self.nodes[self.n] = Node::empty();
        self.nodes[self.n].kind = kind;
        self.nodes[self.n].tag = tag;
        self.nodes[self.n].parent = parent;
        if parent != NONE {
            let p = parent as usize;
            if self.nodes[p].last != NONE {
                let last = self.nodes[p].last as usize;
                self.nodes[last].next = idx;
            } else {
                self.nodes[p].first = idx;
            }
            self.nodes[p].last = idx;
        }
        self.n += 1;
        Some(idx)
    }

    fn attr(&self, attrs: &[Attr], name: &[u8]) -> Option<(u32, u16)> {
        for a in attrs {
            if a.name_len as usize == name.len()
                && eq_ci(&self.src[a.name_off as usize..a.name_off as usize + a.name_len as usize], name)
            {
                return Some((a.val_off, a.val_len));
            }
        }
        None
    }

    fn close_to(&mut self, tag: u8) {
        let mut cur = self.current;
        while cur != NONE && cur != 0 {
            if self.nodes[cur as usize].tag == tag {
                self.current = self.nodes[cur as usize].parent;
                return;
            }
            cur = self.nodes[cur as usize].parent;
        }
    }

    /// Close an open <p>/<li>/<tr>/<td>/<heading> before a sibling-style tag.
    fn implicit_close(&mut self, new_tag: u8) {
        let mut n = self.current;
        while n != NONE && n != 0 {
            let t = self.nodes[n as usize].tag;
            let close = if new_tag == T_LI {
                t == T_LI
            } else if new_tag == T_TR {
                t == T_TR
            } else if new_tag == T_TD || new_tag == T_TH {
                t == T_TD || t == T_TH
            } else if is_heading(new_tag) {
                is_heading(t)
            } else if new_tag == T_P || is_block_tag(new_tag) {
                t == T_P
            } else {
                false
            };
            if close {
                self.current = self.nodes[n as usize].parent;
                return;
            }
            if is_block_tag(t) && !matches!(t, T_LI) {
                // only P/heading/etc. are implicit-close candidates; a real
                // block boundary stops the search
                if !(new_tag == T_LI && t == T_UL) && !(new_tag == T_LI && t == T_OL) {
                    return;
                }
            }
            n = self.nodes[n as usize].parent;
        }
    }

    fn append_text(&mut self, decoded: &[u8]) -> usize {
        let space = self.text.len().saturating_sub(self.text_n);
        let n = decoded.len().min(space);
        if n > 0 {
            self.text[self.text_n..self.text_n + n].copy_from_slice(&decoded[..n]);
            self.text_n += n;
        }
        n
    }

    fn push_text(&mut self, raw: &[u8]) {
        if raw.is_empty() || self.current == NONE {
            return;
        }
        let cur_tag = self.nodes[self.current as usize].tag;
        if cur_tag == T_HEAD || cur_tag == T_TITLE || cur_tag == T_STYLE || cur_tag == T_SCRIPT {
            return;
        }
        let mut tmp = [0u8; 512];
        let mut used = 0usize;
        let mut i = 0usize;
        while i < raw.len() {
            let (adv, out) = decode_entity(&raw[i..]);
            let b = if adv > 0 { out } else { raw[i] };
            if used < tmp.len() {
                tmp[used] = b;
                used += 1;
            } else {
                self.flush_text(&tmp[..used]);
                used = 0;
                tmp[0] = b;
                used = 1;
            }
            i += if adv > 0 { adv } else { 1 };
        }
        if used > 0 {
            self.flush_text(&tmp[..used]);
        }
    }

    fn flush_text(&mut self, decoded: &[u8]) {
        if decoded.is_empty() {
            return;
        }
        // Collapse runs of whitespace once here (except in <pre> subtrees,
        // where layout preserves it because the node text is still raw).
        let off = self.text_n as u32;
        let n = self.append_text(decoded);
        if n == 0 {
            return;
        }
        if let Some(idx) = self.add_node(KIND_TEXT, T_UNKNOWN) {
            self.nodes[idx as usize].text_off = off;
            self.nodes[idx as usize].text_len = n as u32;
        }
    }

    fn run(&mut self) {
        let mut i = 0usize;
        let len = self.src.len();
        while i < len {
            if self.src[i] != b'<' {
                let start = i;
                while i < len && self.src[i] != b'<' {
                    i += 1;
                }
                self.push_text(&self.src[start..i]);
                continue;
            }
            if i + 1 >= len {
                self.push_text(b"<");
                break;
            }
            if self.src[i + 1] == b'!' {
                // comment or doctype
                if i + 3 < len && &self.src[i + 2..i + 4] == b"--" {
                    if let Some(rel) = find_ci(&self.src[i + 4..], b"-->") {
                        i = i + 4 + rel + 3;
                        continue;
                    }
                    break;
                }
                if let Some(rel) = self.src[i..].iter().position(|&b| b == b'>') {
                    i += rel + 1;
                    continue;
                }
                break;
            }
            if self.src[i + 1] == b'/' {
                let mut j = i + 2;
                let ns = j;
                while j < len && (self.src[j].is_ascii_alphanumeric() || self.src[j] == b'-') {
                    j += 1;
                }
                let tag = tag_from_name(&self.src[ns..j]);
                while j < len && self.src[j] != b'>' {
                    j += 1;
                }
                if j < len {
                    j += 1;
                }
                if tag != T_UNKNOWN {
                    self.close_to(tag);
                }
                i = j;
                continue;
            }
            if !(self.src[i + 1].is_ascii_alphabetic()) {
                self.push_text(b"<");
                i += 1;
                continue;
            }
            // opening tag
            let mut j = i + 1;
            let ns = j;
            while j < len && (self.src[j].is_ascii_alphanumeric() || self.src[j] == b'-') {
                j += 1;
            }
            let name = &self.src[ns..j];
            let tag = tag_from_name(name);
            let mut attrs = [Attr::empty(); 12];
            let mut nattr = 0usize;
            let mut self_close = false;
            while j < len {
                while j < len && matches!(self.src[j], b' ' | b'\t' | b'\r' | b'\n') {
                    j += 1;
                }
                if j >= len {
                    break;
                }
                if self.src[j] == b'>' {
                    j += 1;
                    break;
                }
                if self.src[j] == b'/' {
                    self_close = true;
                    j += 1;
                    continue;
                }
                let ans = j;
                while j < len
                    && !matches!(self.src[j], b'=' | b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
                {
                    j += 1;
                }
                let ane = j;
                while j < len && matches!(self.src[j], b' ' | b'\t' | b'\r' | b'\n') {
                    j += 1;
                }
                let mut voff = 0u32;
                let mut vlen = 0u16;
                if j < len && self.src[j] == b'=' {
                    j += 1;
                    while j < len && matches!(self.src[j], b' ' | b'\t' | b'\r' | b'\n') {
                        j += 1;
                    }
                    if j < len && (self.src[j] == b'"' || self.src[j] == b'\'') {
                        let q = self.src[j];
                        j += 1;
                        voff = j as u32;
                        while j < len && self.src[j] != q {
                            j += 1;
                        }
                        vlen = (j - voff as usize).min(u16::MAX as usize) as u16;
                        if j < len {
                            j += 1;
                        }
                    } else {
                        voff = j as u32;
                        while j < len
                            && !matches!(self.src[j], b' ' | b'\t' | b'\r' | b'\n' | b'>')
                        {
                            j += 1;
                        }
                        vlen = (j - voff as usize).min(u16::MAX as usize) as u16;
                    }
                }
                if nattr < attrs.len() && ane > ans {
                    attrs[nattr] = Attr {
                        name_off: ans as u32,
                        name_len: (ane - ans).min(u16::MAX as usize) as u16,
                        val_off: voff,
                        val_len: vlen,
                    };
                    nattr += 1;
                }
            }

            if tag == T_TITLE {
                if let Some(rel) = find_ci(&self.src[j..], b"</title") {
                    let end = j + rel;
                    let raw = &self.src[j..end];
                    unsafe {
                        let mut k = 0usize;
                        let mut x = 0usize;
                        while x < raw.len() && k < TITLE_BUF.len() {
                            let (adv, out) = decode_entity(&raw[x..]);
                            TITLE_BUF[k] = if adv > 0 { out } else { raw[x] };
                            k += 1;
                            x += if adv > 0 { adv } else { 1 };
                        }
                        TITLE_LEN = k;
                    }
                    if let Some(rel2) = self.src[end..].iter().position(|&b| b == b'>') {
                        j = end + rel2 + 1;
                    } else {
                        j = len;
                    }
                }
                i = j;
                continue;
            }
            if tag == T_STYLE {
                if let Some(rel) = find_ci(&self.src[j..], b"</style") {
                    let end = j + rel;
                    unsafe {
                        if STYLE_BLOCK_N < MAX_STYLE_BLOCKS {
                            STYLE_BLOCKS[STYLE_BLOCK_N] = (j as u32, (end - j) as u32);
                            STYLE_BLOCK_N += 1;
                        }
                    }
                    if let Some(rel2) = self.src[end..].iter().position(|&b| b == b'>') {
                        j = end + rel2 + 1;
                    } else {
                        j = len;
                    }
                }
                i = j;
                continue;
            }
            if tag == T_SCRIPT {
                if let Some(rel) = find_ci(&self.src[j..], b"</script") {
                    let end = j + rel;
                    if let Some(rel2) = self.src[end..].iter().position(|&b| b == b'>') {
                        j = end + rel2 + 1;
                    } else {
                        j = len;
                    }
                }
                i = j;
                continue;
            }
            if tag == T_META || tag == T_LINK {
                i = j;
                continue;
            }

            self.implicit_close(tag);
            if let Some(idx) = self.add_node(KIND_ELEM, tag) {
                let k = idx as usize;
                if let Some((o, l)) = self.attr(&attrs, b"class") {
                    self.nodes[k].class_off = o;
                    self.nodes[k].class_len = l;
                }
                if let Some((o, l)) = self.attr(&attrs, b"id") {
                    self.nodes[k].id_off = o;
                    self.nodes[k].id_len = l;
                }
                if let Some((o, l)) = self.attr(&attrs, b"href") {
                    self.nodes[k].href_off = o;
                    self.nodes[k].href_len = l;
                }
                if let Some((o, l)) = self.attr(&attrs, b"src") {
                    self.nodes[k].src_off = o;
                    self.nodes[k].src_len = l;
                }
                if let Some((o, l)) = self.attr(&attrs, b"alt") {
                    self.nodes[k].alt_off = o;
                    self.nodes[k].alt_len = l;
                }
                if let Some((o, l)) = self.attr(&attrs, b"width") {
                    let (px, pct) = parse_dim_attr(&self.src[o as usize..o as usize + l as usize]);
                    self.nodes[k].aw = px;
                    self.nodes[k].aw_pct = pct;
                }
                if let Some((o, l)) = self.attr(&attrs, b"height") {
                    let (px, pct) = parse_dim_attr(&self.src[o as usize..o as usize + l as usize]);
                    self.nodes[k].ah = px;
                    self.nodes[k].ah_pct = pct;
                }
                if let Some((o, l)) = self.attr(&attrs, b"style") {
                    self.nodes[k].style_off = o;
                    self.nodes[k].style_len = l;
                }
                if !is_void(tag) && !self_close {
                    self.current = idx;
                }
            }
            i = j;
            if tag == T_BODY || tag == T_HTML {
                // ensure subsequent content lives under body/html as usual
                // (no special handling needed: current is already the node)
            }
        }
    }
}

/// Parse an HTML `width`/`height` attribute.  Returns (pixels, percent);
/// non-numeric values (including `auto`) produce (0, 0), i.e. intrinsic size.
fn parse_dim_attr(v: &[u8]) -> (u16, u16) {
    let s = trim(v);
    if s.is_empty() {
        return (0, 0);
    }
    if s[s.len() - 1] == b'%' {
        if let Some(p) = parse_dec(&s[..s.len() - 1]) {
            return (0, p.clamp(0, 1000) as u16);
        }
        return (0, 0);
    }
    if let Some(p) = parse_dec(s) {
        return (p.clamp(0, 4096) as u16, 0);
    }
    (0, 0)
}

/// Decode one `&...;` entity at the start of `s`.  Returns (consumed, byte).
/// `(0, _)` means "not an entity, copy the byte verbatim".
fn decode_entity(s: &[u8]) -> (usize, u8) {
    if s.len() < 3 || s[0] != b'&' {
        return (0, 0);
    }
    let mut end = 1usize;
    while end < s.len() && end < 32 && s[end] != b';' && s[end] != b'<' && s[end] != b'&' {
        end += 1;
    }
    if end >= s.len() || s[end] != b';' {
        return (0, 0);
    }
    let body = &s[1..end];
    let out = if eq_ci(body, b"amp") {
        b'&'
    } else if eq_ci(body, b"lt") {
        b'<'
    } else if eq_ci(body, b"gt") {
        b'>'
    } else if eq_ci(body, b"quot") {
        b'"'
    } else if eq_ci(body, b"apos") {
        b'\''
    } else if eq_ci(body, b"nbsp") {
        b' '
    } else if eq_ci(body, b"middot") {
        b'*'
    } else if eq_ci(body, b"mdash") || eq_ci(body, b"ndash") {
        b'-'
    } else if eq_ci(body, b"hellip") {
        b'.'
    } else if eq_ci(body, b"copy") {
        b'c'
    } else if eq_ci(body, b"reg") {
        b'R'
    } else if eq_ci(body, b"trade") {
        b'T'
    } else if body.starts_with(b"#x") || body.starts_with(b"#X") {
        match crate::util::parse_hex(&body[2..]) {
            Some(v) => codepoint_to_ascii(v),
            None => return (0, 0),
        }
    } else if body.starts_with(b"#") {
        match crate::util::parse_dec(&body[1..]) {
            Some(v) => codepoint_to_ascii(v as u32),
            None => return (0, 0),
        }
    } else {
        return (0, 0);
    };
    (end + 1, out)
}

fn codepoint_to_ascii(v: u32) -> u8 {
    match v {
        0x20..=0x7e => v as u8,
        0xa0 => b' ',
        0x2013 | 0x2014 => b'-',
        0x2018 | 0x2019 => b'\'',
        0x201c | 0x201d => b'"',
        0x2022 => b'*',
        0x2026 => b'.',
        _ => b'?',
    }
}
