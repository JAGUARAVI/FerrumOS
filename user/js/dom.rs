//! A small, bounded DOM for the FerrumOS native JS runtime.
//!
//! The tree lives in Rust (integer node ids); JavaScript sees thin wrapper
//! objects defined in `dom.js`.  This keeps the GC out of the DOM and gives
//! the browser a clean API to mirror its own page model later.
//!
//! Supported: document/element/text nodes, attributes, id/className,
//! textContent, a parsed-subset innerHTML, getElementById, querySelector(All)
//! for tag/#id/.class (with descendant combinators), createElement,
//! appendChild/removeChild, and click/input/keydown events with bubbling.

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use alloc::format;

use boa_engine::{
    Context, JsResult, JsValue, NativeFunction, js_string,
    object::builtins::JsArray,
    property::Attribute,
};

use std::sync::{LazyLock, Mutex};

#[derive(Clone, Debug)]
enum Kind {
    Document,
    Element { tag: String },
    Text,
}

#[derive(Clone, Debug)]
struct Node {
    kind: Kind,
    parent: Option<usize>,
    children: Vec<usize>,
    attrs: Vec<(String, String)>,
    text: String,
    alive: bool,
}

struct Dom {
    nodes: Vec<Node>,
}

impl Dom {
    fn new() -> Self {
        let mut dom = Dom { nodes: Vec::new() };
        dom.nodes.push(Node {
            kind: Kind::Document,
            parent: None,
            children: Vec::new(),
            attrs: Vec::new(),
            text: String::new(),
            alive: true,
        });
        dom
    }

    fn new_node(&mut self, kind: Kind) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Node {
            kind,
            parent: None,
            children: Vec::new(),
            attrs: Vec::new(),
            text: String::new(),
            alive: true,
        });
        id
    }

    fn get(&self, id: usize) -> Option<&Node> {
        self.nodes.get(id).filter(|n| n.alive)
    }

    fn get_mut(&mut self, id: usize) -> Option<&mut Node> {
        self.nodes.get_mut(id).filter(|n| n.alive)
    }

    fn append(&mut self, parent: usize, child: usize) -> bool {
        if parent == child || self.get(parent).is_none() || self.get(child).is_none() {
            return false;
        }
        // Reject cycles.
        let mut p = Some(parent);
        while let Some(id) = p {
            if id == child {
                return false;
            }
            p = self.get(id).and_then(|n| n.parent);
        }
        if let Some(old) = self.nodes[child].parent {
            if let Some(op) = self.get_mut(old) {
                op.children.retain(|c| *c != child);
            }
        }
        if let Some(par) = self.get_mut(parent) {
            par.children.push(child);
        }
        if let Some(ch) = self.get_mut(child) {
            ch.parent = Some(parent);
        }
        true
    }

    fn remove(&mut self, parent: usize, child: usize) {
        if let Some(p) = self.get_mut(parent) {
            p.children.retain(|c| *c != child);
        }
        if let Some(c) = self.get_mut(child) {
            if c.parent == Some(parent) {
                c.parent = None;
            }
        }
    }

    fn set_attr(&mut self, id: usize, name: &str, value: &str) {
        if let Some(n) = self.get_mut(id) {
            if let Some(a) = n.attrs.iter_mut().find(|(k, _)| k == name) {
                a.1 = value.to_string();
            } else {
                n.attrs.push((name.to_string(), value.to_string()));
            }
        }
    }

    fn attr(&self, id: usize, name: &str) -> Option<&str> {
        self.get(id)
            .and_then(|n| n.attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()))
    }

    fn text_content(&self, id: usize) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out);
        out
    }

    fn collect_text(&self, id: usize, out: &mut String) {
        let Some(n) = self.get(id) else { return };
        match n.kind {
            Kind::Text => out.push_str(&n.text),
            _ => {
                for c in &n.children {
                    self.collect_text(*c, out);
                }
            }
        }
    }

    fn set_text(&mut self, id: usize, text: &str) {
        if matches!(self.get(id).map(|n| &n.kind), Some(Kind::Text)) {
            if let Some(n) = self.get_mut(id) {
                n.text = text.to_string();
            }
            return;
        }
        // Replace all children with one text node.
        let old: Vec<usize> = self.get(id).map(|n| n.children.clone()).unwrap_or_default();
        for c in old {
            self.remove(id, c);
            if let Some(n) = self.get_mut(c) {
                n.alive = false;
            }
        }
        if text.is_empty() {
            return;
        }
        let t = self.new_node(Kind::Text);
        if let Some(n) = self.get_mut(t) {
            n.text = text.to_string();
        }
        self.append(id, t);
    }

    fn matches_simple(&self, id: usize, sel: &str) -> bool {
        let Some(n) = self.get(id) else { return false };
        let tag = match &n.kind {
            Kind::Element { tag } => tag.as_str(),
            _ => return false,
        };
        if let Some(rest) = sel.strip_prefix('#') {
            return self.attr(id, "id") == Some(rest);
        }
        if let Some(rest) = sel.strip_prefix('.') {
            return self
                .attr(id, "class")
                .map(|c| c.split_ascii_whitespace().any(|x| x == rest))
                .unwrap_or(false);
        }
        let (t, cls) = match sel.split_once('.') {
            Some((t, c)) => (t, Some(c)),
            None => (sel, None),
        };
        if !t.is_empty() && !tag.eq_ignore_ascii_case(t) {
            return false;
        }
        if let Some(c) = cls {
            return self
                .attr(id, "class")
                .map(|v| v.split_ascii_whitespace().any(|x| x == c))
                .unwrap_or(false);
        }
        true
    }

    fn query(&self, root: usize, selector: &str, out: &mut Vec<usize>) {
        // Descendant chains: "div span" means span inside div.
        let parts: Vec<&str> = selector.split_ascii_whitespace().filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            return;
        }
        let mut candidates = vec![root];
        for (i, part) in parts.iter().enumerate() {
            let mut next = Vec::new();
            for id in &candidates {
                self.walk(*id, &mut |nid| {
                    if self.matches_simple(nid, part) {
                        next.push(nid);
                    }
                });
            }
            if i + 1 == parts.len() {
                out.extend(next);
                return;
            }
            candidates = next;
        }
    }

    fn walk(&self, id: usize, f: &mut impl FnMut(usize)) {
        if let Some(n) = self.get(id) {
            for c in &n.children {
                f(*c);
                self.walk(*c, f);
            }
        }
    }

    fn serialize(&self, id: usize, out: &mut String) {
        let Some(n) = self.get(id) else { return };
        match &n.kind {
            Kind::Document => {
                for c in &n.children {
                    self.serialize(*c, out);
                }
            }
            Kind::Text => {
                for ch in n.text.chars() {
                    match ch {
                        '&' => out.push_str("&amp;"),
                        '<' => out.push_str("&lt;"),
                        '>' => out.push_str("&gt;"),
                        _ => out.push(ch),
                    }
                }
            }
            Kind::Element { tag } => {
                out.push('<');
                out.push_str(tag);
                for (k, v) in &n.attrs {
                    out.push(' ');
                    out.push_str(k);
                    out.push_str("=\"");
                    for ch in v.chars() {
                        match ch {
                            '&' => out.push_str("&amp;"),
                            '"' => out.push_str("&quot;"),
                            '<' => out.push_str("&lt;"),
                            _ => out.push(ch),
                        }
                    }
                    out.push('"');
                }
                out.push('>');
                for c in &n.children {
                    self.serialize(*c, out);
                }
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
        }
    }
}

static DOM: LazyLock<Mutex<Dom>> = LazyLock::new(|| Mutex::new(Dom::new()));

fn id_arg(args: &[JsValue], i: usize) -> Option<usize> {
    args.get(i).and_then(JsValue::as_number).map(|n| n as usize)
}

fn str_arg(args: &[JsValue], i: usize, ctx: &mut Context) -> String {
    args.get(i)
        .map(|v| {
            v.to_string(ctx)
                .map(|s| s.to_std_string_escaped())
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

fn dom_id(value: JsValue) -> JsValue {
    match value.as_number() {
        Some(n) => JsValue::from(n as i32),
        None => JsValue::null(),
    }
}

pub fn install(context: &mut Context) -> JsResult<()> {
    // Ensure the document tree exists: <html><body>.
    {
        let mut dom = DOM.lock();
        if dom.nodes.len() == 1 {
            let html = dom.new_node(Kind::Element { tag: "html".into() });
            let body = dom.new_node(Kind::Element { tag: "body".into() });
            dom.append(0, html);
            dom.append(html, body);
        }
    }

    let create = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let tag = str_arg(args, 0, ctx).to_ascii_lowercase();
        let mut dom = DOM.lock();
        Ok(dom_id(JsValue::from(
            dom.new_node(Kind::Element { tag }) as i32,
        )))
    });
    let create_text = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let text = str_arg(args, 0, ctx);
        let mut dom = DOM.lock();
        let id = dom.new_node(Kind::Text);
        if let Some(n) = dom.get_mut(id) {
            n.text = text;
        }
        Ok(JsValue::from(id as i32))
    });
    let append = NativeFunction::from_fn_ptr(|_, args, _| {
        let (Some(p), Some(c)) = (id_arg(args, 0), id_arg(args, 1)) else {
            return Ok(JsValue::from(false));
        };
        Ok(JsValue::from(DOM.lock().append(p, c)))
    });
    let remove = NativeFunction::from_fn_ptr(|_, args, _| {
        let (Some(p), Some(c)) = (id_arg(args, 0), id_arg(args, 1)) else {
            return Ok(JsValue::undefined());
        };
        DOM.lock().remove(p, c);
        Ok(JsValue::undefined())
    });
    let set_attr = NativeFunction::from_fn_ptr(|_, args, ctx| {
        if let (Some(id), Some(name)) = (id_arg(args, 0), args.get(1)) {
            let name = name.to_string(ctx).map(|s| s.to_std_string_escaped()).unwrap_or_default();
            let value = str_arg(args, 2, ctx);
            DOM.lock().set_attr(id, &name, &value);
        }
        Ok(JsValue::undefined())
    });
    let get_attr = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let Some(id) = id_arg(args, 0) else { return Ok(JsValue::null()) };
        let name = str_arg(args, 1, ctx);
        let dom = DOM.lock();
        match dom.attr(id, &name) {
            Some(v) => Ok(JsValue::from(js_string!(v))),
            None => Ok(JsValue::null()),
        }
    });
    let remove_attr = NativeFunction::from_fn_ptr(|_, args, ctx| {
        if let Some(id) = id_arg(args, 0) {
            let name = str_arg(args, 1, ctx);
            if let Some(n) = DOM.lock().get_mut(id) {
                n.attrs.retain(|(k, _)| k != &name);
            }
        }
        Ok(JsValue::undefined())
    });
    let set_text = NativeFunction::from_fn_ptr(|_, args, ctx| {
        if let Some(id) = id_arg(args, 0) {
            let text = str_arg(args, 1, ctx);
            DOM.lock().set_text(id, &text);
        }
        Ok(JsValue::undefined())
    });
    let get_text = NativeFunction::from_fn_ptr(|_, args, _| {
        let Some(id) = id_arg(args, 0) else { return Ok(JsValue::from(js_string!(""))) };
        Ok(JsValue::from(js_string!(DOM.lock().text_content(id).as_str())))
    });
    let children = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let ids: Vec<JsValue> = args
            .first()
            .and_then(JsValue::as_number)
            .map(|id| {
                DOM.lock()
                    .get(id as usize)
                    .map(|n| n.children.iter().map(|c| JsValue::from(*c as i32)).collect())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        Ok(JsArray::from_iter(ids, ctx).into())
    });
    let parent = NativeFunction::from_fn_ptr(|_, args, _| {
        let Some(id) = id_arg(args, 0) else { return Ok(JsValue::null()) };
        match DOM.lock().get(id).and_then(|n| n.parent) {
            Some(p) => Ok(JsValue::from(p as i32)),
            None => Ok(JsValue::null()),
        }
    });
    let tag = NativeFunction::from_fn_ptr(|_, args, _| {
        let Some(id) = id_arg(args, 0) else { return Ok(JsValue::from(js_string!(""))) };
        let dom = DOM.lock();
        match dom.get(id).map(|n| &n.kind) {
            Some(Kind::Element { tag }) => Ok(JsValue::from(js_string!(tag.as_str()))),
            Some(Kind::Text) => Ok(JsValue::from(js_string!("#text"))),
            Some(Kind::Document) => Ok(JsValue::from(js_string!("#document"))),
            None => Ok(JsValue::from(js_string!(""))),
        }
    });
    let by_id = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let id = str_arg(args, 1, ctx);
        let dom = DOM.lock();
        let mut found = JsValue::null();
        for (i, _) in dom.nodes.iter().enumerate() {
            if dom.attr(i, "id") == Some(id.as_str()) {
                found = JsValue::from(i as i32);
                break;
            }
        }
        Ok(found)
    });
    let query = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let root = id_arg(args, 0).unwrap_or(0);
        let selector = str_arg(args, 1, ctx);
        let mut ids = Vec::new();
        DOM.lock().query(root, &selector, &mut ids);
        let values: Vec<JsValue> = ids.into_iter().map(|i| JsValue::from(i as i32)).collect();
        Ok(JsArray::from_iter(values, ctx).into())
    });
    let serialize = NativeFunction::from_fn_ptr(|_, args, _| {
        let id = id_arg(args, 0).unwrap_or(0);
        let mut out = String::new();
        DOM.lock().serialize(id, &mut out);
        Ok(JsValue::from(js_string!(out.as_str())))
    });
    let body = NativeFunction::from_fn_ptr(|_, _, _| {
        let dom = DOM.lock();
        let html = dom.nodes[0].children.first().copied();
        let body = html.and_then(|h| dom.get(h)?.children.first().copied());
        Ok(body.map_or(JsValue::null(), |b| JsValue::from(b as i32)))
    });
    let document_element = NativeFunction::from_fn_ptr(|_, _, _| {
        let dom = DOM.lock();
        Ok(dom.nodes[0]
            .children
            .first()
            .map_or(JsValue::null(), |h| JsValue::from(*h as i32)))
    });
    let set_value = NativeFunction::from_fn_ptr(|_, args, ctx| {
        if let Some(id) = id_arg(args, 0) {
            let v = str_arg(args, 1, ctx);
            let mut dom = DOM.lock();
            dom.set_attr(id, "value", &v);
            if matches!(dom.get(id).map(|n| &n.kind), Some(Kind::Element { .. })) {
                // input.value mirrors the textContent of nothing; keep attr.
            }
        }
        Ok(JsValue::undefined())
    });

    let funcs: [(&str, NativeFunction, usize); 15] = [
        ("__domCreate", create, 1),
        ("__domCreateText", create_text, 1),
        ("__domAppend", append, 2),
        ("__domRemove", remove, 2),
        ("__domSetAttr", set_attr, 3),
        ("__domGetAttr", get_attr, 2),
        ("__domRemoveAttr", remove_attr, 2),
        ("__domSetText", set_text, 2),
        ("__domGetText", get_text, 1),
        ("__domChildren", children, 1),
        ("__domParent", parent, 1),
        ("__domTag", tag, 1),
        ("__domById", by_id, 2),
        ("__domQuery", query, 2),
        ("__domSerialize", serialize, 1),
    ];
    for (name, f, n) in funcs {
        context.register_global_builtin_callable(js_string!(name), n, f)?;
    }
    let _ = context.register_global_builtin_callable(js_string!("__domBody"), 0, body);
    let _ = context.register_global_builtin_callable(
        js_string!("__domDocumentElement"),
        0,
        document_element,
    );
    let _ = context.register_global_builtin_callable(js_string!("__domSetValue"), 2, set_value);
    let _ = context.register_global_property(js_string!("__domDoc"), 0, Attribute::all());

    if let Err(e) = context.eval(boa_engine::Source::from_bytes(DOM_JS)) {
        let msg = format!("js: DOM init failed: {e}\n");
        crate::rt::write_all(2, msg.as_bytes());
        return Err(e);
    }
    Ok(())
}

pub const DOM_JS: &str = include_str!("dom.js");
