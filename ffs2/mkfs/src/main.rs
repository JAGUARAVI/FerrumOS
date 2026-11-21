//! CLI for the deterministic FerrumFS2 fixture builder.
//!
//! The image bytes and the printed summary are stable across runs; see
//! `ffs2/mkfs/src/lib.rs` for the shared implementation.

use std::process::ExitCode;

use ffs2_core::host::FileDevice;
use ffs2_mkfs::{build_image, summary_lines, Options};

#[derive(Debug)]
struct AppError(String);

impl core::fmt::Display for AppError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for AppError {
    fn from(s: String) -> Self {
        AppError(s)
    }
}

impl From<&str> for AppError {
    fn from(s: &str) -> Self {
        AppError(s.to_string())
    }
}

type AppResult<T> = core::result::Result<T, AppError>;

struct Args {
    options: Options,
    out: String,
}

fn usage() -> &'static str {
    "usage: mkfs.ffs2 --size-mb N --label TEXT --out IMAGE [--uuid UUID]\n\
     \n\
     Creates a deterministic FerrumFS2 (format version 2) host image.\n\
     Minimum size is 8 MiB. --uuid uses the canonical 8-4-4-4-12 form;\n\
     without it a deterministic UUID is derived from size and label.\n"
}

fn parse_args() -> AppResult<Args> {
    let mut size_mb: Option<u64> = None;
    let mut label = String::from("ferrumfs2");
    let mut out: Option<String> = None;
    let mut uuid: Option<String> = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--size-mb" | "--size" => {
                let v = it.next().ok_or("--size-mb needs a value")?;
                size_mb = Some(v.parse().map_err(|_| "--size-mb must be an integer")?);
            }
            "--label" => label = it.next().ok_or("--label needs a value")?,
            "--out" | "-o" => out = Some(it.next().ok_or("--out needs a value")?),
            "--uuid" => uuid = Some(it.next().ok_or("--uuid needs a value")?),
            "--help" | "-h" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    Ok(Args {
        options: Options {
            size_mb: size_mb.ok_or("--size-mb is required")?,
            label,
            uuid,
        },
        out: out.ok_or("--out is required")?,
    })
}

fn run() -> AppResult<()> {
    let args = parse_args()?;
    let total_blocks = args
        .options
        .size_mb
        .checked_mul(256)
        .ok_or("size overflows a u64 block count")?;
    let mut dev = FileDevice::create(&args.out, total_blocks)
        .map_err(|e| format!("cannot create {}: {e}", args.out))?;
    let info = build_image(&mut dev, &args.options)?;

    println!("mkfs.ffs2: image {}", args.out);
    for line in summary_lines(&args.options, &info) {
        println!("{line}");
    }
    println!("mkfs.ffs2: done");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mkfs.ffs2: ERROR: {e}");
            ExitCode::FAILURE
        }
    }
}
