// FerrumOS bounded DOM (JS wrappers over user/js/dom.rs integer nodes).
(function () {
  const wrapCache = new Map();

  function tagOf(id) {
    return __domTag(id);
  }

  function wrap(id) {
    if (id === null || id === undefined) return null;
    id = Number(id);
    if (id < 0) return null;
    const cached = wrapCache.get(id);
    if (cached) return cached;
    let node;
    const tag = tagOf(id);
    if (tag === "#text") node = new Text(id);
    else if (tag === "#document") node = new Document(id);
    else node = new Element(id);
    wrapCache.set(id, node);
    return node;
  }

  function decode(s) {
    return String(s)
      .replace(/&lt;/g, "<")
      .replace(/&gt;/g, ">")
      .replace(/&quot;/g, '"')
      .replace(/&#39;/g, "'")
      .replace(/&amp;/g, "&");
  }

  function escapeHTML(s) {
    return String(s)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;");
  }

  const VOID = { br: 1, img: 1, input: 1, meta: 1, link: 1, hr: 1, area: 1, base: 1, col: 1, embed: 1, source: 1, track: 1, wbr: 1 };

  function parseHTML(html, parent) {
    const re = /<(\/?)([a-zA-Z][\w:-]*)((?:\s+[^>]*?)?)(\/?)>|([^<]+)/g;
    const stack = [parent];
    let m;
    while ((m = re.exec(String(html))) !== null) {
      if (m[5] !== undefined) {
        const text = decode(m[5]);
        if (text) stack[stack.length - 1].appendChild(document.createTextNode(text));
        continue;
      }
      const closing = m[1] === "/";
      const name = m[2].toLowerCase();
      if (closing) {
        if (stack.length > 1) stack.pop();
        continue;
      }
      const el = document.createElement(name);
      const attrs = m[3] || "";
      const ar = /([^\s=\/>]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?/g;
      let a;
      while ((a = ar.exec(attrs)) !== null) {
        if (!a[1]) continue;
        el.setAttribute(a[1].toLowerCase(), decode(a[2] || a[3] || a[4] || ""));
      }
      stack[stack.length - 1].appendChild(el);
      if (!m[4] && !VOID[name]) stack.push(el);
    }
  }

  class Event {
    constructor(type, init) {
      init = init || {};
      this.type = String(type);
      this.bubbles = init.bubbles !== false;
      this.cancelable = init.cancelable !== false;
      this.defaultPrevented = false;
      this.propagationStopped = false;
      this.immediateStopped = false;
      this.target = null;
      this.currentTarget = null;
      this.timeStamp = performance.now();
    }
    preventDefault() { this.defaultPrevented = true; }
    stopPropagation() { this.propagationStopped = true; }
    stopImmediatePropagation() { this.propagationStopped = true; this.immediateStopped = true; }
  }
  class CustomEvent extends Event {
    constructor(type, init) { super(type, init); this.detail = (init && init.detail) || null; }
  }
  class MouseEvent extends Event {
    constructor(type, init) {
      super(type, init); init = init || {};
      this.clientX = Number(init.clientX || 0); this.clientY = Number(init.clientY || 0);
      this.button = Number(init.button || 0);
    }
  }
  class KeyboardEvent extends Event {
    constructor(type, init) {
      super(type, init); init = init || {};
      this.key = String(init.key || ""); this.code = String(init.code || "");
      this.repeat = !!init.repeat;
    }
  }
  class InputEvent extends Event {
    constructor(type, init) { super(type, init); this.data = (init && init.data) || ""; }
  }

  class Node {
    constructor(id) {
      this.__id = id;
      this.__listeners = Object.create(null);
    }
    get nodeType() {
      const t = tagOf(this.__id);
      if (t === "#document") return 9;
      if (t === "#text") return 3;
      if (t === "#comment") return 8;
      if (t === "#doctype") return 10;
      if (t === "#document-fragment") return 11;
      return 1;
    }
    get nodeName() {
      const t = tagOf(this.__id);
      return t === "#text" ? "#text" : t === "#document" ? "#document" : t.toUpperCase();
    }
    get parentNode() { return wrap(__domParent(this.__id)); }
    get parentElement() {
      const p = this.parentNode;
      return p && p.nodeType === 1 ? p : null;
    }
    get childNodes() { return __domChildren(this.__id).map(wrap); }
    get firstChild() { const c = __domChildren(this.__id); return c.length ? wrap(c[0]) : null; }
    get lastChild() { const c = __domChildren(this.__id); return c.length ? wrap(c[c.length - 1]) : null; }
    get nextSibling() {
      const p = __domParent(this.__id);
      if (p === null) return null;
      const c = __domChildren(p);
      const i = c.indexOf(this.__id);
      return i >= 0 && i + 1 < c.length ? wrap(c[i + 1]) : null;
    }
    get previousSibling() {
      const p = __domParent(this.__id);
      if (p === null) return null;
      const c = __domChildren(p);
      const i = c.indexOf(this.__id);
      return i > 0 ? wrap(c[i - 1]) : null;
    }
    get ownerDocument() { return document; }
    get isConnected() { return true; }
    appendChild(child) {
      if (!child || child.__id === undefined) throw new TypeError("appendChild: not a Node");
      __domAppend(this.__id, child.__id);
      return child;
    }
    insertBefore(child, before) {
      if (!child || child.__id === undefined) throw new TypeError("insertBefore: not a Node");
      if (!before) return this.appendChild(child);
      if (typeof __domInsertBefore === "function") __domInsertBefore(this.__id, child.__id, before.__id);
      else __domAppend(this.__id, child.__id);
      return child;
    }
    removeChild(child) {
      if (!child || child.__id === undefined) throw new TypeError("removeChild: not a Node");
      __domRemove(this.__id, child.__id);
      return child;
    }
    replaceChild(newChild, oldChild) {
      this.insertBefore(newChild, oldChild);
      this.removeChild(oldChild);
      return oldChild;
    }
    cloneNode(deep) {
      if (typeof __domClone !== "function") return null;
      const id = __domClone(this.__id, !!deep);
      return id === null ? null : wrap(id);
    }
    contains(other) {
      let n = other;
      while (n) {
        if (n.__id === this.__id) return true;
        n = n.parentNode;
      }
      return false;
    }
    get textContent() { return __domGetText(this.__id); }
    set textContent(v) { __domSetText(this.__id, v === null ? "" : String(v)); }
    addEventListener(type, fn) {
      if (typeof fn !== "function") return;
      const list = this.__listeners[type] || (this.__listeners[type] = []);
      if (list.indexOf(fn) < 0) list.push(fn);
    }
    removeEventListener(type, fn) {
      const list = this.__listeners[type];
      if (!list) return;
      const i = list.indexOf(fn);
      if (i >= 0) list.splice(i, 1);
    }
    dispatchEvent(ev) {
      ev.target = this;
      let node = this;
      while (node) {
        ev.currentTarget = node;
        const list = node.__listeners[ev.type];
        if (list) {
          for (const fn of list.slice()) {
            fn.call(node, ev);
            if (ev.immediateStopped) break;
          }
        }
        const handler = node["on" + ev.type];
        if (typeof handler === "function") handler.call(node, ev);
        if (!ev.bubbles || ev.propagationStopped) break;
        node = node.parentNode;
      }
      if (!ev.propagationStopped) {
        const wl = windowListeners[ev.type];
        if (wl) for (const fn of wl.slice()) { ev.currentTarget = globalThis; fn.call(globalThis, ev); }
      }
      return !ev.defaultPrevented;
    }
  }

  class Text extends Node {
    constructor(id) { super(id); }
    get data() { return __domGetText(this.__id); }
    set data(v) { __domSetText(this.__id, String(v)); }
    get nodeValue() { return this.data; }
    set nodeValue(v) { this.data = v; }
    get length() { return this.data.length; }
    get textContent() { return this.data; }
    set textContent(v) { this.data = v; }
  }

  class Element extends Node {
    constructor(id) { super(id); this.__style = null; }
    get tagName() { return tagOf(this.__id).toUpperCase(); }
    get localName() { return tagOf(this.__id); }
    get nodeName() { return this.tagName; }
    get id() { return __domGetAttr(this.__id, "id") || ""; }
    set id(v) { __domSetAttr(this.__id, "id", String(v)); }
    get className() { return __domGetAttr(this.__id, "class") || ""; }
    set className(v) { __domSetAttr(this.__id, "class", String(v)); }
    getAttribute(name) { const v = __domGetAttr(this.__id, String(name)); return v === null ? null : v; }
    setAttribute(name, value) { __domSetAttr(this.__id, String(name), String(value)); }
    removeAttribute(name) { __domRemoveAttr(this.__id, String(name)); }
    hasAttribute(name) { return __domGetAttr(this.__id, String(name)) !== null; }
    toggleAttribute(name, force) {
      const has = this.hasAttribute(name);
      const add = force === undefined ? !has : !!force;
      if (add) this.setAttribute(name, ""); else this.removeAttribute(name);
      return add;
    }
    get children() { return __domChildren(this.__id).map(wrap).filter((n) => n && n.nodeType === 1); }
    get childElementCount() { return this.children.length; }
    get firstElementChild() { return this.children[0] || null; }
    get lastElementChild() { const c = this.children; return c[c.length - 1] || null; }
    get innerHTML() { return __domSerialize(this.__id); }
    set innerHTML(html) {
      while (this.firstChild) this.removeChild(this.firstChild);
      parseHTML(html, this);
    }
    get outerHTML() { return __domSerialize(this.__id); }
    get innerText() { return this.textContent; }
    set innerText(v) { this.textContent = v; }
    get value() {
      if (typeof __domValue === "function") { const v = __domValue(this.__id); return v === null ? "" : v; }
      const v = __domGetAttr(this.__id, "value");
      return v === null ? "" : v;
    }
    set value(v) {
      if (typeof __domSetValue === "function") __domSetValue(this.__id, String(v));
      else __domSetAttr(this.__id, "value", String(v));
    }
    get checked() {
      if (typeof __domChecked === "function") return __domChecked(this.__id);
      return this.hasAttribute("checked");
    }
    set checked(v) {
      if (typeof __domSetChecked === "function") __domSetChecked(this.__id, !!v);
      else if (v) this.setAttribute("checked", ""); else this.removeAttribute("checked");
    }
    get href() { return this.getAttribute("href") || ""; }
    set href(v) { this.setAttribute("href", String(v)); }
    get src() { return this.getAttribute("src") || ""; }
    set src(v) { this.setAttribute("src", String(v)); }
    get style() {
      if (!this.__style) {
        const el = this;
        this.__style = {
          cssText: "",
          setProperty: function (k, v) { __domSetAttr(el.__id, "style-" + k, String(v)); },
          getPropertyValue: function (k) { return __domGetAttr(el.__id, "style-" + k) || ""; },
          removeProperty: function (k) { __domRemoveAttr(el.__id, "style-" + k); },
        };
        for (const prop of ["display", "color", "background", "backgroundColor", "width", "height", "fontSize", "fontWeight", "textAlign", "margin", "padding", "border", "opacity", "visibility", "position", "top", "left"]) {
          Object.defineProperty(this.__style, prop, {
            get: function () { return __domGetAttr(el.__id, "style-" + prop) || ""; },
            set: function (v) { __domSetAttr(el.__id, "style-" + prop, String(v)); },
            enumerable: true,
          });
        }
      }
      return this.__style;
    }
    get classList() {
      const el = this;
      function set(list) {
        const joined = Array.from(new Set(list)).join(" ");
        if (joined) __domSetAttr(el.__id, "class", joined);
        else __domRemoveAttr(el.__id, "class");
      }
      function get() { return (el.className || "").split(/\s+/).filter(Boolean); }
      return {
        add: function () { const l = get(); for (const c of arguments) l.push(c); set(l); },
        remove: function () { const l = get().filter((c) => Array.prototype.indexOf.call(arguments, c) < 0); set(l); },
        toggle: function (c, force) { const l = get(); const has = l.indexOf(c) >= 0; const add = force === undefined ? !has : !!force; if (add && !has) l.push(c); if (!add && has) l.splice(l.indexOf(c), 1); set(l); return add; },
        contains: function (c) { return get().indexOf(c) >= 0; },
        get length() { return get().length; },
        item: function (i) { return get()[i] || null; },
      };
    }
    querySelector(sel) { const r = __domQuery(this.__id, String(sel)); return r.length ? wrap(r[0]) : null; }
    querySelectorAll(sel) { return __domQuery(this.__id, String(sel)).map(wrap); }
    getElementsByTagName(tag) { return this.querySelectorAll(String(tag)); }
    getElementsByClassName(cls) { return this.querySelectorAll("." + String(cls)); }
    closest(sel) {
      let n = this;
      while (n) {
        if (n.nodeType === 1) {
          const ids = __domQuery(__domParent(n.__id) === null ? 0 : n.__id, sel);
          if (ids.length && ids[0] === n.__id) return n;
        }
        n = n.parentNode;
      }
      return null;
    }
    matches(sel) {
      const p = this.parentNode;
      if (!p) return false;
      const ids = __domQuery(p.__id, sel);
      return ids.length > 0 && ids[0] === this.__id;
    }
    click() { return this.dispatchEvent(new MouseEvent("click", { bubbles: true })); }
    focus() {}
    blur() {}
    getBoundingClientRect() { return { x: 0, y: 0, top: 0, left: 0, width: 100, height: 20, right: 100, bottom: 20 }; }
    getContext(kind) {
      if (String(kind) !== "2d") return null;
      if (!this.__ctx) {
        const ops = [];
        const noop = function () { ops.push(Array.prototype.slice.call(arguments)); };
        this.__ctx = {
          canvas: this,
          ops: ops,
          fillStyle: "#000000",
          strokeStyle: "#000000",
          lineWidth: 1,
          font: "10px sans-serif",
          fillRect: noop, clearRect: noop, strokeRect: noop,
          fillText: noop, strokeText: noop,
          beginPath: noop, closePath: noop, moveTo: noop, lineTo: noop,
          arc: noop, rect: noop, fill: noop, stroke: noop, save: noop, restore: noop,
          translate: noop, rotate: noop, scale: noop,
          drawImage: noop,
          measureText: function (t) { return { width: String(t).length * 6 }; },
          toDataURL: function () { return "data:image/png;base64,"; },
        };
      }
      return this.__ctx;
    }
    toDataURL() { return "data:image/png;base64,"; }
  }

  class Document extends Node {
    constructor(id) { super(id); }
    get documentElement() { return wrap(__domDocumentElement()); }
    get body() { return wrap(__domBody()); }
    get head() {
      const els = __domQuery(this.__id, "head");
      if (els.length) return wrap(els[0]);
      const head = this.createElement("head");
      this.documentElement.insertBefore(head, this.documentElement.firstChild);
      return head;
    }
    createElement(tag) { return wrap(__domCreate(String(tag).toLowerCase())); }
    createElementNS(ns, tag) { return this.createElement(tag); }
    createTextNode(text) { return wrap(__domCreateText(String(text))); }
    createDocumentFragment() {
      if (typeof __domCreateFragment === "function") return wrap(__domCreateFragment());
      return this.createElement("div");
    }
    get doctype() {
      if (typeof __domDoctype !== "function") return null;
      const id = __domDoctype();
      return id === null ? null : wrap(id);
    }
    getElementById(id) { return wrap(__domById(this.__id, String(id))); }
    querySelector(sel) { const r = __domQuery(this.__id, String(sel)); return r.length ? wrap(r[0]) : null; }
    querySelectorAll(sel) { return __domQuery(this.__id, String(sel)).map(wrap); }
    getElementsByTagName(tag) { return this.querySelectorAll(String(tag)); }
    getElementsByClassName(cls) { return this.querySelectorAll("." + String(cls)); }
    get title() {
      const t = this.querySelector("title");
      return t ? t.textContent : "";
    }
    set title(v) {
      let t = this.querySelector("title");
      if (!t) { t = this.createElement("title"); this.head.appendChild(t); }
      t.textContent = String(v);
      if (typeof __domNoteTitle === "function") __domNoteTitle();
    }
    get readyState() { return "complete"; }
    get URL() { return location.href; }
    get documentURI() { return location.href; }
    write(html) {
      if (typeof __domNoteWrite === "function") __domNoteWrite();
      parseHTML(String(html), this.body);
    }
    writeln(html) { this.write(String(html) + "\n"); }
    close() {}
    open() { return this; }
  }

  const windowListeners = Object.create(null);
  const document = new Document(0);
  wrapCache.set(0, document);

  globalThis.document = document;
  globalThis.window = globalThis;
  globalThis.self = globalThis;
  globalThis.Node = Node;
  globalThis.Element = Element;
  globalThis.Text = Text;
  globalThis.Document = Document;
  globalThis.Event = Event;
  globalThis.CustomEvent = CustomEvent;
  globalThis.MouseEvent = MouseEvent;
  globalThis.KeyboardEvent = KeyboardEvent;
  globalThis.InputEvent = InputEvent;
  globalThis.HTMLElement = Element;
  globalThis.HTMLCanvasElement = Element;

  globalThis.addEventListener = function (type, fn) {
    const l = windowListeners[type] || (windowListeners[type] = []);
    if (l.indexOf(fn) < 0) l.push(fn);
  };
  globalThis.removeEventListener = function (type, fn) {
    const l = windowListeners[type];
    if (!l) return;
    const i = l.indexOf(fn);
    if (i >= 0) l.splice(i, 1);
  };
  globalThis.dispatchEvent = function (ev) {
    ev.target = globalThis;
    const l = windowListeners[ev.type];
    if (l) for (const fn of l.slice()) fn.call(globalThis, ev);
    return !ev.defaultPrevented;
  };
  globalThis.__ferrumDispatch = function (id, type, key) {
    const ev = new Event(type, { bubbles: true, cancelable: true });
    if (key !== undefined && key !== null) ev.key = String(key);
    const node = wrap(id);
    if (!node) return false;
    node.dispatchEvent(ev);
    return !ev.defaultPrevented;
  };
  globalThis.__ferrumFireLoad = function () {
    document.dispatchEvent(new Event("DOMContentLoaded", { bubbles: false }));
    globalThis.dispatchEvent(new Event("load", { bubbles: false }));
  };

  globalThis.navigator = {
    userAgent: "FerrumJS/0.1 (Boa 0.21.1; FerrumOS; no_std)",
    language: "en-US",
    languages: ["en-US"],
    platform: "FerrumOS x86_64",
    onLine: true,
  };

  globalThis.location = {
    href: (typeof __ferrumUrl === "string" && __ferrumUrl) ? __ferrumUrl : "ferrum://dom/",
    protocol: "ferrum:",
    host: "dom",
    hostname: "dom",
    port: "",
    pathname: "/",
    search: "",
    hash: "",
    origin: "ferrum://dom",
    reload: function () {},
    assign: function (u) { this.href = String(u); },
    replace: function (u) { this.href = String(u); },
    toString: function () { return this.href; },
  };

  globalThis.history = {
    length: 1,
    state: null,
    pushState: function (state, title, url) { this.length++; this.state = state; if (url) location.href = String(url); },
    replaceState: function (state, title, url) { this.state = state; if (url) location.href = String(url); },
    back: function () {}, forward: function () {}, go: function () {},
  };

  globalThis.getComputedStyle = function (el) {
    if (!el || el.__id === undefined) return {};
    if (typeof __domComputed !== "function") return el.style;
    const kebab = function (name) { return String(name).replace(/[A-Z]/g, function (m) { return "-" + m.toLowerCase(); }); };
    const value = function (name) { return __domComputed(el.__id, kebab(name)); };
    const out = { getPropertyValue: value };
    const props = ["color", "backgroundColor", "background", "display", "fontSize", "fontWeight",
      "fontStyle", "textAlign", "lineHeight", "marginTop", "marginBottom", "marginLeft",
      "marginRight", "paddingTop", "paddingBottom", "paddingLeft", "paddingRight",
      "width", "height", "borderWidth", "borderRadius", "flexDirection", "gap",
      "opacity", "visibility"];
    for (const p of props) {
      Object.defineProperty(out, p, { get: function () { return value(p); }, enumerable: true });
    }
    return out;
  };
  globalThis.requestAnimationFrame = function (fn) { return setTimeout(function () { fn(performance.now()); }, 16); };
  globalThis.cancelAnimationFrame = function (id) { clearTimeout(id); };
})();
