//! `hostfs`: offline FerrumFS2 image editor used by the test harness.
//!
//! This is the host-side injection/extraction path for the same on-disk
//! format the kernel mounts at `/disk`.  It deliberately has no FerrumFS1
//! code: `--put`, `--get`, `--image` and `--check` all operate on FFS2
//! images produced by `ffs2-mkfs`/`tools/mkffs2.py`.
//!
//! Usage:
//!   hostfs --image FILE --put HOSTFILE GUESTPATH
//!   hostfs --image FILE --get GUESTPATH HOSTFILE
//!   hostfs --image FILE
//!   hostfs --image FILE --check
//!
//! `--put` may be repeated; all writes in one process share a single FFS2
//! transaction, which keeps bundle staging (Firefox, GTK) bounded.  Parent
//! directories are created as needed and the host file's permission bits are
//! preserved because the VFS uses them for Linux `execve`.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::ExitCode;

use ffs2_core::directory::DT_DIR;
use ffs2_writer::api::OpenOptions;
use ffs2_writer::{WriteError, Writer};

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

impl From<WriteError> for AppError {
    fn from(e: WriteError) -> Self {
        AppError(e.to_string())
    }
}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError(e.to_string())
    }
}

type AppResult<T> = core::result::Result<T, AppError>;

struct Args {
    image: String,
    check: bool,
    puts: Vec<(String, String)>,
    put_list: Option<String>,
    get: Option<(String, String)>,
    ls: Option<String>,
}

fn usage() -> &'static str {
    "usage: hostfs --image FILE [--check] [--put HOSTFILE GUESTPATH]...\n\
     \x20      [--put-list FILE] [--get GUESTPATH HOSTFILE] [--ls PATH]\n\
     \n\
     --image FILE   open a FerrumFS2 image\n\
     --check        validate every FFS2 tree, inode, extent and checksum\n\
     --put H G      copy host file H into the image at guest path G (repeatable)\n\
     --put-list F   read HOST<TAB>GUEST pairs from F (one transaction)\n\
     --get G H      copy guest path G out of the image to host file H\n\
     --ls PATH      list one directory (default: dump the whole tree)\n"
}

fn parse_args() -> AppResult<Args> {
    let mut image = None;
    let mut check = false;
    let mut puts = Vec::new();
    let mut put_list = None;
    let mut get = None;
    let mut ls = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--image" | "-i" => image = Some(it.next().ok_or("--image needs a value")?),
            "--check" => check = true,
            "--put" => {
                let host = it.next().ok_or("--put needs HOSTFILE GUESTPATH")?;
                let guest = it.next().ok_or("--put needs HOSTFILE GUESTPATH")?;
                puts.push((host, guest));
            }
            "--put-list" => put_list = Some(it.next().ok_or("--put-list needs a file")?),
            "--get" => {
                let guest = it.next().ok_or("--get needs GUESTPATH HOSTFILE")?;
                let host = it.next().ok_or("--get needs GUESTPATH HOSTFILE")?;
                get = Some((guest, host));
            }
            "--ls" => ls = Some(it.next().ok_or("--ls needs a path")?),
            "--help" | "-h" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    let image = image.ok_or("--image FILE is required")?;
    Ok(Args { image, check, puts, put_list, get, ls })
}

fn normalize_guest(path: &str) -> AppResult<String> {
    let mut out = String::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => return Err("guest path must not contain '..'".into()),
            name => {
                out.push('/');
                out.push_str(name);
            }
        }
    }
    if out.is_empty() {
        return Err("guest path is empty".into());
    }
    Ok(out)
}

fn mkdir_p(w: &mut Writer<ffs2_core::host::FileDevice>, guest: &str) -> AppResult<()> {
    let mut path = String::new();
    for comp in guest.split('/') {
        if comp.is_empty() {
            continue;
        }
        path.push('/');
        path.push_str(comp);
        match w.mkdir(&path) {
            Ok(_) | Err(WriteError::Exists) => {}
            Err(e) => return Err(AppError(format!("mkdir {path}: {e}"))),
        }
    }
    Ok(())
}

fn load_put_list(path: &str, puts: &mut Vec<(String, String)>) -> AppResult<()> {
    let text = std::fs::read_to_string(path)?;
    for (lineno, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (host, guest) = line
            .split_once('\t')
            .ok_or_else(|| format!("{path}:{}: expected HOST<TAB>GUEST", lineno + 1))?;
        puts.push((host.to_string(), guest.to_string()));
    }
    Ok(())
}

fn put_files(
    w: &mut Writer<ffs2_core::host::FileDevice>,
    puts: &[(String, String)],
) -> AppResult<()> {
    for (host, guest) in puts {
        let guest = normalize_guest(guest)?;
        if let Some((parent, _)) = guest.rsplit_once('/') {
            if !parent.is_empty() {
                mkdir_p(w, parent)?;
            }
        }
        let data = std::fs::read(host)?;
        let mode = std::fs::metadata(host)
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(0o644);
        // Replace an existing name so a re-run gets the new bytes and mode.
        match w.unlink(&guest) {
            Ok(()) | Err(WriteError::NotFound) => {}
            Err(e) => return Err(AppError(format!("unlink {guest}: {e}"))),
        }
        let ino = w.create(&guest, mode)?;
        if !data.is_empty() {
            w.write(&guest, 0, &data)?;
        }
        println!("put: {guest} ({} bytes, inode {ino})", data.len());
    }
    Ok(())
}

fn get_file(
    w: &mut Writer<ffs2_core::host::FileDevice>,
    guest: &str,
    host: &str,
) -> AppResult<()> {
    let guest = normalize_guest(guest)?;
    let data = w.read_file(&guest)?;
    std::fs::write(host, &data)?;
    println!("get: {guest} -> {host} ({} bytes)", data.len());
    Ok(())
}

fn dump_dir(
    w: &Writer<ffs2_core::host::FileDevice>,
    path: &str,
    depth: usize,
) -> AppResult<()> {
    if depth > 32 {
        return Ok(());
    }
    let mut rows = w.list_dir(path)?;
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, ino, file_type, size) in rows {
        let child = if path == "/" {
            format!("/{name}")
        } else {
            format!("{path}/{name}")
        };
        if file_type == DT_DIR {
            println!("d {child}/ (inode {ino})");
            dump_dir(w, &child, depth + 1)?;
        } else {
            println!("f {child} (inode {ino}, {size} bytes)");
        }
    }
    Ok(())
}

fn run() -> AppResult<()> {
    let mut args = parse_args()?;
    if let Some(list) = args.put_list.take() {
        load_put_list(&list, &mut args.puts)?;
    }
    if args.check {
        match ffs2_fsck::check_path(&args.image, ffs2_fsck::Options::default()) {
            Ok(summary) => {
                for line in summary.lines() {
                    println!("{line}");
                }
                println!("fsck.ffs2: RESULT: PASS");
                return Ok(());
            }
            Err(e) => {
                println!("fsck.ffs2: ERROR: {e}");
                println!("fsck.ffs2: RESULT: FAIL");
                return Err("check failed".into());
            }
        }
    }

    let mut w = Writer::open(Path::new(&args.image), OpenOptions::default())?;
    if !args.puts.is_empty() {
        put_files(&mut w, &args.puts)?;
        let stats = w.commit()?;
        println!(
            "commit: generation {} ({} metadata blocks, {} freed, {} free)",
            stats.generation, stats.meta_allocated, stats.freed_blocks, stats.free_blocks
        );
    }
    if let Some((guest, host)) = args.get.as_ref() {
        get_file(&mut w, guest, host)?;
        return Ok(());
    }
    if let Some(path) = args.ls.as_ref() {
        let path = normalize_guest(path)?;
        let mut rows = w.list_dir(&path)?;
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, ino, file_type, size) in rows {
            let ty = if file_type == DT_DIR { "dir" } else { "file" };
            println!("{name}\t{ino}\t{ty}\t{size}");
        }
        return Ok(());
    }
    if args.puts.is_empty() {
        dump_dir(&w, "/", 0)?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = std::io::stdout().flush();
            eprintln!("hostfs: {e}");
            ExitCode::FAILURE
        }
    }
}
