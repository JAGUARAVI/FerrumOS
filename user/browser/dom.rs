// A real, mutable DOM for the native Ferrum browser engine.
//
// The arena is heap-backed (the browser already links the native brk allocator
// for rustls).  Node ids are stable u32 indices; every operation is bounds
// checked and malformed pages, cycles, detached fragments and overflowing
// pages degrade to a safe no-op instead of a panic.
//
// The DOM is the single source of truth for scripts, CSS selectors and events.
// `flatten()` projects it onto the simpler `html::Node` records consumed by the
// paint/layout engine, so layout never has to know about heap strings.

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::html;
use crate::html::Node;
use crate::style::{Style, DISPLAY_NONE};
use crate::util::eq_ci;

pub type NodeId = u32;
pub const NONE_ID: NodeId = u32::MAX;

fn is_stylesheet(n: &DomNode) -> bool {
    n.attr("rel")
        .map(|rel| {
            rel.split_ascii_whitespace()
                .any(|token| eq_ci(token.as_bytes(), b"stylesheet"))
        })
        .unwrap_or(false)
}

pub const KIND_DOCUMENT: u8 = 0;
pub const KIND_ELEMENT: u8 = 1;
pub const KIND_TEXT: u8 = 2;
pub const KIND_COMMENT: u8 = 3;
pub const KIND_DOCTYPE: u8 = 4;
pub const KIND_FRAGMENT: u8 = 5;

pub const MAX_NODES: usize = 8192;
pub const MAX_TEXT: usize = 4 * 1024 * 1024;

#[derive(Clone)]
pub struct Attr {
    pub name: String,
    pub value: String,
}

#[derive(Clone)]
pub struct DomNode {
    pub kind: u8,
    pub tag: u8,
    pub name: String,
    pub attrs: Vec<Attr>,
    pub parent: NodeId,
    pub first: NodeId,
    pub last: NodeId,
    pub next: NodeId,
    pub prev: NodeId,
    /// Text content for text/comment/doctype nodes; empty for elements.
    pub text: String,
    /// Form-control value property (input/textarea/select).  `None` means the
    /// value still comes from the attribute/content.
    pub value: Option<String>,
    pub checked: bool,
    pub selected: bool,
    pub style: Style,
}

impl DomNode {
    fn new(kind: u8, tag: u8, name: String) -> Self {
        DomNode {
            kind,
            tag,
            name,
            attrs: Vec::new(),
            parent: NONE_ID,
            first: NONE_ID,
            last: NONE_ID,
            next: NONE_ID,
            prev: NONE_ID,
            text: String::new(),
            value: None,
            checked: false,
            selected: false,
            style: Style::blank(),
        }
    }

    pub fn is_element(&self) -> bool {
        self.kind == KIND_ELEMENT
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
            .map(|a| a.value.as_str())
    }
}

pub struct Dom {
    nodes: Vec<DomNode>,
    document: NodeId,
    html: NodeId,
    head: NodeId,
    body: NodeId,
}

impl Dom {
    pub fn new() -> Self {
        let mut d = Dom {
            nodes: Vec::new(),
            document: NONE_ID,
            html: NONE_ID,
            head: NONE_ID,
            body: NONE_ID,
        };
        d.reset_empty();
        d
    }

    fn reset_empty(&mut self) {
        self.nodes.clear();
        self.document = NONE_ID;
        self.html = NONE_ID;
        self.head = NONE_ID;
        self.body = NONE_ID;
        self.document = self.alloc(KIND_DOCUMENT, html::T_ROOT, String::from("#document"));
    }

    /// Reset to an empty document.  Returns (document, html, head, body).
    pub fn begin_document(&mut self) -> (NodeId, NodeId, NodeId, NodeId) {
        self.reset_empty();
        let doc = self.document;
        let html = self
            .create_element(Some(html::T_HTML), b"html")
            .unwrap_or(NONE_ID);
        let head = self
            .create_element(Some(html::T_HEAD), b"head")
            .unwrap_or(NONE_ID);
        let body = self
            .create_element(Some(html::T_BODY), b"body")
            .unwrap_or(NONE_ID);
        let _ = self.append_child(doc, html);
        let _ = self.append_child(html, head);
        let _ = self.append_child(html, body);
        self.html = html;
        self.head = head;
        self.body = body;
        (doc, html, head, body)
    }

    pub fn document_id(&self) -> NodeId {
        self.document
    }
    pub fn html_id(&self) -> NodeId {
        self.html
    }
    pub fn head_id(&self) -> NodeId {
        self.head
    }
    pub fn body_id(&self) -> NodeId {
        self.body
    }
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }
    pub fn node(&self, id: NodeId) -> Option<&DomNode> {
        if id == NONE_ID {
            None
        } else {
            self.nodes.get(id as usize)
        }
    }
    pub fn node_mut(&mut self, id: NodeId) -> Option<&mut DomNode> {
        if id == NONE_ID {
            None
        } else {
            self.nodes.get_mut(id as usize)
        }
    }

    fn alloc(&mut self, kind: u8, tag: u8, name: String) -> NodeId {
        if self.nodes.len() >= MAX_NODES {
            return NONE_ID;
        }
        let id = self.nodes.len() as NodeId;
        self.nodes.push(DomNode::new(kind, tag, name));
        id
    }

    pub fn create_element(&mut self, tag: Option<u8>, name: &[u8]) -> Option<NodeId> {
        let mut s = String::new();
        for &b in name {
            let b = b.to_ascii_lowercase();
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':') {
                s.push(b as char);
            }
        }
        if s.is_empty() {
            s.push_str("div");
        }
        let id = self.alloc(KIND_ELEMENT, tag.unwrap_or_else(|| html::tag_from_name(s.as_bytes())), s);
        if id == NONE_ID {
            None
        } else {
            Some(id)
        }
    }

    pub fn create_text(&mut self, text: &str) -> Option<NodeId> {
        let id = self.alloc(KIND_TEXT, html::T_UNKNOWN, String::new());
        if id == NONE_ID {
            return None;
        }
        if let Some(n) = self.nodes.get_mut(id as usize) {
            n.text.push_str(text);
        }
        Some(id)
    }

    pub fn create_comment(&mut self, text: &str) -> Option<NodeId> {
        let id = self.alloc(KIND_COMMENT, html::T_UNKNOWN, String::new());
        if id == NONE_ID {
            return None;
        }
        if let Some(n) = self.nodes.get_mut(id as usize) {
            n.text.push_str(text);
        }
        Some(id)
    }

    pub fn create_fragment(&mut self) -> Option<NodeId> {
        let id = self.alloc(KIND_FRAGMENT, html::T_UNKNOWN, String::from("#document-fragment"));
        if id == NONE_ID {
            None
        } else {
            Some(id)
        }
    }

    pub fn create_doctype(&mut self, name: &str) -> Option<NodeId> {
        let id = self.alloc(KIND_DOCTYPE, html::T_UNKNOWN, String::from("doctype"));
        if id == NONE_ID {
            return None;
        }
        if let Some(n) = self.nodes.get_mut(id as usize) {
            n.text.push_str(name);
        }
        Some(id)
    }

    pub fn last_child(&self, parent: NodeId) -> Option<NodeId> {
        self.node(parent).and_then(|n| {
            if n.last == NONE_ID {
                None
            } else {
                Some(n.last)
            }
        })
    }

    fn is_ancestor(&self, maybe_ancestor: NodeId, mut node: NodeId) -> bool {
        let mut guard = 0usize;
        while node != NONE_ID && guard < MAX_NODES {
            if node == maybe_ancestor {
                return true;
            }
            node = match self.node(node) {
                Some(n) => n.parent,
                None => NONE_ID,
            };
            guard += 1;
        }
        false
    }

    fn detach(&mut self, id: NodeId) {
        let parent = match self.node(id) {
            Some(n) => n.parent,
            None => return,
        };
        if parent == NONE_ID {
            return;
        }
        let (prev, next) = match self.node(id) {
            Some(n) => (n.prev, n.next),
            None => (NONE_ID, NONE_ID),
        };
        if prev != NONE_ID {
            if let Some(p) = self.node_mut(prev) {
                p.next = next;
            }
        } else if let Some(p) = self.node_mut(parent) {
            p.first = next;
        }
        if next != NONE_ID {
            if let Some(n) = self.node_mut(next) {
                n.prev = prev;
            }
        } else if let Some(p) = self.node_mut(parent) {
            p.last = prev;
        }
        if let Some(n) = self.node_mut(id) {
            n.parent = NONE_ID;
            n.next = NONE_ID;
            n.prev = NONE_ID;
        }
    }

    pub fn append_child(&mut self, parent: NodeId, child: NodeId) -> bool {
        self.insert_before(parent, child, NONE_ID)
    }

    /// Insert `child` before `reference` (or append when reference is not a
    /// direct child).  Rejects cycles and non-container parents.
    pub fn insert_before(&mut self, parent: NodeId, child: NodeId, reference: NodeId) -> bool {
        let pkind = match self.node(parent) {
            Some(p) => p.kind,
            None => return false,
        };
        if pkind == KIND_TEXT || pkind == KIND_COMMENT || pkind == KIND_DOCTYPE {
            return false;
        }
        if child == NONE_ID || child == parent || self.node(child).is_none() {
            return false;
        }
        if self.node(child).map(|n| n.kind) == Some(KIND_FRAGMENT) {
            let kids = self.child_nodes(child);
            let mut ok = false;
            for k in kids {
                ok |= self.insert_before(parent, k, reference);
            }
            return ok;
        }
        if self.is_ancestor(child, parent) {
            return false;
        }
        self.detach(child);
        let ref_ok = reference != NONE_ID
            && self
                .node(reference)
                .map(|r| r.parent == parent)
                .unwrap_or(false);
        let next = if ref_ok { reference } else { NONE_ID };
        let prev = if ref_ok {
            self.node(reference).map(|r| r.prev).unwrap_or(NONE_ID)
        } else {
            self.node(parent).map(|p| p.last).unwrap_or(NONE_ID)
        };
        {
            let c = match self.node_mut(child) {
                Some(c) => c,
                None => return false,
            };
            c.parent = parent;
            c.prev = prev;
            c.next = next;
        }
        if prev != NONE_ID {
            if let Some(p) = self.node_mut(prev) {
                p.next = child;
            }
        } else if let Some(p) = self.node_mut(parent) {
            p.first = child;
        }
        if next != NONE_ID {
            if let Some(n) = self.node_mut(next) {
                n.prev = child;
            }
        } else if let Some(p) = self.node_mut(parent) {
            p.last = child;
        }
        true
    }

    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) -> bool {
        let ok = self
            .node(child)
            .map(|c| c.parent == parent && parent != NONE_ID)
            .unwrap_or(false);
        if ok {
            self.detach(child);
        }
        ok
    }

    pub fn replace_child(&mut self, parent: NodeId, new_child: NodeId, old_child: NodeId) -> bool {
        if !self
            .node(old_child)
            .map(|c| c.parent == parent)
            .unwrap_or(false)
        {
            return false;
        }
        if !self.insert_before(parent, new_child, old_child) {
            return false;
        }
        self.detach(old_child);
        true
    }

    pub fn remove_children(&mut self, parent: NodeId) -> usize {
        let mut n = 0usize;
        loop {
            let first = match self.node(parent) {
                Some(p) if p.first != NONE_ID => p.first,
                _ => break,
            };
            if !self.remove_child(parent, first) {
                break;
            }
            n += 1;
            if n > MAX_NODES {
                break;
            }
        }
        n
    }

    pub fn clone_node(&mut self, id: NodeId, deep: bool) -> NodeId {
        self.clone_node_depth(id, deep, 0)
    }

    fn clone_node_depth(&mut self, id: NodeId, deep: bool, depth: usize) -> NodeId {
        if depth > 256 {
            return NONE_ID;
        }
        let src = match self.node(id) {
            Some(n) => n.clone(),
            None => return NONE_ID,
        };
        let new_id = self.alloc(src.kind, src.tag, src.name.clone());
        if new_id == NONE_ID {
            return NONE_ID;
        }
        if let Some(n) = self.node_mut(new_id) {
            n.attrs = src.attrs.clone();
            n.text = src.text.clone();
            n.value = src.value.clone();
            n.checked = src.checked;
            n.selected = src.selected;
        }
        if deep {
            let mut c = src.first;
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                let clone = self.clone_node_depth(c, true, depth + 1);
                if clone == NONE_ID {
                    break;
                }
                let _ = self.append_child(new_id, clone);
                c = self.node(c).map(|n| n.next).unwrap_or(NONE_ID);
                guard += 1;
            }
        }
        new_id
    }

    pub fn attr(&self, id: NodeId, name: &str) -> Option<&str> {
        self.node(id).and_then(|n| n.attr(name))
    }

    pub fn has_attr(&self, id: NodeId, name: &str) -> bool {
        self.attr(id, name).is_some()
    }

    pub fn set_attr(&mut self, id: NodeId, name: &str, value: &str) -> bool {
        let mut lower = String::new();
        for c in name.chars() {
            lower.push(c.to_ascii_lowercase());
        }
        if lower.is_empty() {
            return false;
        }
        let n = match self.node_mut(id) {
            Some(n) => n,
            None => return false,
        };
        if let Some(a) = n.attrs.iter_mut().find(|a| a.name == lower) {
            a.value.clear();
            a.value.push_str(value);
        } else {
            n.attrs.push(Attr {
                name: lower,
                value: String::from(value),
            });
        }
        true
    }

    pub fn remove_attr(&mut self, id: NodeId, name: &str) -> bool {
        let n = match self.node_mut(id) {
            Some(n) => n,
            None => return false,
        };
        let before = n.attrs.len();
        n.attrs.retain(|a| !a.name.eq_ignore_ascii_case(name));
        n.attrs.len() != before
    }

    pub fn attr_list(&self, id: NodeId) -> Vec<Attr> {
        self.node(id).map(|n| n.attrs.clone()).unwrap_or_default()
    }

    pub fn id_attr(&self, id: NodeId) -> &str {
        self.attr(id, "id").unwrap_or("")
    }

    pub fn class_list(&self, id: NodeId) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(v) = self.attr(id, "class") {
            for s in v.as_bytes().split(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c)) {
                if !s.is_empty() {
                    let mut x = String::new();
                    for &b in s {
                        x.push(b as char);
                    }
                    out.push(x);
                }
            }
        }
        out
    }

    pub fn has_class(&self, id: NodeId, class: &str) -> bool {
        self.class_list(id).iter().any(|c| c == class)
    }

    pub fn add_class(&mut self, id: NodeId, class: &str) -> bool {
        if class.is_empty() || self.has_class(id, class) {
            return false;
        }
        let mut v = self.attr(id, "class").unwrap_or("").to_string();
        if !v.is_empty() {
            v.push(' ');
        }
        v.push_str(class);
        self.set_attr(id, "class", &v)
    }

    pub fn remove_class(&mut self, id: NodeId, class: &str) -> bool {
        let classes = self.class_list(id);
        if !classes.iter().any(|c| c == class) {
            return false;
        }
        let mut out = String::new();
        for c in classes {
            if c != class {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&c);
            }
        }
        if out.is_empty() {
            self.remove_attr(id, "class")
        } else {
            self.set_attr(id, "class", &out)
        }
    }

    pub fn toggle_class(&mut self, id: NodeId, class: &str, force: Option<bool>) -> bool {
        let has = self.has_class(id, class);
        let want = force.unwrap_or(!has);
        if want && !has {
            self.add_class(id, class);
        } else if !want && has {
            self.remove_class(id, class);
        }
        want
    }

    pub fn append_text(&mut self, text_node: NodeId, text: &str) -> bool {
        let n = match self.node_mut(text_node) {
            Some(n) if n.kind == KIND_TEXT => n,
            _ => return false,
        };
        if n.text.len() >= MAX_TEXT {
            return false;
        }
        let room = MAX_TEXT.saturating_sub(n.text.len());
        let s = if text.len() > room {
            &text[..room]
        } else {
            text
        };
        n.text.push_str(s);
        true
    }

    pub fn text_content(&self, id: NodeId) -> String {
        let mut out = String::new();
        let mut stack = Vec::new();
        stack.push((id, 0usize));
        while let Some((nid, depth)) = stack.pop() {
            if depth > 512 || out.len() > 4 * 1024 * 1024 {
                break;
            }
            let n = match self.node(nid) {
                Some(n) => n,
                None => continue,
            };
            if n.kind == KIND_TEXT {
                out.push_str(&n.text);
                continue;
            }
            if n.kind == KIND_COMMENT || n.kind == KIND_DOCTYPE {
                continue;
            }
            let mut kids = Vec::new();
            let mut c = n.first;
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                kids.push(c);
                c = self.node(c).map(|x| x.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            for &k in kids.iter().rev() {
                stack.push((k, depth + 1));
            }
        }
        out
    }

    pub fn set_text_content(&mut self, id: NodeId, text: &str) {
        let kind = match self.node(id) {
            Some(n) => n.kind,
            None => return,
        };
        if kind == KIND_TEXT || kind == KIND_COMMENT {
            if let Some(n) = self.node_mut(id) {
                n.text.clear();
                n.text.push_str(text);
            }
            return;
        }
        if kind != KIND_ELEMENT && kind != KIND_DOCUMENT {
            return;
        }
        self.remove_children(id);
        if !text.is_empty() {
            if let Some(t) = self.create_text(text) {
                let _ = self.append_child(id, t);
            }
        }
    }

    pub fn inner_html(&self, id: NodeId) -> String {
        let mut out = String::new();
        let mut c = self.node(id).map(|n| n.first).unwrap_or(NONE_ID);
        let mut guard = 0usize;
        while c != NONE_ID && guard < MAX_NODES {
            let next = self.node(c).map(|n| n.next).unwrap_or(NONE_ID);
            self.serialize_into(c, &mut out, 0);
            c = next;
            guard += 1;
        }
        out
    }

    pub fn outer_html(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.serialize_into(id, &mut out, 0);
        out
    }

    pub fn set_inner_html(&mut self, id: NodeId, html_src: &str) {
        let kind = match self.node(id) {
            Some(n) => n.kind,
            None => return,
        };
        if kind != KIND_ELEMENT && kind != KIND_DOCUMENT {
            return;
        }
        self.remove_children(id);
        html::parse_fragment(html_src.as_bytes(), self, id);
    }

    fn serialize_into(&self, id: NodeId, out: &mut String, depth: usize) {
        if depth > 512 || out.len() > 4 * 1024 * 1024 {
            return;
        }
        let n = match self.node(id) {
            Some(n) => n,
            None => return,
        };
        match n.kind {
            KIND_TEXT => escape_text(out, &n.text),
            KIND_COMMENT => {
                out.push_str("<!--");
                out.push_str(&n.text);
                out.push_str("-->");
            }
            KIND_DOCTYPE => {
                out.push_str("<!doctype ");
                out.push_str(&n.text);
                out.push('>');
            }
            KIND_ELEMENT | KIND_DOCUMENT | KIND_FRAGMENT => {
                if n.kind == KIND_ELEMENT {
                    out.push('<');
                    if n.name.is_empty() {
                        out.push_str(html::tag_name(n.tag));
                    } else {
                        out.push_str(&n.name);
                    }
                    for a in &n.attrs {
                        out.push(' ');
                        out.push_str(&a.name);
                        out.push_str("=\"");
                        escape_attr(out, &a.value);
                        out.push('"');
                    }
                    if html::is_void(n.tag) {
                        out.push_str(">");
                    } else {
                        out.push('>');
                    }
                }
                let raw = n.tag == html::T_SCRIPT || n.tag == html::T_STYLE;
                let mut c = n.first;
                let mut guard = 0usize;
                while c != NONE_ID && guard < MAX_NODES {
                    let next = self.node(c).map(|x| x.next).unwrap_or(NONE_ID);
                    if raw {
                        if let Some(child) = self.node(c) {
                            if child.kind == KIND_TEXT {
                                out.push_str(&child.text);
                            } else {
                                self.serialize_into(c, out, depth + 1);
                            }
                        }
                    } else {
                        self.serialize_into(c, out, depth + 1);
                    }
                    c = next;
                    guard += 1;
                }
                if n.kind == KIND_ELEMENT && !html::is_void(n.tag) {
                    out.push_str("</");
                    if n.name.is_empty() {
                        out.push_str(html::tag_name(n.tag));
                    } else {
                        out.push_str(&n.name);
                    }
                    out.push('>');
                }
            }
            _ => {}
        }
    }

    pub fn title(&self) -> String {
        let mut stack = Vec::new();
        stack.push(self.document);
        while let Some(id) = stack.pop() {
            let n = match self.node(id) {
                Some(n) => n,
                None => continue,
            };
            if n.kind == KIND_ELEMENT && n.tag == html::T_TITLE {
                return self.text_content(id).trim().to_string();
            }
            let mut kids = Vec::new();
            let mut c = n.first;
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                kids.push(c);
                c = self.node(c).map(|x| x.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            for &k in kids.iter().rev() {
                stack.push(k);
            }
        }
        String::new()
    }

    pub fn style_sources(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = Vec::new();
        stack.push(self.document);
        while let Some(id) = stack.pop() {
            let n = match self.node(id) {
                Some(n) => n,
                None => continue,
            };
            if n.kind == KIND_ELEMENT && n.tag == html::T_STYLE {
                out.push(self.text_content(id));
                continue;
            }
            if n.kind == KIND_ELEMENT && n.tag == html::T_LINK && is_stylesheet(n) {
                let text = self.text_content(id);
                if !text.trim().is_empty() {
                    out.push(text);
                }
                continue;
            }
            let mut kids = Vec::new();
            let mut c = n.first;
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                kids.push(c);
                c = self.node(c).map(|x| x.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            for &k in kids.iter().rev() {
                stack.push(k);
            }
        }
        out
    }

    pub fn scripts(&self) -> Vec<(NodeId, String)> {
        let mut out = Vec::new();
        let mut stack = Vec::new();
        stack.push(self.document);
        while let Some(id) = stack.pop() {
            let n = match self.node(id) {
                Some(n) => n,
                None => continue,
            };
            if n.kind == KIND_ELEMENT && n.tag == html::T_SCRIPT {
                if n.attr("src").is_none() {
                    out.push((id, self.text_content(id)));
                }
                continue;
            }
            let mut kids = Vec::new();
            let mut c = n.first;
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                kids.push(c);
                c = self.node(c).map(|x| x.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            for &k in kids.iter().rev() {
                stack.push(k);
            }
        }
        out
    }

    /// Script elements with a non-empty `src`, in document order.  The
    /// browser fetches these synchronously before running the JS document.
    pub fn external_scripts(&self) -> Vec<(NodeId, String)> {
        let mut out = Vec::new();
        let mut stack = Vec::new();
        stack.push(self.document);
        while let Some(id) = stack.pop() {
            let n = match self.node(id) {
                Some(n) => n,
                None => continue,
            };
            if n.kind == KIND_ELEMENT && n.tag == html::T_SCRIPT {
                if let Some(src) = n.attr("src") {
                    if !src.trim().is_empty() {
                        out.push((id, src.to_string()));
                    }
                }
                continue;
            }
            let mut kids = Vec::new();
            let mut c = n.first;
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                kids.push(c);
                c = self.node(c).map(|x| x.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            for &k in kids.iter().rev() {
                stack.push(k);
            }
        }
        out
    }

    /// Replace a script element's external reference with fetched source.
    /// Removing `src` lets the existing JS document runner execute it.
    pub fn inline_script(&mut self, id: NodeId, source: &str) {
        self.remove_attr(id, "src");
        self.set_text_content(id, source);
    }

    /// Stylesheet links with a non-empty `href`, in document order.  The
    /// browser fetches these synchronously before scripts and the first
    /// cascade, matching its single-shot page model.
    pub fn external_stylesheets(&self) -> Vec<(NodeId, String)> {
        let mut out = Vec::new();
        let mut stack = Vec::new();
        stack.push(self.document);
        while let Some(id) = stack.pop() {
            let n = match self.node(id) {
                Some(n) => n,
                None => continue,
            };
            if n.kind == KIND_ELEMENT && n.tag == html::T_LINK {
                if is_stylesheet(n) {
                    if let Some(href) = n.attr("href") {
                        if !href.trim().is_empty() {
                            out.push((id, href.to_string()));
                        }
                    }
                }
                continue;
            }
            let mut kids = Vec::new();
            let mut c = n.first;
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                kids.push(c);
                c = self.node(c).map(|x| x.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            for &k in kids.iter().rev() {
                stack.push(k);
            }
        }
        out
    }

    /// Store fetched CSS on the link node.  Dropping `href` marks it as
    /// resolved; `style_sources()` then contributes the link's text content.
    pub fn inline_stylesheet(&mut self, id: NodeId, source: &str) {
        self.remove_attr(id, "href");
        self.set_text_content(id, source);
    }

    pub fn form_value(&self, id: NodeId) -> Option<String> {
        let n = self.node(id)?;
        if !n.is_element() {
            return None;
        }
        if let Some(v) = &n.value {
            return Some(v.clone());
        }
        match n.tag {
            html::T_TEXTAREA => Some(self.text_content(id)),
            html::T_SELECT => {
                let mut c = n.first;
                let mut guard = 0usize;
                let mut first = None;
                while c != NONE_ID && guard < MAX_NODES {
                    let cn = match self.node(c) {
                        Some(x) => x,
                        None => break,
                    };
                    if cn.kind == KIND_ELEMENT && cn.tag == html::T_OPTION {
                        let v = cn
                            .value
                            .clone()
                            .or_else(|| cn.attr("value").map(|s| s.to_string()))
                            .unwrap_or_else(|| self.text_content(c));
                        if first.is_none() {
                            first = Some(v.clone());
                        }
                        if cn.selected || cn.attr("selected").is_some() {
                            return Some(v);
                        }
                    }
                    c = cn.next;
                    guard += 1;
                }
                first
            }
            html::T_INPUT => Some(
                n.attr("value")
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
            ),
            _ => None,
        }
    }

    pub fn set_form_value(&mut self, id: NodeId, value: &str) {
        let tag = match self.node_mut(id) {
            Some(n) if n.is_element() => {
                n.value = Some(String::from(value));
                if n.tag == html::T_TEXTAREA {
                    n.text.clear();
                    n.text.push_str(value);
                }
                n.tag
            }
            _ => return,
        };
        if tag == html::T_INPUT {
            let _ = self.set_attr(id, "value", value);
        }
    }

    /// Read one inline-style declaration (property names are CSS kebab-case).
    pub fn style_prop(&self, id: NodeId, name: &str) -> String {
        let text = self.attr(id, "style").unwrap_or("");
        for part in text.split(';') {
            let mut it = part.splitn(2, ':');
            let p = it.next().unwrap_or("").trim();
            let v = it.next().unwrap_or("").trim();
            if p.eq_ignore_ascii_case(name) {
                return String::from(v);
            }
        }
        String::new()
    }

    /// Set/remove one inline-style declaration, preserving the rest verbatim.
    pub fn set_style_prop(&mut self, id: NodeId, name: &str, value: &str) {
        let text = self.attr(id, "style").unwrap_or("").to_string();
        let mut out = String::new();
        let mut replaced = false;
        for part in text.split(';') {
            let mut it = part.splitn(2, ':');
            let p = it.next().unwrap_or("").trim();
            let v = it.next().unwrap_or("").trim();
            if p.is_empty() {
                continue;
            }
            if p.eq_ignore_ascii_case(name) {
                if !value.is_empty() {
                    if !out.is_empty() {
                        out.push(';');
                    }
                    out.push_str(name);
                    out.push(':');
                    out.push_str(value);
                }
                replaced = true;
            } else {
                if !out.is_empty() {
                    out.push(';');
                }
                out.push_str(p);
                out.push(':');
                out.push_str(v);
            }
        }
        if !replaced && !value.is_empty() {
            if !out.is_empty() {
                out.push(';');
            }
            out.push_str(name);
            out.push(':');
            out.push_str(value);
        }
        if out.is_empty() {
            self.remove_attr(id, "style");
        } else {
            self.set_attr(id, "style", &out);
        }
    }

    pub fn remove_style_prop(&mut self, id: NodeId, name: &str) {
        self.set_style_prop(id, name, "");
    }

    pub fn input_type(&self, id: NodeId) -> String {
        self.attr(id, "type")
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| String::from("text"))
    }

    pub fn checked(&self, id: NodeId) -> bool {
        self.node(id)
            .map(|n| n.checked || n.attr("checked").is_some())
            .unwrap_or(false)
    }

    pub fn set_checked(&mut self, id: NodeId, v: bool) {
        if let Some(n) = self.node_mut(id) {
            n.checked = v;
        }
    }

    pub fn selected(&self, id: NodeId) -> bool {
        self.node(id)
            .map(|n| n.selected || n.attr("selected").is_some())
            .unwrap_or(false)
    }

    pub fn set_selected(&mut self, id: NodeId, v: bool) {
        if let Some(n) = self.node_mut(id) {
            n.selected = v;
        }
    }

    pub fn parent_element(&self, id: NodeId) -> NodeId {
        let mut p = self.node(id).map(|n| n.parent).unwrap_or(NONE_ID);
        let mut guard = 0usize;
        while p != NONE_ID && guard < MAX_NODES {
            if self.node(p).map(|n| n.kind == KIND_ELEMENT).unwrap_or(false) {
                return p;
            }
            p = self.node(p).map(|n| n.parent).unwrap_or(NONE_ID);
            guard += 1;
        }
        NONE_ID
    }

    pub fn child_elements(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut c = self.node(id).map(|n| n.first).unwrap_or(NONE_ID);
        let mut guard = 0usize;
        while c != NONE_ID && guard < MAX_NODES {
            if self.node(c).map(|n| n.is_element()).unwrap_or(false) {
                out.push(c);
            }
            c = self.node(c).map(|n| n.next).unwrap_or(NONE_ID);
            guard += 1;
        }
        out
    }

    pub fn child_nodes(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut c = self.node(id).map(|n| n.first).unwrap_or(NONE_ID);
        let mut guard = 0usize;
        while c != NONE_ID && guard < MAX_NODES {
            out.push(c);
            c = self.node(c).map(|n| n.next).unwrap_or(NONE_ID);
            guard += 1;
        }
        out
    }

    pub fn first_element_child(&self, id: NodeId) -> NodeId {
        self.child_elements(id).into_iter().next().unwrap_or(NONE_ID)
    }

    pub fn next_element_sibling(&self, id: NodeId) -> NodeId {
        let mut p = self.node(id).map(|n| n.next).unwrap_or(NONE_ID);
        let mut guard = 0usize;
        while p != NONE_ID && guard < MAX_NODES {
            if self.node(p).map(|n| n.is_element()).unwrap_or(false) {
                return p;
            }
            p = self.node(p).map(|n| n.next).unwrap_or(NONE_ID);
            guard += 1;
        }
        NONE_ID
    }

    pub fn prev_element_sibling(&self, id: NodeId) -> NodeId {
        let mut p = self.node(id).map(|n| n.prev).unwrap_or(NONE_ID);
        let mut guard = 0usize;
        while p != NONE_ID && guard < MAX_NODES {
            if self.node(p).map(|n| n.is_element()).unwrap_or(false) {
                return p;
            }
            p = self.node(p).map(|n| n.prev).unwrap_or(NONE_ID);
            guard += 1;
        }
        NONE_ID
    }

    pub fn get_element_by_id(&self, id: &str) -> Option<NodeId> {
        let mut stack = vec![self.document];
        while let Some(nid) = stack.pop() {
            let n = self.node(nid)?;
            if n.is_element() && n.attr("id") == Some(id) {
                return Some(nid);
            }
            let mut kids = Vec::new();
            let mut c = n.first;
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                kids.push(c);
                c = self.node(c).map(|x| x.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            for &k in kids.iter().rev() {
                stack.push(k);
            }
        }
        None
    }

    pub fn get_elements_by_tag_name(&self, root: NodeId, name: &str) -> Vec<NodeId> {
        let mut out = Vec::new();
        let lower = name.to_ascii_lowercase();
        self.collect_elements(root, &mut out, &|_, n| {
            lower == "*" || n.name == lower || html::tag_name(n.tag) == lower
        });
        out
    }

    pub fn get_elements_by_class_name(&self, root: NodeId, class: &str) -> Vec<NodeId> {
        let mut out = Vec::new();
        self.collect_elements(root, &mut out, &|_, n| {
            n.attr("class")
                .map(|v| {
                    v.as_bytes()
                        .split(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c))
                        .any(|s| s == class.as_bytes())
                })
                .unwrap_or(false)
        });
        out
    }

    fn collect_elements<F: Fn(NodeId, &DomNode) -> bool>(
        &self,
        root: NodeId,
        out: &mut Vec<NodeId>,
        f: &F,
    ) {
        let mut stack = Vec::new();
        if let Some(n) = self.node(root) {
            let mut c = n.first;
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                stack.push(c);
                c = self.node(c).map(|x| x.next).unwrap_or(NONE_ID);
                guard += 1;
            }
        }
        while let Some(id) = stack.pop() {
            let n = match self.node(id) {
                Some(n) => n,
                None => continue,
            };
            if n.is_element() && f(id, n) {
                out.push(id);
            }
            let mut kids = Vec::new();
            let mut c = n.first;
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                kids.push(c);
                c = self.node(c).map(|x| x.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            for &k in kids.iter().rev() {
                stack.push(k);
            }
        }
    }

    pub fn query_selector(&self, root: NodeId, selector: &str) -> Option<NodeId> {
        self.query_selector_all(root, selector).into_iter().next()
    }

    pub fn query_selector_all(&self, root: NodeId, selector: &str) -> Vec<NodeId> {
        let sels = Selector::parse_list(selector.as_bytes());
        let mut out = Vec::new();
        if sels.is_empty() {
            return out;
        }
        self.collect_elements(root, &mut out, &|id, _| {
            sels.iter().any(|s| s.matches(self, id))
        });
        out
    }
}

fn escape_text(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
}

fn escape_attr(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
}

// ---------------------------------------------------------------------------
// Selectors
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AttrSel {
    name: String,
    op: u8, // 0 presence, 1 =, 2 ~=, 3 |=, 4 ^=, 5 $=, 6 *=
    value: String,
}

#[derive(Clone)]
struct Pseudo {
    kind: u8, // 1 first-child, 2 last-child, 3 only-child, 4 nth-child,
    // 5 first-of-type, 6 last-of-type, 7 empty, 8 root
    a: i32,
    b: i32,
}

#[derive(Clone)]
struct Compound {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    attrs: Vec<AttrSel>,
    pseudos: Vec<Pseudo>,
}

impl Compound {
    fn matches(&self, dom: &Dom, id: NodeId) -> bool {
        let n = match dom.node(id) {
            Some(n) if n.is_element() => n,
            _ => return false,
        };
        if let Some(t) = &self.tag {
            if t != "*" {
                let name = if n.name.is_empty() {
                    html::tag_name(n.tag)
                } else {
                    n.name.as_str()
                };
                if !name.eq_ignore_ascii_case(t) {
                    return false;
                }
            }
        }
        if let Some(want) = &self.id {
            if n.attr("id") != Some(want.as_str()) {
                return false;
            }
        }
        for c in &self.classes {
            let mut ok = false;
            if let Some(v) = n.attr("class") {
                ok = v
                    .as_bytes()
                    .split(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c))
                    .any(|s| s == c.as_bytes());
            }
            if !ok {
                return false;
            }
        }
        for a in &self.attrs {
            let v = n.attr(&a.name);
            match a.op {
                0 => {
                    if v.is_none() {
                        return false;
                    }
                }
                1 => {
                    if v != Some(a.value.as_str()) {
                        return false;
                    }
                }
                2 => {
                    let ok = v
                        .map(|s| {
                            s.as_bytes()
                                .split(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c))
                                .any(|w| w == a.value.as_bytes())
                        })
                        .unwrap_or(false);
                    if !ok {
                        return false;
                    }
                }
                3 => {
                    let ok = v
                        .map(|s| {
                            s == a.value
                                || (s.starts_with(&a.value) && s.as_bytes().get(a.value.len()) == Some(&b'-'))
                        })
                        .unwrap_or(false);
                    if !ok {
                        return false;
                    }
                }
                4 => {
                    if !v.map(|s| s.starts_with(&a.value)).unwrap_or(false) {
                        return false;
                    }
                }
                5 => {
                    if !v.map(|s| s.ends_with(&a.value)).unwrap_or(false) {
                        return false;
                    }
                }
                6 => {
                    if !v.map(|s| s.contains(&a.value)).unwrap_or(false) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        for p in &self.pseudos {
            if !pseudo_matches(dom, id, p) {
                return false;
            }
        }
        true
    }

    fn specificity(&self) -> u32 {
        let mut a = 0u32;
        let mut b = 0u32;
        let mut c = 0u32;
        if self.id.is_some() {
            a += 1;
        }
        b += self.classes.len() as u32 + self.attrs.len() as u32 + self.pseudos.len() as u32;
        if self.tag.as_deref().map(|t| t != "*").unwrap_or(false) {
            c += 1;
        }
        a << 16 | b << 8 | c
    }
}

fn pseudo_matches(dom: &Dom, id: NodeId, p: &Pseudo) -> bool {
    match p.kind {
        1 => dom.prev_element_sibling(id) == NONE_ID,
        2 => dom.next_element_sibling(id) == NONE_ID,
        3 => dom.prev_element_sibling(id) == NONE_ID && dom.next_element_sibling(id) == NONE_ID,
        4 => {
            let mut idx = 1i32;
            let mut c = dom.prev_element_sibling(id);
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                idx += 1;
                c = dom.prev_element_sibling(c);
                guard += 1;
            }
            if p.a == 0 {
                idx == p.b
            } else {
                let d = idx - p.b;
                d % p.a == 0 && d / p.a >= 0
            }
        }
        5 => {
            let n = dom.node(id);
            let mut c = dom.prev_element_sibling(id);
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                if dom.node(c).map(|x| x.tag) == n.map(|x| x.tag) {
                    return false;
                }
                c = dom.prev_element_sibling(c);
                guard += 1;
            }
            true
        }
        6 => {
            let n = dom.node(id);
            let mut c = dom.next_element_sibling(id);
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                if dom.node(c).map(|x| x.tag) == n.map(|x| x.tag) {
                    return false;
                }
                c = dom.next_element_sibling(c);
                guard += 1;
            }
            true
        }
        7 => {
            let mut c = dom.node(id).map(|n| n.first).unwrap_or(NONE_ID);
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                let n = match dom.node(c) {
                    Some(n) => n,
                    None => break,
                };
                if n.kind == KIND_ELEMENT || (n.kind == KIND_TEXT && !n.text.trim().is_empty()) {
                    return false;
                }
                c = n.next;
                guard += 1;
            }
            true
        }
        8 => dom
            .node(id)
            .map(|n| n.parent == dom.document_id())
            .unwrap_or(false),
        _ => false,
    }
}

#[derive(Clone)]
struct SelPart {
    comb: u8, // 0 descendant, 1 child, 2 adjacent, 3 general sibling
    compound: Compound,
}

#[derive(Clone)]
pub struct Selector {
    parts: Vec<SelPart>,
    pub specificity: u32,
}

impl Selector {
    pub fn parse(sel: &str) -> Option<Selector> {
        let s = trim_ascii(sel.as_bytes());
        if s.is_empty() {
            return None;
        }
        let mut parts: Vec<SelPart> = Vec::new();
        let mut i = 0usize;
        let mut comb = 0u8;
        skip_ws(s, &mut i);
        while i < s.len() {
            let (compound, ni) = parse_compound(s, i)?;
            parts.push(SelPart { comb, compound });
            i = ni;
            if i >= s.len() {
                break;
            }
            let mut had_ws = false;
            while i < s.len() && is_ws(s[i]) {
                i += 1;
                had_ws = true;
            }
            if i >= s.len() {
                break;
            }
            comb = match s[i] {
                b'>' => {
                    i += 1;
                    1
                }
                b'+' => {
                    i += 1;
                    2
                }
                b'~' => {
                    i += 1;
                    3
                }
                _ => {
                    if !had_ws {
                        return None;
                    }
                    0
                }
            };
            skip_ws(s, &mut i);
        }
        if parts.is_empty() {
            return None;
        }
        let specificity = parts.iter().map(|p| p.compound.specificity()).sum();
        Some(Selector { parts, specificity })
    }

    pub fn parse_list(src: &[u8]) -> Vec<Selector> {
        let mut out = Vec::new();
        let mut start = 0usize;
        let mut depth = 0usize;
        let mut quote = 0u8;
        let mut i = 0usize;
        while i <= src.len() {
            let b = if i < src.len() { src[i] } else { b',' };
            if quote != 0 {
                if b == quote {
                    quote = 0;
                }
            } else if b == b'"' || b == b'\'' {
                quote = b;
            } else if b == b'[' || b == b'(' {
                depth += 1;
            } else if b == b']' || b == b')' {
                depth = depth.saturating_sub(1);
            } else if b == b',' && depth == 0 {
                let part = trim_ascii(&src[start..i]);
                if !part.is_empty() {
                    if let Ok(s) = core::str::from_utf8(part) {
                        if let Some(sel) = Selector::parse(s) {
                            out.push(sel);
                        }
                    }
                }
                start = i + 1;
            }
            i += 1;
        }
        out
    }

    pub fn matches(&self, dom: &Dom, id: NodeId) -> bool {
        if self.parts.is_empty() {
            return false;
        }
        self.match_part(dom, id, self.parts.len() - 1, 0)
    }

    fn match_part(&self, dom: &Dom, id: NodeId, pi: usize, depth: usize) -> bool {
        if depth > 256 || id == NONE_ID {
            return false;
        }
        let part = &self.parts[pi];
        if !part.compound.matches(dom, id) {
            return false;
        }
        if pi == 0 {
            return true;
        }
        match part.comb {
            1 => {
                let p = dom.parent_element(id);
                self.match_part(dom, p, pi - 1, depth + 1)
            }
            2 => {
                let p = dom.prev_element_sibling(id);
                self.match_part(dom, p, pi - 1, depth + 1)
            }
            3 => {
                let mut p = dom.prev_element_sibling(id);
                let mut guard = 0usize;
                while p != NONE_ID && guard < MAX_NODES {
                    if self.match_part(dom, p, pi - 1, depth + 1) {
                        return true;
                    }
                    p = dom.prev_element_sibling(p);
                    guard += 1;
                }
                false
            }
            _ => {
                let mut p = dom.parent_element(id);
                let mut guard = 0usize;
                while p != NONE_ID && guard < MAX_NODES {
                    if self.match_part(dom, p, pi - 1, depth + 1) {
                        return true;
                    }
                    p = dom.parent_element(p);
                    guard += 1;
                }
                false
            }
        }
    }
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c)
}

fn skip_ws(s: &[u8], i: &mut usize) {
    while *i < s.len() && is_ws(s[*i]) {
        *i += 1;
    }
}

fn trim_ascii(s: &[u8]) -> &[u8] {
    let mut a = 0usize;
    let mut b = s.len();
    while a < b && is_ws(s[a]) {
        a += 1;
    }
    while b > a && is_ws(s[b - 1]) {
        b -= 1;
    }
    &s[a..b]
}

fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn is_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b >= 0x80
}

fn parse_ident(s: &[u8], i: &mut usize) -> Option<String> {
    if *i >= s.len() || !is_name_start(s[*i]) {
        return None;
    }
    let start = *i;
    *i += 1;
    while *i < s.len() && is_name_char(s[*i]) {
        *i += 1;
    }
    let mut out = String::new();
    for &b in &s[start..*i] {
        out.push(b as char);
    }
    Some(out)
}

fn parse_compound(s: &[u8], mut i: usize) -> Option<(Compound, usize)> {
    let mut c = Compound {
        tag: None,
        id: None,
        classes: Vec::new(),
        attrs: Vec::new(),
        pseudos: Vec::new(),
    };
    let mut any = false;
    if i < s.len() && s[i] == b'*' {
        c.tag = Some(String::from("*"));
        i += 1;
        any = true;
    } else if i < s.len() && is_name_start(s[i]) {
        let name = parse_ident(s, &mut i)?;
        c.tag = Some(name);
        any = true;
    }
    loop {
        if i >= s.len() {
            break;
        }
        match s[i] {
            b'#' => {
                i += 1;
                c.id = Some(parse_ident(s, &mut i)?);
                any = true;
            }
            b'.' => {
                i += 1;
                c.classes.push(parse_ident(s, &mut i)?);
                any = true;
            }
            b'[' => {
                i += 1;
                skip_ws(s, &mut i);
                let name = parse_ident(s, &mut i)?;
                skip_ws(s, &mut i);
                if i >= s.len() {
                    return None;
                }
                if s[i] == b']' {
                    i += 1;
                    c.attrs.push(AttrSel {
                        name: name.to_ascii_lowercase(),
                        op: 0,
                        value: String::new(),
                    });
                    any = true;
                    continue;
                }
                let op: u8;
                if s[i] == b'=' {
                    op = 1;
                    i += 1;
                } else if i + 1 < s.len() && s[i + 1] == b'=' {
                    op = match s[i] {
                        b'~' => 2,
                        b'|' => 3,
                        b'^' => 4,
                        b'$' => 5,
                        b'*' => 6,
                        _ => return None,
                    };
                    i += 2;
                } else {
                    return None;
                }
                skip_ws(s, &mut i);
                let val = if i < s.len() && (s[i] == b'"' || s[i] == b'\'') {
                    let q = s[i];
                    i += 1;
                    let st = i;
                    while i < s.len() && s[i] != q {
                        i += 1;
                    }
                    if i >= s.len() {
                        return None;
                    }
                    let mut v = String::new();
                    for &b in &s[st..i] {
                        v.push(b as char);
                    }
                    i += 1;
                    v
                } else {
                    let st = i;
                    while i < s.len() && s[i] != b']' && !is_ws(s[i]) {
                        i += 1;
                    }
                    let mut v = String::new();
                    for &b in &s[st..i] {
                        v.push(b as char);
                    }
                    v
                };
                skip_ws(s, &mut i);
                if i >= s.len() || s[i] != b']' {
                    return None;
                }
                i += 1;
                c.attrs.push(AttrSel {
                    name: name.to_ascii_lowercase(),
                    op,
                    value: val,
                });
                any = true;
            }
            b':' => {
                i += 1;
                if i < s.len() && s[i] == b':' {
                    return None;
                }
                let name = parse_ident(s, &mut i)?;
                let mut p = Pseudo {
                    kind: 0,
                    a: 0,
                    b: 0,
                };
                let lname = name.to_ascii_lowercase();
                if lname == "first-child" {
                    p.kind = 1;
                } else if lname == "last-child" {
                    p.kind = 2;
                } else if lname == "only-child" {
                    p.kind = 3;
                } else if lname == "nth-child" {
                    p.kind = 4;
                    if i >= s.len() || s[i] != b'(' {
                        return None;
                    }
                    i += 1;
                    let st = i;
                    while i < s.len() && s[i] != b')' {
                        i += 1;
                    }
                    if i >= s.len() {
                        return None;
                    }
                    let arg = trim_ascii(&s[st..i]);
                    i += 1;
                    parse_nth(arg, &mut p)?;
                } else if lname == "first-of-type" {
                    p.kind = 5;
                } else if lname == "last-of-type" {
                    p.kind = 6;
                } else if lname == "empty" {
                    p.kind = 7;
                } else if lname == "root" {
                    p.kind = 8;
                } else {
                    return None;
                }
                c.pseudos.push(p);
                any = true;
            }
            _ => break,
        }
    }
    if !any {
        return None;
    }
    Some((c, i))
}

fn parse_nth(arg: &[u8], p: &mut Pseudo) -> Option<()> {
    let a = trim_ascii(arg);
    if eq_ascii(a, b"odd") {
        p.a = 2;
        p.b = 1;
        return Some(());
    }
    if eq_ascii(a, b"even") {
        p.a = 2;
        p.b = 0;
        return Some(());
    }
    if let Some(pos) = a.iter().position(|&b| b == b'n') {
        let ac = trim_ascii(&a[..pos]);
        p.a = if ac.is_empty() || ac == b"+" {
            1
        } else if ac == b"-" {
            -1
        } else {
            parse_i32(ac)?
        };
        let rest = trim_ascii(&a[pos + 1..]);
        if rest.is_empty() {
            p.b = 0;
        } else {
            let r = if rest[0] == b'+' || rest[0] == b'-' {
                rest
            } else {
                return None;
            };
            p.b = parse_i32(r)?;
        }
        Some(())
    } else {
        p.a = 0;
        p.b = parse_i32(a)?;
        Some(())
    }
}

fn parse_i32(s: &[u8]) -> Option<i32> {
    if s.is_empty() {
        return None;
    }
    let mut sign = 1i32;
    let mut i = 0usize;
    if s[0] == b'-' {
        sign = -1;
        i = 1;
    } else if s[0] == b'+' {
        i = 1;
    }
    if i >= s.len() {
        return None;
    }
    let mut v = 0i32;
    while i < s.len() {
        if !s[i].is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((s[i] - b'0') as i32)?;
        i += 1;
    }
    Some(v * sign)
}

fn eq_ascii(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| x.to_ascii_lowercase() == y.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Flat projection for layout/paint
// ---------------------------------------------------------------------------

pub struct FlatInfo {
    pub count: usize,
    pub body: u16,
    pub text_len: usize,
    pub attr_len: usize,
}

struct ByteSink<'a> {
    buf: &'a mut [u8],
    n: usize,
}

impl<'a> ByteSink<'a> {
    fn put(&mut self, s: &str) -> (u32, u16) {
        let off = self.n as u32;
        let room = self.buf.len().saturating_sub(self.n);
        let n = s.len().min(room);
        if n > 0 {
            self.buf[self.n..self.n + n].copy_from_slice(&s.as_bytes()[..n]);
            self.n += n;
        }
        (off, n.min(u16::MAX as usize) as u16)
    }
}

impl Dom {
    /// Build the layout projection.  `nodes` is indexed in document order and
    /// each record carries its DOM id so pointer hit-testing can dispatch
    /// events back to the real tree.
    pub fn flatten(&self, nodes: &mut [Node], text: &mut [u8], attrs: &mut [u8]) -> FlatInfo {
        let max = nodes.len().min(MAX_NODES).min(u16::MAX as usize);
        let mut map: Vec<u32> = vec![NONE_ID; self.nodes.len()];
        let mut order: Vec<NodeId> = Vec::new();
        let mut stack: Vec<NodeId> = Vec::new();
        stack.push(self.document);
        while let Some(id) = stack.pop() {
            if order.len() >= max {
                break;
            }
            map[id as usize] = order.len() as u32;
            order.push(id);
            let mut kids: Vec<NodeId> = Vec::new();
            let mut c = self.node(id).map(|n| n.first).unwrap_or(NONE_ID);
            let mut guard = 0usize;
            while c != NONE_ID && guard < MAX_NODES {
                kids.push(c);
                c = self.node(c).map(|n| n.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            for &k in kids.iter().rev() {
                stack.push(k);
            }
        }

        let mut tsink = ByteSink { buf: text, n: 0 };
        let mut asink = ByteSink { buf: attrs, n: 0 };
        let mut body_flat = 0u16;
        for i in 0..order.len() {
            let id = order[i];
            let src = match self.node(id) {
                Some(n) => n,
                None => continue,
            };
            let mut n = Node::empty();
            n.dom_id = id;
            n.kind = if src.kind == KIND_TEXT {
                html::KIND_TEXT
            } else {
                html::KIND_ELEM
            };
            n.tag = src.tag;
            n.parent = if src.parent != NONE_ID {
                let p = map[src.parent as usize];
                if p != NONE_ID && p < i as u32 {
                    p as u16
                } else {
                    html::NONE
                }
            } else {
                html::NONE
            };
            n.style = src.style;
            match src.kind {
                KIND_TEXT => {
                    let (off, len) = tsink.put(&src.text);
                    n.text_off = off;
                    n.text_len = len as u32;
                }
                KIND_COMMENT | KIND_DOCTYPE | KIND_DOCUMENT | KIND_FRAGMENT => {
                    n.style.display = DISPLAY_NONE;
                }
                KIND_ELEMENT => {
                    if src.tag == html::T_INPUT {
                        n.flags |= html::F_INPUT;
                    }
                    if src.tag == html::T_BUTTON {
                        n.flags |= html::F_BUTTON;
                    }
                    if self.checked(id) {
                        n.flags |= html::F_CHECKED;
                    }
                    if src.attr("disabled").is_some() {
                        n.flags |= html::F_DISABLED;
                    }
                    if let Some(v) = src.attr("href") {
                        let (o, l) = asink.put(v);
                        n.href_off = o;
                        n.href_len = l;
                    }
                    if let Some(v) = src.attr("src") {
                        let (o, l) = asink.put(v);
                        n.src_off = o;
                        n.src_len = l;
                    }
                    if let Some(v) = src.attr("alt") {
                        let (o, l) = asink.put(v);
                        n.alt_off = o;
                        n.alt_len = l;
                    }
                    if let Some(v) = src.attr("placeholder") {
                        let (o, l) = asink.put(v);
                        n.placeholder_off = o;
                        n.placeholder_len = l;
                    }
                    if let Some(v) = self.form_value(id) {
                        let (o, l) = asink.put(&v);
                        n.value_off = o;
                        n.value_len = l;
                    }
                    if let Some(v) = src.attr("width") {
                        let (px, pct) = html::parse_dim_attr(v.as_bytes());
                        n.aw = px;
                        n.aw_pct = pct;
                    }
                    if let Some(v) = src.attr("height") {
                        let (px, pct) = html::parse_dim_attr(v.as_bytes());
                        n.ah = px;
                        n.ah_pct = pct;
                    }
                }
                _ => {}
            }
            nodes[i] = n;
            if id == self.body {
                body_flat = i as u16;
            }
        }

        // Link siblings in the flat projection.
        for i in 0..order.len() {
            let id = order[i];
            let mut first = NONE_ID;
            let mut last = NONE_ID;
            let mut c = self.node(id).map(|n| n.first).unwrap_or(NONE_ID);
            let mut guard = 0usize;
            let mut prev = NONE_ID;
            while c != NONE_ID && guard < MAX_NODES {
                let ci = map[c as usize];
                if ci != NONE_ID && ci < order.len() as u32 {
                    if first == NONE_ID {
                        first = ci;
                    }
                    if prev != NONE_ID {
                        nodes[prev as usize].next = ci as u16;
                    }
                    prev = ci;
                    last = ci;
                }
                c = self.node(c).map(|n| n.next).unwrap_or(NONE_ID);
                guard += 1;
            }
            nodes[i].first = if first == NONE_ID {
                html::NONE
            } else {
                first as u16
            };
            nodes[i].last = if last == NONE_ID {
                html::NONE
            } else {
                last as u16
            };
        }

        FlatInfo {
            count: order.len(),
            body: body_flat,
            text_len: tsink.n,
            attr_len: asink.n,
        }
    }
}
