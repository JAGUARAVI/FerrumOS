//! CLI wrapper for the FerrumFS2 checker library.

use std::process::ExitCode;

use ffs2_fsck::{check_path, Options};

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

fn usage() -> &'static str {
    "usage: fsck.ffs2 --check [--recover] --image IMAGE\n\
     \n\
     Validates the FerrumFS2 superblock ring, B-trees, inodes, extents,\n\
     directories, free space, refcounts and data checksums. Read-only; no\n\
     in-place repair. --recover ignores torn/uncommitted superblock slots and\n\
     validates the highest valid generation (crash replay).\n\
     Exit 0 = clean, 1 = error.\n"
}

fn parse() -> AppResult<(String, Options)> {
    let mut image: Option<String> = None;
    let mut check = false;
    let mut recover = false;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--recover" => recover = true,
            "--image" | "-i" => image = Some(it.next().ok_or("--image needs a value")?),
            "--help" | "-h" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}\n{}", usage()).into()),
        }
    }
    if !check {
        return Err("only --check is implemented (no in-place repair)".into());
    }
    Ok((
        image.ok_or("--image is required")?,
        Options { recover },
    ))
}

fn run() -> AppResult<()> {
    let (image, opts) = parse()?;
    let summary = check_path(&image, opts)?;
    for line in summary.lines() {
        println!("{line}");
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fsck.ffs2: ERROR: {e}");
            ExitCode::FAILURE
        }
    }
}
