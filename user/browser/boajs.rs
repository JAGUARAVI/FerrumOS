//! Page JavaScript through the vendored no_std Boa engine.
//!
//! The browser DOM (integer `NodeId`s) is the single source of truth.  A
//! browser-local bridge implements the same small primitives that the native
//! `/disk/bin/js` DOM bridge uses (`user/js/dom.rs`, `user/js/dom.js`), so the
//! shared DOM/JS wrapper layer runs unchanged.  Boa supplies the language,
//! job queue and GC; this module supplies browser globals, timers, events and
//! computed-style reads.
//!
//! The engine is linked statically (`build/boa/libboa_engine.rlib`, no_std +
//! the FerrumOS `std` shim).  Page scripts use the native ABI only.

#![allow(dead_code)]

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use boa_engine::{
    js_string, Context, JsNativeError, JsResult, JsValue, NativeFunction, Source,
    object::{builtins::JsArray, ObjectInitializer},
    property::Attribute,
};

use crate::dom::{
    Dom, NodeId, KIND_COMMENT, KIND_DOCTYPE, KIND_DOCUMENT, KIND_ELEMENT,
    KIND_FRAGMENT, KIND_TEXT, NONE_ID,
};
use crate::style;

pub const DOM_JS: &str = include_str!("../js/dom.js");

const TIMERS_JS: &str = r#"
(function () {
  const timers = new Map();
  let nextId = 1;
  function schedule(fn, ms, args, repeat) {
    if (typeof fn !== "function") throw new TypeError("timer callback must be a function");
    const delay = Math.max(0, Number(ms) || 0);
    const id = nextId++;
    timers.set(id, { fn: fn, args: args, due: performance.now() + delay, repeat: repeat, delay: delay });
    return id;
  }
  globalThis.setTimeout = function (fn, ms) {
    return schedule(fn, ms, Array.prototype.slice.call(arguments, 2), false);
  };
  globalThis.setInterval = function (fn, ms) {
    return schedule(fn, ms, Array.prototype.slice.call(arguments, 2), true);
  };
  globalThis.clearTimeout = function (id) { timers.delete(Number(id)); };
  globalThis.clearInterval = function (id) { timers.delete(Number(id)); };
  globalThis.__ferrumRunTimers = function (now) {
    let ran = 0;
    const due = [];
    for (const [id, t] of timers) {
      if (t.due <= now) due.push([id, t]);
    }
    for (const [id, t] of due) {
      if (!timers.has(id)) continue;
      if (t.repeat) {
        t.due = now + Math.max(1, t.delay);
      } else {
        timers.delete(id);
      }
      t.fn.apply(globalThis, t.args);
      ran++;
      if (ran >= 64) break;
    }
    return ran;
  };
  globalThis.__ferrumNextDue = function () {
    let due = -1;
    for (const t of timers.values()) {
      if (due < 0 || t.due < due) due = t.due;
    }
    return due;
  };
  globalThis.requestAnimationFrame = function (fn) {
    return setTimeout(function () { fn(performance.now()); }, 16);
  };
  globalThis.cancelAnimationFrame = function (id) { clearTimeout(id); };
  globalThis.queueMicrotask = function (fn) { Promise.resolve().then(fn); };

  function area(name) {
    const map = new Map();
    return {
      getItem: function (k) { const v = map.get(String(k)); return v === undefined ? null : v; },
      setItem: function (k, v) { map.set(String(k), String(v)); },
      removeItem: function (k) { map.delete(String(k)); },
      clear: function () { map.clear(); },
      key: function (i) { const ks = Array.from(map.keys()); return i >= 0 && i < ks.length ? ks[i] : null; },
      get length() { return map.size; },
    };
  }
  globalThis.localStorage = area("local");
  globalThis.sessionStorage = area("session");
})();
"#;

/// Native-webview bridge surface.  This is deliberately small: page code can
/// send one bounded string to its host, and the host can deliver one bounded
/// string to `window.ferrumOnNative`.  It is not a general RPC or DOM proxy.
#[cfg(ferrum_webview)]
const WEBVIEW_JS: &str = r#"
(function () {
  const ferrum = globalThis.ferrum || {};
  ferrum.postMessage = function (message) {
    __ferrumHostMessage(String(message));
  };
  ferrum.version = "0.1";
  globalThis.ferrum = ferrum;
  globalThis.__ferrumNativeMessage = function (message) {
    const text = String(message);
    if (typeof globalThis.ferrumOnNative === "function") {
      globalThis.ferrumOnNative(text);
      return true;
    }
    globalThis.dispatchEvent(new CustomEvent("ferrummessage", { detail: text }));
    return false;
  };
})();
"#;

#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub scripts: usize,
    pub writes: usize,
    pub mutations: usize,
    pub errors: usize,
}

static mut CTX: Option<Context> = None;
static mut DOM_PTR: *mut Dom = core::ptr::null_mut();
static mut DIRTY: bool = false;
static mut TITLE_OVERRIDE: bool = false;
static mut STATS: Stats = Stats { scripts: 0, writes: 0, mutations: 0, errors: 0 };
#[cfg(ferrum_webview)]
static mut HOST_INBOX: Option<Vec<String>> = None;

fn dom<'a>() -> &'a mut Dom {
    let p = unsafe { DOM_PTR };
    debug_assert!(!p.is_null());
    unsafe { &mut *p }
}

fn note_mutation() {
    unsafe {
        STATS.mutations = STATS.mutations.saturating_add(1);
        DIRTY = true;
    }
}

fn arg_id(args: &[JsValue], i: usize) -> Option<NodeId> {
    args.get(i)
        .and_then(|v| v.as_number())
        .filter(|n| *n >= 0.0 && *n < u32::MAX as f64)
        .map(|n| n as NodeId)
}

fn arg_str(args: &[JsValue], i: usize, ctx: &mut Context) -> String {
    args.get(i)
        .map(|v| {
            v.to_string(ctx)
                .map(|s| s.to_std_string_escaped())
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

/// The DOM wrapper exposes `el.style.backgroundColor = ...` as a synthetic
/// `style-backgroundColor` attribute.  Translate it to the DOM's real inline
/// style declaration so scripts can change layout/paint, not just an inert
/// attribute.
fn style_prop_name(synthetic: &str) -> String {
    let raw = synthetic.strip_prefix("style-").unwrap_or(synthetic);
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_uppercase() {
            out.push('-');
            out.push(ch.to_ascii_lowercase());
        } else if ch == '-' {
            out.push('-');
        } else {
            out.push(ch);
        }
    }
    out
}

fn str_value(v: String) -> JsValue {
    JsValue::from(js_string!(v.as_str()))
}

fn node_tag(d: &Dom, id: NodeId) -> String {
    match d.node(id) {
        Some(n) => match n.kind {
            KIND_ELEMENT => n.name.clone(),
            KIND_TEXT => String::from("#text"),
            KIND_COMMENT => String::from("#comment"),
            KIND_DOCTYPE => String::from("#doctype"),
            KIND_FRAGMENT => String::from("#document-fragment"),
            KIND_DOCUMENT => String::from("#document"),
            _ => String::new(),
        },
        None => String::new(),
    }
}

fn computed_value(id: NodeId, name: &str) -> String {
    let st = match dom().node(id) {
        Some(n) => n.style,
        None => return String::new(),
    };
    match name {
        "color" => format!("#{:06x}", st.color & 0xffffff),
        "background-color" | "background" => {
            if st.bg_set {
                format!("#{:06x}", st.bg & 0xffffff)
            } else {
                String::from("transparent")
            }
        }
        "display" => String::from(match st.display {
            style::DISPLAY_NONE => "none",
            style::DISPLAY_INLINE => "inline",
            style::DISPLAY_INLINE_BLOCK => "inline-block",
            style::DISPLAY_FLEX => "flex",
            _ => "block",
        }),
        "font-size" => format!("{}px", 16 * st.scale.max(1) as i32),
        "font-weight" => String::from(if st.is_bold() { "bold" } else { "normal" }),
        "font-style" => String::from(if st.is_italic() { "italic" } else { "normal" }),
        "text-align" => String::from(match st.align {
            2 => "center",
            3 => "right",
            _ => "left",
        }),
        "line-height" => {
            if st.line_h > 0 {
                format!("{}px", st.line_h)
            } else {
                String::from("normal")
            }
        }
        "margin-top" => format!("{}px", st.mt.max(0)),
        "margin-bottom" => format!("{}px", st.mb.max(0)),
        "margin-left" => format!("{}px", st.ml.max(0)),
        "margin-right" => format!("{}px", st.mr.max(0)),
        "padding-top" => format!("{}px", st.pt.max(0)),
        "padding-bottom" => format!("{}px", st.pb.max(0)),
        "padding-left" => format!("{}px", st.pl.max(0)),
        "padding-right" => format!("{}px", st.pr.max(0)),
        "width" => {
            if st.w_px >= 0 {
                format!("{}px", st.w_px)
            } else {
                String::from("auto")
            }
        }
        "height" => {
            if st.h_px >= 0 {
                format!("{}px", st.h_px)
            } else {
                String::from("auto")
            }
        }
        "border-width" => format!("{}px", st.border.max(0)),
        "border-radius" => format!("{}px", st.radius.max(0)),
        "flex-direction" => String::from(if st.flex_dir == style::FLEX_COLUMN {
            "column"
        } else {
            "row"
        }),
        "gap" => format!("{}px", st.gap.max(0)),
        "opacity" => {
            // `opacity` is stored as percent 0..=100 (inherited); render it
            // as the CSS number a script expects.
            let pct = st.opacity.clamp(0, 100) as i32;
            if pct >= 100 {
                String::from("1")
            } else if pct % 10 == 0 {
                format!("0.{}", pct / 10)
            } else {
                format!("0.{:02}", pct)
            }
        }
        "white-space" => String::from(match st.white_space {
            2 => "nowrap",
            3 => "pre",
            _ => "normal",
        }),
        "text-transform" => String::from(match st.text_case {
            1 => "uppercase",
            2 => "lowercase",
            _ => "none",
        }),
        "letter-spacing" => {
            if st.letter_spacing == 0 {
                String::from("normal")
            } else if st.letter_spacing == 1 {
                String::from("normal")
            } else {
                let v = st.letter_spacing as i32;
                if v % 16 == 0 {
                    format!("{}px", v / 16)
                } else {
                    format!("{}.{:02}px", v / 16, (v % 16).abs() * 100 / 16)
                }
            }
        }
        "box-sizing" => String::from(if st.border_box == 1 {
            "border-box"
        } else {
            "content-box"
        }),
        "visibility" => String::from("visible"),
        _ => String::new(),
    }
}

/// The computed properties the style object exposes (camelCase, the form a
/// script reads as a property).  `getPropertyValue("white-space")` maps the
/// same names.
const COMPUTED_PROPS: &[&str] = &[
    "color", "backgroundColor", "display", "fontSize", "fontWeight",
    "fontStyle", "textAlign", "lineHeight", "marginTop", "marginBottom",
    "marginLeft", "marginRight", "paddingTop", "paddingBottom", "paddingLeft",
    "paddingRight", "width", "height", "borderWidth", "borderRadius",
    "flexDirection", "gap", "opacity", "whiteSpace", "textTransform",
    "letterSpacing", "boxSizing",
];

/// camelCase -> `computed_value`'s kebab/lowercase key.
fn camel_to_kebab(name: &str) -> String {
    let mut out = String::new();
    for (i, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i != 0 {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn kebab_to_lower(name: &str) -> String {
    name.to_ascii_lowercase()
}

fn install_globals(context: &mut Context) -> JsResult<()> {
    // console / print: `[jslog] ` is the existing machine-readable marker.
    let log = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let mut out = String::from("[jslog] ");
        for (i, value) in args.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(
                &value
                    .to_string(ctx)
                    .map(|s| s.to_std_string_escaped())
                    .unwrap_or_else(|_| String::from("<error>")),
            );
        }
        out.push('\n');
        crate::write_all(1, out.as_bytes());
        Ok(JsValue::undefined())
    });
    let mut console = boa_engine::object::ObjectInitializer::new(context);
    for name in ["log", "info", "warn", "error", "debug"] {
        console.function(log.clone(), js_string!(name), 1);
    }
    let console = console.build();
    let _ = context.register_global_property(js_string!("console"), console, Attribute::all());
    let _ = context.register_global_builtin_callable(js_string!("print"), 1, log);

    let now = NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::from(crate::uptime() as f64)));
    let performance = boa_engine::object::ObjectInitializer::new(context)
        .function(now, js_string!("now"), 0)
        .build();
    let _ = context.register_global_property(js_string!("performance"), performance, Attribute::all());

    // --- DOM primitives used by user/js/dom.js ----------------------------
    let create = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let tag = arg_str(args, 0, ctx);
        let id = dom().create_element(None, tag.as_bytes());
        Ok(id.map_or(JsValue::null(), |i| JsValue::from(i as i32)))
    });
    let create_text = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let text = arg_str(args, 0, ctx);
        Ok(dom()
            .create_text(&text)
            .map_or(JsValue::null(), |i| JsValue::from(i as i32)))
    });
    let create_fragment = NativeFunction::from_fn_ptr(|_, _, _| {
        Ok(dom()
            .create_fragment()
            .map_or(JsValue::null(), |i| JsValue::from(i as i32)))
    });
    let append = NativeFunction::from_fn_ptr(|_, args, _| {
        if let (Some(p), Some(c)) = (arg_id(args, 0), arg_id(args, 1)) {
            if dom().append_child(p, c) {
                note_mutation();
                return Ok(JsValue::from(true));
            }
        }
        Ok(JsValue::from(false))
    });
    let insert_before = NativeFunction::from_fn_ptr(|_, args, _| {
        if let (Some(p), Some(c), Some(b)) =
            (arg_id(args, 0), arg_id(args, 1), arg_id(args, 2))
        {
            if dom().insert_before(p, c, b) {
                note_mutation();
                return Ok(JsValue::from(true));
            }
        }
        Ok(JsValue::from(false))
    });
    let remove = NativeFunction::from_fn_ptr(|_, args, _| {
        if let (Some(p), Some(c)) = (arg_id(args, 0), arg_id(args, 1)) {
            if dom().remove_child(p, c) {
                note_mutation();
                return Ok(JsValue::from(true));
            }
        }
        Ok(JsValue::from(false))
    });
    let set_attr = NativeFunction::from_fn_ptr(|_, args, ctx| {
        if let Some(id) = arg_id(args, 0) {
            let name = arg_str(args, 1, ctx);
            let value = arg_str(args, 2, ctx);
            if name.starts_with("style-") {
                dom().set_style_prop(id, &style_prop_name(&name), &value);
                note_mutation();
            } else if dom().set_attr(id, &name, &value) {
                note_mutation();
            }
        }
        Ok(JsValue::undefined())
    });
    let get_attr = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let Some(id) = arg_id(args, 0) else { return Ok(JsValue::null()) };
        let name = arg_str(args, 1, ctx);
        if name.starts_with("style-") {
            return Ok(str_value(dom().style_prop(id, &style_prop_name(&name))));
        }
        match dom().attr(id, &name) {
            Some(v) => Ok(str_value(v.to_string())),
            None => Ok(JsValue::null()),
        }
    });
    let remove_attr = NativeFunction::from_fn_ptr(|_, args, ctx| {
        if let Some(id) = arg_id(args, 0) {
            let name = arg_str(args, 1, ctx);
            if name.starts_with("style-") {
                dom().remove_style_prop(id, &style_prop_name(&name));
                note_mutation();
            } else if dom().remove_attr(id, &name) {
                note_mutation();
            }
        }
        Ok(JsValue::undefined())
    });
    let set_text = NativeFunction::from_fn_ptr(|_, args, ctx| {
        if let Some(id) = arg_id(args, 0) {
            let text = arg_str(args, 1, ctx);
            dom().set_text_content(id, &text);
            note_mutation();
        }
        Ok(JsValue::undefined())
    });
    let get_text = NativeFunction::from_fn_ptr(|_, args, _| {
        let Some(id) = arg_id(args, 0) else { return Ok(str_value(String::new())) };
        Ok(str_value(dom().text_content(id)))
    });
    let children = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let Some(id) = arg_id(args, 0) else { return Ok(JsValue::null()) };
        let ids = dom().child_nodes(id);
        let values: Vec<JsValue> = ids.into_iter().map(|i| JsValue::from(i as i32)).collect();
        Ok(JsArray::from_iter(values, ctx).into())
    });
    let parent = NativeFunction::from_fn_ptr(|_, args, _| {
        let Some(id) = arg_id(args, 0) else { return Ok(JsValue::null()) };
        let d = dom();
        Ok(match d.node(id).map(|n| n.parent) {
            Some(p) if p != NONE_ID => JsValue::from(p as i32),
            _ => JsValue::null(),
        })
    });
    let tag = NativeFunction::from_fn_ptr(|_, args, _| {
        let Some(id) = arg_id(args, 0) else { return Ok(str_value(String::new())) };
        Ok(str_value(node_tag(dom(), id)))
    });
    let by_id = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let id = arg_str(args, 1, ctx);
        Ok(dom()
            .get_element_by_id(&id)
            .map_or(JsValue::null(), |i| JsValue::from(i as i32)))
    });
    let query = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let root = arg_id(args, 0).unwrap_or_else(|| dom().document_id());
        let selector = arg_str(args, 1, ctx);
        let ids = dom().query_selector_all(root, &selector);
        let values: Vec<JsValue> = ids.into_iter().map(|i| JsValue::from(i as i32)).collect();
        Ok(JsArray::from_iter(values, ctx).into())
    });
    let serialize = NativeFunction::from_fn_ptr(|_, args, _| {
        let id = arg_id(args, 0).unwrap_or(0);
        Ok(str_value(dom().inner_html(id)))
    });
    let clone_node = NativeFunction::from_fn_ptr(|_, args, _| {
        let Some(id) = arg_id(args, 0) else { return Ok(JsValue::null()) };
        let deep = args.get(1).and_then(|v| v.as_boolean()).unwrap_or(false);
        let new_id = dom().clone_node(id, deep);
        note_mutation();
        Ok(if new_id == NONE_ID {
            JsValue::null()
        } else {
            JsValue::from(new_id as i32)
        })
    });
    let body = NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::from(dom().body_id() as i32)));
    let document_element =
        NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::from(dom().html_id() as i32)));
    let doctype = NativeFunction::from_fn_ptr(|_, _, _| {
        let d = dom();
        for id in d.child_nodes(d.document_id()) {
            if d.node(id).map(|n| n.kind) == Some(KIND_DOCTYPE) {
                return Ok(JsValue::from(id as i32));
            }
        }
        Ok(JsValue::null())
    });
    let value = NativeFunction::from_fn_ptr(|_, args, _| {
        let Some(id) = arg_id(args, 0) else { return Ok(JsValue::null()) };
        Ok(match dom().form_value(id) {
            Some(v) => str_value(v),
            None => JsValue::null(),
        })
    });
    let set_value = NativeFunction::from_fn_ptr(|_, args, ctx| {
        if let Some(id) = arg_id(args, 0) {
            let v = arg_str(args, 1, ctx);
            dom().set_form_value(id, &v);
            note_mutation();
        }
        Ok(JsValue::undefined())
    });
    let checked = NativeFunction::from_fn_ptr(|_, args, _| {
        let Some(id) = arg_id(args, 0) else { return Ok(JsValue::from(false)) };
        Ok(JsValue::from(dom().checked(id)))
    });
    let set_checked = NativeFunction::from_fn_ptr(|_, args, _| {
        if let Some(id) = arg_id(args, 0) {
            let v = args.get(1).and_then(|v| v.as_boolean()).unwrap_or(false);
            dom().set_checked(id, v);
            note_mutation();
        }
        Ok(JsValue::undefined())
    });
    let computed = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let Some(id) = arg_id(args, 0) else { return Ok(str_value(String::new())) };
        let name = arg_str(args, 1, ctx);
        Ok(str_value(computed_value(id, &name)))
    });
    // `getComputedStyle(el)` returns a style object whose camelCase (and
    // kebab-case / CSSStyleDeclaration `getPropertyValue`) reads map to the
    // same computed values.  Built on the same `computed_value` primitive so
    // the compact interpreter and Boa cannot disagree.
    let computed_style = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let id = arg_id(args, 0).unwrap_or(0);
        let mut obj = ObjectInitializer::new(ctx);
        for name in COMPUTED_PROPS {
            let v = computed_value(id, name);
            obj.property(js_string!(*name), js_string!(v.clone()), Attribute::all());
            // kebab-case alias: `white-space` is not a valid JS identifier,
            // so scripts use getPropertyValue for it.
            let kebab = camel_to_kebab(name);
            if kebab != *name {
                obj.property(js_string!(kebab), js_string!(v), Attribute::all());
            }
        }
        let getter = NativeFunction::from_fn_ptr(|this, args, ctx| {
            // The element id travels on the style object as `__ferrumId`, so
            // the getter is a plain fn pointer (no captured state).
            let id = this
                .as_object()
                .and_then(|o| o.get(js_string!("__ferrumId"), ctx).ok())
                .and_then(|v| v.as_number())
                .map(|n| n as NodeId)
                .unwrap_or(NONE_ID);
            let name = arg_str(args, 0, ctx);
            let snake = kebab_to_lower(&name);
            Ok(str_value(computed_value(id, &snake)))
        });
        obj.function(getter, js_string!("getPropertyValue"), 1)
            .property(js_string!("__ferrumId"), JsValue::from(id as i32),
                      Attribute::all());
        Ok(obj.build().into())
    });
    let note_write = NativeFunction::from_fn_ptr(|_, _, _| {
        unsafe { STATS.writes = STATS.writes.saturating_add(1) };
        Ok(JsValue::undefined())
    });
    let note_title = NativeFunction::from_fn_ptr(|_, _, _| {
        unsafe { TITLE_OVERRIDE = true };
        Ok(JsValue::undefined())
    });
    let note_mutation_fn = NativeFunction::from_fn_ptr(|_, _, _| {
        note_mutation();
        Ok(JsValue::undefined())
    });

    let funcs: [(&str, NativeFunction, usize); 24] = [
        ("__domCreate", create, 1),
        ("__domCreateText", create_text, 1),
        ("__domCreateFragment", create_fragment, 0),
        ("__domAppend", append, 2),
        ("__domInsertBefore", insert_before, 3),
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
        ("__domClone", clone_node, 2),
        ("__domDoctype", doctype, 0),
        ("__domValue", value, 1),
        ("__domSetValue", set_value, 2),
        ("__domChecked", checked, 1),
        ("__domSetChecked", set_checked, 2),
        ("__domComputed", computed, 2),
    ];
    for (name, f, n) in funcs {
        let _ = context.register_global_builtin_callable(js_string!(name), n, f);
    }
    let _ = context.register_global_builtin_callable(
        js_string!("getComputedStyle"), 1, computed_style);
    for (name, f, n) in [
        ("__domBody", body, 0),
        ("__domDocumentElement", document_element, 0),
        ("__domNoteWrite", note_write, 0),
        ("__domNoteTitle", note_title, 0),
        ("__domNoteMutation", note_mutation_fn, 0),
    ] {
        let _ = context.register_global_builtin_callable(js_string!(name), n, f);
    }
    let _ = context.register_global_property(js_string!("__domDoc"), 0, Attribute::all());
    #[cfg(ferrum_webview)]
    {
        let post = NativeFunction::from_fn_ptr(|_, args, ctx| {
            if let Some(msgs) = unsafe { (*core::ptr::addr_of_mut!(HOST_INBOX)).as_mut() } {
                if msgs.len() < 16 {
                    let mut text = arg_str(args, 0, ctx);
                    if text.len() > 4096 {
                        text.truncate(4096);
                    }
                    msgs.push(text);
                }
            } else {
                let mut text = arg_str(args, 0, ctx);
                if text.len() > 4096 {
                    text.truncate(4096);
                }
                unsafe {
                    *core::ptr::addr_of_mut!(HOST_INBOX) = Some(alloc::vec![text]);
                }
            }
            Ok(JsValue::undefined())
        });
        let _ = context.register_global_builtin_callable(
            js_string!("__ferrumHostMessage"),
            1,
            post,
        );
    }
    let navigator = {
        let mut o = boa_engine::object::ObjectInitializer::new(context);
        o.property(
            js_string!("userAgent"),
            js_string!("FerrumOS/0.2 (Boa 0.21.1; native ABI)"),
            Attribute::all(),
        )
        .property(js_string!("language"), js_string!("en-US"), Attribute::all())
        .build()
    };
    let _ = context.register_global_property(js_string!("navigator"), navigator, Attribute::all());
    Ok(())
}

fn new_context(url: &[u8]) -> JsResult<Context> {
    let mut context = Context::default();
    let u = core::str::from_utf8(url).unwrap_or("");
    let _ = context.register_global_property(
        js_string!("__ferrumUrl"),
        js_string!(u),
        Attribute::all(),
    );
    install_globals(&mut context)?;
    context.eval(Source::from_bytes(TIMERS_JS))?;
    // The shared DOM wrapper layer used by /disk/bin/js.
    context.eval(Source::from_bytes(DOM_JS))?;
    #[cfg(ferrum_webview)]
    context.eval(Source::from_bytes(WEBVIEW_JS))?;
    Ok(context)
}

fn context() -> &'static mut Context {
    unsafe {
        let p = core::ptr::addr_of_mut!(CTX);
        if (*p).is_none() {
            *p = Some(new_context(b"").expect("Boa context"));
        }
        (*p).as_mut().unwrap()
    }
}

fn call_global(name: &str, args: &[JsValue], context: &mut Context) -> Result<JsValue, boa_engine::JsError> {
    let f = context
        .global_object()
        .get(js_string!(name), context)?
        .as_callable()
        .ok_or_else(|| boa_engine::JsError::from(JsNativeError::typ().with_message("global callable missing")))?;
    f.call(&JsValue::undefined(), args, context)
}

pub fn platform_init() {
    std::platform::set_write(|b| {
        crate::write_all(1, b);
    });
    std::platform::set_abort(|| crate::exit(134));
    std::platform::set_exit(|code| crate::exit(code));
    std::platform::set_now_nanos(now_nanos);
    std::platform::set_epoch_nanos(now_nanos);
    std::platform::set_random(random_u64);
}

fn now_nanos() -> u64 {
    crate::uptime().saturating_mul(1_000_000)
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    if crate::random(&mut b) == 8 {
        u64::from_le_bytes(b)
    } else {
        let t = crate::uptime();
        t.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x2545_f491_4f6c_dd1d
    }
}

pub fn reset() {
    unsafe {
        let p = core::ptr::addr_of_mut!(CTX);
        *p = None;
        DOM_PTR = core::ptr::null_mut();
        DIRTY = false;
        TITLE_OVERRIDE = false;
        STATS = Stats::default();
        #[cfg(ferrum_webview)]
        {
            *core::ptr::addr_of_mut!(HOST_INBOX) = None;
        }
    }
}

pub fn run_document(dom: &mut Dom) -> Stats {
    let scripts = dom.scripts();
    // No script element means no page JS, timers or listeners.  Do not create a
    // Boa context for static pages; this also keeps navigation between
    // scriptless pages from accumulating engine state.
    if scripts.is_empty() {
        return Stats::default();
    }
    unsafe { DOM_PTR = dom as *mut Dom };
    let ctx = context();
    let mut st = Stats::default();
    let _ = ctx.run_jobs();
    for (_id, source) in scripts {
        st.scripts += 1;
        match ctx.eval(Source::from_bytes(source.as_bytes())) {
            Ok(_) => {}
            Err(e) => {
                st.errors += 1;
                let msg = format!("[js] page script error: {e}\n");
                crate::write_all(1, msg.as_bytes());
            }
        }
        let _ = ctx.run_jobs();
    }
    unsafe {
        STATS.scripts = st.scripts;
        STATS.errors = STATS.errors.saturating_add(st.errors);
    }
    unsafe { DOM_PTR = core::ptr::null_mut() };
    take_stats()
}

fn take_stats() -> Stats {
    unsafe { STATS }
}

pub fn run_timers(dom: &mut Dom, now: u64, _drain_zero: bool) -> bool {
    unsafe {
        if (*core::ptr::addr_of!(CTX)).is_none() {
            return false;
        }
    }
    unsafe { DOM_PTR = dom as *mut Dom };
    let ctx = context();
    let ran = call_global(
        "__ferrumRunTimers",
        &[JsValue::from(now as f64)],
        ctx,
    )
    .ok()
    .and_then(|v| v.as_number())
    .unwrap_or(0.0);
    let _ = ctx.run_jobs();
    unsafe { DOM_PTR = core::ptr::null_mut() };
    ran > 0.0
}

pub fn tick(dom: &mut Dom, now: u64) -> bool {
    run_timers(dom, now, false)
}

pub fn dispatch(dom: &mut Dom, target: u32, kind: &[u8], key: &[u8]) -> bool {
    unsafe {
        if (*core::ptr::addr_of!(CTX)).is_none() {
            return false;
        }
    }
    unsafe { DOM_PTR = dom as *mut Dom };
    let ctx = context();
    let ty = core::str::from_utf8(kind).unwrap_or("click");
    let k = core::str::from_utf8(key).unwrap_or("");
    let prevented = call_global(
        "__ferrumDispatch",
        &[
            JsValue::from(target as i32),
            JsValue::from(js_string!(ty)),
            JsValue::from(js_string!(k)),
        ],
        ctx,
    )
    .ok()
    .and_then(|v| v.as_boolean())
    .map(|ok| !ok)
    .unwrap_or(false);
    let _ = ctx.run_jobs();
    unsafe { DOM_PTR = core::ptr::null_mut() };
    prevented
}

pub fn take_dirty() -> bool {
    unsafe {
        let d = DIRTY;
        DIRTY = false;
        d
    }
}

/// Pop the oldest message a webview page sent with `ferrum.postMessage()`.
/// The queue is bounded in the native bridge (16 messages, 4 KiB each).
#[cfg(ferrum_webview)]
pub fn take_host_message() -> Option<String> {
    unsafe {
        let inbox = (*core::ptr::addr_of_mut!(HOST_INBOX)).as_mut()?;
        if inbox.is_empty() {
            None
        } else {
            Some(inbox.remove(0))
        }
    }
}

/// Deliver a host string to `window.ferrumOnNative` in the live page.  Returns
/// false when the page installed no handler or no script context exists.
#[cfg(ferrum_webview)]
pub fn deliver_native_message(dom: &mut Dom, message: &str) -> bool {
    unsafe {
        if (*core::ptr::addr_of!(CTX)).is_none() {
            return false;
        }
    }
    unsafe { DOM_PTR = dom as *mut Dom };
    let ctx = context();
    let delivered = call_global(
        "__ferrumNativeMessage",
        &[JsValue::from(js_string!(message))],
        ctx,
    )
    .ok()
    .and_then(|v| v.as_boolean())
    .unwrap_or(false);
    let _ = ctx.run_jobs();
    unsafe { DOM_PTR = core::ptr::null_mut() };
    delivered
}

pub fn next_due() -> Option<u64> {
    unsafe {
        if (*core::ptr::addr_of!(CTX)).is_none() {
            return None;
        }
    }
    let ctx = context();
    let due = call_global("__ferrumNextDue", &[], ctx)
        .ok()
        .and_then(|v| v.as_number())
        .unwrap_or(-1.0);
    if due < 0.0 {
        None
    } else {
        Some(due.max(0.0) as u64)
    }
}

pub fn title_override() -> bool {
    unsafe { TITLE_OVERRIDE }
}

pub fn mark_dirty() {
    mark_dirty();
}