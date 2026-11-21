//! FerrumOS native JS command line and host bindings.
//!
//! M0/M1: engine bootstrap, `print`/`console.log`, error reporting, promise
//! job draining.
//! M2: PIT/RTC `performance.now`/`Date`, a real timer event loop,
//! `fetch`/XHR over the native socket syscalls, and bounded RAM-backed
//! `localStorage`/`sessionStorage`.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use alloc::{format, vec};

use boa_engine::{
    Context, JsNativeError, JsValue, NativeFunction, Source, js_string,
    object::{JsObject, ObjectInitializer},
    property::Attribute,
};

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use crate::rt;

fn js_to_string(value: &JsValue, context: &mut Context) -> String {
    value
        .to_string(context)
        .map(|s| s.to_std_string_escaped())
        .unwrap_or_else(|_| String::from("<error>"))
}

fn arg_string(args: &[JsValue], i: usize, context: &mut Context) -> String {
    args.get(i).map_or_else(String::new, |v| js_to_string(v, context))
}

fn print_values(args: &[JsValue], context: &mut Context) {
    let mut out = String::new();
    for (i, value) in args.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&js_to_string(value, context));
    }
    out.push('\n');
    rt::write_all(1, out.as_bytes());
}

static LOCAL: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn storage_key(area: &str, key: &str) -> String {
    let mut s = String::with_capacity(area.len() + 1 + key.len());
    s.push_str(area);
    s.push(':');
    s.push_str(key);
    s
}

fn install_globals(context: &mut Context) {
    let print = NativeFunction::from_fn_ptr(|_, args, ctx| {
        print_values(args, ctx);
        Ok(JsValue::undefined())
    });
    let _ = context.register_global_builtin_callable(js_string!("print"), 1, print);

    let mut console = ObjectInitializer::new(context);
    for name in ["log", "info", "warn", "error", "debug"] {
        let f = NativeFunction::from_fn_ptr(|_, args, ctx| {
            print_values(args, ctx);
            Ok(JsValue::undefined())
        });
        console.function(f, js_string!(name), 1);
    }
    let console = console.build();
    let _ = context.register_global_property(js_string!("console"), console, Attribute::all());

    // performance.now(): milliseconds since boot, from SYS_UPTIME.
    let now = NativeFunction::from_fn_ptr(|_, _, _| {
        Ok(JsValue::from(rt::uptime() as f64))
    });
    let performance = ObjectInitializer::new(context)
        .function(now, js_string!("now"), 0)
        .build();
    let _ = context.register_global_property(
        js_string!("performance"),
        performance,
        Attribute::all(),
    );

    // ---------------------------------------------------------------------
    // fetch / XMLHttpRequest primitives
    // ---------------------------------------------------------------------
    let http_get = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let url = arg_string(args, 0, ctx);
        if url.starts_with("https://") {
            return Err(JsNativeError::typ()
                .with_message("TLS is not supported by the native FerrumOS runtime")
                .into());
        }
        let mut body = vec![0u8; 1024 * 1024];
        let out = crate::net::http_get(url.as_bytes(), &mut body);
        if !out.ok {
            let msg = core::str::from_utf8(crate::net::err_str(out.err))
                .unwrap_or("network error")
                .to_string();
            return Err(JsNativeError::typ().with_message(msg).into());
        }
        let text = core::str::from_utf8(&body[..out.body_len])
            .unwrap_or("")
            .to_string();
        let reason = core::str::from_utf8(&out.reason[..out.reason_len])
            .unwrap_or("")
            .to_string();
        let content_type = core::str::from_utf8(&out.content_type[..out.ct_len])
            .unwrap_or("")
            .to_string();
        let mut obj = ObjectInitializer::new(ctx);
        obj.property(js_string!("status"), out.status as i32, Attribute::all())
            .property(js_string!("reason"), js_string!(reason.as_str()), Attribute::all())
            .property(js_string!("contentType"), js_string!(content_type.as_str()), Attribute::all())
            .property(js_string!("body"), js_string!(text.as_str()), Attribute::all());
        Ok(obj.build().into())
    });
    let _ = context.register_global_builtin_callable(js_string!("__ferrumHttpGet"), 1, http_get);

    // ---------------------------------------------------------------------
    // bounded RAM storage (M2); survives for the life of the process
    // ---------------------------------------------------------------------
    let get = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let area = arg_string(args, 0, ctx);
        let key = arg_string(args, 1, ctx);
        let store = LOCAL.lock();
        match store.get(&storage_key(&area, &key)) {
            Some(v) => Ok(JsValue::from(js_string!(v.as_str()))),
            None => Ok(JsValue::null()),
        }
    });
    let set = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let area = arg_string(args, 0, ctx);
        let key = arg_string(args, 1, ctx);
        let value = arg_string(args, 2, ctx);
        LOCAL.lock().insert(storage_key(&area, &key), value);
        Ok(JsValue::undefined())
    });
    let del = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let area = arg_string(args, 0, ctx);
        let key = arg_string(args, 1, ctx);
        LOCAL.lock().remove(&storage_key(&area, &key));
        Ok(JsValue::undefined())
    });
    let clear = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let area = arg_string(args, 0, ctx);
        let prefix = format!("{area}:");
        LOCAL.lock().retain(|k, _| !k.starts_with(&prefix));
        Ok(JsValue::undefined())
    });
    let len = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let area = arg_string(args, 0, ctx);
        let prefix = format!("{area}:");
        let n = LOCAL.lock().keys().filter(|k| k.starts_with(&prefix)).count();
        Ok(JsValue::from(n as i32))
    });
    let key_at = NativeFunction::from_fn_ptr(|_, args, ctx| {
        let area = arg_string(args, 0, ctx);
        let index = args
            .get(1)
            .and_then(JsValue::as_number)
            .unwrap_or(-1.0) as isize;
        if index < 0 {
            return Ok(JsValue::null());
        }
        let prefix = format!("{area}:");
        let store = LOCAL.lock();
        let mut keys: Vec<&String> = store.keys().filter(|k| k.starts_with(&prefix)).collect();
        keys.sort();
        match keys.get(index as usize) {
            Some(k) => Ok(JsValue::from(js_string!(&k[prefix.len()..]))),
            None => Ok(JsValue::null()),
        }
    });

    for (name, f, n) in [
        ("__storageGet", get, 2),
        ("__storageSet", set, 3),
        ("__storageDelete", del, 2),
        ("__storageClear", clear, 1),
        ("__storageLen", len, 1),
        ("__storageKey", key_at, 2),
    ] {
        let _ = context.register_global_builtin_callable(js_string!(name), n, f);
    }

    // Timer / fetch / DOM-independent Web API layer written in JS.  Keeping
    // the callback closures in JS means the GC traces them correctly.
    if let Err(err) = context.eval(Source::from_bytes(HOST_JS)) {
        let msg = format!("js: host runtime init failed: {err}\n");
        rt::write_all(2, msg.as_bytes());
    }

    let _ = context.register_global_property(
        js_string!("globalThis"),
        context.global_object(),
        Attribute::all(),
    );

    if let Err(err) = crate::dom::install(context) {
        let msg = format!("js: DOM init failed: {err}\n");
        rt::write_all(2, msg.as_bytes());
    }
}

/// Normalise a JavaScript URL string and read a file through the VFS.
fn read_script(path: &str) -> Option<Vec<u8>> {
    rt::read_file(path)
}

fn global_function(context: &mut Context, name: &str) -> Option<JsObject> {
    let value = context.global_object().get(js_string!(name), context).ok()?;
    value.as_callable()
}

fn call_js(
    function: &JsObject,
    args: &[JsValue],
    context: &mut Context,
) -> Result<JsValue, boa_engine::JsError> {
    function.call(&JsValue::undefined(), args, context)
}

fn run_event_loop(context: &mut Context) -> Result<(), boa_engine::JsError> {
    let run_timers = global_function(context, "__ferrumRunTimers");
    let next_due = global_function(context, "__ferrumNextDue");
    let start = rt::uptime();
    let mut iterations = 0usize;

    loop {
        context.run_jobs()?;
        let now = rt::uptime() as f64;
        let pending = match &run_timers {
            Some(f) => call_js(f, &[JsValue::from(now)], context)?
                .as_number()
                .unwrap_or(0.0),
            None => 0.0,
        };
        if pending <= 0.0 {
            break;
        }
        iterations += 1;
        if iterations > 100_000 || rt::uptime().saturating_sub(start) > 120_000 {
            rt::write_all(2, b"js: event loop did not settle (timer limit)\n");
            break;
        }
        let due = match &next_due {
            Some(f) => call_js(f, &[], context)?
                .as_number()
                .unwrap_or(now),
            None => now,
        };
        if due > now {
            let wait = (due - now).min(50.0) as u64;
            rt::sleep(wait.max(1));
        }
    }
    Ok(())
}

fn dump_document(context: &mut Context, path: &str) {
    let result = (|| -> Result<(), boa_engine::JsError> {
        let document = context.global_object().get(js_string!("document"), context)?;
        let document = document
            .as_object()
            .ok_or_else(|| JsNativeError::typ().with_message("no document"))?;
        let body = document.get(js_string!("body"), context)?;
        let body = body
            .as_object()
            .ok_or_else(|| JsNativeError::typ().with_message("no body"))?;
        let html = body.get(js_string!("innerHTML"), context)?;
        let html = html.to_string(context)?.to_std_string_escaped();
        let title = document.get(js_string!("title"), context)?;
        let title = title.to_string(context)?.to_std_string_escaped();
        let page = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title></head><body>{html}</body></html>\n"
        );
        let n = rt::write_file(path, page.as_bytes());
        if n < 0 {
            let msg = format!("js: cannot write {path} ({n})\n");
            rt::write_all(2, msg.as_bytes());
        }
        Ok(())
    })();
    if let Err(err) = result {
        let msg = format!("js: DOM dump failed: {err}\n");
        rt::write_all(2, msg.as_bytes());
    }
}

pub fn run(argc: usize, argv: *const *const u8) -> i32 {
    let mut args: Vec<&str> = Vec::new();
    for i in 0..argc.min(16) {
        let ptr = unsafe { argv.add(i) };
        if ptr.is_null() {
            break;
        }
        let p = unsafe { *ptr };
        if p.is_null() {
            break;
        }
        let mut len = 0;
        while len < 4096 && unsafe { *p.add(len) } != 0 {
            len += 1;
        }
        let bytes = unsafe { core::slice::from_raw_parts(p, len) };
        args.push(core::str::from_utf8(bytes).unwrap_or(""));
    }

    let mut code: Option<Vec<u8>> = None;
    let mut from_eval = false;
    let mut dump_dom: Option<String> = None;
    let mut show_heap = false;
    let mut i = 1;
    while i < args.len() {
        match args[i] {
            "-e" | "--eval" => {
                if i + 1 >= args.len() {
                    rt::write_all(2, b"js: -e needs a code argument\n");
                    return 2;
                }
                code = Some(args[i + 1].as_bytes().to_vec());
                from_eval = true;
                i += 2;
            }
            "--heap" => {
                show_heap = true;
                i += 1;
            }
            "--dump-dom" => {
                if i + 1 >= args.len() {
                    rt::write_all(2, b"js: --dump-dom needs a path\n");
                    return 2;
                }
                dump_dom = Some(String::from(args[i + 1]));
                i += 2;
            }
            "--version" | "-v" => {
                rt::write_all(1, b"ferrum-js 0.1 (Boa 0.21.1, native int 0x80)\n");
                return 0;
            }
            "--help" | "-h" => {
                rt::write_all(
                    1,
                    b"usage: js [-e CODE] [FILE]\n  -e, --eval CODE   evaluate CODE\n  -v, --version     print version\n",
                );
                return 0;
            }
            other if !other.starts_with('-') => match read_script(other) {
                Some(data) => {
                    code = Some(data);
                }
                None => {
                    let msg = format!("js: cannot read {other}\n");
                    rt::write_all(2, msg.as_bytes());
                    return 2;
                }
            },
            other => {
                let msg = format!("js: unknown option {other}\n");
                rt::write_all(2, msg.as_bytes());
                return 2;
            }
        }
        i += 1;
    }

    let Some(code) = code else {
        rt::write_all(2, b"js: no input (use -e CODE or a file)\n");
        return 2;
    };

    let mut context = Context::default();
    install_globals(&mut context);

    let source = match core::str::from_utf8(&code) {
        Ok(s) => Source::from_bytes(s),
        Err(_) => {
            rt::write_all(2, b"js: input is not UTF-8\n");
            return 1;
        }
    };

    match context.eval(source) {
        Ok(value) => {
            if let Some(fire) = global_function(&mut context, "__ferrumFireLoad") {
                let _ = call_js(&fire, &[], &mut context);
            }
            if let Err(err) = run_event_loop(&mut context) {
                let msg = format!("Uncaught {err}\n");
                rt::write_all(2, msg.as_bytes());
                return 1;
            }
            if let Some(path) = &dump_dom {
                dump_document(&mut context, path);
            }
            if show_heap {
                let (chunks, total, free) = crate::heap::stats();
                let msg = format!(
                    "heap: chunks={chunks} mapped={total} free={free} used={}\n",
                    total.saturating_sub(free)
                );
                rt::write_all(1, msg.as_bytes());
            }
            if from_eval && !value.is_undefined() {
                let s = js_to_string(&value, &mut context);
                rt::write_all(1, s.as_bytes());
                rt::write_all(1, b"\n");
            }
            0
        }
        Err(err) => {
            let msg = format!("Uncaught {err}\n");
            rt::write_all(2, msg.as_bytes());
            1
        }
    }
}

const HOST_JS: &str = r#"
(function () {
  const timers = new Map();
  let nextId = 1;
  function schedule(fn, ms, args, repeat) {
    if (typeof fn !== "function") throw new TypeError("timer callback must be a function");
    const id = nextId++;
    const delay = Math.max(0, Number(ms) || 0);
    timers.set(id, { fn, args, due: performance.now() + delay, repeat, delay });
    return id;
  }
  globalThis.setTimeout = function (fn, ms, ...args) { return schedule(fn, ms, args, false); };
  globalThis.setInterval = function (fn, ms, ...args) { return schedule(fn, ms, args, true); };
  globalThis.clearTimeout = function (id) { timers.delete(id); };
  globalThis.clearInterval = function (id) { timers.delete(id); };
  globalThis.queueMicrotask = function (fn) { Promise.resolve().then(fn); };
  globalThis.__ferrumRunTimers = function (now) {
    let ran = 0;
    for (const [id, t] of Array.from(timers)) {
      if (t.due <= now) {
        if (t.repeat) t.due = now + t.delay;
        else timers.delete(id);
        t.fn.apply(undefined, t.args);
        if (++ran > 5000) break;
      }
    }
    return timers.size;
  };
  globalThis.__ferrumNextDue = function () {
    let due = Infinity;
    for (const t of timers.values()) if (t.due < due) due = t.due;
    return due;
  };

  globalThis.fetch = function (input) {
    return new Promise(function (resolve, reject) {
      try {
        const r = __ferrumHttpGet(String(input));
        resolve({
          ok: r.status >= 200 && r.status < 300,
          status: r.status,
          statusText: r.reason,
          url: String(input),
          headers: {
            get: function (name) {
              return String(name).toLowerCase() === "content-type" ? r.contentType : null;
            }
          },
          text: function () { return Promise.resolve(r.body); },
          json: function () { return Promise.resolve(JSON.parse(r.body)); }
        });
      } catch (e) { reject(e); }
    });
  };

  globalThis.XMLHttpRequest = class XMLHttpRequest {
    constructor() {
      this.readyState = 0; this.status = 0; this.responseText = ""; this.response = "";
      this.onload = null; this.onerror = null; this.onreadystatechange = null;
      this._url = "";
    }
    open(method, url) { this._url = String(url); this.readyState = 1; }
    setRequestHeader() {}
    getResponseHeader(name) {
      return String(name).toLowerCase() === "content-type" ? this._contentType || null : null;
    }
    send() {
      try {
        const r = __ferrumHttpGet(this._url);
        this.status = r.status; this.responseText = r.body; this.response = r.body;
        this._contentType = r.contentType; this.readyState = 4;
        if (this.onreadystatechange) this.onreadystatechange();
        if (this.onload) this.onload();
      } catch (e) {
        this.status = 0; this.readyState = 4;
        if (this.onreadystatechange) this.onreadystatechange();
        if (this.onerror) this.onerror(e);
      }
    }
  };

  function makeStorage(area) {
    return {
      getItem: function (k) { const v = __storageGet(area, String(k)); return v === null ? null : v; },
      setItem: function (k, v) { __storageSet(area, String(k), String(v)); },
      removeItem: function (k) { __storageDelete(area, String(k)); },
      clear: function () { __storageClear(area); },
      key: function (i) { return __storageKey(area, i); },
      get length() { return __storageLen(area); }
    };
  }
  globalThis.localStorage = makeStorage("l");
  globalThis.sessionStorage = makeStorage("s");
})();
"#;
