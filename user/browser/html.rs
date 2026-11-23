// HTML parsing for the native Ferrum browser engine.
//
// The tokenizer and tree builder are deliberately forgiving: malformed tags,
// misnested formatting elements, truncated attributes, bogus comments and EOF
// in the middle of a construct must never panic.  The output is a real DOM
// arena (`crate::dom::Dom`) with parent/child/sibling links; the flat `Node`
// record below is only the layout/paint projection built from that tree.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::dom::{self, Dom, NodeId, NONE_ID};
use crate::style::Style;
use crate::util::{eq_ci, parse_dec, parse_hex, trim};

pub const NONE: u16 = u16::MAX;

pub const KIND_ELEM: u8 = 0;
pub const KIND_TEXT: u8 = 1;

// Tag ids.  Unknown/custom elements use T_UNKNOWN and keep their real name in
// the DOM node; CSS tag matching and serialization use the name.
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
pub const T_TEXTAREA: u8 = 56;
pub const T_SELECT: u8 = 57;
pub const T_OPTION: u8 = 58;
pub const T_OPTGROUP: u8 = 59;
pub const T_BASE: u8 = 60;
pub const T_AREA: u8 = 61;
pub const T_EMBED: u8 = 62;
pub const T_SOURCE: u8 = 63;
pub const T_TRACK: u8 = 64;
pub const T_WBR: u8 = 65;
pub const T_TFOOT: u8 = 66;
pub const T_CAPTION: u8 = 67;
pub const T_COLGROUP: u8 = 68;
pub const T_COL: u8 = 69;
pub const T_DL: u8 = 70;
pub const T_DT: u8 = 71;
pub const T_DD: u8 = 72;
pub const T_DETAILS: u8 = 73;
pub const T_SUMMARY: u8 = 74;
pub const T_MARK: u8 = 75;
pub const T_U: u8 = 76;
pub const T_S: u8 = 77;
pub const T_SUB: u8 = 78;
pub const T_SUP: u8 = 79;
pub const T_INS: u8 = 80;
pub const T_DEL: u8 = 81;
pub const T_VIDEO: u8 = 82;
pub const T_AUDIO: u8 = 83;
pub const T_CANVAS: u8 = 84;
pub const T_IFRAME: u8 = 85;
pub const T_NOSCRIPT: u8 = 86;
pub const T_TEMPLATE: u8 = 87;
pub const T_XMP: u8 = 88;
pub const T_PLAINTEXT: u8 = 89;

/// Flat layout/paint projection of one DOM node.  Text and attribute values
/// live in caller-owned byte buffers; offsets never point into the source page
/// so DOM-created nodes serialize and lay out exactly like parsed ones.
#[derive(Clone, Copy)]
pub struct Node {
    pub kind: u8,
    pub tag: u8,
    pub parent: u16,
    pub first: u16,
    pub last: u16,
    pub next: u16,
    pub text_off: u32,
    pub text_len: u32,
    pub href_off: u32,
    pub href_len: u16,
    pub src_off: u32,
    pub src_len: u16,
    pub alt_off: u32,
    pub alt_len: u16,
    pub value_off: u32,
    pub value_len: u16,
    pub placeholder_off: u32,
    pub placeholder_len: u16,
    pub aw: u16,
    pub ah: u16,
    pub aw_pct: u16,
    pub ah_pct: u16,
    pub dom_id: u32,
    pub flags: u8,
    pub style: Style,
}

pub const F_CHECKED: u8 = 1;
pub const F_DISABLED: u8 = 2;
pub const F_INPUT: u8 = 4;
pub const F_BUTTON: u8 = 8;

impl Node {
    pub const fn empty() -> Self {
        Node {
            kind: KIND_ELEM,
            tag: T_UNKNOWN,
            parent: NONE,
            first: NONE,
            last: NONE,
            next: NONE,
            text_off: 0,
            text_len: 0,
            href_off: 0,
            href_len: 0,
            src_off: 0,
            src_len: 0,
            alt_off: 0,
            alt_len: 0,
            value_off: 0,
            value_len: 0,
            placeholder_off: 0,
            placeholder_len: 0,
            aw: 0,
            ah: 0,
            aw_pct: 0,
            ah_pct: 0,
            dom_id: NONE_ID,
            flags: 0,
            style: Style::blank(),
        }
    }
}

pub fn tag_from_name(name: &[u8]) -> u8 {
    let n = name.len();
    match n {
        1 => match lower(name[0]) {
            b'a' => T_A,
            b'b' => T_B,
            b'i' => T_I,
            b'p' => T_P,
            b's' => T_S,
            b'u' => T_U,
            _ => T_UNKNOWN,
        },
        2 => match (lower(name[0]), lower(name[1])) {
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
            (b'd', b'l') => T_DL,
            (b'd', b't') => T_DT,
            (b'd', b'd') => T_DD,
            _ => T_UNKNOWN,
        },
        3 => match (lower(name[0]), lower(name[1]), lower(name[2])) {
            (b'd', b'i', b'v') => T_DIV,
            (b'p', b'r', b'e') => T_PRE,
            (b'i', b'm', b'g') => T_IMG,
            (b'n', b'a', b'v') => T_NAV,
            (b'b', b'i', b'g') => T_BIG,
            (b's', b'u', b'b') => T_SUB,
            (b's', b'u', b'p') => T_SUP,
            (b'i', b'n', b's') => T_INS,
            (b'd', b'e', b'l') => T_DEL,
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
            (b'b', b'a', b's', b'e') => T_BASE,
            (b'a', b'r', b'e', b'a') => T_AREA,
            (b'm', b'a', b'r', b'k') => T_MARK,
            _ => T_UNKNOWN,
        },
        5 => match name {
            b"title" => T_TITLE,
            b"style" => T_STYLE,
            b"table" => T_TABLE,
            b"tbody" => T_TBODY,
            b"thead" => T_THEAD,
            b"tfoot" => T_TFOOT,
            b"small" => T_SMALL,
            b"label" => T_LABEL,
            b"input" => T_INPUT,
            b"embed" => T_EMBED,
            b"audio" => T_AUDIO,
            b"video" => T_VIDEO,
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
            b"option" => T_OPTION,
            b"select" => T_SELECT,
            b"source" => T_SOURCE,
            b"iframe" => T_IFRAME,
            b"canvas" => T_CANVAS,
            _ => T_UNKNOWN,
        },
        7 => match name {
            b"section" => T_SECTION,
            b"article" => T_ARTICLE,
            b"caption" => T_CAPTION,
            b"details" => T_DETAILS,
            b"summary" => T_SUMMARY,
            b"track" => T_TRACK,
            _ => T_UNKNOWN,
        },
        8 => match name {
            b"textarea" => T_TEXTAREA,
            b"optgroup" => T_OPTGROUP,
            b"colgroup" => T_COLGROUP,
            b"noscript" => T_NOSCRIPT,
            b"template" => T_TEMPLATE,
            _ => T_UNKNOWN,
        },
        9 => match name {
            b"plaintext" => T_PLAINTEXT,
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

/// Canonical lower-case name for a known tag id (used by DOM serialization,
/// UA defaults and diagnostics).  Unknown elements keep their stored name.
pub fn tag_name(tag: u8) -> &'static str {
    match tag {
        T_ROOT => "#document",
        T_HTML => "html",
        T_HEAD => "head",
        T_BODY => "body",
        T_TITLE => "title",
        T_STYLE => "style",
        T_SCRIPT => "script",
        T_H1 => "h1",
        T_H2 => "h2",
        T_H3 => "h3",
        T_H4 => "h4",
        T_H5 => "h5",
        T_H6 => "h6",
        T_P => "p",
        T_DIV => "div",
        T_SPAN => "span",
        T_A => "a",
        T_STRONG => "strong",
        T_B => "b",
        T_EM => "em",
        T_I => "i",
        T_UL => "ul",
        T_OL => "ol",
        T_LI => "li",
        T_BR => "br",
        T_HR => "hr",
        T_PRE => "pre",
        T_CODE => "code",
        T_BLOCKQUOTE => "blockquote",
        T_TABLE => "table",
        T_THEAD => "thead",
        T_TBODY => "tbody",
        T_TR => "tr",
        T_TD => "td",
        T_TH => "th",
        T_IMG => "img",
        T_META => "meta",
        T_LINK => "link",
        T_SECTION => "section",
        T_HEADER => "header",
        T_FOOTER => "footer",
        T_NAV => "nav",
        T_MAIN => "main",
        T_ARTICLE => "article",
        T_ASIDE => "aside",
        T_BUTTON => "button",
        T_BIG => "big",
        T_SMALL => "small",
        T_CENTER => "center",
        T_FIGURE => "figure",
        T_FIGCAPTION => "figcaption",
        T_FORM => "form",
        T_INPUT => "input",
        T_LABEL => "label",
        T_TT => "tt",
        T_TEXTAREA => "textarea",
        T_SELECT => "select",
        T_OPTION => "option",
        T_OPTGROUP => "optgroup",
        T_BASE => "base",
        T_AREA => "area",
        T_EMBED => "embed",
        T_SOURCE => "source",
        T_TRACK => "track",
        T_WBR => "wbr",
        T_TFOOT => "tfoot",
        T_CAPTION => "caption",
        T_COLGROUP => "colgroup",
        T_COL => "col",
        T_DL => "dl",
        T_DT => "dt",
        T_DD => "dd",
        T_DETAILS => "details",
        T_SUMMARY => "summary",
        T_MARK => "mark",
        T_U => "u",
        T_S => "s",
        T_SUB => "sub",
        T_SUP => "sup",
        T_INS => "ins",
        T_DEL => "del",
        T_VIDEO => "video",
        T_AUDIO => "audio",
        T_CANVAS => "canvas",
        T_IFRAME => "iframe",
        T_NOSCRIPT => "noscript",
        T_TEMPLATE => "template",
        T_XMP => "xmp",
        T_PLAINTEXT => "plaintext",
        _ => "unknown",
    }
}

pub fn is_void(tag: u8) -> bool {
    matches!(
        tag,
        T_BR | T_HR | T_IMG | T_META | T_LINK | T_INPUT | T_BASE | T_AREA | T_EMBED
            | T_SOURCE | T_TRACK | T_WBR | T_COL
    )
}

pub fn is_raw_text(tag: u8) -> bool {
    matches!(tag, T_SCRIPT | T_STYLE | T_TITLE | T_TEXTAREA | T_XMP | T_PLAINTEXT)
}

/// Tags that open a block box for the parser's implicit-close rules.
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
            | T_TFOOT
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
            | T_DL
            | T_DT
            | T_DD
            | T_DETAILS
            | T_SUMMARY
            | T_CAPTION
    )
}

fn is_heading(tag: u8) -> bool {
    (T_H1..=T_H6).contains(&tag)
}

fn is_head_only(tag: u8) -> bool {
    matches!(tag, T_BASE | T_LINK | T_META | T_TITLE | T_STYLE | T_SCRIPT | T_NOSCRIPT | T_TEMPLATE)
}

#[inline]
fn lower(b: u8) -> u8 {
    b.to_ascii_lowercase()
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c)
}

/// Decode character references into an ASCII-approximated string.  The console
/// font is an 8x16 Latin glyph set, so codepoints outside printable ASCII are
/// mapped to a readable equivalent (or `?`) instead of being dropped.
pub fn decode_entities(raw: &[u8]) -> String {
    let mut out = String::new();
    decode_entities_into(&mut out, raw);
    out
}

pub fn decode_entities_into(out: &mut String, raw: &[u8]) {
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] != b'&' {
            push_byte(out, raw[i]);
            i += 1;
            continue;
        }
        let mut end = i + 1;
        while end < raw.len() && end < i + 34 && raw[end] != b';' && raw[end] != b'<' && raw[end] != b'&' {
            end += 1;
        }
        if end >= raw.len() || raw[end] != b';' {
            push_byte(out, b'&');
            i += 1;
            continue;
        }
        let body = &raw[i + 1..end];
        if let Some(b) = named_entity(body) {
            push_byte(out, b);
            i = end + 1;
            continue;
        }
        if body.starts_with(b"#x") || body.starts_with(b"#X") {
            if let Some(v) = parse_hex(&body[2..]) {
                push_byte(out, codepoint_to_ascii(v));
                i = end + 1;
                continue;
            }
        } else if body.starts_with(b"#") {
            if let Some(v) = parse_dec(&body[1..]) {
                push_byte(out, codepoint_to_ascii(v as u32));
                i = end + 1;
                continue;
            }
        }
        // Unknown reference: keep the source text, matching HTML's forgiving
        // treatment of a bare ampersand.
        push_byte(out, b'&');
        i += 1;
    }
}

fn push_byte(out: &mut String, b: u8) {
    if b >= 0x20 && b != 0x7f {
        out.push(b as char);
    } else if b == b'\n' || b == b'\t' || b == b'\r' {
        out.push(b as char);
    }
}

fn named_entity(body: &[u8]) -> Option<u8> {
    let b = if eq_ci(body, b"amp") {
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
    } else if eq_ci(body, b"ensp") || eq_ci(body, b"emsp") || eq_ci(body, b"thinsp") {
        b' '
    } else if eq_ci(body, b"middot") || eq_ci(body, b"bull") {
        b'*'
    } else if eq_ci(body, b"mdash") || eq_ci(body, b"ndash") || eq_ci(body, b"minus") {
        b'-'
    } else if eq_ci(body, b"hellip") {
        b'.'
    } else if eq_ci(body, b"copy") {
        b'c'
    } else if eq_ci(body, b"reg") {
        b'R'
    } else if eq_ci(body, b"trade") {
        b'T'
    } else if eq_ci(body, b"lsquo") || eq_ci(body, b"rsquo") {
        b'\''
    } else if eq_ci(body, b"ldquo") || eq_ci(body, b"rdquo") {
        b'"'
    } else if eq_ci(body, b"laquo") {
        b'<'
    } else if eq_ci(body, b"raquo") {
        b'>'
    } else if eq_ci(body, b"times") {
        b'x'
    } else if eq_ci(body, b"divide") || eq_ci(body, b"sol") {
        b'/'
    } else if eq_ci(body, b"plusmn") {
        b'+'
    } else if eq_ci(body, b"deg") {
        b'^'
    } else if eq_ci(body, b"micro") {
        b'u'
    } else if eq_ci(body, b"para") || eq_ci(body, b"sect") {
        b'#'
    } else if eq_ci(body, b"frac12") {
        b'1'
    } else if eq_ci(body, b"frac14") {
        b'1'
    } else if eq_ci(body, b"frac34") {
        b'3'
    } else if eq_ci(body, b"euro") {
        b'E'
    } else if eq_ci(body, b"pound") {
        b'L'
    } else if eq_ci(body, b"yen") {
        b'Y'
    } else if eq_ci(body, b"cent") {
        b'c'
    } else if eq_ci(body, b"larr") {
        b'<'
    } else if eq_ci(body, b"rarr") {
        b'>'
    } else if eq_ci(body, b"uarr") {
        b'^'
    } else if eq_ci(body, b"darr") {
        b'v'
    } else if eq_ci(body, b"check") {
        b'v'
    } else if eq_ci(body, b"cross") {
        b'x'
    } else {
        return None;
    };
    Some(b)
}

fn codepoint_to_ascii(v: u32) -> u8 {
    match v {
        0x20..=0x7e => v as u8,
        0xa0 => b' ',
        0x2013 | 0x2014 | 0x2212 => b'-',
        0x2018 | 0x2019 | 0x2032 => b'\'',
        0x201c | 0x201d | 0x2033 => b'"',
        0x2022 | 0x00b7 => b'*',
        0x2026 => b'.',
        0x00a9 => b'c',
        0x00ae => b'R',
        0x2122 => b'T',
        0x00b0 => b'^',
        0x00b1 => b'+',
        0x00d7 => b'x',
        0x00f7 => b'/',
        0x2190 => b'<',
        0x2192 => b'>',
        0x2191 => b'^',
        0x2193 => b'v',
        _ => b'?',
    }
}

/// Parse an HTML `width`/`height` attribute.  Returns (pixels, percent);
/// non-numeric values (including `auto`) produce (0, 0), i.e. intrinsic size.
pub fn parse_dim_attr(v: &[u8]) -> (u16, u16) {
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

pub struct ParseResult {
    pub count: usize,
    pub body: NodeId,
    pub root: NodeId,
}

/// Parse a standalone document.  The DOM is reset and given the implicit
/// `html`/`head`/`body` skeleton (an explicit `<html>`/`<head>`/`<body>` merges
/// attributes into those nodes rather than duplicating them).
pub fn parse(src: &[u8], dom: &mut Dom) -> ParseResult {
    let (root, html, head, body) = dom.begin_document();
    let mut b = Builder {
        dom,
        stack: Vec::new(),
        fragment: false,
        head_node: head,
        body_node: body,
        html_node: html,
        in_body: false,
    };
    b.stack.push(root);
    b.stack.push(html);
    b.stack.push(head);
    b.run(src);
    let count = dom.node_count();
    ParseResult { count, body, root }
}

/// Parse an HTML fragment into `parent` (used by `innerHTML`).  Existing
/// children are expected to have been removed by the caller.
pub fn parse_fragment(src: &[u8], dom: &mut Dom, parent: NodeId) {
    let mut b = Builder {
        dom,
        stack: Vec::new(),
        fragment: true,
        head_node: NONE_ID,
        body_node: NONE_ID,
        html_node: NONE_ID,
        in_body: true,
    };
    b.stack.push(parent);
    b.run(src);
}

struct Builder<'a> {
    dom: &'a mut Dom,
    stack: Vec<NodeId>,
    fragment: bool,
    head_node: NodeId,
    body_node: NodeId,
    html_node: NodeId,
    in_body: bool,
}

#[derive(Clone)]
struct Attr {
    name: String,
    value: String,
}

impl<'a> Builder<'a> {
    fn current(&self) -> NodeId {
        *self.stack.last().unwrap_or(&NONE_ID)
    }

    fn current_tag(&self) -> u8 {
        let id = self.current();
        if id == NONE_ID {
            T_UNKNOWN
        } else {
            self.dom.node(id).map(|n| n.tag).unwrap_or(T_UNKNOWN)
        }
    }

    fn switch_body(&mut self) {
        if self.fragment || self.in_body || self.body_node == NONE_ID {
            self.in_body = true;
            return;
        }
        self.in_body = true;
        self.stack.truncate(1);
        if self.html_node != NONE_ID {
            self.stack.push(self.html_node);
        }
        self.stack.push(self.body_node);
    }

    fn switch_head(&mut self) {
        if self.fragment || self.head_node == NONE_ID {
            return;
        }
        self.stack.truncate(1);
        if self.html_node != NONE_ID {
            self.stack.push(self.html_node);
        }
        self.stack.push(self.head_node);
    }

    fn pop_until(&mut self, idx: usize) {
        if idx + 1 <= self.stack.len() {
            self.stack.truncate(idx);
        }
    }

    fn find_open(&self, name: &[u8]) -> Option<usize> {
        let mut i = self.stack.len();
        while i > 1 {
            i -= 1;
            let id = self.stack[i];
            if let Some(n) = self.dom.node(id) {
                if n.name.len() == name.len() && eq_ci(n.name.as_bytes(), name) {
                    return Some(i);
                }
            }
        }
        None
    }

    fn find_open_tag(&self, tag: u8) -> Option<usize> {
        let mut i = self.stack.len();
        while i > 1 {
            i -= 1;
            if self.dom.node(self.stack[i]).map(|n| n.tag) == Some(tag) {
                return Some(i);
            }
        }
        None
    }

    fn close_name(&mut self, name: &[u8]) {
        if let Some(i) = self.find_open(name) {
            self.pop_until(i);
        }
    }

    fn close_tag(&mut self, tag: u8) {
        if let Some(i) = self.find_open_tag(tag) {
            self.pop_until(i);
        }
    }

    fn close_p(&mut self) {
        let mut i = self.stack.len();
        while i > 1 {
            i -= 1;
            let t = self.dom.node(self.stack[i]).map(|n| n.tag).unwrap_or(T_UNKNOWN);
            if t == T_P {
                self.pop_until(i);
                return;
            }
            if matches!(t, T_TABLE | T_TD | T_TH | T_CAPTION | T_HTML | T_BODY) {
                return;
            }
        }
    }

    fn implicit_close(&mut self, tag: u8) {
        if tag == T_LI {
            let mut i = self.stack.len();
            while i > 1 {
                i -= 1;
                let t = self.dom.node(self.stack[i]).map(|n| n.tag).unwrap_or(T_UNKNOWN);
                if t == T_LI {
                    self.pop_until(i);
                    break;
                }
                if matches!(t, T_UL | T_OL | T_TABLE | T_TD | T_TH | T_BODY | T_HTML) {
                    break;
                }
            }
        } else if tag == T_DT || tag == T_DD {
            let mut i = self.stack.len();
            while i > 1 {
                i -= 1;
                let t = self.dom.node(self.stack[i]).map(|n| n.tag).unwrap_or(T_UNKNOWN);
                if t == T_DT || t == T_DD {
                    self.pop_until(i);
                    break;
                }
                if matches!(t, T_DL | T_BODY | T_HTML) {
                    break;
                }
            }
        } else if tag == T_TR {
            if let Some(i) = self.find_open_tag(T_TR) {
                self.pop_until(i);
            }
            if let Some(i) = self.find_open_tag(T_TD) {
                self.pop_until(i);
            }
            if let Some(i) = self.find_open_tag(T_TH) {
                self.pop_until(i);
            }
        } else if tag == T_TD || tag == T_TH {
            for t in [T_TD, T_TH] {
                if let Some(i) = self.find_open_tag(t) {
                    self.pop_until(i);
                }
            }
        } else if tag == T_THEAD || tag == T_TBODY || tag == T_TFOOT {
            for t in [T_TD, T_TH, T_TR, T_THEAD, T_TBODY, T_TFOOT] {
                if let Some(i) = self.find_open_tag(t) {
                    self.pop_until(i);
                }
            }
        } else if tag == T_OPTION {
            if let Some(i) = self.find_open_tag(T_OPTION) {
                self.pop_until(i);
            }
        } else if tag == T_OPTGROUP {
            if let Some(i) = self.find_open_tag(T_OPTION) {
                self.pop_until(i);
            }
            if let Some(i) = self.find_open_tag(T_OPTGROUP) {
                self.pop_until(i);
            }
        } else if is_heading(tag) {
            for t in T_H1..=T_H6 {
                if let Some(i) = self.find_open_tag(t) {
                    self.pop_until(i);
                }
            }
        }
        if tag == T_P || is_block_tag(tag) || is_heading(tag) {
            self.close_p();
        }
        if tag == T_A {
            if let Some(i) = self.find_open_tag(T_A) {
                self.pop_until(i);
            }
        }
    }

    fn table_parent(&mut self, tag: u8) -> NodeId {
        let cur = self.current();
        let cur_tag = self.current_tag();
        if matches!(tag, T_TD | T_TH) {
            if cur_tag == T_TABLE || matches!(cur_tag, T_TBODY | T_THEAD | T_TFOOT) {
                if cur_tag == T_TABLE {
                    let tbody = self
                        .dom
                        .create_element(Some(T_TBODY), b"tbody")
                        .unwrap_or(cur);
                    let _ = self.dom.append_child(cur, tbody);
                    self.stack.push(tbody);
                }
                let section = self.current();
                let tr = self.dom.create_element(Some(T_TR), b"tr").unwrap_or(section);
                let _ = self.dom.append_child(section, tr);
                self.stack.push(tr);
                return tr;
            }
        } else if tag == T_TR && cur_tag == T_TABLE {
            let tbody = self
                .dom
                .create_element(Some(T_TBODY), b"tbody")
                .unwrap_or(cur);
            let _ = self.dom.append_child(cur, tbody);
            self.stack.push(tbody);
            return tbody;
        } else if tag == T_COL && cur_tag == T_TABLE {
            let cg = self
                .dom
                .create_element(Some(T_COLGROUP), b"colgroup")
                .unwrap_or(cur);
            let _ = self.dom.append_child(cur, cg);
            self.stack.push(cg);
            return cg;
        }
        cur
    }

    fn insert_element(&mut self, tag: u8, name: &str, attrs: &[Attr], self_closing: bool) -> NodeId {
        // Special structural elements.
        if !self.fragment {
            if tag == T_HTML {
                for a in attrs {
                    if self.dom.attr(self.html_node, &a.name).is_none() {
                        let _ = self.dom.set_attr(self.html_node, &a.name, &a.value);
                    }
                }
                self.stack.truncate(1);
                self.stack.push(self.html_node);
                self.in_body = false;
                return self.html_node;
            }
            if tag == T_HEAD {
                self.switch_head();
                for a in attrs {
                    if self.dom.attr(self.head_node, &a.name).is_none() {
                        let _ = self.dom.set_attr(self.head_node, &a.name, &a.value);
                    }
                }
                return self.head_node;
            }
            if tag == T_BODY {
                for a in attrs {
                    if self.dom.attr(self.body_node, &a.name).is_none() {
                        let _ = self.dom.set_attr(self.body_node, &a.name, &a.value);
                    }
                }
                self.switch_body();
                return self.body_node;
            }
            if self.current() == self.head_node && !is_head_only(tag) && tag != T_HTML {
                self.switch_body();
            }
        }

        self.implicit_close(tag);
        let parent = if matches!(tag, T_TR | T_TD | T_TH | T_COL) {
            self.table_parent(tag)
        } else {
            self.current()
        };

        let node = match self.dom.create_element(if tag == T_UNKNOWN { None } else { Some(tag) }, name.as_bytes()) {
            Some(n) => n,
            None => return NONE_ID,
        };
        for a in attrs {
            let _ = self.dom.set_attr(node, &a.name, &a.value);
        }
        let _ = self.dom.append_child(parent, node);
        if !is_void(tag) && !self_closing {
            self.stack.push(node);
        } else if tag == T_INPUT || tag == T_TEXTAREA || tag == T_SELECT || tag == T_OPTION {
            // Form value initialisation is done by the DOM on demand.
        }
        node
    }

    fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.fragment && self.current() == self.head_node {
            let has_non_ws = text.as_bytes().iter().any(|&b| !is_space(b));
            if !has_non_ws {
                return;
            }
            self.switch_body();
        }
        if self.current() == NONE_ID {
            return;
        }
        if let Some(last) = self.dom.last_child(self.current()) {
            if self.dom.node(last).map(|n| n.kind) == Some(dom::KIND_TEXT) {
                let _ = self.dom.append_text(last, text);
                return;
            }
        }
        if let Some(t) = self.dom.create_text(text) {
            let _ = self.dom.append_child(self.current(), t);
        }
    }

    fn insert_raw(&mut self, tag: u8, name: &str, attrs: &[Attr], raw: &[u8]) -> NodeId {
        if !self.fragment && self.current() == self.head_node && !is_head_only(tag) {
            self.switch_body();
        }
        let parent = self.current();
        let node = match self.dom.create_element(if tag == T_UNKNOWN { None } else { Some(tag) }, name.as_bytes()) {
            Some(n) => n,
            None => return NONE_ID,
        };
        for a in attrs {
            let _ = self.dom.set_attr(node, &a.name, &a.value);
        }
        let text = if tag == T_TITLE || tag == T_TEXTAREA {
            decode_entities(raw)
        } else {
            let mut s = String::new();
            for &b in raw {
                s.push(b as char);
            }
            s
        };
        if !text.is_empty() {
            if let Some(t) = self.dom.create_text(&text) {
                let _ = self.dom.append_child(node, t);
            }
        }
        let _ = self.dom.append_child(parent, node);
        node
    }

    fn insert_comment(&mut self, text: &str) {
        if self.current() == NONE_ID {
            return;
        }
        if let Some(c) = self.dom.create_comment(text) {
            let _ = self.dom.append_child(self.current(), c);
        }
    }

    fn insert_doctype(&mut self, name: &str) {
        if self.fragment {
            return;
        }
        if let Some(d) = self.dom.create_doctype(name) {
            let root = self.dom.document_id();
            let html = self.html_node;
            let _ = self.dom.insert_before(root, d, html);
        }
    }

    fn run(&mut self, src: &[u8]) {
        let mut i = 0usize;
        let len = src.len();
        while i < len {
            if src[i] != b'<' {
                let start = i;
                while i < len && src[i] != b'<' {
                    i += 1;
                }
                let txt = decode_entities(&src[start..i]);
                self.insert_text(&txt);
                continue;
            }
            if i + 1 >= len {
                self.insert_text("<");
                break;
            }
            if src[i + 1] == b'!' {
                if i + 3 < len && &src[i + 2..i + 4] == b"--" {
                    // comment
                    let start = i + 4;
                    if let Some(rel) = crate::util::find(&src[start..], b"-->") {
                        let body = &src[start..start + rel];
                        let mut s = String::new();
                        for &b in body {
                            s.push(b as char);
                        }
                        self.insert_comment(&s);
                        i = start + rel + 3;
                    } else {
                        let mut s = String::new();
                        for &b in &src[start..] {
                            s.push(b as char);
                        }
                        self.insert_comment(&s);
                        break;
                    }
                    continue;
                }
                // doctype / bogus declaration
                let mut j = i + 2;
                while j < len && src[j] != b'>' {
                    j += 1;
                }
                let body = trim(&src[i + 2..j.min(len)]);
                if body.len() >= 7 && eq_ci(&body[..7], b"doctype") {
                    let name = trim(&body[7..]);
                    let n = name.split(|&b| is_space(b)).next().unwrap_or(b"html");
                    let mut s = String::new();
                    for &b in n {
                        s.push(b as char);
                    }
                    self.insert_doctype(&s);
                }
                i = if j < len { j + 1 } else { len };
                continue;
            }
            if src[i + 1] == b'?' {
                let mut j = i + 2;
                while j < len && src[j] != b'>' {
                    j += 1;
                }
                i = if j < len { j + 1 } else { len };
                continue;
            }
            if src[i + 1] == b'/' {
                let mut j = i + 2;
                let ns = j;
                while j < len && !is_space(src[j]) && src[j] != b'>' && src[j] != b'/' {
                    j += 1;
                }
                let name = &src[ns..j];
                while j < len && src[j] != b'>' {
                    j += 1;
                }
                if j < len {
                    j += 1;
                }
                if !name.is_empty() {
                    if eq_ci(name, b"head") && !self.fragment {
                        self.switch_body();
                    } else if eq_ci(name, b"body") || eq_ci(name, b"html") {
                        // Keep the implicit body/html nodes alive; content after
                        // </body> still parses into body in forgiving mode.
                        if !self.fragment {
                            self.switch_body();
                        }
                    } else {
                        self.close_name(name);
                    }
                }
                i = j;
                continue;
            }
            if !src[i + 1].is_ascii_alphabetic() {
                self.insert_text("<");
                i += 1;
                continue;
            }

            // Opening tag.
            let mut j = i + 1;
            let ns = j;
            while j < len && (src[j].is_ascii_alphanumeric() || matches!(src[j], b'-' | b'_' | b':')) {
                j += 1;
            }
            if j == ns {
                self.insert_text("<");
                i += 1;
                continue;
            }
            let tag = tag_from_name(&src[ns..j]);
            let name = {
                let mut s = String::new();
                for &b in &src[ns..j] {
                    s.push(lower(b) as char);
                }
                s
            };
            let mut attrs: Vec<Attr> = Vec::new();
            let mut self_closing = false;
            let malformed_eof = loop {
                while j < len && is_space(src[j]) {
                    j += 1;
                }
                if j >= len {
                    break true;
                }
                if src[j] == b'>' {
                    j += 1;
                    break false;
                }
                if src[j] == b'/' {
                    self_closing = true;
                    j += 1;
                    continue;
                }
                let ans = j;
                while j < len
                    && !is_space(src[j])
                    && !matches!(src[j], b'=' | b'>' | b'/')
                {
                    j += 1;
                }
                let ane = j;
                while j < len && is_space(src[j]) {
                    j += 1;
                }
                let mut value: Vec<u8> = Vec::new();
                if j < len && src[j] == b'=' {
                    j += 1;
                    while j < len && is_space(src[j]) {
                        j += 1;
                    }
                    if j < len && (src[j] == b'"' || src[j] == b'\'') {
                        let q = src[j];
                        j += 1;
                        let vs = j;
                        while j < len && src[j] != q {
                            j += 1;
                        }
                        value.extend_from_slice(&src[vs..j]);
                        if j < len {
                            j += 1;
                        }
                    } else {
                        let vs = j;
                        while j < len && !is_space(src[j]) && src[j] != b'>' {
                            j += 1;
                        }
                        value.extend_from_slice(&src[vs..j]);
                    }
                }
                if ane > ans {
                    let mut an = String::new();
                    for &b in &src[ans..ane] {
                        an.push(lower(b) as char);
                    }
                    if !attrs.iter().any(|a: &Attr| a.name == an) {
                        let val = decode_entities(&value);
                        attrs.push(Attr { name: an, value: val });
                    }
                }
            };
            i = j;
            let _ = malformed_eof;

            if is_raw_text(tag) {
                let end_name = tag_name(tag);
                let mut close = None;
                let mut k = j;
                while k + 2 <= len {
                    if src[k] == b'<' && src[k + 1] == b'/' {
                        let mut p = k + 2;
                        let mut q = 0usize;
                        while p < len && q < end_name.len() && lower(src[p]) == end_name.as_bytes()[q] {
                            p += 1;
                            q += 1;
                        }
                        if q == end_name.len()
                            && (p >= len || is_space(src[p]) || src[p] == b'>' || src[p] == b'/')
                        {
                            close = Some((k, p));
                            break;
                        }
                    }
                    k += 1;
                }
                let (raw_end, tag_end) = if let Some((cstart, mut p)) = close {
                    while p < len && src[p] != b'>' {
                        p += 1;
                    }
                    if p < len {
                        p += 1;
                    }
                    (cstart, p)
                } else {
                    (len, len)
                };
                self.insert_raw(tag, &name, &attrs, &src[j..raw_end]);
                i = tag_end;
                if tag == T_PLAINTEXT {
                    break;
                }
                continue;
            }

            self.insert_element(tag, &name, &attrs, self_closing);
        }
        // EOF: the tree is already linked; truncate the open-element stack.
        self.stack.truncate(1);
    }
}
