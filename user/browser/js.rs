// Native JavaScript engine for the Ferrum browser.
//
// This is a from-scratch interpreter (no SpiderMonkey, V8, Boa, QuickJS,
// WebKit, Blitz, eval, WebAssembly or JIT).  It implements a practical ES5
// language core on the native ABI:
//
//   * var/let/const with lexical scopes and closures
//   * functions, arguments, recursion, return and this
//   * object/array literals, prototypes, `new`, instanceof and in
//   * ES6 class declarations/expressions (constructor/instance/static methods;
//     no extends/super yet)
//   * strings, arrays, numbers, Math and JSON.stringify
//   * if/else, while, do/while, for, for-in, break/continue
//   * throw/try/catch/finally and runtime TypeError/RangeError values
//   * setTimeout/setInterval with a browser tick, event listeners
//   * DOM bindings for the native DOM arena (document/element/style/classList)
//
// Deliberately absent (and documented): eval, Function(string), regexp,
// template literals, class extends/super, async/await, generators, BigInt,
// WebAssembly, JIT, modules, fetch/workers/service workers and SpiderMonkey
// parity.

use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::dom::{self, Dom, KIND_COMMENT, KIND_DOCTYPE, KIND_DOCUMENT, KIND_ELEMENT, KIND_TEXT, NONE_ID};

const MAX_STEPS: u64 = 2_000_000;
const MAX_CALL_DEPTH: usize = 48;
const MAX_ARRAY: usize = 100_000;
const MAX_OBJECTS: usize = 32_000;
const MAX_ENVS: usize = 32_000;
const MAX_STRING: usize = 2 * 1024 * 1024;
const MAX_TIMERS: usize = 64;

pub struct Stats {
    pub scripts: usize,
    pub writes: usize,
    pub mutations: usize,
    pub errors: usize,
}

// ---------------------------------------------------------------------------
// Values and heap objects
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Value {
    Undef,
    Null,
    Bool(bool),
    Num(f64),
    Str(Rc<str>),
    Obj(u32),
}

impl Value {
    fn str(s: &str) -> Value {
        Value::Str(Rc::from(s))
    }
    fn string(s: String) -> Value {
        Value::Str(Rc::from(s.as_str()))
    }
    fn obj(id: u32) -> Value {
        Value::Obj(id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeId {
    // globals
    ParseInt,
    ParseFloat,
    IsNaN,
    IsFinite,
    SetTimeout,
    ClearTimeout,
    SetInterval,
    ClearInterval,
    GetComputedStyle,
    ComputedGet,
    // constructors
    CtorArray,
    CtorObject,
    CtorError,
    CtorEvent,
    CtorFunction,
    // document
    DocGetElementById,
    DocCreateElement,
    DocCreateTextNode,
    DocCreateComment,
    DocCreateFragment,
    DocQuerySelector,
    DocQuerySelectorAll,
    DocGetElementsByTagName,
    DocGetElementsByClassName,
    DocWrite,
    DocAddEventListener,
    // node
    NodeAppendChild,
    NodeInsertBefore,
    NodeRemoveChild,
    NodeReplaceChild,
    NodeCloneNode,
    NodeSetAttribute,
    NodeGetAttribute,
    NodeHasAttribute,
    NodeRemoveAttribute,
    NodeQuerySelector,
    NodeQuerySelectorAll,
    NodeGetElementsByTagName,
    NodeGetElementsByClassName,
    NodeAddEventListener,
    NodeRemoveEventListener,
    NodeDispatchEvent,
    NodeClick,
    NodeFocus,
    NodeBlur,
    // classList
    ClassAdd,
    ClassRemove,
    ClassToggle,
    ClassContains,
    ClassItem,
    // style
    StyleSetProperty,
    StyleGetProperty,
    StyleRemoveProperty,
    // event
    EventPreventDefault,
    EventStopPropagation,
    // console
    ConsoleLog,
    ConsoleError,
    ConsoleWarn,
    // arrays
    ArrPush,
    ArrPop,
    ArrShift,
    ArrUnshift,
    ArrJoin,
    ArrSlice,
    ArrIndexOf,
    ArrMap,
    ArrForEach,
    ArrFilter,
    ArrReduce,
    ArrConcat,
    ArrReverse,
    ArrSort,
    ArrIsArray,
    // strings
    StrCharAt,
    StrCharCodeAt,
    StrIndexOf,
    StrLastIndexOf,
    StrSlice,
    StrSubstring,
    StrSubstr,
    StrToUpper,
    StrToLower,
    StrTrim,
    StrSplit,
    StrReplace,
    StrIncludes,
    StrStartsWith,
    StrEndsWith,
    StrRepeat,
    StrConcat,
    StrToString,
    StrValueOf,
    // numbers
    NumToFixed,
    NumToString,
    // functions / objects
    FuncCall,
    FuncApply,
    FuncBind,
    ObjHasOwn,
    ObjKeys,
    ObjToString,
    // math
    MathAbs,
    MathCeil,
    MathFloor,
    MathRound,
    MathMax,
    MathMin,
    MathPow,
    MathSqrt,
    MathRandom,
    // json
    JsonStringify,
}

struct Obj {
    kind: ObjKind,
    props: Vec<(String, Value)>,
    proto: u32,
}

enum ObjKind {
    Plain,
    Array(Vec<Value>),
    Function(Rc<FuncDef>, u32),
    Native(NativeId),
    Host(HostKind),
    Error,
    Bound(Value, Value, Vec<Value>),
}

enum HostKind {
    Window,
    Document,
    Node(u32),
    ClassList(u32),
    Style(u32),
    ComputedStyle(u32),
    Event(EventState),
    Console,
}

struct EventState {
    target: u32,
    current: u32,
    ty: String,
    key: String,
    prevented: bool,
    stopped: bool,
}

#[derive(Clone)]
struct FuncDef {
    name: Option<String>,
    params: Vec<String>,
    body: Rc<Vec<Stmt>>,
}

struct ClassDef {
    name: Option<String>,
    ctor: Rc<FuncDef>,
    methods: Vec<(String, Rc<FuncDef>, bool)>, // (name, function, static)
}

struct Env {
    parent: Option<u32>,
    vars: Vec<Binding>,
    is_function: bool,
    this_value: Value,
}

struct Binding {
    name: String,
    value: Value,
    mutable: bool,
}

struct Listener {
    node: u32,
    ty: String,
    handler: Value,
    once: bool,
}

struct Timer {
    id: u32,
    due: u64,
    interval: Option<u64>,
    func: Value,
    args: Vec<Value>,
    alive: bool,
}

struct Runtime {
    envs: Vec<Env>,
    objs: Vec<Obj>,
    global: u32,
    window: u32,
    document: u32,
    console: u32,
    object_proto: u32,
    function_proto: u32,
    array_proto: u32,
    string_proto: u32,
    number_proto: u32,
    boolean_proto: u32,
    error_proto: u32,
    node_objs: Vec<(u32, u32)>,
    listeners: Vec<Listener>,
    timers: Vec<Timer>,
    timer_next: u32,
    dirty: bool,
    mutations: usize,
    writes: usize,
    error_count: usize,
    title_override: bool,
    steps: u64,
    call_depth: usize,
    focus_node: u32,
}

impl Runtime {
    fn new() -> Runtime {
        let mut rt = Runtime {
            envs: Vec::new(),
            objs: Vec::new(),
            global: 0,
            window: 0,
            document: 0,
            console: 0,
            object_proto: 0,
            function_proto: 0,
            array_proto: 0,
            string_proto: 0,
            number_proto: 0,
            boolean_proto: 0,
            error_proto: 0,
            node_objs: Vec::new(),
            listeners: Vec::new(),
            timers: Vec::new(),
            timer_next: 1,
            dirty: false,
            mutations: 0,
            writes: 0,
            error_count: 0,
            title_override: false,
            steps: 0,
            call_depth: 0,
            focus_node: NONE_ID,
        };
        // Prototypes first, in dependency order.
        rt.object_proto = rt.alloc_obj(ObjKind::Plain, u32::MAX);
        rt.function_proto = rt.alloc_obj(ObjKind::Plain, rt.object_proto);
        rt.array_proto = rt.alloc_obj(ObjKind::Plain, rt.object_proto);
        rt.string_proto = rt.alloc_obj(ObjKind::Plain, rt.object_proto);
        rt.number_proto = rt.alloc_obj(ObjKind::Plain, rt.object_proto);
        rt.boolean_proto = rt.alloc_obj(ObjKind::Plain, rt.object_proto);
        rt.error_proto = rt.alloc_obj(ObjKind::Plain, rt.object_proto);

        // Function/array/string methods live on their prototypes.
        for (name, id) in FUNCTION_METHODS {
            rt.proto_method(rt.function_proto, name, *id);
        }
        for (name, id) in ARRAY_METHODS {
            rt.proto_method(rt.array_proto, name, *id);
        }
        for (name, id) in STRING_METHODS {
            rt.proto_method(rt.string_proto, name, *id);
        }
        rt.proto_method(rt.number_proto, "toFixed", NativeId::NumToFixed);
        rt.proto_method(rt.number_proto, "toString", NativeId::NumToString);
        rt.proto_method(rt.boolean_proto, "toString", NativeId::StrToString);
        rt.proto_method(rt.object_proto, "hasOwnProperty", NativeId::ObjHasOwn);
        rt.proto_method(rt.object_proto, "toString", NativeId::ObjToString);
        rt.proto_method(rt.object_proto, "valueOf", NativeId::ObjToString);

        rt.window = rt.alloc_obj(ObjKind::Host(HostKind::Window), rt.object_proto);
        rt.document = rt.alloc_obj(ObjKind::Host(HostKind::Document), rt.object_proto);
        rt.console = rt.alloc_obj(ObjKind::Host(HostKind::Console), rt.object_proto);

        let global_env = Env {
            parent: None,
            vars: Vec::new(),
            is_function: true,
            this_value: Value::Obj(rt.window),
        };
        rt.envs.push(global_env);
        rt.global = 0;

        // Global bindings.
        rt.bind_global("document", Value::Obj(rt.document));
        rt.bind_global("window", Value::Obj(rt.window));
        rt.bind_global("console", Value::Obj(rt.console));
        rt.bind_global("undefined", Value::Undef);
        rt.bind_global("NaN", Value::Num(f64::NAN));
        rt.bind_global("Infinity", Value::Num(f64::INFINITY));
        rt.window_prop("document", Value::Obj(rt.document));
        rt.window_prop("console", Value::Obj(rt.console));
        rt.window_prop("window", Value::Obj(rt.window));

        let globals: [(&str, NativeId); 9] = [
            ("parseInt", NativeId::ParseInt),
            ("parseFloat", NativeId::ParseFloat),
            ("isNaN", NativeId::IsNaN),
            ("isFinite", NativeId::IsFinite),
            ("setTimeout", NativeId::SetTimeout),
            ("clearTimeout", NativeId::ClearTimeout),
            ("setInterval", NativeId::SetInterval),
            ("clearInterval", NativeId::ClearInterval),
            ("getComputedStyle", NativeId::GetComputedStyle),
        ];
        for (name, nid) in globals {
            let v = rt.native_value(nid);
            rt.bind_global(name, v.clone());
            rt.window_prop(name, v);
        }
        for (name, val) in rt.builtin_ctors() {
            rt.bind_global(&name, val.clone());
            rt.window_prop(&name, val);
        }
        let math = rt.make_math();
        rt.bind_global("Math", math.clone());
        rt.window_prop("Math", math);
        let json = rt.make_json();
        rt.bind_global("JSON", json.clone());
        rt.window_prop("JSON", json);
        rt
    }

    fn alloc_obj(&mut self, kind: ObjKind, proto: u32) -> u32 {
        if self.objs.len() >= MAX_OBJECTS {
            return u32::MAX;
        }
        let id = self.objs.len() as u32;
        self.objs.push(Obj {
            kind,
            props: Vec::new(),
            proto,
        });
        id
    }

    fn native_value(&mut self, id: NativeId) -> Value {
        Value::Obj(self.alloc_obj(ObjKind::Native(id), self.function_proto))
    }

    fn proto_method(&mut self, obj: u32, name: &str, id: NativeId) {
        let v = self.native_value(id);
        self.prop_set(obj, name, v);
    }

    fn prop_set(&mut self, obj: u32, name: &str, val: Value) {
        if obj == u32::MAX {
            return;
        }
        if let Some(o) = self.objs.get_mut(obj as usize) {
            if let Some(p) = o.props.iter_mut().find(|p| p.0 == name) {
                p.1 = val;
            } else {
                o.props.push((String::from(name), val));
            }
        }
    }

    fn prop_get(&self, obj: u32, name: &str) -> Option<Value> {
        let o = self.objs.get(obj as usize)?;
        o.props.iter().find(|p| p.0 == name).map(|p| p.1.clone())
    }

    fn bind_global(&mut self, name: &str, val: Value) {
        if let Some(e) = self.envs.get_mut(self.global as usize) {
            e.vars.push(Binding {
                name: String::from(name),
                value: val,
                mutable: true,
            });
        }
    }

    fn window_prop(&mut self, name: &str, val: Value) {
        self.prop_set(self.window, name, val);
    }

    fn builtin_ctors(&mut self) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        let specs: [(&str, NativeId, u32); 5] = [
            ("Array", NativeId::CtorArray, self.array_proto),
            ("Object", NativeId::CtorObject, self.object_proto),
            ("Error", NativeId::CtorError, self.error_proto),
            ("Event", NativeId::CtorEvent, self.object_proto),
            ("Function", NativeId::CtorFunction, self.function_proto),
        ];
        for (name, id, proto) in specs {
            let oid = self.alloc_obj(ObjKind::Native(id), self.function_proto);
            self.prop_set(oid, "prototype", Value::Obj(proto));
            self.prop_set(oid, "name", Value::str(name));
            out.push((String::from(name), Value::Obj(oid)));
        }
        if let Some(array_ctor) = out.iter().find(|x| x.0 == "Array").map(|x| x.1.clone()) {
            if let Value::Obj(id) = array_ctor {
                self.proto_method(id, "isArray", NativeId::ArrIsArray);
            }
        }
        if let Some(object_ctor) = out.iter().find(|x| x.0 == "Object").map(|x| x.1.clone()) {
            if let Value::Obj(id) = object_ctor {
                self.proto_method(id, "keys", NativeId::ObjKeys);
            }
        }
        out
    }

    fn make_math(&mut self) -> Value {
        let id = self.alloc_obj(ObjKind::Plain, self.object_proto);
        self.prop_set(id, "PI", Value::Num(core::f64::consts::PI));
        self.prop_set(id, "E", Value::Num(core::f64::consts::E));
        let table: [(&str, NativeId); 9] = [
            ("abs", NativeId::MathAbs),
            ("ceil", NativeId::MathCeil),
            ("floor", NativeId::MathFloor),
            ("round", NativeId::MathRound),
            ("max", NativeId::MathMax),
            ("min", NativeId::MathMin),
            ("pow", NativeId::MathPow),
            ("sqrt", NativeId::MathSqrt),
            ("random", NativeId::MathRandom),
        ];
        for (name, nid) in table {
            self.proto_method(id, name, nid);
        }
        Value::Obj(id)
    }

    fn make_json(&mut self) -> Value {
        let id = self.alloc_obj(ObjKind::Plain, self.object_proto);
        self.proto_method(id, "stringify", NativeId::JsonStringify);
        Value::Obj(id)
    }

    fn node_obj(&mut self, node: u32) -> u32 {
        if let Some((_, id)) = self.node_objs.iter().find(|x| x.0 == node) {
            return *id;
        }
        let id = self.alloc_obj(ObjKind::Host(HostKind::Node(node)), self.object_proto);
        if id != u32::MAX {
            self.node_objs.push((node, id));
        }
        id
    }
}

const FUNCTION_METHODS: &[(&str, NativeId)] = &[
    ("call", NativeId::FuncCall),
    ("apply", NativeId::FuncApply),
    ("bind", NativeId::FuncBind),
];

const ARRAY_METHODS: &[(&str, NativeId)] = &[
    ("push", NativeId::ArrPush),
    ("pop", NativeId::ArrPop),
    ("shift", NativeId::ArrShift),
    ("unshift", NativeId::ArrUnshift),
    ("join", NativeId::ArrJoin),
    ("slice", NativeId::ArrSlice),
    ("indexOf", NativeId::ArrIndexOf),
    ("map", NativeId::ArrMap),
    ("forEach", NativeId::ArrForEach),
    ("filter", NativeId::ArrFilter),
    ("reduce", NativeId::ArrReduce),
    ("concat", NativeId::ArrConcat),
    ("reverse", NativeId::ArrReverse),
    ("sort", NativeId::ArrSort),
];

const STRING_METHODS: &[(&str, NativeId)] = &[
    ("charAt", NativeId::StrCharAt),
    ("charCodeAt", NativeId::StrCharCodeAt),
    ("indexOf", NativeId::StrIndexOf),
    ("lastIndexOf", NativeId::StrLastIndexOf),
    ("slice", NativeId::StrSlice),
    ("substring", NativeId::StrSubstring),
    ("substr", NativeId::StrSubstr),
    ("toUpperCase", NativeId::StrToUpper),
    ("toLowerCase", NativeId::StrToLower),
    ("trim", NativeId::StrTrim),
    ("split", NativeId::StrSplit),
    ("replace", NativeId::StrReplace),
    ("includes", NativeId::StrIncludes),
    ("startsWith", NativeId::StrStartsWith),
    ("endsWith", NativeId::StrEndsWith),
    ("repeat", NativeId::StrRepeat),
    ("concat", NativeId::StrConcat),
    ("toString", NativeId::StrToString),
    ("valueOf", NativeId::StrValueOf),
];

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    Punct(u8),
    Op(&'static str),
    Eof,
}

struct Lexer<'a> {
    s: &'a [u8],
    i: usize,
}

fn is_id_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$' || b >= 0x80
}

fn is_id_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0c | 0x0b)
}

const OPS3: &[&str] = &[">>>", "===", "!==", "**=", "<<=", ">>="];
const OPS2: &[&str] = &[
    "==", "!=", "<=", ">=", "&&", "||", "++", "--", "+=", "-=", "*=", "/=", "%=", "&=",
    "|=", "^=", "**", "<<", ">>", "=>",
];

impl<'a> Lexer<'a> {
    fn lex(mut self) -> Result<Vec<Tok>, String> {
        let mut out = Vec::new();
        loop {
            while self.i < self.s.len() && is_space(self.s[self.i]) {
                self.i += 1;
            }
            if self.i >= self.s.len() {
                out.push(Tok::Eof);
                return Ok(out);
            }
            let b = self.s[self.i];
            if b == b'/' && self.i + 1 < self.s.len() && self.s[self.i + 1] == b'/' {
                while self.i < self.s.len() && self.s[self.i] != b'\n' {
                    self.i += 1;
                }
                continue;
            }
            if b == b'/' && self.i + 1 < self.s.len() && self.s[self.i + 1] == b'*' {
                self.i += 2;
                while self.i + 1 < self.s.len()
                    && !(self.s[self.i] == b'*' && self.s[self.i + 1] == b'/')
                {
                    self.i += 1;
                }
                self.i = (self.i + 2).min(self.s.len());
                continue;
            }
            if b.is_ascii_digit() || (b == b'.' && self.i + 1 < self.s.len() && self.s[self.i + 1].is_ascii_digit()) {
                let start = self.i;
                if b == b'0' && self.i + 1 < self.s.len() && (self.s[self.i + 1] == b'x' || self.s[self.i + 1] == b'X') {
                    self.i += 2;
                    let hs = self.i;
                    while self.i < self.s.len() && self.s[self.i].is_ascii_hexdigit() {
                        self.i += 1;
                    }
                    let txt = core::str::from_utf8(&self.s[hs..self.i]).unwrap_or("0");
                    let v = u64::from_str_radix(txt, 16).unwrap_or(0) as f64;
                    out.push(Tok::Num(v));
                    continue;
                }
                while self.i < self.s.len()
                    && (self.s[self.i].is_ascii_digit() || self.s[self.i] == b'.')
                {
                    self.i += 1;
                }
                if self.i < self.s.len() && (self.s[self.i] == b'e' || self.s[self.i] == b'E') {
                    self.i += 1;
                    if self.i < self.s.len() && (self.s[self.i] == b'+' || self.s[self.i] == b'-') {
                        self.i += 1;
                    }
                    while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                        self.i += 1;
                    }
                }
                let txt = core::str::from_utf8(&self.s[start..self.i]).unwrap_or("0");
                let v = txt.parse::<f64>().unwrap_or(0.0);
                out.push(Tok::Num(v));
                continue;
            }
            if is_id_start(b) {
                let start = self.i;
                self.i += 1;
                while self.i < self.s.len() && is_id_char(self.s[self.i]) {
                    self.i += 1;
                }
                let s = core::str::from_utf8(&self.s[start..self.i]).unwrap_or("");
                out.push(Tok::Ident(String::from(s)));
                continue;
            }
            if b == b'"' || b == b'\'' {
                let q = b;
                self.i += 1;
                let mut s = String::new();
                let mut closed = false;
                while self.i < self.s.len() {
                    let c = self.s[self.i];
                    if c == q {
                        self.i += 1;
                        closed = true;
                        break;
                    }
                    if c == b'\\' {
                        self.i += 1;
                        if self.i >= self.s.len() {
                            break;
                        }
                        let e = self.s[self.i];
                        self.i += 1;
                        match e {
                            b'n' => s.push('\n'),
                            b'r' => s.push('\r'),
                            b't' => s.push('\t'),
                            b'b' => s.push('\u{8}'),
                            b'f' => s.push('\u{c}'),
                            b'v' => s.push('\u{b}'),
                            b'0' => s.push('\0'),
                            b'x' => {
                                let v = self.hex2();
                                s.push(v as char);
                            }
                            b'u' => {
                                let mut v = 0u32;
                                for _ in 0..4 {
                                    if self.i >= self.s.len() {
                                        break;
                                    }
                                    let d = self.s[self.i];
                                    self.i += 1;
                                    v = v * 16 + hex_val(d).unwrap_or(0) as u32;
                                }
                                s.push(char::from_u32(v).unwrap_or('?'));
                            }
                            b'\n' => {}
                            other => s.push(other as char),
                        }
                        continue;
                    }
                    s.push(c as char);
                    self.i += 1;
                }
                if !closed {
                    return Err(String::from("unterminated string"));
                }
                out.push(Tok::Str(s));
                continue;
            }
            // operators / punctuation
            let rest = &self.s[self.i..];
            let mut matched = false;
            for op in OPS3 {
                if rest.starts_with(op.as_bytes()) {
                    out.push(Tok::Op(op));
                    self.i += 3;
                    matched = true;
                    break;
                }
            }
            if matched {
                continue;
            }
            for op in OPS2 {
                if rest.starts_with(op.as_bytes()) {
                    out.push(Tok::Op(op));
                    self.i += 2;
                    matched = true;
                    break;
                }
            }
            if matched {
                continue;
            }
            if matches!(
                b,
                b'{' | b'}' | b'(' | b')' | b'[' | b']' | b';' | b',' | b'.' | b':' | b'?'
                    | b'+' | b'-' | b'*' | b'/' | b'%' | b'<' | b'>' | b'=' | b'!' | b'&'
                    | b'|' | b'^' | b'~'
            ) {
                out.push(Tok::Punct(b));
                self.i += 1;
                continue;
            }
            // Unknown byte: skip it rather than aborting the whole page.
            self.i += 1;
        }
    }

    fn hex2(&mut self) -> u8 {
        let mut v = 0u8;
        for _ in 0..2 {
            if self.i < self.s.len() {
                v = v.wrapping_mul(16).wrapping_add(hex_val(self.s[self.i]).unwrap_or(0));
                self.i += 1;
            }
        }
        v
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Expr {
    Undef,
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Ident(String),
    This,
    Array(Vec<Option<Expr>>),
    Object(Vec<(String, Expr)>),
    Function(Rc<FuncDef>),
    Unary(String, Box<Expr>),
    Update(String, Box<Expr>, bool),
    Binary(String, Box<Expr>, Box<Expr>),
    Logical(String, Box<Expr>, Box<Expr>),
    Assign(String, Box<Expr>, Box<Expr>),
    Conditional(Box<Expr>, Box<Expr>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    New(Box<Expr>, Vec<Expr>),
    Member(Box<Expr>, Box<Expr>, bool),
    Class(Rc<ClassDef>),
    Seq(Vec<Expr>),
}

enum Stmt {
    Empty,
    Expr(Expr),
    Var(u8, Vec<(String, Option<Expr>)>),
    Block(Vec<Stmt>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    While(Expr, Box<Stmt>),
    DoWhile(Box<Stmt>, Expr),
    For(Option<Box<Stmt>>, Option<Expr>, Option<Expr>, Box<Stmt>),
    ForIn(String, bool, Expr, Box<Stmt>),
    Return(Option<Expr>),
    Break(Option<String>),
    Continue(Option<String>),
    FunctionDecl(Rc<FuncDef>),
    ClassDecl(Rc<ClassDef>),
    Throw(Expr),
    Try(Box<Stmt>, Option<(String, Box<Stmt>)>, Option<Box<Stmt>>),
    Switch(Expr, Vec<(Option<Expr>, Vec<Stmt>)>),
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

struct Parser {
    t: Vec<Tok>,
    p: usize,
    depth: usize,
}

fn parse_program(src: &[u8]) -> Result<Vec<Stmt>, String> {
    let toks = Lexer { s: src, i: 0 }.lex()?;
    let mut p = Parser {
        t: toks,
        p: 0,
        depth: 0,
    };
    let mut out = Vec::new();
    while !p.at_eof() {
        if p.at_punct(b'}') {
            p.bump();
            continue;
        }
        out.push(p.parse_stmt()?);
    }
    Ok(out)
}

impl Parser {
    fn at_eof(&self) -> bool {
        matches!(self.t.get(self.p), Some(Tok::Eof) | None)
    }
    fn peek(&self) -> &Tok {
        self.t.get(self.p).unwrap_or(&Tok::Eof)
    }
    fn bump(&mut self) -> Tok {
        let t = self.t.get(self.p).cloned().unwrap_or(Tok::Eof);
        if self.p < self.t.len() {
            self.p += 1;
        }
        t
    }
    fn at_punct(&self, c: u8) -> bool {
        matches!(self.peek(), Tok::Punct(x) if *x == c)
    }
    fn eat_punct(&mut self, c: u8) -> bool {
        if self.at_punct(c) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn expect_punct(&mut self, c: u8) -> Result<(), String> {
        if self.eat_punct(c) {
            Ok(())
        } else {
            Err(format!("expected '{}'", c as char))
        }
    }
    fn at_op(&self, s: &str) -> bool {
        matches!(self.peek(), Tok::Op(x) if *x == s)
    }
    fn eat_op(&mut self, s: &str) -> bool {
        if self.at_op(s) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn at_ident(&self, s: &str) -> bool {
        matches!(self.peek(), Tok::Ident(x) if x == s)
    }
    fn eat_ident(&mut self, s: &str) -> bool {
        if self.at_ident(s) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn expect_ident(&mut self) -> Result<String, String> {
        match self.bump() {
            Tok::Ident(s) => Ok(s),
            _ => Err(String::from("expected identifier")),
        }
    }
    fn optional_semi(&mut self) {
        self.eat_punct(b';');
    }
    fn enter(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > 256 {
            Err(String::from("nesting too deep"))
        } else {
            Ok(())
        }
    }
    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        self.enter()?;
        let r = self.parse_stmt_inner();
        self.leave();
        r
    }

    fn parse_stmt_inner(&mut self) -> Result<Stmt, String> {
        if self.eat_punct(b';') {
            return Ok(Stmt::Empty);
        }
        if self.at_punct(b'{') {
            let b = self.parse_block()?;
            return Ok(Stmt::Block(b));
        }
        if self.at_ident("var") || self.at_ident("let") || self.at_ident("const") {
            let kind = self.bump_var_kind();
            let st = self.parse_var_list(kind)?;
            self.optional_semi();
            return Ok(st);
        }
        if self.at_ident("function") {
            let f = self.parse_function(true)?;
            return Ok(Stmt::FunctionDecl(f));
        }
        if self.at_ident("class") {
            let c = self.parse_class(true)?;
            return Ok(Stmt::ClassDecl(c));
        }
        if self.eat_ident("if") {
            self.expect_punct(b'(')?;
            let c = self.parse_expr()?;
            self.expect_punct(b')')?;
            let then = Box::new(self.parse_stmt()?);
            let els = if self.eat_ident("else") {
                Some(Box::new(self.parse_stmt()?))
            } else {
                None
            };
            return Ok(Stmt::If(c, then, els));
        }
        if self.eat_ident("while") {
            self.expect_punct(b'(')?;
            let c = self.parse_expr()?;
            self.expect_punct(b')')?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(Stmt::While(c, body));
        }
        if self.eat_ident("do") {
            let body = Box::new(self.parse_stmt()?);
            if !self.eat_ident("while") {
                return Err(String::from("expected while after do"));
            }
            self.expect_punct(b'(')?;
            let c = self.parse_expr()?;
            self.expect_punct(b')')?;
            self.optional_semi();
            return Ok(Stmt::DoWhile(body, c));
        }
        if self.eat_ident("for") {
            return self.parse_for();
        }
        if self.eat_ident("return") {
            if self.at_punct(b';') || self.at_punct(b'}') || self.at_eof() {
                self.optional_semi();
                return Ok(Stmt::Return(None));
            }
            let e = self.parse_expr()?;
            self.optional_semi();
            return Ok(Stmt::Return(Some(e)));
        }
        if self.eat_ident("break") {
            let label = if let Tok::Ident(s) = self.peek().clone() {
                if !matches!(s.as_str(), "var" | "let" | "const" | "if") {
                    self.bump();
                    Some(s)
                } else {
                    None
                }
            } else {
                None
            };
            self.optional_semi();
            return Ok(Stmt::Break(label));
        }
        if self.eat_ident("continue") {
            let label = if let Tok::Ident(s) = self.peek().clone() {
                if !matches!(s.as_str(), "var" | "let" | "const" | "if") {
                    self.bump();
                    Some(s)
                } else {
                    None
                }
            } else {
                None
            };
            self.optional_semi();
            return Ok(Stmt::Continue(label));
        }
        if self.eat_ident("throw") {
            let e = self.parse_expr()?;
            self.optional_semi();
            return Ok(Stmt::Throw(e));
        }
        if self.eat_ident("try") {
            let block = Box::new(Stmt::Block(self.parse_block()?));
            let mut catch = None;
            let mut finally = None;
            if self.eat_ident("catch") {
                let name = if self.eat_punct(b'(') {
                    let n = self.expect_ident()?;
                    self.expect_punct(b')')?;
                    n
                } else {
                    String::from("e")
                };
                catch = Some((name, Box::new(Stmt::Block(self.parse_block()?))));
            }
            if self.eat_ident("finally") {
                finally = Some(Box::new(Stmt::Block(self.parse_block()?)));
            }
            if catch.is_none() && finally.is_none() {
                return Err(String::from("try without catch/finally"));
            }
            return Ok(Stmt::Try(block, catch, finally));
        }
        if self.eat_ident("switch") {
            return self.parse_switch();
        }
        if self.at_ident("case") || self.at_ident("default") {
            return Err(String::from("case outside switch"));
        }
        if self.eat_ident("debugger") {
            self.optional_semi();
            return Ok(Stmt::Empty);
        }
        // Labelled statement: consume `label:` and execute the inner statement.
        if let Tok::Ident(name) = self.peek().clone() {
            if self.p + 1 < self.t.len() && matches!(self.t.get(self.p + 1), Some(Tok::Punct(b':'))) {
                self.bump();
                self.bump();
                let _ = name;
                return self.parse_stmt();
            }
        }
        let e = self.parse_expr()?;
        self.optional_semi();
        Ok(Stmt::Expr(e))
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect_punct(b'{')?;
        let mut out = Vec::new();
        while !self.at_punct(b'}') && !self.at_eof() {
            out.push(self.parse_stmt()?);
        }
        self.expect_punct(b'}')?;
        Ok(out)
    }

    fn bump_var_kind(&mut self) -> u8 {
        if self.eat_ident("var") {
            0
        } else if self.eat_ident("let") {
            1
        } else {
            self.eat_ident("const");
            2
        }
    }

    fn parse_var_list(&mut self, kind: u8) -> Result<Stmt, String> {
        let mut list = Vec::new();
        loop {
            let name = self.expect_ident()?;
            let init = if self.eat_punct(b'=') {
                Some(self.parse_assign()?)
            } else {
                None
            };
            list.push((name, init));
            if !self.eat_punct(b',') {
                break;
            }
        }
        Ok(Stmt::Var(kind, list))
    }

    fn parse_for(&mut self) -> Result<Stmt, String> {
        self.expect_punct(b'(')?;
        if self.eat_punct(b';') {
            let test = if self.at_punct(b';') {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect_punct(b';')?;
            let update = if self.at_punct(b')') {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect_punct(b')')?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(Stmt::For(None, test, update, body));
        }
        if self.at_ident("var") || self.at_ident("let") || self.at_ident("const") {
            let kind = self.bump_var_kind();
            let name = self.expect_ident()?;
            if self.eat_ident("in") {
                let obj = self.parse_expr()?;
                self.expect_punct(b')')?;
                let body = Box::new(self.parse_stmt()?);
                return Ok(Stmt::ForIn(name, kind == 0, obj, body));
            }
            let init = if self.eat_punct(b'=') {
                Some(self.parse_assign()?)
            } else {
                None
            };
            let mut list = vec![(name, init)];
            while self.eat_punct(b',') {
                let n = self.expect_ident()?;
                let v = if self.eat_punct(b'=') {
                    Some(self.parse_assign()?)
                } else {
                    None
                };
                list.push((n, v));
            }
            self.expect_punct(b';')?;
            let test = if self.at_punct(b';') {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect_punct(b';')?;
            let update = if self.at_punct(b')') {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect_punct(b')')?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(Stmt::For(
                Some(Box::new(Stmt::Var(kind, list))),
                test,
                update,
                body,
            ));
        }
        let e = self.parse_expr()?;
        if self.eat_ident("in") {
            if let Expr::Ident(name) = e {
                let obj = self.parse_expr()?;
                self.expect_punct(b')')?;
                let body = Box::new(self.parse_stmt()?);
                return Ok(Stmt::ForIn(name, false, obj, body));
            }
            return Err(String::from("invalid for-in target"));
        }
        self.expect_punct(b';')?;
        let test = if self.at_punct(b';') {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect_punct(b';')?;
        let update = if self.at_punct(b')') {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect_punct(b')')?;
        let body = Box::new(self.parse_stmt()?);
        Ok(Stmt::For(Some(Box::new(Stmt::Expr(e))), test, update, body))
    }

    fn parse_switch(&mut self) -> Result<Stmt, String> {
        self.expect_punct(b'(')?;
        let e = self.parse_expr()?;
        self.expect_punct(b')')?;
        self.expect_punct(b'{')?;
        let mut cases = Vec::new();
        while !self.at_punct(b'}') && !self.at_eof() {
            let test = if self.eat_ident("case") {
                Some(self.parse_expr()?)
            } else if self.eat_ident("default") {
                None
            } else {
                return Err(String::from("expected case/default"));
            };
            self.expect_punct(b':')?;
            let mut body = Vec::new();
            while !self.at_ident("case")
                && !self.at_ident("default")
                && !self.at_punct(b'}')
                && !self.at_eof()
            {
                body.push(self.parse_stmt()?);
            }
            cases.push((test, body));
        }
        self.expect_punct(b'}')?;
        Ok(Stmt::Switch(e, cases))
    }

    fn parse_function(&mut self, decl: bool) -> Result<Rc<FuncDef>, String> {
        // `function` already consumed for declarations and expressions.
        if !self.eat_ident("function") {
            return Err(String::from("expected function"));
        }
        let name = if let Tok::Ident(_) = self.peek() {
            Some(self.expect_ident()?)
        } else {
            None
        };
        if decl && name.is_none() {
            return Err(String::from("function declaration needs a name"));
        }
        self.expect_punct(b'(')?;
        let mut params = Vec::new();
        if !self.at_punct(b')') {
            loop {
                params.push(self.expect_ident()?);
                if !self.eat_punct(b',') {
                    break;
                }
            }
        }
        self.expect_punct(b')')?;
        let body = self.parse_block()?;
        Ok(Rc::new(FuncDef {
            name,
            params,
            body: Rc::new(body),
        }))
    }

    fn parse_method(&mut self, name: String) -> Result<Rc<FuncDef>, String> {
        self.expect_punct(b'(')?;
        let mut params = Vec::new();
        if !self.at_punct(b')') {
            loop {
                params.push(self.expect_ident()?);
                if !self.eat_punct(b',') {
                    break;
                }
            }
        }
        self.expect_punct(b')')?;
        let body = self.parse_block()?;
        Ok(Rc::new(FuncDef {
            name: Some(name),
            params,
            body: Rc::new(body),
        }))
    }

    fn parse_class(&mut self, decl: bool) -> Result<Rc<ClassDef>, String> {
        if !self.eat_ident("class") {
            return Err(String::from("expected class"));
        }
        let name = if let Tok::Ident(_) = self.peek() {
            Some(self.expect_ident()?)
        } else {
            None
        };
        if decl && name.is_none() {
            return Err(String::from("class declaration needs a name"));
        }
        if self.at_ident("extends") {
            // The interpreter's function model has no super()/derived-constructor
            // path yet.  Refuse inheritance instead of silently constructing a
            // child that never initializes the parent.
            return Err(String::from("class extends is not supported"));
        }
        self.expect_punct(b'{')?;
        let mut ctor: Option<Rc<FuncDef>> = None;
        let mut methods = Vec::new();
        while !self.at_punct(b'}') && !self.at_eof() {
            if self.eat_punct(b';') {
                continue;
            }
            let is_static = if self.at_ident("static") {
                self.bump();
                true
            } else {
                false
            };
            let mname = match self.bump() {
                Tok::Ident(s) | Tok::Str(s) => s,
                Tok::Punct(b'[') => {
                    return Err(String::from("computed class method names are not supported"));
                }
                _ => return Err(String::from("expected class method name")),
            };
            let f = self.parse_method(mname.clone())?;
            if !is_static && mname == "constructor" {
                if ctor.is_some() {
                    return Err(String::from("duplicate class constructor"));
                }
                ctor = Some(f);
            } else {
                methods.push((mname, f, is_static));
            }
        }
        self.expect_punct(b'}')?;
        let ctor = ctor.unwrap_or_else(|| {
            Rc::new(FuncDef {
                name: Some(String::from("constructor")),
                params: Vec::new(),
                body: Rc::new(Vec::new()),
            })
        });
        Ok(Rc::new(ClassDef {
            name,
            ctor,
            methods,
        }))
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        let first = self.parse_assign()?;
        if !self.eat_punct(b',') {
            return Ok(first);
        }
        let mut list = vec![first];
        loop {
            list.push(self.parse_assign()?);
            if !self.eat_punct(b',') {
                break;
            }
        }
        Ok(Expr::Seq(list))
    }

    fn parse_assign(&mut self) -> Result<Expr, String> {
        let left = self.parse_conditional()?;
        let op = if self.at_punct(b'=') {
            self.bump();
            Some("=")
        } else if self.at_op("+=") {
            self.bump();
            Some("+=")
        } else if self.at_op("-=") {
            self.bump();
            Some("-=")
        } else if self.at_op("*=") {
            self.bump();
            Some("*=")
        } else if self.at_op("/=") {
            self.bump();
            Some("/=")
        } else if self.at_op("%=") {
            self.bump();
            Some("%=")
        } else if self.at_op("&=") {
            self.bump();
            Some("&=")
        } else if self.at_op("|=") {
            self.bump();
            Some("|=")
        } else if self.at_op("^=") {
            self.bump();
            Some("^=")
        } else if self.at_op("<<=") {
            self.bump();
            Some("<<=")
        } else if self.at_op(">>=") {
            self.bump();
            Some(">>=")
        } else if self.at_op("**=") {
            self.bump();
            Some("**=")
        } else {
            None
        };
        if let Some(op) = op {
            let right = self.parse_assign()?;
            return Ok(Expr::Assign(
                String::from(op),
                Box::new(left),
                Box::new(right),
            ));
        }
        Ok(left)
    }

    fn parse_conditional(&mut self) -> Result<Expr, String> {
        let c = self.parse_or()?;
        if self.eat_punct(b'?') {
            let a = self.parse_assign()?;
            self.expect_punct(b':')?;
            let b = self.parse_assign()?;
            return Ok(Expr::Conditional(Box::new(c), Box::new(a), Box::new(b)));
        }
        Ok(c)
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_and()?;
        while self.eat_op("||") {
            let r = self.parse_and()?;
            e = Expr::Logical(String::from("||"), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_bitor()?;
        while self.eat_op("&&") {
            let r = self.parse_bitor()?;
            e = Expr::Logical(String::from("&&"), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_bitor(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_bitxor()?;
        while self.eat_punct(b'|') {
            let r = self.parse_bitxor()?;
            e = Expr::Binary(String::from("|"), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_bitxor(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_bitand()?;
        while self.eat_punct(b'^') {
            let r = self.parse_bitand()?;
            e = Expr::Binary(String::from("^"), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_bitand(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_eq()?;
        while self.eat_punct(b'&') {
            let r = self.parse_eq()?;
            e = Expr::Binary(String::from("&"), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_eq(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_rel()?;
        loop {
            let op = if self.at_op("===") {
                "==="
            } else if self.at_op("!==") {
                "!=="
            } else if self.at_op("==") {
                "=="
            } else if self.at_op("!=") {
                "!="
            } else {
                break;
            };
            self.bump();
            let r = self.parse_rel()?;
            e = Expr::Binary(String::from(op), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_rel(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_shift()?;
        loop {
            let op = if self.at_punct(b'<') {
                "<"
            } else if self.at_punct(b'>') {
                ">"
            } else if self.at_op("<=") {
                "<="
            } else if self.at_op(">=") {
                ">="
            } else if self.at_ident("in") {
                "in"
            } else if self.at_ident("instanceof") {
                "instanceof"
            } else {
                break;
            };
            self.bump();
            let r = self.parse_shift()?;
            e = Expr::Binary(String::from(op), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_shift(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_add()?;
        loop {
            let op = if self.at_op("<<") {
                "<<"
            } else if self.at_op(">>") {
                ">>"
            } else if self.at_op(">>>") {
                ">>>"
            } else {
                break;
            };
            self.bump();
            let r = self.parse_add()?;
            e = Expr::Binary(String::from(op), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_add(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_mul()?;
        loop {
            let op = if self.at_punct(b'+') {
                "+"
            } else if self.at_punct(b'-') {
                "-"
            } else {
                break;
            };
            self.bump();
            let r = self.parse_mul()?;
            e = Expr::Binary(String::from(op), Box::new(e), Box::new(r));
        }
        Ok(e)
    }
    fn parse_mul(&mut self) -> Result<Expr, String> {
        let mut e = self.parse_unary()?;
        loop {
            let op = if self.at_punct(b'*') {
                "*"
            } else if self.at_punct(b'/') {
                "/"
            } else if self.at_punct(b'%') {
                "%"
            } else {
                break;
            };
            self.bump();
            let r = self.parse_unary()?;
            e = Expr::Binary(String::from(op), Box::new(e), Box::new(r));
        }
        Ok(e)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.at_ident("new") {
            self.bump();
            let callee = self.parse_primary()?;
            let mut callee = callee;
            loop {
                if self.eat_punct(b'.') {
                    let name = self.expect_ident()?;
                    callee = Expr::Member(
                        Box::new(callee),
                        Box::new(Expr::Str(name)),
                        false,
                    );
                } else if self.eat_punct(b'[') {
                    let p = self.parse_expr()?;
                    self.expect_punct(b']')?;
                    callee = Expr::Member(Box::new(callee), Box::new(p), true);
                } else {
                    break;
                }
            }
            let args = if self.eat_punct(b'(') {
                self.parse_args_after_paren()?
            } else {
                Vec::new()
            };
            let e = Expr::New(Box::new(callee), args);
            return self.parse_postfix(e);
        }
        if self.at_ident("typeof")
            || self.at_ident("void")
            || self.at_ident("delete")
        {
            let op = self.expect_ident()?;
            let e = self.parse_unary()?;
            return Ok(Expr::Unary(op, Box::new(e)));
        }
        if self.at_punct(b'!') || self.at_punct(b'~') || self.at_punct(b'+') || self.at_punct(b'-') {
            let c = match self.bump() {
                Tok::Punct(c) => c,
                _ => return Err(String::from("bad unary")),
            };
            let e = self.parse_unary()?;
            return Ok(Expr::Unary(String::from(c as char), Box::new(e)));
        }
        if self.at_op("++") || self.at_op("--") {
            let op = if self.at_op("++") { "++" } else { "--" };
            self.bump();
            let e = self.parse_unary()?;
            return Ok(Expr::Update(String::from(op), Box::new(e), true));
        }
        let e = self.parse_primary()?;
        self.parse_postfix(e)
    }

    fn parse_postfix(&mut self, mut e: Expr) -> Result<Expr, String> {
        loop {
            if self.eat_punct(b'.') {
                let name = self.expect_ident()?;
                e = Expr::Member(Box::new(e), Box::new(Expr::Str(name)), false);
            } else if self.eat_punct(b'[') {
                let p = self.parse_expr()?;
                self.expect_punct(b']')?;
                e = Expr::Member(Box::new(e), Box::new(p), true);
            } else if self.eat_punct(b'(') {
                let args = self.parse_args_after_paren()?;
                e = Expr::Call(Box::new(e), args);
            } else if self.at_op("++") || self.at_op("--") {
                let op = if self.at_op("++") { "++" } else { "--" };
                self.bump();
                e = Expr::Update(String::from(op), Box::new(e), false);
            } else {
                break;
            }
        }
        Ok(e)
    }

    fn parse_args_after_paren(&mut self) -> Result<Vec<Expr>, String> {
        let mut args = Vec::new();
        if !self.at_punct(b')') {
            loop {
                args.push(self.parse_assign()?);
                if !self.eat_punct(b',') {
                    break;
                }
                if self.at_punct(b')') {
                    break;
                }
            }
        }
        self.expect_punct(b')')?;
        Ok(args)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let t = self.bump();
        match t {
            Tok::Num(n) => Ok(Expr::Num(n)),
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::Ident(s) => {
                if s == "true" {
                    Ok(Expr::Bool(true))
                } else if s == "false" {
                    Ok(Expr::Bool(false))
                } else if s == "null" {
                    Ok(Expr::Null)
                } else if s == "undefined" {
                    Ok(Expr::Undef)
                } else if s == "this" {
                    Ok(Expr::This)
                } else if s == "class" {
                    self.p = self.p.saturating_sub(1);
                    let c = self.parse_class(false)?;
                    Ok(Expr::Class(c))
                } else if s == "function" {
                    self.p = self.p.saturating_sub(1);
                    let f = self.parse_function(false)?;
                    Ok(Expr::Function(f))
                } else {
                    Ok(Expr::Ident(s))
                }
            }
            Tok::Punct(b'(') => {
                if self.eat_punct(b')') {
                    return Ok(Expr::Undef);
                }
                let e = self.parse_expr()?;
                self.expect_punct(b')')?;
                Ok(e)
            }
            Tok::Punct(b'[') => {
                let mut items = Vec::new();
                if !self.at_punct(b']') {
                    loop {
                        if self.at_punct(b',') {
                            items.push(None);
                            self.bump();
                            if self.at_punct(b']') {
                                break;
                            }
                            continue;
                        }
                        items.push(Some(self.parse_assign()?));
                        if !self.eat_punct(b',') {
                            break;
                        }
                        if self.at_punct(b']') {
                            break;
                        }
                    }
                }
                self.expect_punct(b']')?;
                Ok(Expr::Array(items))
            }
            Tok::Punct(b'{') => {
                let mut props = Vec::new();
                if !self.at_punct(b'}') {
                    loop {
                        let key = match self.bump() {
                            Tok::Ident(s) => s,
                            Tok::Str(s) => s,
                            Tok::Num(n) => format_num(n),
                            _ => return Err(String::from("bad object key")),
                        };
                        let val = if self.eat_punct(b':') {
                            self.parse_assign()?
                        } else if self.at_punct(b',') || self.at_punct(b'}') {
                            Expr::Ident(key.clone())
                        } else {
                            return Err(String::from("expected ':' in object literal"));
                        };
                        props.push((key, val));
                        if !self.eat_punct(b',') {
                            break;
                        }
                        if self.at_punct(b'}') {
                            break;
                        }
                    }
                }
                self.expect_punct(b'}')?;
                Ok(Expr::Object(props))
            }
            other => {
                let _ = other;
                Err(String::from("unexpected token"))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// String/number conversion
// ---------------------------------------------------------------------------

fn fabs(x: f64) -> f64 {
    if x < 0.0 {
        -x
    } else {
        x
    }
}

fn ffloor(x: f64) -> f64 {
    if x.is_nan() || x.is_infinite() {
        return x;
    }
    if fabs(x) > 9.0e18 {
        return x;
    }
    let t = x as i64 as f64;
    if t > x {
        t - 1.0
    } else {
        t
    }
}

fn fceil(x: f64) -> f64 {
    -ffloor(-x)
}

fn fround(x: f64) -> f64 {
    if x.is_nan() || x.is_infinite() {
        return x;
    }
    ffloor(x + 0.5)
}

fn fsqrt(x: f64) -> f64 {
    if x <= 0.0 {
        return if x == 0.0 { 0.0 } else { f64::NAN };
    }
    if x.is_infinite() {
        return x;
    }
    let mut g = if x > 1.0 { x / 2.0 } else { 1.0 };
    let mut i = 0;
    while i < 40 {
        let next = 0.5 * (g + x / g);
        if fabs(next - g) < 1.0e-12 {
            g = next;
            break;
        }
        g = next;
        i += 1;
    }
    g
}

fn fln(x: f64) -> f64 {
    if x <= 0.0 || x.is_nan() {
        return f64::NAN;
    }
    let bits = x.to_bits();
    let exp = (((bits >> 52) & 0x7ff) as i32 - 1023) as f64;
    let mant = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | 0x3ff0_0000_0000_0000);
    let z = (mant - 1.0) / (mant + 1.0);
    let z2 = z * z;
    let mut term = z;
    let mut sum = 0.0;
    let mut k = 1;
    while k < 25 {
        sum += term / k as f64;
        term *= z2;
        k += 2;
    }
    2.0 * sum + exp * core::f64::consts::LN_2
}

fn fexp(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x > 700.0 {
        return f64::INFINITY;
    }
    if x < -700.0 {
        return 0.0;
    }
    let k = fround(x / core::f64::consts::LN_2);
    let r = x - k * core::f64::consts::LN_2;
    let mut term = 1.0;
    let mut sum = 1.0;
    let mut i = 1;
    while i < 30 {
        term *= r / i as f64;
        sum += term;
        i += 1;
    }
    let ki = k as i32;
    if ki > 1023 {
        f64::INFINITY
    } else if ki < -1022 {
        0.0
    } else {
        f64::from_bits(((ki + 1023) as u64) << 52) * sum
    }
}

fn fpow(x: f64, y: f64) -> f64 {
    if y == 0.0 {
        return 1.0;
    }
    if x == 0.0 {
        return if y > 0.0 { 0.0 } else { f64::INFINITY };
    }
    let iy = ffloor(y);
    if iy == y && fabs(y) <= 64.0 {
        let mut n = fabs(y) as u32;
        let mut base = x;
        let mut out = 1.0;
        while n > 0 {
            if n & 1 != 0 {
                out *= base;
            }
            base *= base;
            n >>= 1;
        }
        return if y < 0.0 { 1.0 / out } else { out };
    }
    if x < 0.0 {
        return f64::NAN;
    }
    fexp(y * fln(x))
}

fn format_num(n: f64) -> String {
    if n.is_nan() {
        return String::from("NaN");
    }
    if n.is_infinite() {
        return if n < 0.0 {
            String::from("-Infinity")
        } else {
            String::from("Infinity")
        };
    }
    if n == 0.0 {
        return String::from("0");
    }
    if (n - ffloor(n)) == 0.0 && fabs(n) < 1e21 {
        return format!("{}", n as i64);
    }
    let s = format!("{}", n);
    if s.len() > 200 {
        s[..200].to_string()
    } else {
        s
    }
}

fn parse_num_str(s: &str) -> f64 {
    let t = s.trim();
    if t.is_empty() {
        return 0.0;
    }
    if t == "Infinity" || t == "+Infinity" {
        return f64::INFINITY;
    }
    if t == "-Infinity" {
        return f64::NEG_INFINITY;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn char_at(s: &str, i: usize) -> String {
    s.chars().nth(i).map(|c| c.to_string()).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Interpreter state
// ---------------------------------------------------------------------------

struct Interp<'a> {
    rt: &'a mut Runtime,
    dom: &'a mut Dom,
}

#[derive(Clone)]
enum Ref {
    Var(String, u32),
    Member(Value, String),
    Invalid,
}

enum Flow {
    Normal,
    Return(Value),
    Break(Option<String>),
    Continue(Option<String>),
}

impl<'a> Interp<'a> {
    fn step(&mut self) -> Result<(), Value> {
        self.rt.steps += 1;
        if self.rt.steps > MAX_STEPS {
            return Err(self.error("RangeError", "script step limit exceeded"));
        }
        Ok(())
    }

    fn error(&mut self, name: &str, msg: &str) -> Value {
        self.error_obj(name, msg)
    }

    fn error_obj(&mut self, name: &str, msg: &str) -> Value {
        let id = self.rt.alloc_obj(ObjKind::Error, self.rt.error_proto);
        if id != u32::MAX {
            self.rt.prop_set(id, "name", Value::str(name));
            self.rt.prop_set(id, "message", Value::str(msg));
        }
        Value::Obj(id)
    }

    fn mark_dirty(&mut self) {
        self.rt.dirty = true;
        self.rt.mutations = self.rt.mutations.saturating_add(1);
    }

    fn env_new(&mut self, parent: Option<u32>, is_function: bool, this_value: Value) -> u32 {
        if self.rt.envs.len() >= MAX_ENVS {
            return self.rt.global;
        }
        let id = self.rt.envs.len() as u32;
        self.rt.envs.push(Env {
            parent,
            vars: Vec::new(),
            is_function,
            this_value,
        });
        id
    }

    fn declare_hoisted(&mut self, env: u32, name: &str) {
        let target = self.function_env(env);
        if let Some(e) = self.rt.envs.get_mut(target as usize) {
            if !e.vars.iter().any(|b| b.name == name) {
                e.vars.push(Binding {
                    name: String::from(name),
                    value: Value::Undef,
                    mutable: true,
                });
            }
        }
    }

    fn this_of(&self, env: u32) -> Value {
        self.rt
            .envs
            .get(env as usize)
            .map(|e| e.this_value.clone())
            .unwrap_or(Value::Undef)
    }

    fn function_env(&self, mut env: u32) -> u32 {
        let mut guard = 0usize;
        while guard < MAX_ENVS {
            guard += 1;
            match self.rt.envs.get(env as usize) {
                Some(e) if e.is_function => return env,
                Some(e) => match e.parent {
                    Some(p) => env = p,
                    None => return env,
                },
                None => return env,
            }
        }
        env
    }

    fn declare_var(&mut self, env: u32, name: &str, val: Value, mutable: bool, is_var: bool) {
        let target = if is_var {
            self.function_env(env)
        } else {
            env
        };
        if let Some(e) = self.rt.envs.get_mut(target as usize) {
            if let Some(b) = e.vars.iter_mut().find(|b| b.name == name) {
                b.value = val.clone();
                b.mutable = mutable;
            } else {
                e.vars.push(Binding {
                    name: String::from(name),
                    value: val.clone(),
                    mutable,
                });
            }
        }
        if target == self.rt.global {
            self.rt.window_prop(name, val);
        }
    }

    fn assign_existing_inner(&mut self, env: u32, name: &str, val: Value) -> Result<Option<bool>, Value> {
        let mut cur = env;
        let mut guard = 0usize;
        let mut found = None;
        while guard < MAX_ENVS {
            guard += 1;
            let mut immutable = false;
            let mut hit = false;
            if let Some(e) = self.rt.envs.get_mut(cur as usize) {
                if let Some(b) = e.vars.iter_mut().find(|b| b.name == name) {
                    if !b.mutable {
                        immutable = true;
                    } else {
                        b.value = val.clone();
                    }
                    hit = true;
                }
                if !hit {
                    match e.parent {
                        Some(p) => cur = p,
                        None => break,
                    }
                }
            } else {
                break;
            }
            if hit {
                if immutable {
                    return Err(self.error("TypeError", "assignment to constant"));
                }
                found = Some(true);
                break;
            }
        }
        Ok(found)
    }

    fn lookup(&self, env: u32, name: &str) -> Option<Value> {
        let mut cur = env;
        let mut guard = 0usize;
        while guard < MAX_ENVS {
            guard += 1;
            match self.rt.envs.get(cur as usize) {
                Some(e) => {
                    if let Some(b) = e.vars.iter().find(|b| b.name == name) {
                        return Some(b.value.clone());
                    }
                    match e.parent {
                        Some(p) => cur = p,
                        None => break,
                    }
                }
                None => break,
            }
        }
        self.rt.prop_get(self.rt.window, name)
    }

    fn assign_existing(&mut self, env: u32, name: &str, val: Value) -> Result<bool, Value> {
        let r = self.assign_existing_inner(env, name, val.clone())?;
        if r.is_some() && env == self.rt.global {
            self.rt.window_prop(name, val);
        }
        Ok(r.is_some())
    }

    fn make_function(&mut self, def: Rc<FuncDef>, env: u32) -> Value {
        let id = self
            .rt
            .alloc_obj(ObjKind::Function(def, env), self.rt.function_proto);
        Value::Obj(id)
    }

    fn eval_class(&mut self, def: &Rc<ClassDef>, env: u32) -> Result<Value, Value> {
        let ctor = self.make_function(def.ctor.clone(), env);
        let cid = match ctor {
            Value::Obj(id) => id,
            _ => return Err(self.error("RangeError", "object limit")),
        };
        let proto = self.rt.alloc_obj(ObjKind::Plain, self.rt.object_proto);
        if proto == u32::MAX {
            return Err(self.error("RangeError", "object limit"));
        }
        self.rt.prop_set(cid, "prototype", Value::Obj(proto));
        self.rt.prop_set(proto, "constructor", Value::Obj(cid));
        for (name, f, is_static) in &def.methods {
            let val = self.make_function(f.clone(), env);
            if *is_static {
                self.rt.prop_set(cid, name, val);
            } else {
                self.rt.prop_set(proto, name, val);
            }
        }
        Ok(ctor)
    }

    fn hoist(&mut self, stmts: &[Stmt], env: u32) {
        for st in stmts {
            match st {
                Stmt::Var(kind, list) if *kind == 0 => {
                    for (name, _) in list {
                        self.declare_hoisted(env, name);
                    }
                }
                Stmt::FunctionDecl(f) => {
                    if let Some(name) = f.name.clone() {
                        let val = self.make_function(f.clone(), env);
                        self.declare_var(env, &name, val, true, true);
                    }
                }
                Stmt::Block(b) => self.hoist(b, env),
                Stmt::If(_, a, b) => {
                    self.hoist_stmt(a, env);
                    if let Some(b) = b {
                        self.hoist_stmt(b, env);
                    }
                }
                Stmt::While(_, b)
                | Stmt::DoWhile(b, _)
                | Stmt::For(_, _, _, b)
                | Stmt::ForIn(_, _, _, b) => self.hoist_stmt(b, env),
                Stmt::Try(a, c, f) => {
                    self.hoist_stmt(a, env);
                    if let Some((_, b)) = c {
                        self.hoist_stmt(b, env);
                    }
                    if let Some(b) = f {
                        self.hoist_stmt(b, env);
                    }
                }
                Stmt::Switch(_, cases) => {
                    for (_, body) in cases {
                        self.hoist(body, env);
                    }
                }
                _ => {}
            }
        }
    }

    fn hoist_stmt(&mut self, st: &Stmt, env: u32) {
        match st {
            Stmt::Block(b) => self.hoist(b, env),
            Stmt::If(_, a, b) => {
                self.hoist_stmt(a, env);
                if let Some(b) = b {
                    self.hoist_stmt(b, env);
                }
            }
            Stmt::While(_, b) | Stmt::DoWhile(b, _) | Stmt::For(_, _, _, b) | Stmt::ForIn(_, _, _, b) => {
                self.hoist_stmt(b, env)
            }
            Stmt::Var(kind, list) if *kind == 0 => {
                for (name, _) in list {
                    self.declare_hoisted(env, name);
                }
            }
            Stmt::FunctionDecl(f) => {
                if let Some(name) = f.name.clone() {
                    let val = self.make_function(f.clone(), env);
                    self.declare_var(env, &name, val, true, true);
                }
            }
            Stmt::Try(a, c, f) => {
                self.hoist_stmt(a, env);
                if let Some((_, b)) = c {
                    self.hoist_stmt(b, env);
                }
                if let Some(b) = f {
                    self.hoist_stmt(b, env);
                }
            }
            Stmt::Switch(_, cases) => {
                for (_, body) in cases {
                    self.hoist(body, env);
                }
            }
            _ => {}
        }
    }

    fn exec_stmts(&mut self, stmts: &[Stmt], env: u32) -> Result<Flow, Value> {
        for st in stmts {
            match self.exec_stmt(st, env)? {
                Flow::Normal => {}
                other => return Ok(other),
            }
        }
        Ok(Flow::Normal)
    }

    fn exec_stmt(&mut self, st: &Stmt, env: u32) -> Result<Flow, Value> {
        self.step()?;
        match st {
            Stmt::Empty => Ok(Flow::Normal),
            Stmt::Expr(e) => {
                self.eval_expr(e, env)?;
                Ok(Flow::Normal)
            }
            Stmt::Var(kind, list) => {
                for (name, init) in list {
                    let val = if let Some(e) = init {
                        self.eval_expr(e, env)?
                    } else {
                        Value::Undef
                    };
                    self.declare_var(env, name, val, *kind != 2, *kind == 0);
                }
                Ok(Flow::Normal)
            }
            Stmt::Block(body) => {
                let tv = self.this_of(env);
                let inner = self.env_new(Some(env), false, tv);
                self.hoist(body, inner);
                self.exec_stmts(body, inner)
            }
            Stmt::FunctionDecl(f) => {
                if let Some(name) = f.name.clone() {
                    let val = self.make_function(f.clone(), env);
                    self.declare_var(env, &name, val, true, true);
                }
                Ok(Flow::Normal)
            }
            Stmt::ClassDecl(c) => {
                let val = self.eval_class(c, env)?;
                if let Some(name) = c.name.clone() {
                    self.declare_var(env, &name, val, true, false);
                }
                Ok(Flow::Normal)
            }
            Stmt::If(c, a, b) => {
                let cv = self.eval_expr(c, env)?;
                if self.truthy(&cv) {
                    self.exec_stmt(a, env)
                } else if let Some(b) = b {
                    self.exec_stmt(b, env)
                } else {
                    Ok(Flow::Normal)
                }
            }
            Stmt::While(c, body) => {
                let mut guard = 0u64;
                loop {
                    let cv = self.eval_expr(c, env)?;
                    if !self.truthy(&cv) {
                        break;
                    }
                    guard += 1;
                    if guard > MAX_STEPS {
                        return Err(self.error("RangeError", "loop limit"));
                    }
                    match self.exec_stmt(body, env)? {
                        Flow::Break(_) => break,
                        Flow::Continue(_) | Flow::Normal => {}
                        other => return Ok(other),
                    }
                    self.step()?;
                }
                Ok(Flow::Normal)
            }
            Stmt::DoWhile(body, c) => {
                let mut guard = 0u64;
                loop {
                    guard += 1;
                    if guard > MAX_STEPS {
                        return Err(self.error("RangeError", "loop limit"));
                    }
                    match self.exec_stmt(body, env)? {
                        Flow::Break(_) => break,
                        Flow::Continue(_) | Flow::Normal => {}
                        other => return Ok(other),
                    }
                    let cv = self.eval_expr(c, env)?;
                    if !self.truthy(&cv) {
                        break;
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::For(init, test, update, body) => {
                let tv = self.this_of(env);
                let loop_env = self.env_new(Some(env), false, tv);
                if let Some(i) = init {
                    self.exec_stmt(i, loop_env)?;
                }
                let mut guard = 0u64;
                loop {
                    if let Some(t) = test {
                        let tv = self.eval_expr(t, loop_env)?;
                        if !self.truthy(&tv) {
                            break;
                        }
                    }
                    guard += 1;
                    if guard > MAX_STEPS {
                        return Err(self.error("RangeError", "loop limit"));
                    }
                    match self.exec_stmt(body, loop_env)? {
                        Flow::Break(_) => break,
                        Flow::Continue(_) | Flow::Normal => {}
                        other => return Ok(other),
                    }
                    if let Some(u) = update {
                        self.eval_expr(u, loop_env)?;
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::ForIn(name, is_var, obj, body) => {
                let ov = self.eval_expr(obj, env)?;
                let keys = self.object_keys(&ov);
                let tv = self.this_of(env);
                let loop_env = self.env_new(Some(env), false, tv);
                for k in keys {
                    self.declare_var(loop_env, name, Value::str(&k), true, *is_var);
                    match self.exec_stmt(body, loop_env)? {
                        Flow::Break(_) => break,
                        Flow::Continue(_) | Flow::Normal => {}
                        other => return Ok(other),
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::Return(e) => {
                let v = if let Some(e) = e {
                    self.eval_expr(e, env)?
                } else {
                    Value::Undef
                };
                Ok(Flow::Return(v))
            }
            Stmt::Break(l) => Ok(Flow::Break(l.clone())),
            Stmt::Continue(l) => Ok(Flow::Continue(l.clone())),
            Stmt::Throw(e) => {
                let v = self.eval_expr(e, env)?;
                Err(v)
            }
            Stmt::Try(block, catch, finally) => {
                let mut res = self.exec_stmt(block, env);
                if let Err(err) = &res {
                    if let Some((name, body)) = catch {
                        let tv = self.this_of(env);
                        let cenv = self.env_new(Some(env), false, tv);
                        self.declare_var(cenv, name, err.clone(), true, false);
                        res = self.exec_stmt(body, cenv);
                    }
                }
                if let Some(f) = finally {
                    match self.exec_stmt(f, env) {
                        Ok(Flow::Normal) => {}
                        other => return other,
                    }
                }
                res
            }
            Stmt::Switch(e, cases) => {
                let v = self.eval_expr(e, env)?;
                let mut start = None;
                for (i, (test, _)) in cases.iter().enumerate() {
                    if let Some(t) = test {
                        let tv = self.eval_expr(t, env)?;
                        if strict_eq(&v, &tv) {
                            start = Some(i);
                            break;
                        }
                    }
                }
                if start.is_none() {
                    start = cases.iter().position(|(t, _)| t.is_none());
                }
                if let Some(s) = start {
                    for (_, body) in cases.iter().skip(s) {
                        match self.exec_stmts(body, env)? {
                            Flow::Break(_) => return Ok(Flow::Normal),
                            Flow::Normal => {}
                            other => return Ok(other),
                        }
                    }
                }
                Ok(Flow::Normal)
            }
        }
    }

    fn eval_expr(&mut self, e: &Expr, env: u32) -> Result<Value, Value> {
        self.step()?;
        match e {
            Expr::Undef => Ok(Value::Undef),
            Expr::Null => Ok(Value::Null),
            Expr::Bool(b) => Ok(Value::Bool(*b)),
            Expr::Num(n) => Ok(Value::Num(*n)),
            Expr::Str(s) => Ok(Value::str(s)),
            Expr::This => Ok(self.rt.envs.get(env as usize).map(|e| e.this_value.clone()).unwrap_or(Value::Undef)),
            Expr::Ident(name) => self
                .lookup(env, name)
                .ok_or_else(|| self.error("ReferenceError", &format!("{} is not defined", name))),
            Expr::Function(def) => Ok(self.make_function(def.clone(), env)),
            Expr::Class(def) => self.eval_class(def, env),
            Expr::Array(items) => {
                if items.len() > MAX_ARRAY {
                    return Err(self.error("RangeError", "array too large"));
                }
                let mut vals = Vec::new();
                for it in items {
                    vals.push(if let Some(x) = it {
                        self.eval_expr(x, env)?
                    } else {
                        Value::Undef
                    });
                }
                let id = self.rt.alloc_obj(ObjKind::Array(vals), self.rt.array_proto);
                Ok(Value::Obj(id))
            }
            Expr::Object(props) => {
                let id = self.rt.alloc_obj(ObjKind::Plain, self.rt.object_proto);
                for (k, v) in props {
                    let val = self.eval_expr(v, env)?;
                    self.rt.prop_set(id, k, val);
                }
                Ok(Value::Obj(id))
            }
            Expr::Unary(op, inner) => self.eval_unary(op, inner, env),
            Expr::Update(op, target, prefix) => {
                let r = self.eval_ref(target, env)?;
                let old = self.get_ref(&r)?;
                let n = if op == "++" {
                    to_number(&old) + 1.0
                } else {
                    to_number(&old) - 1.0
                };
                self.set_ref(&r, Value::Num(n))?;
                Ok(if *prefix { Value::Num(n) } else { old })
            }
            Expr::Binary(op, a, b) => {
                let l = self.eval_expr(a, env)?;
                let r = self.eval_expr(b, env)?;
                self.binary(op, l, r)
            }
            Expr::Logical(op, a, b) => {
                let l = self.eval_expr(a, env)?;
                if op == "&&" {
                    if self.truthy(&l) {
                        self.eval_expr(b, env)
                    } else {
                        Ok(l)
                    }
                } else if self.truthy(&l) {
                    Ok(l)
                } else {
                    self.eval_expr(b, env)
                }
            }
            Expr::Assign(op, target, rhs) => {
                let r = self.eval_ref(target, env)?;
                let rv = self.eval_expr(rhs, env)?;
                if op == "=" {
                    self.set_ref(&r, rv.clone())?;
                    return Ok(rv);
                }
                let old = self.get_ref(&r)?;
                let bop = &op[..op.len().saturating_sub(1)];
                let nv = self.binary(bop, old, rv)?;
                self.set_ref(&r, nv.clone())?;
                Ok(nv)
            }
            Expr::Conditional(c, a, b) => {
                let cv = self.eval_expr(c, env)?;
                if self.truthy(&cv) {
                    self.eval_expr(a, env)
                } else {
                    self.eval_expr(b, env)
                }
            }
            Expr::Call(callee, args) => {
                let (f, this) = if let Expr::Member(obj, key, _) = &**callee {
                    let ov = self.eval_expr(obj, env)?;
                    let k = self.eval_expr(key, env)?;
                    let kname = self.to_prop_key(&k);
                    (self.get_prop(&ov, &kname)?, ov)
                } else {
                    (self.eval_expr(callee, env)?, Value::Obj(self.rt.window))
                };
                let mut av = Vec::new();
                for a in args {
                    av.push(self.eval_expr(a, env)?);
                }
                self.call_value(f, this, av)
            }
            Expr::New(callee, args) => {
                let f = self.eval_expr(callee, env)?;
                let mut av = Vec::new();
                for a in args {
                    av.push(self.eval_expr(a, env)?);
                }
                self.construct(f, av)
            }
            Expr::Member(obj, key, _) => {
                let ov = self.eval_expr(obj, env)?;
                let kv = self.eval_expr(key, env)?;
                let k = self.to_prop_key(&kv);
                self.get_prop(&ov, &k)
            }
            Expr::Seq(list) => {
                let mut last = Value::Undef;
                for x in list {
                    last = self.eval_expr(x, env)?;
                }
                Ok(last)
            }
        }
    }

    fn eval_unary(&mut self, op: &str, inner: &Expr, env: u32) -> Result<Value, Value> {
        if op == "typeof" {
            if let Expr::Ident(name) = inner {
                if let Some(v) = self.lookup(env, name) {
                    return Ok(Value::str(type_of(&v)));
                }
                return Ok(Value::str("undefined"));
            }
        }
        if op == "delete" {
            if let Expr::Member(obj, key, _) = inner {
                let ov = self.eval_expr(obj, env)?;
                let kv = self.eval_expr(key, env)?;
                let k = self.to_prop_key(&kv);
                self.delete_prop(&ov, &k);
            }
            return Ok(Value::Bool(true));
        }
        let v = self.eval_expr(inner, env)?;
        Ok(match op {
            "typeof" => Value::str(type_of(&v)),
            "void" => Value::Undef,
            "!" => Value::Bool(!self.truthy(&v)),
            "-" => Value::Num(-to_number(&v)),
            "+" => Value::Num(to_number(&v)),
            "~" => Value::Num((!(to_i32(&v))) as f64),
            _ => Value::Undef,
        })
    }

    fn eval_ref(&mut self, e: &Expr, env: u32) -> Result<Ref, Value> {
        match e {
            Expr::Ident(name) => Ok(Ref::Var(name.clone(), env)),
            Expr::Member(obj, key, _) => {
                let ov = self.eval_expr(obj, env)?;
                let kv = self.eval_expr(key, env)?;
                Ok(Ref::Member(ov, self.to_prop_key(&kv)))
            }
            _ => Err(self.error("ReferenceError", "invalid assignment target")),
        }
    }

    fn get_ref(&mut self, r: &Ref) -> Result<Value, Value> {
        match r {
            Ref::Var(name, env) => self
                .lookup(*env, name)
                .ok_or_else(|| self.error("ReferenceError", &format!("{} is not defined", name))),
            Ref::Member(o, k) => self.get_prop(o, k),
            Ref::Invalid => Ok(Value::Undef),
        }
    }

    fn set_ref(&mut self, r: &Ref, v: Value) -> Result<(), Value> {
        match r {
            Ref::Var(name, env) => {
                if !self.assign_existing(*env, name, v.clone())? {
                    self.declare_var(self.rt.global, name, v, true, true);
                }
                Ok(())
            }
            Ref::Member(o, k) => self.set_prop(o, k, v),
            Ref::Invalid => Ok(()),
        }
    }

    fn binary(&mut self, op: &str, l: Value, r: Value) -> Result<Value, Value> {
        match op {
            "+" => {
                if matches!(l, Value::Str(_)) || matches!(r, Value::Str(_)) {
                    let a = self.to_string(&l);
                    let b = self.to_string(&r);
                    Ok(Value::string(format!("{}{}", a, b)))
                } else {
                    Ok(Value::Num(to_number(&l) + to_number(&r)))
                }
            }
            "-" => Ok(Value::Num(to_number(&l) - to_number(&r))),
            "*" => Ok(Value::Num(to_number(&l) * to_number(&r))),
            "/" => Ok(Value::Num(to_number(&l) / to_number(&r))),
            "%" => Ok(Value::Num(to_number(&l) % to_number(&r))),
            "**" => Ok(Value::Num(fpow(to_number(&l), to_number(&r)))),
            "==" => Ok(Value::Bool(self.loose_eq(&l, &r))),
            "!=" => Ok(Value::Bool(!self.loose_eq(&l, &r))),
            "===" => Ok(Value::Bool(strict_eq(&l, &r))),
            "!==" => Ok(Value::Bool(!strict_eq(&l, &r))),
            "<" | ">" | "<=" | ">=" => {
                let ord = self.compare(&l, &r);
                Ok(Value::Bool(match op {
                    "<" => ord == core::cmp::Ordering::Less,
                    ">" => ord == core::cmp::Ordering::Greater,
                    "<=" => ord != core::cmp::Ordering::Greater,
                    _ => ord != core::cmp::Ordering::Less,
                }))
            }
            "&" => Ok(Value::Num((to_i32(&l) & to_i32(&r)) as f64)),
            "|" => Ok(Value::Num((to_i32(&l) | to_i32(&r)) as f64)),
            "^" => Ok(Value::Num((to_i32(&l) ^ to_i32(&r)) as f64)),
            "<<" => Ok(Value::Num((to_i32(&l) << (to_u32(&r) & 31)) as f64)),
            ">>" => Ok(Value::Num((to_i32(&l) >> (to_u32(&r) & 31)) as f64)),
            ">>>" => Ok(Value::Num(((to_u32(&l)) >> (to_u32(&r) & 31)) as f64)),
            "in" => {
                let key = self.to_prop_key(&l);
                Ok(Value::Bool(self.has_prop(&r, &key)))
            }
            "instanceof" => {
                let ok = self.instance_of(&l, &r);
                Ok(Value::Bool(ok))
            }
            _ => Ok(Value::Undef),
        }
    }

    fn truthy(&self, v: &Value) -> bool {
        match v {
            Value::Undef | Value::Null => false,
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Str(s) => !s.is_empty(),
            Value::Obj(_) => true,
        }
    }

    fn to_string(&mut self, v: &Value) -> String {
        match v {
            Value::Undef => String::from("undefined"),
            Value::Null => String::from("null"),
            Value::Bool(b) => String::from(if *b { "true" } else { "false" }),
            Value::Num(n) => format_num(*n),
            Value::Str(s) => s.to_string(),
            Value::Obj(id) => self.obj_to_string(*id),
        }
    }

    fn obj_to_string(&mut self, id: u32) -> String {
        let array = match self.rt.objs.get(id as usize).map(|o| &o.kind) {
            Some(ObjKind::Array(v)) => Some(v.clone()),
            _ => None,
        };
        if let Some(items) = array {
            let mut out = String::new();
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if !matches!(v, Value::Undef | Value::Null) {
                    out.push_str(&self.to_string(v));
                }
            }
            return out;
        }
        let fname = match self.rt.objs.get(id as usize).map(|o| &o.kind) {
            Some(ObjKind::Function(def, _)) => Some(def.name.clone().unwrap_or_default()),
            _ => None,
        };
        if let Some(name) = fname {
            return format!("function {}() {{ [native code] }}", name);
        }
        let is_error = matches!(self.rt.objs.get(id as usize).map(|o| &o.kind), Some(ObjKind::Error));
        if is_error {
            let name = self.rt.prop_get(id, "name").map(|v| self.to_string(&v)).unwrap_or_else(|| String::from("Error"));
            let msg = self.rt.prop_get(id, "message").map(|v| self.to_string(&v)).unwrap_or_default();
            return if msg.is_empty() {
                name
            } else {
                format!("{}: {}", name, msg)
            };
        }
        match self.rt.objs.get(id as usize).map(|o| &o.kind) {
            Some(ObjKind::Host(HostKind::Document)) => String::from("[object HTMLDocument]"),
            Some(ObjKind::Host(HostKind::Window)) => String::from("[object Window]"),
            Some(ObjKind::Host(HostKind::Node(n))) => {
                let n = *n;
                if let Some(node) = self.dom.node(n) {
                    if node.kind == KIND_ELEMENT {
                        format!("[object {}Element]", tag_upper(node))
                    } else {
                        String::from("[object Text]")
                    }
                } else {
                    String::from("[object Node]")
                }
            }
            _ => String::from("[object Object]"),
        }
    }

    fn to_prop_key(&mut self, v: &Value) -> String {
        match v {
            Value::Num(n) => format_num(*n),
            Value::Str(s) => s.to_string(),
            _ => self.to_string(v),
        }
    }

    fn loose_eq(&mut self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Null, Value::Undef) | (Value::Undef, Value::Null) => true,
            (Value::Num(x), Value::Num(y)) => x == y,
            (Value::Str(x), Value::Str(y)) => x == y,
            (Value::Bool(x), Value::Bool(y)) => x == y,
            (Value::Null, _) | (_, Value::Null) => false,
            (Value::Undef, _) | (_, Value::Undef) => false,
            (Value::Num(_), Value::Str(_)) | (Value::Str(_), Value::Num(_)) => {
                to_number(a) == to_number(b)
            }
            (Value::Bool(_), _) => self.loose_eq(&Value::Num(to_number(a)), b),
            (_, Value::Bool(_)) => self.loose_eq(a, &Value::Num(to_number(b))),
            (Value::Obj(_), _) => {
                let s = self.to_string(a);
                self.loose_eq(&Value::string(s), b)
            }
            (_, Value::Obj(_)) => {
                let s = self.to_string(b);
                self.loose_eq(a, &Value::string(s))
            }
            _ => false,
        }
    }

    fn compare(&mut self, a: &Value, b: &Value) -> core::cmp::Ordering {
        if let (Value::Str(x), Value::Str(y)) = (a, b) {
            return x.as_ref().cmp(y.as_ref());
        }
        let x = to_number(a);
        let y = to_number(b);
        x.partial_cmp(&y).unwrap_or(core::cmp::Ordering::Equal)
    }

    fn instance_of(&mut self, a: &Value, b: &Value) -> bool {
        let fid = match b {
            Value::Obj(id) => *id,
            _ => return false,
        };
        let proto = match self.rt.objs.get(fid as usize) {
            Some(o) => match &o.kind {
                ObjKind::Function(_, _) => match self.rt.prop_get(fid, "prototype") {
                    Some(Value::Obj(p)) => p,
                    _ => return false,
                },
                ObjKind::Native(NativeId::CtorArray) => self.rt.array_proto,
                ObjKind::Native(NativeId::CtorObject) => self.rt.object_proto,
                ObjKind::Native(NativeId::CtorError) => self.rt.error_proto,
                ObjKind::Native(NativeId::CtorEvent) => self.rt.object_proto,
                _ => return false,
            },
            None => return false,
        };
        let mut cur = match a {
            Value::Obj(id) => *id,
            _ => return false,
        };
        let mut guard = 0usize;
        while guard < 256 {
            guard += 1;
            let obj = match self.rt.objs.get(cur as usize) {
                Some(o) => o,
                None => return false,
            };
            if obj.proto == proto {
                return true;
            }
            if obj.proto == u32::MAX {
                return false;
            }
            cur = obj.proto;
        }
        false
    }
}

fn strict_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Undef, Value::Undef) | (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Num(x), Value::Num(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Obj(x), Value::Obj(y)) => x == y,
        _ => false,
    }
}

fn type_of(v: &Value) -> &'static str {
    match v {
        Value::Undef => "undefined",
        Value::Null => "object",
        Value::Bool(_) => "boolean",
        Value::Num(_) => "number",
        Value::Str(_) => "string",
        Value::Obj(_) => "object",
    }
}

fn to_number(v: &Value) -> f64 {
    match v {
        Value::Undef => f64::NAN,
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Num(n) => *n,
        Value::Str(s) => parse_num_str(s),
        Value::Obj(_) => f64::NAN,
    }
}

fn to_i32(v: &Value) -> i32 {
    let n = to_number(v);
    if n.is_nan() || n.is_infinite() {
        return 0;
    }
    (n as i64) as i32
}

fn to_u32(v: &Value) -> u32 {
    to_i32(v) as u32
}

fn tag_upper(n: &dom::DomNode) -> String {
    let s = if n.name.is_empty() {
        crate::html::tag_name(n.tag)
    } else {
        n.name.as_str()
    };
    s.to_ascii_uppercase()
}

#[derive(Clone, Copy)]
enum HostRef {
    Window,
    Document,
    Node(u32),
    ClassList(u32),
    Style(u32),
    Computed(u32),
    Event,
    Console,
}

impl<'a> Interp<'a> {
    fn make_array(&mut self, vals: Vec<Value>) -> Value {
        let id = self.rt.alloc_obj(ObjKind::Array(vals), self.rt.array_proto);
        Value::Obj(id)
    }

    fn proto_get(&self, mut obj: u32, name: &str) -> Option<Value> {
        let mut guard = 0usize;
        while guard < 256 {
            guard += 1;
            let o = self.rt.objs.get(obj as usize)?;
            if let Some(p) = o.props.iter().find(|p| p.0 == name) {
                return Some(p.1.clone());
            }
            if o.proto == u32::MAX {
                return None;
            }
            obj = o.proto;
        }
        None
    }

    fn get_prop(&mut self, base: &Value, name: &str) -> Result<Value, Value> {
        match base {
            Value::Undef => Err(self.error("TypeError", "cannot read property of undefined")),
            Value::Null => Err(self.error("TypeError", "cannot read property of null")),
            Value::Str(s) => {
                let n = char_len(s);
                if name == "length" {
                    return Ok(Value::Num(n as f64));
                }
                if let Some(idx) = parse_index(name) {
                    if idx < n {
                        return Ok(Value::string(char_at(s, idx)));
                    }
                    return Ok(Value::Undef);
                }
                self.proto_get(self.rt.string_proto, name)
                    .ok_or_else(|| self.error("TypeError", &format!("string.{} is not a function", name)))
            }
            Value::Num(_) => self
                .proto_get(self.rt.number_proto, name)
                .ok_or_else(|| self.error("TypeError", &format!("number.{} is not a function", name))),
            Value::Bool(_) => self
                .proto_get(self.rt.boolean_proto, name)
                .ok_or_else(|| self.error("TypeError", &format!("boolean.{} is not a function", name))),
            Value::Obj(id) => {
                let id = *id;
                if let Some(v) = self.rt.prop_get(id, name) {
                    return Ok(v);
                }
                let hr = match self.rt.objs.get(id as usize).map(|o| &o.kind) {
                    Some(ObjKind::Array(_)) => {
                        if name == "length" {
                            if let Some(ObjKind::Array(v)) = self.rt.objs.get(id as usize).map(|o| &o.kind) {
                                return Ok(Value::Num(v.len() as f64));
                            }
                        }
                        if let Some(idx) = parse_index(name) {
                            let v = match self.rt.objs.get(id as usize).map(|o| &o.kind) {
                                Some(ObjKind::Array(v)) => v.get(idx).cloned().unwrap_or(Value::Undef),
                                _ => Value::Undef,
                            };
                            return Ok(v);
                        }
                        None
                    }
                    Some(ObjKind::Function(def, _)) => {
                        if name == "prototype" {
                            // Lazy function.prototype object.
                            let p = self.rt.alloc_obj(ObjKind::Plain, self.rt.object_proto);
                            self.rt.prop_set(p, "constructor", Value::Obj(id));
                            self.rt.prop_set(id, "prototype", Value::Obj(p));
                            return Ok(Value::Obj(p));
                        }
                        if name == "name" {
                            return Ok(Value::string(def.name.clone().unwrap_or_default()));
                        }
                        if name == "length" {
                            return Ok(Value::Num(def.params.len() as f64));
                        }
                        None
                    }
                    Some(ObjKind::Error) => None,
                    Some(ObjKind::Native(_)) => None,
                    Some(ObjKind::Bound(_, _, _)) => None,
                    Some(ObjKind::Host(h)) => Some(match h {
                        HostKind::Window => HostRef::Window,
                        HostKind::Document => HostRef::Document,
                        HostKind::Node(n) => HostRef::Node(*n),
                        HostKind::ClassList(n) => HostRef::ClassList(*n),
                        HostKind::Style(n) => HostRef::Style(*n),
                        HostKind::ComputedStyle(n) => HostRef::Computed(*n),
                        HostKind::Event(_) => HostRef::Event,
                        HostKind::Console => HostRef::Console,
                    }),
                    Some(ObjKind::Plain) => None,
                    None => None,
                };
                if let Some(hr) = hr {
                    return self.host_prop(id, hr, name);
                }
                let proto = self.rt.objs.get(id as usize).map(|o| o.proto).unwrap_or(u32::MAX);
                if proto != u32::MAX {
                    if let Some(v) = self.proto_get(proto, name) {
                        return Ok(v);
                    }
                }
                Ok(Value::Undef)
            }
        }
    }

    fn set_prop(&mut self, base: &Value, name: &str, val: Value) -> Result<(), Value> {
        let id = match base {
            Value::Obj(id) => *id,
            _ => return Err(self.error("TypeError", "cannot set property on primitive")),
        };
        if let Some(o) = self.rt.objs.get_mut(id as usize) {
            if let ObjKind::Array(items) = &mut o.kind {
                if name == "length" {
                    let n = to_number(&val);
                    if n < 0.0 || n.is_nan() {
                        return Err(self.error("RangeError", "invalid array length"));
                    }
                    let n = (n as usize).min(MAX_ARRAY);
                    items.resize(n, Value::Undef);
                    return Ok(());
                }
                if let Some(idx) = parse_index(name) {
                    if idx < MAX_ARRAY {
                        if idx >= items.len() {
                            items.resize(idx + 1, Value::Undef);
                        }
                        items[idx] = val;
                        return Ok(());
                    }
                }
            }
        }
        let host = match self.rt.objs.get(id as usize).map(|o| &o.kind) {
            Some(ObjKind::Host(h)) => Some(match h {
                HostKind::Window => HostRef::Window,
                HostKind::Document => HostRef::Document,
                HostKind::Node(n) => HostRef::Node(*n),
                HostKind::ClassList(n) => HostRef::ClassList(*n),
                HostKind::Style(n) => HostRef::Style(*n),
                HostKind::ComputedStyle(n) => HostRef::Computed(*n),
                HostKind::Event(_) => HostRef::Event,
                HostKind::Console => HostRef::Console,
            }),
            _ => None,
        };
        if let Some(hr) = host {
            if self.host_set(id, hr, name, &val) {
                return Ok(());
            }
        }
        self.rt.prop_set(id, name, val);
        Ok(())
    }

    fn has_prop(&mut self, base: &Value, name: &str) -> bool {
        let id = match base {
            Value::Obj(id) => *id,
            _ => return false,
        };
        if self.rt.prop_get(id, name).is_some() {
            return true;
        }
        if let Some(o) = self.rt.objs.get(id as usize) {
            if let ObjKind::Array(items) = &o.kind {
                if name == "length" {
                    return true;
                }
                if let Some(idx) = parse_index(name) {
                    return idx < items.len();
                }
            }
            if let ObjKind::Host(HostKind::Node(n)) = &o.kind {
                if self.dom.attr(*n, name).is_some() {
                    return true;
                }
            }
        }
        let mut proto = self.rt.objs.get(id as usize).map(|o| o.proto).unwrap_or(u32::MAX);
        let mut guard = 0usize;
        while proto != u32::MAX && guard < 256 {
            guard += 1;
            if self.rt.prop_get(proto, name).is_some() {
                return true;
            }
            proto = self.rt.objs.get(proto as usize).map(|o| o.proto).unwrap_or(u32::MAX);
        }
        false
    }

    fn delete_prop(&mut self, base: &Value, name: &str) {
        if let Value::Obj(id) = base {
            if let Some(o) = self.rt.objs.get_mut(*id as usize) {
                o.props.retain(|p| p.0 != name);
            }
        }
    }

    fn object_keys(&mut self, v: &Value) -> Vec<String> {
        let mut out = Vec::new();
        let id = match v {
            Value::Obj(id) => *id,
            _ => return out,
        };
        if let Some(o) = self.rt.objs.get(id as usize) {
            if let ObjKind::Array(items) = &o.kind {
                for i in 0..items.len() {
                    out.push(format!("{}", i));
                }
            }
            for (k, _) in &o.props {
                if !out.contains(k) {
                    out.push(k.clone());
                }
            }
        }
        out
    }

    fn host_prop(&mut self, id: u32, hr: HostRef, name: &str) -> Result<Value, Value> {
        match hr {
            HostRef::Document => self.doc_prop(id, name),
            HostRef::Node(n) => self.node_prop(n, name),
            HostRef::ClassList(n) => self.classlist_prop(n, name),
            HostRef::Style(n) => self.style_prop(n, name),
            HostRef::Computed(n) => self.computed_prop(n, name),
            HostRef::Event => self.event_prop(id, name),
            HostRef::Console => {
                let nid = match name {
                    "log" | "info" | "debug" | "warn" => NativeId::ConsoleLog,
                    "error" => NativeId::ConsoleError,
                    _ => return Ok(Value::Undef),
                };
                Ok(self.rt.native_value(nid))
            }
            HostRef::Window => {
                if let Some(v) = self.rt.prop_get(id, name) {
                    return Ok(v);
                }
                match name {
                    "document" => Ok(Value::Obj(self.rt.document)),
                    "console" => Ok(Value::Obj(self.rt.console)),
                    "innerWidth" => Ok(Value::Num(crate::gfx::width() as f64)),
                    "innerHeight" => Ok(Value::Num(crate::gfx::height() as f64)),
                    _ => Ok(Value::Undef),
                }
            }
        }
    }

    fn host_set(&mut self, obj: u32, hr: HostRef, name: &str, val: &Value) -> bool {
        match hr {
            HostRef::Document => {
                if name == "title" {
                    let s = self.to_string(val);
                    self.set_document_title(&s);
                    self.rt.title_override = true;
                    self.mark_dirty();
                    return true;
                }
                false
            }
            HostRef::Node(n) => self.set_node_prop(n, name, val),
            HostRef::Style(n) => {
                let s = self.to_string(val);
                let css = camel_to_kebab(name);
                self.dom.set_style_prop(n, &css, &s);
                self.mark_dirty();
                true
            }
            HostRef::ClassList(_) | HostRef::Computed(_) => false,
            HostRef::Event => {
                if name == "returnValue" {
                    if !self.truthy(val) {
                        self.event_set_prevented(obj, true);
                    }
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    fn doc_prop(&mut self, _id: u32, name: &str) -> Result<Value, Value> {
        match name {
            "documentElement" => return Ok(Value::Obj(self.rt.node_obj(self.dom.html_id()))),
            "head" => return Ok(Value::Obj(self.rt.node_obj(self.dom.head_id()))),
            "body" => return Ok(Value::Obj(self.rt.node_obj(self.dom.body_id()))),
            "title" => return Ok(Value::string(self.dom.title())),
            "readyState" => return Ok(Value::str("complete")),
            "nodeType" => return Ok(Value::Num(9.0)),
            "nodeName" => return Ok(Value::str("#document")),
            "activeElement" => {
                let n = self.rt.focus_node;
                if n != NONE_ID {
                    return Ok(Value::Obj(self.rt.node_obj(n)));
                }
            }
            "doctype" => {
                let mut c = self.dom.node(self.dom.document_id()).map(|n| n.first).unwrap_or(NONE_ID);
                let mut guard = 0usize;
                while c != NONE_ID && guard < 9000 {
                    if self.dom.node(c).map(|n| n.kind == KIND_DOCTYPE).unwrap_or(false) {
                        return Ok(Value::Obj(self.rt.node_obj(c)));
                    }
                    c = self.dom.node(c).map(|n| n.next).unwrap_or(NONE_ID);
                    guard += 1;
                }
            }
            _ => {}
        }
        let nid = match name {
            "getElementById" => NativeId::DocGetElementById,
            "createElement" => NativeId::DocCreateElement,
            "createTextNode" => NativeId::DocCreateTextNode,
            "createComment" => NativeId::DocCreateComment,
            "querySelector" => NativeId::DocQuerySelector,
            "querySelectorAll" => NativeId::DocQuerySelectorAll,
            "getElementsByTagName" => NativeId::DocGetElementsByTagName,
            "getElementsByClassName" => NativeId::DocGetElementsByClassName,
            "createDocumentFragment" => NativeId::DocCreateFragment,
            "write" | "writeln" => NativeId::DocWrite,
            "addEventListener" => NativeId::DocAddEventListener,
            _ => return Ok(Value::Undef),
        };
        Ok(self.rt.native_value(nid))
    }

    fn node_prop(&mut self, n: u32, name: &str) -> Result<Value, Value> {
        let node = match self.dom.node(n) {
            Some(x) => x.clone(),
            None => return Ok(Value::Undef),
        };
        match name {
            "nodeType" => {
                return Ok(Value::Num(match node.kind {
                    KIND_ELEMENT => 1.0,
                    KIND_TEXT => 3.0,
                    KIND_COMMENT => 8.0,
                    KIND_DOCUMENT => 9.0,
                    KIND_DOCTYPE => 10.0,
                    dom::KIND_FRAGMENT => 11.0,
                    _ => 0.0,
                }))
            }
            "nodeName" | "tagName" => {
                if node.kind == KIND_TEXT {
                    return Ok(Value::str("#text"));
                }
                if node.kind == KIND_COMMENT {
                    return Ok(Value::str("#comment"));
                }
                if node.kind == dom::KIND_FRAGMENT {
                    return Ok(Value::str("#document-fragment"));
                }
                return Ok(Value::string(tag_upper(&node)));
            }
            "id" => return Ok(Value::string(node.attr("id").unwrap_or("").to_string())),
            "className" => return Ok(Value::string(node.attr("class").unwrap_or("").to_string())),
            "textContent" | "innerText" => return Ok(Value::string(self.dom.text_content(n))),
            "innerHTML" => return Ok(Value::string(self.dom.inner_html(n))),
            "outerHTML" => return Ok(Value::string(self.dom.outer_html(n))),
            "value" => {
                let v = self.dom.form_value(n).unwrap_or_default();
                return Ok(Value::string(v));
            }
            "checked" => return Ok(Value::Bool(self.dom.checked(n))),
            "selected" => return Ok(Value::Bool(self.dom.selected(n))),
            "disabled" => return Ok(Value::Bool(node.attr("disabled").is_some())),
            "readOnly" => return Ok(Value::Bool(node.attr("readonly").is_some())),
            "type" => return Ok(Value::string(self.dom.input_type(n))),
            "name" | "href" | "src" | "alt" | "placeholder" | "title" | "rel" | "action"
            | "method" | "target" | "htmlFor" => {
                let key = match name {
                    "htmlFor" => "for",
                    _ => name,
                };
                return Ok(Value::string(node.attr(key).unwrap_or("").to_string()));
            }
            "children" => {
                let kids = self.dom.child_elements(n);
                let mut vals = Vec::new();
                for k in kids {
                    vals.push(Value::Obj(self.rt.node_obj(k)));
                }
                return Ok(self.make_array(vals));
            }
            "childNodes" => {
                let kids = self.dom.child_nodes(n);
                let mut vals = Vec::new();
                for k in kids {
                    vals.push(Value::Obj(self.rt.node_obj(k)));
                }
                return Ok(self.make_array(vals));
            }
            "parentNode" => {
                let p = node.parent;
                if p == NONE_ID {
                    return Ok(Value::Null);
                }
                return Ok(Value::Obj(self.rt.node_obj(p)));
            }
            "parentElement" => {
                let p = self.dom.parent_element(n);
                if p == NONE_ID {
                    return Ok(Value::Null);
                }
                return Ok(Value::Obj(self.rt.node_obj(p)));
            }
            "firstChild" => {
                let c = node.first;
                return Ok(if c == NONE_ID {
                    Value::Null
                } else {
                    Value::Obj(self.rt.node_obj(c))
                });
            }
            "lastChild" => {
                let c = node.last;
                return Ok(if c == NONE_ID {
                    Value::Null
                } else {
                    Value::Obj(self.rt.node_obj(c))
                });
            }
            "nextSibling" => {
                let c = node.next;
                return Ok(if c == NONE_ID {
                    Value::Null
                } else {
                    Value::Obj(self.rt.node_obj(c))
                });
            }
            "previousSibling" => {
                let c = node.prev;
                return Ok(if c == NONE_ID {
                    Value::Null
                } else {
                    Value::Obj(self.rt.node_obj(c))
                });
            }
            "firstElementChild" => {
                let c = self.dom.first_element_child(n);
                return Ok(if c == NONE_ID {
                    Value::Null
                } else {
                    Value::Obj(self.rt.node_obj(c))
                });
            }
            "nextElementSibling" => {
                let c = self.dom.next_element_sibling(n);
                return Ok(if c == NONE_ID {
                    Value::Null
                } else {
                    Value::Obj(self.rt.node_obj(c))
                });
            }
            "previousElementSibling" => {
                let c = self.dom.prev_element_sibling(n);
                return Ok(if c == NONE_ID {
                    Value::Null
                } else {
                    Value::Obj(self.rt.node_obj(c))
                });
            }
            "classList" => {
                let id = self.rt.alloc_obj(ObjKind::Host(HostKind::ClassList(n)), self.rt.object_proto);
                return Ok(Value::Obj(id));
            }
            "style" => {
                let id = self.rt.alloc_obj(ObjKind::Host(HostKind::Style(n)), self.rt.object_proto);
                return Ok(Value::Obj(id));
            }
            "selectedIndex" => {
                let kids = self.dom.child_elements(n);
                for (i, k) in kids.iter().enumerate() {
                    if self.dom.selected(*k) {
                        return Ok(Value::Num(i as f64));
                    }
                }
                return Ok(Value::Num(-1.0));
            }
            "options" => {
                let kids = self.dom.child_elements(n);
                let mut vals = Vec::new();
                for k in kids {
                    if self.dom.node(k).map(|x| x.tag == crate::html::T_OPTION).unwrap_or(false) {
                        vals.push(Value::Obj(self.rt.node_obj(k)));
                    }
                }
                return Ok(self.make_array(vals));
            }
            _ => {}
        }
        let nid = match name {
            "appendChild" => NativeId::NodeAppendChild,
            "insertBefore" => NativeId::NodeInsertBefore,
            "removeChild" => NativeId::NodeRemoveChild,
            "replaceChild" => NativeId::NodeReplaceChild,
            "cloneNode" => NativeId::NodeCloneNode,
            "setAttribute" => NativeId::NodeSetAttribute,
            "getAttribute" => NativeId::NodeGetAttribute,
            "hasAttribute" => NativeId::NodeHasAttribute,
            "removeAttribute" => NativeId::NodeRemoveAttribute,
            "querySelector" => NativeId::NodeQuerySelector,
            "querySelectorAll" => NativeId::NodeQuerySelectorAll,
            "getElementsByTagName" => NativeId::NodeGetElementsByTagName,
            "getElementsByClassName" => NativeId::NodeGetElementsByClassName,
            "addEventListener" => NativeId::NodeAddEventListener,
            "removeEventListener" => NativeId::NodeRemoveEventListener,
            "dispatchEvent" => NativeId::NodeDispatchEvent,
            "click" => NativeId::NodeClick,
            "focus" => NativeId::NodeFocus,
            "blur" => NativeId::NodeBlur,
            _ => return Ok(Value::Undef),
        };
        Ok(self.rt.native_value(nid))
    }

    fn set_node_prop(&mut self, n: u32, name: &str, val: &Value) -> bool {
        let s = self.to_string(val);
        match name {
            "textContent" | "innerText" => {
                self.dom.set_text_content(n, &s);
                self.mark_dirty();
            }
            "innerHTML" => {
                self.dom.set_inner_html(n, &s);
                self.mark_dirty();
            }
            "id" | "className" | "name" | "href" | "src" | "alt" | "placeholder" | "title"
            | "rel" | "action" | "method" | "target" | "type" => {
                let key = if name == "className" { "class" } else { name };
                if s.is_empty() {
                    self.dom.remove_attr(n, key);
                } else {
                    self.dom.set_attr(n, key, &s);
                }
                self.mark_dirty();
            }
            "value" => {
                self.dom.set_form_value(n, &s);
                self.mark_dirty();
            }
            "checked" => {
                self.dom.set_checked(n, self.truthy(val));
                self.mark_dirty();
            }
            "selected" => {
                self.dom.set_selected(n, self.truthy(val));
                self.mark_dirty();
            }
            "disabled" => {
                if self.truthy(val) {
                    self.dom.set_attr(n, "disabled", "");
                } else {
                    self.dom.remove_attr(n, "disabled");
                }
                self.mark_dirty();
            }
            "style" => {
                if s.is_empty() {
                    self.dom.remove_attr(n, "style");
                } else {
                    self.dom.set_attr(n, "style", &s);
                }
                self.mark_dirty();
            }
            "onclick" | "oninput" | "onsubmit" | "onkeydown" | "onkeyup" | "onchange"
            | "onmouseover" | "onmouseout" => {
                let oid = self.rt.node_obj(n);
                self.rt.prop_set(oid, name, val.clone());
            }
            _ => return false,
        }
        true
    }

    fn classlist_prop(&mut self, n: u32, name: &str) -> Result<Value, Value> {
        match name {
            "length" => Ok(Value::Num(self.dom.class_list(n).len() as f64)),
            "value" => Ok(Value::string(self.dom.attr(n, "class").unwrap_or("").to_string())),
            "add" => Ok(self.rt.native_value(NativeId::ClassAdd)),
            "remove" => Ok(self.rt.native_value(NativeId::ClassRemove)),
            "toggle" => Ok(self.rt.native_value(NativeId::ClassToggle)),
            "contains" => Ok(self.rt.native_value(NativeId::ClassContains)),
            "item" => Ok(self.rt.native_value(NativeId::ClassItem)),
            _ => Ok(Value::Undef),
        }
    }

    fn style_prop(&mut self, n: u32, name: &str) -> Result<Value, Value> {
        match name {
            "setProperty" => return Ok(self.rt.native_value(NativeId::StyleSetProperty)),
            "getPropertyValue" => return Ok(self.rt.native_value(NativeId::StyleGetProperty)),
            "removeProperty" => return Ok(self.rt.native_value(NativeId::StyleRemoveProperty)),
            "cssText" => return Ok(Value::string(self.dom.attr(n, "style").unwrap_or("").to_string())),
            "length" => return Ok(Value::Num(0.0)),
            _ => {}
        }
        let css = camel_to_kebab(name);
        Ok(Value::string(self.dom.style_prop(n, &css)))
    }

    fn computed_prop(&mut self, n: u32, name: &str) -> Result<Value, Value> {
        if name == "getPropertyValue" {
            return Ok(self.rt.native_value(NativeId::ComputedGet));
        }
        let css = camel_to_kebab(name);
        Ok(Value::string(self.computed_value(n, &css)))
    }

    fn computed_value(&self, n: u32, name: &str) -> String {
        let st = match self.dom.node(n) {
            Some(node) => node.style,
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
                crate::style::DISPLAY_NONE => "none",
                crate::style::DISPLAY_INLINE => "inline",
                crate::style::DISPLAY_INLINE_BLOCK => "inline-block",
                crate::style::DISPLAY_FLEX => "flex",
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
            "margin-top" => format!("{}px", st.mt),
            "margin-bottom" => format!("{}px", st.mb),
            "margin-left" => format!("{}px", st.ml),
            "margin-right" => format!("{}px", st.mr),
            "padding-top" => format!("{}px", st.pt),
            "padding-bottom" => format!("{}px", st.pb),
            "padding-left" => format!("{}px", st.pl),
            "padding-right" => format!("{}px", st.pr),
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
            "border-width" => format!("{}px", st.border),
            "border-radius" => format!("{}px", st.radius),
            "flex-direction" => String::from(if st.flex_dir == crate::style::FLEX_COLUMN {
                "column"
            } else {
                "row"
            }),
            "gap" => format!("{}px", st.gap),
            "opacity" => {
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
                let v = st.letter_spacing as i32;
                if v == 0 || v == 1 {
                    String::from("normal")
                } else if v % 16 == 0 {
                    format!("{}px", v / 16)
                } else {
                    format!("{}.{:02}px", v / 16, (v % 16).abs() * 100 / 16)
                }
            }
            "box-sizing" => String::from(if st.border_box == 1 {
                "border-box"
            } else {
                "content-box"
            }),
            _ => String::new(),
        }
    }

    fn event_prop(&mut self, id: u32, name: &str) -> Result<Value, Value> {
        let (ty, key, target, current, prevented) = match self.rt.objs.get(id as usize).map(|o| &o.kind) {
            Some(ObjKind::Host(HostKind::Event(e))) => (
                e.ty.clone(),
                e.key.clone(),
                e.target,
                e.current,
                e.prevented,
            ),
            _ => return Ok(Value::Undef),
        };
        match name {
            "type" => Ok(Value::string(ty)),
            "key" => Ok(Value::string(key)),
            "target" => {
                if target == NONE_ID {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Obj(self.rt.node_obj(target)))
                }
            }
            "currentTarget" => {
                if current == NONE_ID {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Obj(self.rt.node_obj(current)))
                }
            }
            "defaultPrevented" => Ok(Value::Bool(prevented)),
            "preventDefault" => Ok(self.rt.native_value(NativeId::EventPreventDefault)),
            "stopPropagation" | "stopImmediatePropagation" => {
                Ok(self.rt.native_value(NativeId::EventStopPropagation))
            }
            _ => Ok(Value::Undef),
        }
    }

    fn set_document_title(&mut self, s: &str) {
        let head = self.dom.head_id();
        let mut title = NONE_ID;
        let mut c = self.dom.node(head).map(|n| n.first).unwrap_or(NONE_ID);
        let mut guard = 0usize;
        while c != NONE_ID && guard < 9000 {
            if self.dom.node(c).map(|n| n.tag == crate::html::T_TITLE).unwrap_or(false) {
                title = c;
                break;
            }
            c = self.dom.node(c).map(|n| n.next).unwrap_or(NONE_ID);
            guard += 1;
        }
        if title == NONE_ID {
            if let Some(t) = self.dom.create_element(Some(crate::html::T_TITLE), b"title") {
                let _ = self.dom.append_child(head, t);
                title = t;
            }
        }
        if title != NONE_ID {
            self.dom.set_text_content(title, s);
        }
    }

    fn event_set_prevented(&mut self, id: u32, v: bool) {
        if let Some(ObjKind::Host(HostKind::Event(e))) = self
            .rt
            .objs
            .get_mut(id as usize)
            .map(|o| &mut o.kind)
        {
            e.prevented = v;
        }
    }

    fn event_set_stopped(&mut self, id: u32) {
        if let Some(ObjKind::Host(HostKind::Event(e))) = self
            .rt
            .objs
            .get_mut(id as usize)
            .map(|o| &mut o.kind)
        {
            e.stopped = true;
        }
    }
}

fn parse_index(s: &str) -> Option<usize> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0usize;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as usize)?;
    }
    Some(v)
}

fn camel_to_kebab(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_uppercase() {
            out.push('-');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

impl<'a> Interp<'a> {
    fn call_value(&mut self, f: Value, this: Value, args: Vec<Value>) -> Result<Value, Value> {
        let id = match f {
            Value::Obj(id) => id,
            _ => return Err(self.error("TypeError", "value is not a callable function")),
        };
        let kind = match self.rt.objs.get(id as usize) {
            Some(o) => match &o.kind {
                ObjKind::Function(def, env) => Some((def.clone(), *env)),
                ObjKind::Native(nid) => {
                    let nid = *nid;
                    return self.call_native(nid, this, &args);
                }
                ObjKind::Bound(target, bthis, bargs) => {
                    let target = target.clone();
                    let bthis = bthis.clone();
                    let mut all = bargs.clone();
                    all.extend(args);
                    return self.call_value(target, bthis, all);
                }
                _ => None,
            },
            None => None,
        };
        let (def, closure) = match kind {
            Some(x) => x,
            None => return Err(self.error("TypeError", "object is not callable")),
        };
        if self.rt.call_depth >= MAX_CALL_DEPTH {
            return Err(self.error("RangeError", "call stack limit"));
        }
        self.rt.call_depth += 1;
        let env = self.env_new(Some(closure), true, this);
        for (i, p) in def.params.iter().enumerate() {
            let v = args.get(i).cloned().unwrap_or(Value::Undef);
            self.declare_var(env, p, v, true, false);
        }
        let args_arr = self.make_array(args);
        self.declare_var(env, "arguments", args_arr, true, false);
        self.hoist(&def.body, env);
        let res = self.exec_stmts(&def.body, env);
        self.rt.call_depth = self.rt.call_depth.saturating_sub(1);
        match res? {
            Flow::Return(v) => Ok(v),
            _ => Ok(Value::Undef),
        }
    }

    fn construct(&mut self, f: Value, args: Vec<Value>) -> Result<Value, Value> {
        let fid = match f {
            Value::Obj(id) => id,
            _ => return Err(self.error("TypeError", "not a constructor")),
        };
        let is_native_ctor = matches!(
            self.rt.objs.get(fid as usize).map(|o| &o.kind),
            Some(ObjKind::Native(
                NativeId::CtorArray
                    | NativeId::CtorObject
                    | NativeId::CtorError
                    | NativeId::CtorEvent
                    | NativeId::CtorFunction
            ))
        );
        if is_native_ctor {
            let proto = self
                .rt
                .prop_get(fid, "prototype")
                .and_then(|v| match v {
                    Value::Obj(p) => Some(p),
                    _ => None,
                })
                .unwrap_or(self.rt.object_proto);
            let obj = self.rt.alloc_obj(ObjKind::Plain, proto);
            let r = self.call_value(Value::Obj(fid), Value::Obj(obj), args)?;
            if let Value::Obj(_) = r {
                return Ok(r);
            }
            return Ok(Value::Obj(obj));
        }
        match self.rt.objs.get(fid as usize).map(|o| &o.kind) {
            Some(ObjKind::Function(_, _)) => {
                let proto = match self.rt.prop_get(fid, "prototype") {
                    Some(Value::Obj(p)) => p,
                    _ => {
                        let p = self.rt.alloc_obj(ObjKind::Plain, self.rt.object_proto);
                        self.rt.prop_set(fid, "prototype", Value::Obj(p));
                        p
                    }
                };
                let obj = self.rt.alloc_obj(ObjKind::Plain, proto);
                let r = self.call_value(Value::Obj(fid), Value::Obj(obj), args)?;
                if let Value::Obj(_) = r {
                    Ok(r)
                } else {
                    Ok(Value::Obj(obj))
                }
            }
            _ => Err(self.error("TypeError", "not a constructor")),
        }
    }

    fn this_node(&mut self, this: &Value) -> Result<u32, Value> {
        match this {
            Value::Obj(id) => match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                Some(ObjKind::Host(HostKind::Node(n))) => Ok(*n),
                _ => Err(self.error("TypeError", "method called on a non-element")),
            },
            _ => Err(self.error("TypeError", "method called on a non-element")),
        }
    }

    fn arg_str(&mut self, args: &[Value], i: usize) -> String {
        args.get(i).map(|v| self.to_string(v)).unwrap_or_default()
    }

    fn arg_num(&mut self, args: &[Value], i: usize) -> f64 {
        args.get(i).map(to_number).unwrap_or(f64::NAN)
    }

    fn arg_node(&mut self, args: &[Value], i: usize) -> Result<u32, Value> {
        match args.get(i) {
            Some(Value::Obj(id)) => match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                Some(ObjKind::Host(HostKind::Node(n))) => Ok(*n),
                _ => Err(self.error("TypeError", "argument is not a DOM node")),
            },
            _ => Err(self.error("TypeError", "argument is not a DOM node")),
        }
    }

    fn this_array(&mut self, this: &Value) -> Result<u32, Value> {
        match this {
            Value::Obj(id) => match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                Some(ObjKind::Array(_)) => Ok(*id),
                _ => Err(self.error("TypeError", "array method on non-array")),
            },
            _ => Err(self.error("TypeError", "array method on non-array")),
        }
    }

    fn call_native(&mut self, nid: NativeId, this: Value, args: &[Value]) -> Result<Value, Value> {
        match nid {
            NativeId::CtorArray => {
                if args.len() == 1 {
                    if let Value::Num(n) = args[0] {
                        let len = n.max(0.0) as usize;
                        if len > MAX_ARRAY {
                            return Err(self.error("RangeError", "array too large"));
                        }
                        return Ok(self.make_array(vec![Value::Undef; len]));
                    }
                }
                Ok(self.make_array(args.to_vec()))
            }
            NativeId::CtorObject => {
                if let Some(Value::Obj(id)) = args.first() {
                    Ok(Value::Obj(*id))
                } else {
                    let id = self.rt.alloc_obj(ObjKind::Plain, self.rt.object_proto);
                    Ok(Value::Obj(id))
                }
            }
            NativeId::CtorError => {
                let msg = self.arg_str(args, 0);
                Ok(self.error_obj("Error", &msg))
            }
            NativeId::CtorEvent => {
                let ty = self.arg_str(args, 0);
                let id = self.rt.alloc_obj(
                    ObjKind::Host(HostKind::Event(EventState {
                        target: NONE_ID,
                        current: NONE_ID,
                        ty,
                        key: String::new(),
                        prevented: false,
                        stopped: false,
                    })),
                    self.rt.object_proto,
                );
                Ok(Value::Obj(id))
            }
            NativeId::CtorFunction => Err(self.error("TypeError", "Function() is not supported (no eval)")),
            NativeId::ParseInt => {
                let s = self.arg_str(args, 0);
                let t = s.trim();
                let mut end = 0usize;
                let b = t.as_bytes();
                if !b.is_empty() && (b[0] == b'-' || b[0] == b'+') {
                    end = 1;
                }
                while end < b.len() && b[end].is_ascii_digit() {
                    end += 1;
                }
                let v = if end == 0 || (end == 1 && !b[0].is_ascii_digit()) {
                    f64::NAN
                } else {
                    t[..end].parse::<f64>().unwrap_or(f64::NAN)
                };
                Ok(Value::Num(v))
            }
            NativeId::ParseFloat => {
                let s = self.arg_str(args, 0);
                Ok(Value::Num(parse_num_str(&s)))
            }
            NativeId::IsNaN => Ok(Value::Bool(self.arg_num(args, 0).is_nan())),
            NativeId::IsFinite => Ok(Value::Bool(self.arg_num(args, 0).is_finite())),
            NativeId::SetTimeout | NativeId::SetInterval => {
                let func = args.first().cloned().unwrap_or(Value::Undef);
                let delay = args.get(1).map(to_number).unwrap_or(0.0).max(0.0).min(600_000.0) as u64;
                let mut targs = Vec::new();
                for a in args.iter().skip(2) {
                    targs.push(a.clone());
                }
                let id = self.rt.timer_next;
                self.rt.timer_next = self.rt.timer_next.saturating_add(1).max(1);
                if self.rt.timers.len() < MAX_TIMERS {
                    self.rt.timers.push(Timer {
                        id,
                        due: crate::uptime() + delay,
                        interval: if nid == NativeId::SetInterval { Some(delay.max(10)) } else { None },
                        func,
                        args: targs,
                        alive: true,
                    });
                }
                Ok(Value::Num(id as f64))
            }
            NativeId::ClearTimeout | NativeId::ClearInterval => {
                let id = self.arg_num(args, 0) as u32;
                for t in &mut self.rt.timers {
                    if t.id == id {
                        t.alive = false;
                    }
                }
                Ok(Value::Undef)
            }
            NativeId::GetComputedStyle => {
                let n = self.arg_node(args, 0)?;
                let id = self
                    .rt
                    .alloc_obj(ObjKind::Host(HostKind::ComputedStyle(n)), self.rt.object_proto);
                Ok(Value::Obj(id))
            }
            NativeId::ComputedGet => {
                let n = match &this {
                    Value::Obj(id) => match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                        Some(ObjKind::Host(HostKind::ComputedStyle(n))) => *n,
                        _ => return Err(self.error("TypeError", "invalid computed style receiver")),
                    },
                    _ => return Err(self.error("TypeError", "invalid computed style receiver")),
                };
                let name = self.arg_str(args, 0);
                Ok(Value::string(self.computed_value(n, &name)))
            }
            NativeId::DocGetElementById => {
                let id = self.arg_str(args, 0);
                match self.dom.get_element_by_id(&id) {
                    Some(n) => Ok(Value::Obj(self.rt.node_obj(n))),
                    None => Ok(Value::Null),
                }
            }
            NativeId::DocCreateElement => {
                let name = self.arg_str(args, 0);
                match self.dom.create_element(None, name.as_bytes()) {
                    Some(n) => {
                        self.mark_dirty();
                        Ok(Value::Obj(self.rt.node_obj(n)))
                    }
                    None => Err(self.error("RangeError", "DOM node limit")),
                }
            }
            NativeId::DocCreateTextNode => {
                let s = self.arg_str(args, 0);
                match self.dom.create_text(&s) {
                    Some(n) => {
                        self.mark_dirty();
                        Ok(Value::Obj(self.rt.node_obj(n)))
                    }
                    None => Err(self.error("RangeError", "DOM node limit")),
                }
            }
            NativeId::DocCreateComment => {
                let s = self.arg_str(args, 0);
                match self.dom.create_comment(&s) {
                    Some(n) => {
                        self.mark_dirty();
                        Ok(Value::Obj(self.rt.node_obj(n)))
                    }
                    None => Err(self.error("RangeError", "DOM node limit")),
                }
            }
            NativeId::DocCreateFragment => match self.dom.create_fragment() {
                Some(n) => {
                    self.mark_dirty();
                    Ok(Value::Obj(self.rt.node_obj(n)))
                }
                None => Err(self.error("RangeError", "DOM node limit")),
            },
            NativeId::DocQuerySelector | NativeId::DocQuerySelectorAll => {
                let sel = self.arg_str(args, 0);
                let root = self.dom.document_id();
                if nid == NativeId::DocQuerySelector {
                    match self.dom.query_selector(root, &sel) {
                        Some(n) => Ok(Value::Obj(self.rt.node_obj(n))),
                        None => Ok(Value::Null),
                    }
                } else {
                    let ns = self.dom.query_selector_all(root, &sel);
                    let mut vals = Vec::new();
                    for n in ns {
                        vals.push(Value::Obj(self.rt.node_obj(n)));
                    }
                    Ok(self.make_array(vals))
                }
            }
            NativeId::DocGetElementsByTagName | NativeId::DocGetElementsByClassName => {
                let name = self.arg_str(args, 0);
                let root = self.dom.document_id();
                let ns = if nid == NativeId::DocGetElementsByTagName {
                    self.dom.get_elements_by_tag_name(root, &name)
                } else {
                    self.dom.get_elements_by_class_name(root, &name)
                };
                let mut vals = Vec::new();
                for n in ns {
                    vals.push(Value::Obj(self.rt.node_obj(n)));
                }
                Ok(self.make_array(vals))
            }
            NativeId::DocWrite => {
                let mut s = String::new();
                for a in args {
                    s.push_str(&self.to_string(a));
                }
                let body = self.dom.body_id();
                crate::html::parse_fragment(s.as_bytes(), self.dom, body);
                self.rt.writes += 1;
                self.mark_dirty();
                Ok(Value::Undef)
            }
            NativeId::DocAddEventListener => {
                self.add_listener(self.dom.document_id(), args, false);
                Ok(Value::Undef)
            }
            NativeId::NodeAppendChild => {
                let parent = self.this_node(&this)?;
                let child = self.arg_node(args, 0)?;
                if self.dom.append_child(parent, child) {
                    self.mark_dirty();
                }
                Ok(Value::Obj(self.rt.node_obj(child)))
            }
            NativeId::NodeInsertBefore => {
                let parent = self.this_node(&this)?;
                let child = self.arg_node(args, 0)?;
                let reference = if args.len() > 1 && !matches!(args.get(1), Some(Value::Null)) {
                    self.arg_node(args, 1)?
                } else {
                    NONE_ID
                };
                if self.dom.insert_before(parent, child, reference) {
                    self.mark_dirty();
                }
                Ok(Value::Obj(self.rt.node_obj(child)))
            }
            NativeId::NodeRemoveChild => {
                let parent = self.this_node(&this)?;
                let child = self.arg_node(args, 0)?;
                self.dom.remove_child(parent, child);
                self.mark_dirty();
                Ok(Value::Obj(self.rt.node_obj(child)))
            }
            NativeId::NodeReplaceChild => {
                let parent = self.this_node(&this)?;
                let newc = self.arg_node(args, 0)?;
                let old = self.arg_node(args, 1)?;
                self.dom.replace_child(parent, newc, old);
                self.mark_dirty();
                Ok(Value::Obj(self.rt.node_obj(old)))
            }
            NativeId::NodeCloneNode => {
                let n = self.this_node(&this)?;
                let deep = args.first().map(|v| self.truthy(v)).unwrap_or(false);
                match self.dom.clone_node(n, deep) {
                    id if id != NONE_ID => {
                        self.mark_dirty();
                        Ok(Value::Obj(self.rt.node_obj(id)))
                    }
                    _ => Err(self.error("RangeError", "DOM node limit")),
                }
            }
            NativeId::NodeSetAttribute => {
                let n = self.this_node(&this)?;
                let k = self.arg_str(args, 0);
                let v = self.arg_str(args, 1);
                self.dom.set_attr(n, &k, &v);
                self.mark_dirty();
                Ok(Value::Undef)
            }
            NativeId::NodeGetAttribute => {
                let n = self.this_node(&this)?;
                let k = self.arg_str(args, 0);
                Ok(self
                    .dom
                    .attr(n, &k)
                    .map(|s| Value::string(s.to_string()))
                    .unwrap_or(Value::Null))
            }
            NativeId::NodeHasAttribute => {
                let n = self.this_node(&this)?;
                let k = self.arg_str(args, 0);
                Ok(Value::Bool(self.dom.has_attr(n, &k)))
            }
            NativeId::NodeRemoveAttribute => {
                let n = self.this_node(&this)?;
                let k = self.arg_str(args, 0);
                self.dom.remove_attr(n, &k);
                self.mark_dirty();
                Ok(Value::Undef)
            }
            NativeId::NodeQuerySelector | NativeId::NodeQuerySelectorAll => {
                let n = self.this_node(&this)?;
                let sel = self.arg_str(args, 0);
                if nid == NativeId::NodeQuerySelector {
                    match self.dom.query_selector(n, &sel) {
                        Some(x) => Ok(Value::Obj(self.rt.node_obj(x))),
                        None => Ok(Value::Null),
                    }
                } else {
                    let ns = self.dom.query_selector_all(n, &sel);
                    let mut vals = Vec::new();
                    for x in ns {
                        vals.push(Value::Obj(self.rt.node_obj(x)));
                    }
                    Ok(self.make_array(vals))
                }
            }
            NativeId::NodeGetElementsByTagName | NativeId::NodeGetElementsByClassName => {
                let n = self.this_node(&this)?;
                let name = self.arg_str(args, 0);
                let ns = if nid == NativeId::NodeGetElementsByTagName {
                    self.dom.get_elements_by_tag_name(n, &name)
                } else {
                    self.dom.get_elements_by_class_name(n, &name)
                };
                let mut vals = Vec::new();
                for x in ns {
                    vals.push(Value::Obj(self.rt.node_obj(x)));
                }
                Ok(self.make_array(vals))
            }
            NativeId::NodeAddEventListener => {
                let n = self.this_node(&this)?;
                self.add_listener(n, args, false);
                Ok(Value::Undef)
            }
            NativeId::NodeRemoveEventListener => {
                let n = self.this_node(&this)?;
                let ty = self.arg_str(args, 0);
                let handler = args.get(1).cloned().unwrap_or(Value::Undef);
                self.rt
                    .listeners
                    .retain(|l| !(l.node == n && l.ty == ty && strict_eq(&l.handler, &handler)));
                Ok(Value::Undef)
            }
            NativeId::NodeDispatchEvent => {
                let n = self.this_node(&this)?;
                let ev = args.first().cloned().unwrap_or(Value::Undef);
                let prevented = self.dispatch_event_obj(ev, n);
                Ok(Value::Bool(prevented))
            }
            NativeId::NodeClick => {
                let n = self.this_node(&this)?;
                let ev = self.make_event("click", "", n);
                let prevented = self.dispatch_event_obj(ev, n);
                Ok(Value::Bool(prevented))
            }
            NativeId::NodeFocus => {
                let n = self.this_node(&this)?;
                self.rt.focus_node = n;
                Ok(Value::Undef)
            }
            NativeId::NodeBlur => {
                self.rt.focus_node = NONE_ID;
                Ok(Value::Undef)
            }
            NativeId::ClassAdd | NativeId::ClassRemove | NativeId::ClassToggle | NativeId::ClassContains => {
                let n = match &this {
                    Value::Obj(id) => match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                        Some(ObjKind::Host(HostKind::ClassList(n))) => *n,
                        _ => return Err(self.error("TypeError", "invalid classList receiver")),
                    },
                    _ => return Err(self.error("TypeError", "invalid classList receiver")),
                };
                let mut changed = false;
                if nid == NativeId::ClassContains {
                    let c = self.arg_str(args, 0);
                    return Ok(Value::Bool(self.dom.has_class(n, &c)));
                }
                if nid == NativeId::ClassToggle {
                    let c = self.arg_str(args, 0);
                    let force = args.get(1).map(|v| self.truthy(v));
                    let on = self.dom.toggle_class(n, &c, force);
                    self.mark_dirty();
                    return Ok(Value::Bool(on));
                }
                for a in args {
                    let c = self.to_string(a);
                    if nid == NativeId::ClassAdd {
                        changed |= self.dom.add_class(n, &c);
                    } else {
                        changed |= self.dom.remove_class(n, &c);
                    }
                }
                if changed {
                    self.mark_dirty();
                }
                Ok(Value::Undef)
            }
            NativeId::ClassItem => {
                let n = match &this {
                    Value::Obj(id) => match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                        Some(ObjKind::Host(HostKind::ClassList(n))) => *n,
                        _ => return Err(self.error("TypeError", "invalid classList receiver")),
                    },
                    _ => return Err(self.error("TypeError", "invalid classList receiver")),
                };
                let idx = self.arg_num(args, 0).max(0.0) as usize;
                let list = self.dom.class_list(n);
                Ok(list.get(idx).map(|s| Value::str(s)).unwrap_or(Value::Null))
            }
            NativeId::StyleSetProperty => {
                let n = match &this {
                    Value::Obj(id) => match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                        Some(ObjKind::Host(HostKind::Style(n))) => *n,
                        _ => return Err(self.error("TypeError", "invalid style receiver")),
                    },
                    _ => return Err(self.error("TypeError", "invalid style receiver")),
                };
                let k = self.arg_str(args, 0);
                let v = self.arg_str(args, 1);
                self.dom.set_style_prop(n, &k, &v);
                self.mark_dirty();
                Ok(Value::Undef)
            }
            NativeId::StyleGetProperty => {
                let n = match &this {
                    Value::Obj(id) => match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                        Some(ObjKind::Host(HostKind::Style(n))) => *n,
                        _ => return Err(self.error("TypeError", "invalid style receiver")),
                    },
                    _ => return Err(self.error("TypeError", "invalid style receiver")),
                };
                let k = self.arg_str(args, 0);
                Ok(Value::string(self.dom.style_prop(n, &k)))
            }
            NativeId::StyleRemoveProperty => {
                let n = match &this {
                    Value::Obj(id) => match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                        Some(ObjKind::Host(HostKind::Style(n))) => *n,
                        _ => return Err(self.error("TypeError", "invalid style receiver")),
                    },
                    _ => return Err(self.error("TypeError", "invalid style receiver")),
                };
                let k = self.arg_str(args, 0);
                self.dom.remove_style_prop(n, &k);
                self.mark_dirty();
                Ok(Value::Undef)
            }
            NativeId::EventPreventDefault => {
                if let Value::Obj(id) = this {
                    self.event_set_prevented(id, true);
                }
                Ok(Value::Undef)
            }
            NativeId::EventStopPropagation => {
                if let Value::Obj(id) = this {
                    self.event_set_stopped(id);
                }
                Ok(Value::Undef)
            }
            NativeId::ConsoleLog | NativeId::ConsoleError | NativeId::ConsoleWarn => {
                let mut s = String::new();
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        s.push(' ');
                    }
                    s.push_str(&self.to_string(a));
                    if s.len() > 360 {
                        break;
                    }
                }
                let mut line = String::from("[jslog] ");
                line.push_str(&s);
                line.push('\n');
                crate::write_all(1, line.as_bytes());
                Ok(Value::Undef)
            }
            NativeId::ArrPush
            | NativeId::ArrPop
            | NativeId::ArrShift
            | NativeId::ArrUnshift
            | NativeId::ArrJoin
            | NativeId::ArrSlice
            | NativeId::ArrIndexOf
            | NativeId::ArrMap
            | NativeId::ArrForEach
            | NativeId::ArrFilter
            | NativeId::ArrReduce
            | NativeId::ArrConcat
            | NativeId::ArrReverse
            | NativeId::ArrSort => self.array_method(nid, &this, args),
            NativeId::ArrIsArray => Ok(Value::Bool(match args.first() {
                Some(Value::Obj(id)) => matches!(
                    self.rt.objs.get(*id as usize).map(|o| &o.kind),
                    Some(ObjKind::Array(_))
                ),
                _ => false,
            })),
            NativeId::StrCharAt
            | NativeId::StrCharCodeAt
            | NativeId::StrIndexOf
            | NativeId::StrLastIndexOf
            | NativeId::StrSlice
            | NativeId::StrSubstring
            | NativeId::StrSubstr
            | NativeId::StrToUpper
            | NativeId::StrToLower
            | NativeId::StrTrim
            | NativeId::StrSplit
            | NativeId::StrReplace
            | NativeId::StrIncludes
            | NativeId::StrStartsWith
            | NativeId::StrEndsWith
            | NativeId::StrRepeat
            | NativeId::StrConcat
            | NativeId::StrToString
            | NativeId::StrValueOf => self.string_method(nid, &this, args),
            NativeId::NumToFixed => {
                let n = to_number(&this);
                let d = self.arg_num(args, 0).max(0.0).min(10.0) as usize;
                Ok(Value::string(format!("{:.*}", d, n)))
            }
            NativeId::NumToString => Ok(Value::string(format_num(to_number(&this)))),
            NativeId::FuncCall => {
                let f = this.clone();
                let this_arg = args.first().cloned().unwrap_or(Value::Undef);
                let rest: Vec<Value> = args.iter().skip(1).cloned().collect();
                self.call_value(f, this_arg, rest)
            }
            NativeId::FuncApply => {
                let f = this.clone();
                let this_arg = args.first().cloned().unwrap_or(Value::Undef);
                let rest = match args.get(1) {
                    Some(Value::Obj(id)) => match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                        Some(ObjKind::Array(v)) => v.clone(),
                        _ => Vec::new(),
                    },
                    _ => Vec::new(),
                };
                self.call_value(f, this_arg, rest)
            }
            NativeId::FuncBind => {
                let f = this.clone();
                let this_arg = args.first().cloned().unwrap_or(Value::Undef);
                let rest: Vec<Value> = args.iter().skip(1).cloned().collect();
                let id = self
                    .rt
                    .alloc_obj(ObjKind::Bound(f, this_arg, rest), self.rt.function_proto);
                Ok(Value::Obj(id))
            }
            NativeId::ObjHasOwn => {
                let k = self.arg_str(args, 0);
                let has = if let Value::Obj(id) = &this {
                    self.rt.prop_get(*id, &k).is_some()
                } else {
                    false
                };
                Ok(Value::Bool(has))
            }
            NativeId::ObjKeys => {
                let id = match args.first() {
                    Some(Value::Obj(id)) => *id,
                    _ => return Err(self.error("TypeError", "Object.keys needs an object")),
                };
                let mut keys = Vec::new();
                if let Some(o) = self.rt.objs.get(id as usize) {
                    if let ObjKind::Array(v) = &o.kind {
                        for i in 0..v.len() {
                            keys.push(Value::string(format!("{}", i)));
                        }
                    }
                    for (k, _) in &o.props {
                        keys.push(Value::str(k));
                    }
                }
                Ok(self.make_array(keys))
            }
            NativeId::ObjToString => Ok(Value::str("[object Object]")),
            NativeId::MathAbs => Ok(Value::Num(fabs(self.arg_num(args, 0)))),
            NativeId::MathCeil => Ok(Value::Num(fceil(self.arg_num(args, 0)))),
            NativeId::MathFloor => Ok(Value::Num(ffloor(self.arg_num(args, 0)))),
            NativeId::MathRound => Ok(Value::Num(fround(self.arg_num(args, 0)))),
            NativeId::MathMax => {
                let mut m = f64::NEG_INFINITY;
                for a in args {
                    let x = to_number(a);
                    if x > m || m.is_nan() {
                        m = x;
                    }
                }
                Ok(Value::Num(m))
            }
            NativeId::MathMin => {
                let mut m = f64::INFINITY;
                for a in args {
                    let x = to_number(a);
                    if x < m || m.is_nan() {
                        m = x;
                    }
                }
                Ok(Value::Num(m))
            }
            NativeId::MathPow => Ok(Value::Num(fpow(self.arg_num(args, 0), self.arg_num(args, 1)))),
            NativeId::MathSqrt => Ok(Value::Num(fsqrt(self.arg_num(args, 0)))),
            NativeId::MathRandom => {
                let mut b = [0u8; 8];
                let n = crate::random(&mut b);
                if n <= 0 {
                    let t = crate::uptime();
                    return Ok(Value::Num(((t % 100000) as f64) / 100000.0));
                }
                let mut v = 0u64;
                for x in b {
                    v = v.rotate_left(8) ^ x as u64;
                }
                Ok(Value::Num((v % 1_000_003) as f64 / 1_000_003.0))
            }
            NativeId::JsonStringify => {
                let v = args.first().cloned().unwrap_or(Value::Undef);
                let mut s = String::new();
                self.json_value(&v, &mut s, 0);
                Ok(Value::string(s))
            }
        }
    }

    fn array_method(&mut self, nid: NativeId, this: &Value, args: &[Value]) -> Result<Value, Value> {
        let id = self.this_array(this)?;
        let mut items = match self.rt.objs.get(id as usize).map(|o| &o.kind) {
            Some(ObjKind::Array(v)) => v.clone(),
            _ => Vec::new(),
        };
        match nid {
            NativeId::ArrPush => {
                for a in args {
                    if items.len() < MAX_ARRAY {
                        items.push(a.clone());
                    }
                }
                if let Some(ObjKind::Array(v)) = self.rt.objs.get_mut(id as usize).map(|o| &mut o.kind) {
                    *v = items;
                }
                Ok(Value::Num(self.array_len(id) as f64))
            }
            NativeId::ArrPop => {
                let v = items.pop().unwrap_or(Value::Undef);
                self.set_array(id, items);
                Ok(v)
            }
            NativeId::ArrShift => {
                let v = if items.is_empty() { Value::Undef } else { items.remove(0) };
                self.set_array(id, items);
                Ok(v)
            }
            NativeId::ArrUnshift => {
                for a in args.iter().rev() {
                    items.insert(0, a.clone());
                }
                self.set_array(id, items);
                Ok(Value::Num(self.array_len(id) as f64))
            }
            NativeId::ArrJoin => {
                let sep = if args.is_empty() {
                    String::from(",")
                } else {
                    self.to_string(&args[0])
                };
                let mut out = String::new();
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(&sep);
                    }
                    if !matches!(v, Value::Undef | Value::Null) {
                        out.push_str(&self.to_string(v));
                    }
                }
                Ok(Value::string(out))
            }
            NativeId::ArrSlice => {
                let len = items.len() as i32;
                let mut s = self.arg_num(args, 0) as i32;
                if s < 0 {
                    s += len;
                }
                s = s.clamp(0, len);
                let mut e = if args.len() > 1 && !matches!(args[1], Value::Undef) {
                    self.arg_num(args, 1) as i32
                } else {
                    len
                };
                if e < 0 {
                    e += len;
                }
                e = e.clamp(0, len);
                Ok(self.make_array(items[s.min(e) as usize..e.max(s) as usize].to_vec()))
            }
            NativeId::ArrIndexOf => {
                let needle = args.first().cloned().unwrap_or(Value::Undef);
                for (i, v) in items.iter().enumerate() {
                    if strict_eq(v, &needle) {
                        return Ok(Value::Num(i as f64));
                    }
                }
                Ok(Value::Num(-1.0))
            }
            NativeId::ArrMap | NativeId::ArrForEach | NativeId::ArrFilter => {
                let cb = args.first().cloned().unwrap_or(Value::Undef);
                let mut out = Vec::new();
                for (i, v) in items.iter().enumerate() {
                    let r = self.call_value(
                        cb.clone(),
                        Value::Undef,
                        vec![v.clone(), Value::Num(i as f64), Value::Obj(id)],
                    )?;
                    if nid == NativeId::ArrMap {
                        out.push(r);
                    } else if nid == NativeId::ArrFilter && self.truthy(&r) {
                        out.push(v.clone());
                    }
                }
                if nid == NativeId::ArrForEach {
                    Ok(Value::Undef)
                } else {
                    Ok(self.make_array(out))
                }
            }
            NativeId::ArrReduce => {
                let cb = args.first().cloned().unwrap_or(Value::Undef);
                let mut acc = args.get(1).cloned().unwrap_or(Value::Undef);
                let mut start = 0usize;
                if args.len() < 2 {
                    if items.is_empty() {
                        return Err(self.error("TypeError", "reduce of empty array"));
                    }
                    acc = items[0].clone();
                    start = 1;
                }
                for (i, v) in items.iter().enumerate().skip(start) {
                    acc = self.call_value(
                        cb.clone(),
                        Value::Undef,
                        vec![acc, v.clone(), Value::Num(i as f64), Value::Obj(id)],
                    )?;
                }
                Ok(acc)
            }
            NativeId::ArrConcat => {
                let mut out = items.clone();
                for a in args {
                    if let Value::Obj(aid) = a {
                        if let Some(ObjKind::Array(v)) = self.rt.objs.get(*aid as usize).map(|o| &o.kind) {
                            out.extend(v.clone());
                            continue;
                        }
                    }
                    out.push(a.clone());
                }
                Ok(self.make_array(out))
            }
            NativeId::ArrReverse => {
                items.reverse();
                self.set_array(id, items);
                Ok(Value::Obj(id))
            }
            NativeId::ArrSort => {
                if let Some(cb) = args.first() {
                    let cb = cb.clone();
                    // Bounded insertion sort with a user comparator.
                    let n = items.len().min(4096);
                    for i in 1..n {
                        let mut j = i;
                        while j > 0 {
                            let ord = self.call_value(
                                cb.clone(),
                                Value::Undef,
                                vec![items[j - 1].clone(), items[j].clone()],
                            )?;
                            if to_number(&ord) <= 0.0 {
                                break;
                            }
                            items.swap(j - 1, j);
                            j -= 1;
                        }
                    }
                } else {
                    items.sort_by(|a, b| self.to_string(a).cmp(&self.to_string(b)));
                }
                self.set_array(id, items);
                Ok(Value::Obj(id))
            }
            _ => Ok(Value::Undef),
        }
    }

    fn array_len(&self, id: u32) -> usize {
        match self.rt.objs.get(id as usize).map(|o| &o.kind) {
            Some(ObjKind::Array(v)) => v.len(),
            _ => 0,
        }
    }

    fn set_array(&mut self, id: u32, v: Vec<Value>) {
        if let Some(ObjKind::Array(x)) = self.rt.objs.get_mut(id as usize).map(|o| &mut o.kind) {
            *x = v;
        }
    }

    fn string_method(&mut self, nid: NativeId, this: &Value, args: &[Value]) -> Result<Value, Value> {
        let s = self.to_string(this);
        let chars: Vec<char> = s.chars().collect();
        let len = chars.len();
        match nid {
            NativeId::StrCharAt => {
                let i = self.arg_num(args, 0).max(0.0) as usize;
                Ok(Value::string(chars.get(i).map(|c| c.to_string()).unwrap_or_default()))
            }
            NativeId::StrCharCodeAt => {
                let i = self.arg_num(args, 0).max(0.0) as usize;
                Ok(Value::Num(chars.get(i).map(|c| *c as u32 as f64).unwrap_or(f64::NAN)))
            }
            NativeId::StrIndexOf => {
                let needle = self.arg_str(args, 0);
                Ok(Value::Num(s.find(&needle).map(|i| s[..i].chars().count() as f64).unwrap_or(-1.0)))
            }
            NativeId::StrLastIndexOf => {
                let needle = self.arg_str(args, 0);
                Ok(Value::Num(s.rfind(&needle).map(|i| s[..i].chars().count() as f64).unwrap_or(-1.0)))
            }
            NativeId::StrSlice | NativeId::StrSubstring | NativeId::StrSubstr => {
                let mut start = self.arg_num(args, 0) as i32;
                let mut end = if args.len() > 1 && !matches!(args[1], Value::Undef) {
                    self.arg_num(args, 1) as i32
                } else {
                    len as i32
                };
                if nid == NativeId::StrSubstr {
                    end = start.saturating_add(end.max(0));
                }
                if nid == NativeId::StrSlice {
                    if start < 0 {
                        start += len as i32;
                    }
                    if end < 0 {
                        end += len as i32;
                    }
                }
                start = start.clamp(0, len as i32);
                end = end.clamp(0, len as i32);
                let (a, b) = if start <= end { (start, end) } else { (end, start) };
                Ok(Value::string(chars[a as usize..b as usize].iter().collect()))
            }
            NativeId::StrToUpper => Ok(Value::string(s.to_uppercase())),
            NativeId::StrToLower => Ok(Value::string(s.to_lowercase())),
            NativeId::StrTrim => Ok(Value::string(s.trim().to_string())),
            NativeId::StrSplit => {
                if args.is_empty() || matches!(args[0], Value::Undef) {
                    return Ok(self.make_array(vec![Value::string(s)]));
                }
                let sep = self.arg_str(args, 0);
                let mut vals = Vec::new();
                if sep.is_empty() {
                    for c in s.chars() {
                        vals.push(Value::string(c.to_string()));
                    }
                } else {
                    for part in s.split(&sep) {
                        vals.push(Value::str(part));
                    }
                }
                Ok(self.make_array(vals))
            }
            NativeId::StrReplace => {
                let from = self.arg_str(args, 0);
                let to = self.arg_str(args, 1);
                Ok(Value::string(s.replacen(&from, &to, 1)))
            }
            NativeId::StrIncludes => {
                let n = self.arg_str(args, 0);
                Ok(Value::Bool(s.contains(&n)))
            }
            NativeId::StrStartsWith => {
                let n = self.arg_str(args, 0);
                Ok(Value::Bool(s.starts_with(&n)))
            }
            NativeId::StrEndsWith => {
                let n = self.arg_str(args, 0);
                Ok(Value::Bool(s.ends_with(&n)))
            }
            NativeId::StrRepeat => {
                let n = self.arg_num(args, 0).max(0.0).min(10_000.0) as usize;
                let mut out = String::new();
                for _ in 0..n {
                    if out.len() + s.len() > MAX_STRING {
                        break;
                    }
                    out.push_str(&s);
                }
                Ok(Value::string(out))
            }
            NativeId::StrConcat => {
                let mut out = s;
                for a in args {
                    out.push_str(&self.to_string(a));
                }
                Ok(Value::string(out))
            }
            NativeId::StrToString | NativeId::StrValueOf => Ok(Value::string(s)),
            _ => Ok(Value::Undef),
        }
    }

    fn json_value(&mut self, v: &Value, out: &mut String, depth: usize) {
        if depth > 64 || out.len() > MAX_STRING {
            out.push_str("null");
            return;
        }
        match v {
            Value::Undef => out.push_str("null"),
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Num(n) => {
                if n.is_finite() {
                    out.push_str(&format_num(*n))
                } else {
                    out.push_str("null")
                }
            }
            Value::Str(s) => {
                out.push('"');
                for c in s.chars() {
                    match c {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        '\t' => out.push_str("\\t"),
                        _ => out.push(c),
                    }
                }
                out.push('"');
            }
            Value::Obj(id) => {
                let kind = match self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                    Some(ObjKind::Array(v)) => {
                        let vals = v.clone();
                        out.push('[');
                        for (i, x) in vals.iter().enumerate() {
                            if i > 0 {
                                out.push(',');
                            }
                            self.json_value(x, out, depth + 1);
                        }
                        out.push(']');
                        return;
                    }
                    Some(ObjKind::Function(_, _)) | Some(ObjKind::Native(_)) => {
                        out.push_str("null");
                        return;
                    }
                    Some(_) => {}
                    None => {
                        out.push_str("null");
                        return;
                    }
                };
                let _ = kind;
                let props = self
                    .rt
                    .objs
                    .get(*id as usize)
                    .map(|o| o.props.clone())
                    .unwrap_or_default();
                out.push('{');
                let mut first = true;
                for (k, x) in props {
                    if matches!(x, Value::Undef) {
                        continue;
                    }
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    out.push('"');
                    for c in k.chars() {
                        match c {
                            '"' => out.push_str("\\\""),
                            '\\' => out.push_str("\\\\"),
                            _ => out.push(c),
                        }
                    }
                    out.push_str("\":");
                    self.json_value(&x, out, depth + 1);
                }
                out.push('}');
            }
        }
    }

    fn add_listener(&mut self, node: u32, args: &[Value], once: bool) {
        if self.rt.listeners.len() >= 512 {
            return;
        }
        let ty = self.arg_str(args, 0);
        let handler = args.get(1).cloned().unwrap_or(Value::Undef);
        if matches!(handler, Value::Obj(_)) {
            self.rt.listeners.push(Listener {
                node,
                ty,
                handler,
                once,
            });
        }
    }

    fn make_event(&mut self, ty: &str, key: &str, target: u32) -> Value {
        let id = self.rt.alloc_obj(
            ObjKind::Host(HostKind::Event(EventState {
                target,
                current: target,
                ty: String::from(ty),
                key: String::from(key),
                prevented: false,
                stopped: false,
            })),
            self.rt.object_proto,
        );
        Value::Obj(id)
    }

    fn event_parts(&self, ev: &Value) -> Option<(u32, String, u32, bool, bool)> {
        if let Value::Obj(id) = ev {
            if let Some(ObjKind::Host(HostKind::Event(e))) = self.rt.objs.get(*id as usize).map(|o| &o.kind) {
                let gid = match ev {
                    Value::Obj(x) => *x,
                    _ => 0,
                };
                return Some((gid, e.ty.clone(), e.target, e.prevented, e.stopped));
            }
        }
        None
    }

    fn dispatch_event_obj(&mut self, ev: Value, target: u32) -> bool {
        let eid = match ev {
            Value::Obj(id) => id,
            _ => return false,
        };
        let (ty, mut prevented) = match self.rt.objs.get(eid as usize).map(|o| &o.kind) {
            Some(ObjKind::Host(HostKind::Event(e))) => (e.ty.clone(), e.prevented),
            _ => return false,
        };
        // Normalise a text/comment target to its element parent (DOM events
        // target elements, not character data).
        let mut tnode = target;
        if let Some(n) = self.dom.node(tnode) {
            if n.kind == KIND_TEXT || n.kind == KIND_COMMENT {
                tnode = self.dom.parent_element(tnode);
            }
        }
        if tnode == NONE_ID {
            tnode = self.dom.document_id();
        }
        if let Some(ObjKind::Host(HostKind::Event(e))) = self.rt.objs.get_mut(eid as usize).map(|o| &mut o.kind) {
            e.target = tnode;
            e.current = tnode;
        }
        let mut path = Vec::new();
        let mut cur = tnode;
        let mut guard = 0usize;
        while cur != NONE_ID && guard < 9000 {
            path.push(cur);
            if cur == self.dom.document_id() {
                break;
            }
            cur = self.dom.node(cur).map(|n| n.parent).unwrap_or(NONE_ID);
            guard += 1;
        }
        for &node in &path {
            if let Some(ObjKind::Host(HostKind::Event(e))) = self.rt.objs.get_mut(eid as usize).map(|o| &mut o.kind) {
                e.current = node;
                if e.stopped {
                    break;
                }
            }
            let mut handlers = Vec::new();
            let mut i = 0usize;
            while i < self.rt.listeners.len() {
                if self.rt.listeners[i].node == node && self.rt.listeners[i].ty == ty {
                    handlers.push(self.rt.listeners[i].handler.clone());
                    if self.rt.listeners[i].once {
                        self.rt.listeners.remove(i);
                    } else {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            let obj = self.rt.node_obj(node);
            if let Some(v) = self.rt.prop_get(obj, &format!("on{}", ty)) {
                handlers.push(v);
            }
            for h in handlers {
                if let Err(err) = self.call_value(h, Value::Obj(obj), vec![ev.clone()]) {
                    let name = self.to_string(&err);
                    crate::write_all(1, format!("[js] event error: {}\n", name).as_bytes());
                    self.rt.error_count += 1;
                    break;
                }
                if let Some(ObjKind::Host(HostKind::Event(e))) = self.rt.objs.get(eid as usize).map(|o| &o.kind) {
                    prevented |= e.prevented;
                }
            }
        }
        if let Some(ObjKind::Host(HostKind::Event(e))) = self.rt.objs.get(eid as usize).map(|o| &o.kind) {
            prevented = e.prevented;
        }
        prevented
    }

    fn run_scripts(&mut self) -> Stats {
        let start_writes = self.rt.writes;
        let start_mut = self.rt.mutations;
        let start_err = self.rt.error_count;
        let scripts = self.dom.scripts();
        let count = scripts.len();
        for (node, src) in scripts {
            if src.trim().is_empty() {
                continue;
            }
            self.rt.steps = 0;
            let r = parse_program(src.as_bytes());
            let r = match r {
                Ok(prog) => {
                    let env = self.rt.global;
                    let this = self.rt.envs[env as usize].this_value.clone();
                    let _ = this;
                    self.hoist(&prog, env);
                    match self.exec_stmts(&prog, env) {
                        Ok(_) => Ok(()),
                        Err(e) => Err(e),
                    }
                }
                Err(msg) => {
                    crate::write_all(1, format!("[js] syntax error in script #{}: {}\n", node, msg).as_bytes());
                    self.rt.error_count += 1;
                    Err(Value::Undef)
                }
            };
            if let Err(e) = r {
                if !matches!(e, Value::Undef) {
                    let name = self.to_string(&e);
                    crate::write_all(1, format!("[js] runtime error: {}\n", name).as_bytes());
                    self.rt.error_count += 1;
                }
            }
        }
        Stats {
            scripts: count,
            writes: self.rt.writes.saturating_sub(start_writes),
            mutations: self.rt.mutations.saturating_sub(start_mut),
            errors: self.rt.error_count.saturating_sub(start_err),
        }
    }

    fn run_due_timers(&mut self, now: u64, limit: usize) -> bool {
        let mut ran = false;
        let mut n = 0usize;
        loop {
            let mut idx = None;
            for (i, t) in self.rt.timers.iter().enumerate() {
                if t.alive && t.due <= now {
                    idx = Some(i);
                    break;
                }
            }
            let i = match idx {
                Some(i) => i,
                None => break,
            };
            if n >= limit {
                break;
            }
            n += 1;
            let (func, args, interval) = {
                let t = &self.rt.timers[i];
                (t.func.clone(), t.args.clone(), t.interval)
            };
            let res = self.call_value(func, Value::Obj(self.rt.window), args);
            if let Err(e) = res {
                let msg = self.to_string(&e);
                crate::write_all(1, format!("[js] timer error: {}\n", msg).as_bytes());
                self.rt.error_count += 1;
            }
            if let Some(iv) = interval {
                if let Some(t) = self.rt.timers.get_mut(i) {
                    t.due = now + iv;
                }
            } else {
                self.rt.timers[i].alive = false;
            }
            ran = true;
        }
        self.rt.timers.retain(|t| t.alive);
        ran
    }
}

// ---------------------------------------------------------------------------
// Persistent runtime and public browser boundary
// ---------------------------------------------------------------------------

static mut RT: Option<Runtime> = None;

fn runtime() -> &'static mut Runtime {
    unsafe {
        let p = core::ptr::addr_of_mut!(RT);
        if (*p).is_none() {
            *p = Some(Runtime::new());
        }
        (*p).as_mut().unwrap()
    }
}

pub fn reset() {
    unsafe {
        let p = core::ptr::addr_of_mut!(RT);
        *p = Some(Runtime::new());
    }
}

pub fn run_document(dom: &mut Dom) -> Stats {
    let rt = runtime();
    let mut it = Interp { rt, dom };
    it.run_scripts()
}

pub fn run_timers(dom: &mut Dom, now: u64, _drain_zero: bool) -> bool {
    let rt = runtime();
    let mut it = Interp { rt, dom };
    it.run_due_timers(now, 64)
}

pub fn tick(dom: &mut Dom, now: u64) -> bool {
    let rt = runtime();
    let mut it = Interp { rt, dom };
    it.run_due_timers(now, 8)
}

pub fn dispatch(dom: &mut Dom, target: u32, kind: &[u8], key: &[u8]) -> bool {
    let ty = core::str::from_utf8(kind).unwrap_or("click");
    let key = core::str::from_utf8(key).unwrap_or("");
    let rt = runtime();
    let mut it = Interp { rt, dom };
    let ev = it.make_event(ty, key, target);
    it.dispatch_event_obj(ev, target)
}

pub fn take_dirty() -> bool {
    let rt = runtime();
    let d = rt.dirty;
    rt.dirty = false;
    d
}

/// Earliest pending `setTimeout`/`setInterval` deadline, if any.  The browser
/// frame loop uses this to sleep until the next visual event instead of
/// polling on a fixed 40 ms tick.
pub fn next_due() -> Option<u64> {
    let rt = runtime();
    let mut out: Option<u64> = None;
    for t in &rt.timers {
        if t.alive {
            out = Some(match out {
                Some(v) => v.min(t.due),
                None => t.due,
            });
        }
    }
    out
}

pub fn title_override() -> bool {
    runtime().title_override
}

pub fn mark_dirty() {
    runtime().dirty = true;
}
