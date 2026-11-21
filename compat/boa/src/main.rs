//! Minimal Boa JavaScript runner for FerrumOS.
//!
//! Usage:
//!   boa-js -e CODE
//!   boa-js FILE.js
//!   boa-js                 (FerrumOS: evaluates /disk/modern.js)
//!
//! The process creates a fresh `boa_engine::Context`, registers a native
//! `print` (Boa has no host globals by default), evaluates the source, runs
//! pending promise jobs, then prints the completion value.  It is deliberately
//! single-threaded: everything runs on the main thread.
//!
//! The no-argument form exists because the FerrumOS kernel shell's `linux`
//! command starts a Linux task with argv[0] only (it does not forward further
//! arguments), so the in-guest regression test cannot pass a path.  On a Linux
//! host the `-e` and FILE forms are the supported interface.
//!
//! If the script sets `globalThis.__boa_status`, the process exits 0 only when
//! the value is exactly `"ok"`.  Scripts that test the engine use this to turn
//! a failing async check (which only rejects a promise) into a nonzero exit.

use std::process::ExitCode;

use boa_engine::{js_string, Context, JsResult, JsValue, NativeFunction, Source};

/// `print(...args)`: stringify each argument with ToString and write one line.
fn print_fn(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let mut line = String::new();
    for (i, arg) in args.iter().enumerate() {
        if i != 0 {
            line.push(' ');
        }
        let text = arg.to_string(context)?;
        line.push_str(&text.to_std_string_escaped());
    }
    println!("{line}");
    Ok(JsValue::undefined())
}

fn usage() -> ExitCode {
    eprintln!("usage: boa-js -e CODE | boa-js FILE.js");
    ExitCode::from(2)
}

/// Path used when FerrumOS invokes the binary without arguments.
const DEFAULT_SCRIPT: &str = "/disk/modern.js";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let source_text = match args.next() {
        Some(flag) if flag == "-e" => match args.next() {
            Some(code) => code,
            None => return usage(),
        },
        Some(path) => match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                eprintln!("boa-js: cannot read {path}: {err}");
                return ExitCode::from(2);
            }
        },
        None => match std::fs::read_to_string(DEFAULT_SCRIPT) {
            Ok(text) => text,
            Err(err) => {
                eprintln!("boa-js: cannot read {DEFAULT_SCRIPT}: {err}");
                return usage();
            }
        },
    };
    if args.next().is_some() {
        return usage();
    }

    let mut context = Context::default();
    if let Err(err) =
        context.register_global_builtin_callable(js_string!("print"), 1, NativeFunction::from_fn_ptr(print_fn))
    {
        eprintln!("boa-js: cannot register print: {err}");
        return ExitCode::from(1);
    }

    let value = match context.eval(Source::from_bytes(source_text.as_bytes())) {
        Ok(value) => value,
        Err(err) => {
            eprintln!("boa-js: uncaught exception: {err}");
            return ExitCode::from(1);
        }
    };

    if let Err(err) = context.run_jobs() {
        eprintln!("boa-js: job queue failed: {err}");
        return ExitCode::from(1);
    }

    println!("boa-js result: {}", value.display());

    // Optional machine-readable completion flag used by tests/javascript/boa_test.py.
    let status = context
        .global_object()
        .get(js_string!("__boa_status"), &mut context);
    match status {
        Ok(value) if value.is_undefined() => ExitCode::SUCCESS,
        Ok(value) => match value.as_string() {
            Some(s) if s.to_std_string_escaped() == "ok" => ExitCode::SUCCESS,
            _ => {
                eprintln!("boa-js: script status was {}", value.display());
                ExitCode::from(1)
            }
        },
        Err(err) => {
            eprintln!("boa-js: cannot read script status: {err}");
            ExitCode::from(1)
        }
    }
}
