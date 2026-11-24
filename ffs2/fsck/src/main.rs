//! CLI wrapper for the FerrumFS2 checker and bounded repair library.

use std::process::ExitCode;

use ffs2_fsck::{check_path, repair_path, Options};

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
     \n\
     usage: fsck.ffs2 --repair [--dry-run] --image IMAGE\n\
     \n\
     Repairs a bounded set of derived-metadata inconsistencies on an atomic\n\
     temporary copy: non-mirrored/invalid superblock pairs, free and refcount\n\
     trees, redundant data checksums, orphan extents for missing inodes, and\n\
     derived inode/directory fields. --dry-run validates the repaired copy but\n\
     leaves the original image untouched. Unique data and metadata corruption,\n\
     snapshots, xattrs, orphan inodes (no lost+found) and tree reallocation are\n\
     refused with an exact error.\n\
     \n\
     Exit 0 = clean/repaired, 1 = error or refusal.\n"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Check,
    Repair,
}

fn parse() -> AppResult<(String, Mode, Options, bool)> {
    let mut image: Option<String> = None;
    let mut mode: Option<Mode> = None;
    let mut recover = false;
    let mut dry_run = false;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--check" => {
                if mode == Some(Mode::Repair) {
                    return Err("--check and --repair are mutually exclusive".into());
                }
                mode = Some(Mode::Check);
            }
            "--repair" => {
                if mode == Some(Mode::Check) {
                    return Err("--check and --repair are mutually exclusive".into());
                }
                mode = Some(Mode::Repair);
            }
            "--recover" => recover = true,
            "--dry-run" => dry_run = true,
            "--image" | "-i" => image = Some(it.next().ok_or("--image needs a value")?),
            "--help" | "-h" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}\n{}", usage()).into()),
        }
    }
    let mode = mode.ok_or("one of --check or --repair is required")?;
    if dry_run && mode != Mode::Repair {
        return Err("--dry-run is only valid with --repair".into());
    }
    if recover && mode != Mode::Check {
        return Err("--recover is only valid with --check; --repair always selects the highest valid generation".into());
    }
    Ok((
        image.ok_or("--image is required")?,
        mode,
        Options { recover },
        dry_run,
    ))
}

fn run() -> AppResult<()> {
    let (image, mode, opts, dry_run) = parse()?;
    match mode {
        Mode::Check => {
            let summary = check_path(&image, opts)?;
            for line in summary.lines() {
                println!("{line}");
            }
        }
        Mode::Repair => {
            let report = repair_path(&image, dry_run)?;
            for line in report.lines() {
                println!("{line}");
            }
        }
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
