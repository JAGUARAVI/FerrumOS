//! `ffs2-write`: host FerrumFS2 image editor and crash-test workload driver.
//!
//! Each top-level mutating command is its own transaction and is committed
//! before the next line runs. `begin`/`commit` group commands, and `--batch N`
//! commits every N mutations (the 10k-file benchmark uses this). On a command
//! error the process exits without committing the open transaction; the image
//! remains at the last durable generation.

use std::io::Read;
use std::process::ExitCode;

use ffs2_core::directory::DT_DIR;
use ffs2_writer::api::OpenOptions;
use ffs2_writer::{AllocPolicy, CommitStats, WriteError, Writer};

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

type AppResult<T> = core::result::Result<T, AppError>;

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn usage() -> &'static str {
    "usage: ffs2-write --image IMAGE [--repair-ring] [--batch N] [--quiet] [--script FILE]\n\
     \n\
     Runs a line-oriented write script against a FerrumFS2 host image. Without\n\
     --script the script is read from stdin. Commands:\n\
       begin | commit | sync\n\
       mkdir PATH\n\
       create PATH [MODE]              (MODE octal, default 644)\n\
       write PATH OFFSET LENGTH [SEED] deterministic pattern bytes\n\
       writefile PATH OFFSET HOSTFILE\n\
       truncate PATH SIZE\n\
       fallocate PATH OFFSET LENGTH\n\
       punch PATH OFFSET LENGTH        (release blocks, keep size)\n\
       unlink PATH | rmdir PATH\n\
       rename SRC DST [replace|noreplace]\n\
       link SRC DST | reflink SRC DST | symlink TARGET PATH\n\
       setxattr PATH NAME VALUE|@FILE [create|replace]\n\
       getxattr PATH NAME | listxattr PATH | removexattr PATH NAME\n\
       stat PATH | ls PATH | statfs | dump | verify | repair-refcounts\n\
       snapshot NAME                   (refused: format-reserved)\n\
     \n\
     --repair-ring copies the highest valid superblock generation into torn\n\
     slots (explicit crash recovery; never a silent fallback).\n"
}

struct Args {
    image: String,
    script: Option<String>,
    repair_ring: bool,
    batch: u64,
    quiet: bool,
    policy: AllocPolicy,
}

fn parse_args() -> AppResult<Args> {
    let mut image = None;
    let mut script = None;
    let mut repair_ring = false;
    let mut batch = 1u64;
    let mut quiet = false;
    let mut policy = AllocPolicy::BestFit;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--image" | "-i" => image = Some(it.next().ok_or("--image needs a value")?),
            "--script" | "-s" => script = Some(it.next().ok_or("--script needs a value")?),
            "--repair-ring" => repair_ring = true,
            "--batch" => {
                batch = it
                    .next()
                    .ok_or("--batch needs a value")?
                    .parse()
                    .map_err(|_| "--batch must be an integer")?
            }
            "--quiet" | "-q" => quiet = true,
            "--alloc" => {
                policy = match it.next().ok_or("--alloc needs a value")?.as_str() {
                    "best" | "best-fit" => AllocPolicy::BestFit,
                    "first" | "first-fit" => AllocPolicy::FirstFit,
                    other => return Err(format!("unknown allocation policy {other}").into()),
                }
            }
            "--help" | "-h" => {
                print!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    Ok(Args {
        image: image.ok_or("--image is required")?,
        script,
        repair_ring,
        batch,
        quiet,
        policy,
    })
}

struct Runner {
    writer: Writer<ffs2_core::host::FileDevice>,
    batch: u64,
    pending: u64,
    explicit: bool,
    quiet: bool,
    commits: u64,
}

impl Runner {
    fn print_commit(&self, stats: &CommitStats) {
        if !self.quiet {
            println!(
                "commit {}: gen {} seq {} slot {} +meta {} -freed {} free {}",
                self.commits,
                stats.generation,
                stats.sequence,
                stats.slot,
                stats.meta_allocated,
                stats.freed_blocks,
                stats.free_blocks
            );
        }
    }

    fn do_commit(&mut self) -> AppResult<()> {
        if self.writer.dirty() == 0 {
            self.pending = 0;
            return Ok(());
        }
        let stats = self.writer.commit()?;
        if stats.sequence != self.writer.superblock().sequence {
            return Err("commit returned a stale sequence".into());
        }
        self.commits += 1;
        self.print_commit(&stats);
        self.pending = 0;
        Ok(())
    }

    fn after_mutation(&mut self) -> AppResult<()> {
        if self.explicit {
            return Ok(());
        }
        self.pending += 1;
        if self.batch > 0 && self.pending >= self.batch {
            self.do_commit()?;
        }
        Ok(())
    }

    fn stat(&self, path: &str) -> AppResult<()> {
        let (ino, inode) = self.writer.inode(path)?;
        println!(
            "ino {ino}: mode=0o{:06o} nlink={} size={} blocks={} parent={} generation={} inline_len={}",
            inode.mode, inode.nlink, inode.size, inode.blocks, inode.parent_ino,
            inode.generation, inode.inline_len
        );
        let extents = self.writer.state().extents_for(ino);
        println!("extents: {}", extents.len());
        for (logical, ext) in extents {
            println!(
                "  logical={logical} physical={} length={} flags=0x{:x} checksum=0x{:08x}",
                ext.physical, ext.length, ext.flags, ext.checksum
            );
        }
        Ok(())
    }

    fn dump(&self) {
        let st = self.writer.state();
        let paths = 1 + st.dirs.len();
        println!(
            "state: generation={} sequence={} root_tree={} free={} pending_free={} reserve={}",
            st.sb.generation,
            st.sb.sequence,
            st.sb.root_tree,
            st.live_free(),
            st.pending_free(),
            st.metadata_reserve
        );
        println!(
            "state: inodes={} dirs={} path_entries={} extents={} refcount_blocks={} checksums={}",
            st.inodes.len(),
            st.dirs.len(),
            paths,
            st.extents.len(),
            st.refs.len(),
            st.checksums.len()
        );
        println!(
            "roots: inode={} extent={} dir={} free={} checksum={} refcount={}",
            st.roots.inode.block,
            st.roots.extent.block,
            st.roots.directory.block,
            st.roots.free.block,
            st.roots.checksum.block,
            st.roots.refcount.block
        );
        let mut free_ranges = 0usize;
        let mut free_blocks = 0u64;
        for (_, l) in st.final_free().iter() {
            free_ranges += 1;
            free_blocks += l;
        }
        println!("free: {free_ranges} ranges, {free_blocks} blocks");
    }

    fn run_line(&mut self, line: &str) -> AppResult<()> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let cmd = parts.next().unwrap();
        let mut arg = |name: &str| -> AppResult<&str> {
            parts
                .next()
                .ok_or_else(|| AppError(format!("{cmd}: missing {name}")))
        };
        match cmd {
            "begin" => {
                if self.explicit {
                    return Err("begin: a transaction is already open".into());
                }
                self.explicit = true;
                self.pending = 0;
            }
            "commit" | "sync" => {
                self.do_commit()?;
                self.explicit = false;
            }
            "mkdir" => {
                let p = arg("path")?;
                self.writer.mkdir(p)?;
                self.after_mutation()?;
            }
            "create" => {
                let p = arg("path")?;
                let mode = match parts.next() {
                    Some(s) => u32::from_str_radix(s.trim_start_matches("0o"), 8)
                        .map_err(|_| "create: mode must be octal")?,
                    None => 0o644,
                };
                self.writer.create(p, mode)?;
                self.after_mutation()?;
            }
            "write" => {
                let p = arg("path")?;
                let off: u64 = arg("offset")?.parse().map_err(|_| "write: bad offset")?;
                let len: u64 = arg("length")?.parse().map_err(|_| "write: bad length")?;
                let seed: u8 = match parts.next() {
                    Some(s) => s.parse().map_err(|_| "write: bad seed")?,
                    None => 7,
                };
                self.writer.write_pattern(p, off, len, seed)?;
                self.after_mutation()?;
            }
            "writefile" => {
                let p = arg("path")?;
                let off: u64 = arg("offset")?.parse().map_err(|_| "writefile: bad offset")?;
                let host = arg("hostfile")?;
                let data = std::fs::read(host)
                    .map_err(|e| format!("writefile: cannot read {host}: {e}"))?;
                self.writer.write(p, off, &data)?;
                self.after_mutation()?;
            }
            "truncate" => {
                let p = arg("path")?;
                let n: u64 = arg("size")?.parse().map_err(|_| "truncate: bad size")?;
                self.writer.truncate(p, n)?;
                self.after_mutation()?;
            }
            "fallocate" => {
                let p = arg("path")?;
                let off: u64 = arg("offset")?.parse().map_err(|_| "fallocate: bad offset")?;
                let len: u64 = arg("length")?.parse().map_err(|_| "fallocate: bad length")?;
                self.writer.fallocate(p, off, len)?;
                self.after_mutation()?;
            }
            "punch" => {
                let p = arg("path")?;
                let off: u64 = arg("offset")?.parse().map_err(|_| "punch: bad offset")?;
                let len: u64 = arg("length")?.parse().map_err(|_| "punch: bad length")?;
                self.writer.punch_hole(p, off, len)?;
                self.after_mutation()?;
            }
            "unlink" => {
                let p = arg("path")?;
                self.writer.unlink(p)?;
                self.after_mutation()?;
            }
            "rmdir" => {
                let p = arg("path")?;
                self.writer.rmdir(p)?;
                self.after_mutation()?;
            }
            "rename" => {
                let s = arg("src")?;
                let d = arg("dst")?;
                let replace = match parts.next() {
                    Some("noreplace") => false,
                    Some("replace") | None => true,
                    Some(other) => return Err(format!("rename: unknown flag {other}").into()),
                };
                self.writer.rename(s, d, replace)?;
                self.after_mutation()?;
            }
            "link" => {
                let s = arg("src")?;
                let d = arg("dst")?;
                self.writer.link(s, d)?;
                self.after_mutation()?;
            }
            "reflink" => {
                let s = arg("src")?;
                let d = arg("dst")?;
                self.writer.reflink(s, d)?;
                self.after_mutation()?;
            }
            "symlink" => {
                let t = arg("target")?;
                let p = arg("path")?;
                self.writer.symlink(t, p)?;
                self.after_mutation()?;
            }
            "snapshot" => {
                let n = arg("name")?;
                self.writer.snapshot(n)?;
            }
            "setxattr" => {
                let p = arg("path")?;
                let name = arg("name")?;
                let raw = arg("value")?;
                let value = match raw.strip_prefix('@') {
                    Some(host) => std::fs::read(host)
                        .map_err(|e| format!("setxattr: cannot read {host}: {e}"))?,
                    None => raw.as_bytes().to_vec(),
                };
                let flags = match parts.next() {
                    Some("create") => ffs2_writer::ops::XATTR_CREATE,
                    Some("replace") => ffs2_writer::ops::XATTR_REPLACE,
                    Some(other) => {
                        return Err(format!("setxattr: unknown flag {other}").into())
                    }
                    None => 0,
                };
                self.writer.setxattr(p, name, &value, flags)?;
                self.after_mutation()?;
            }
            "getxattr" => {
                let p = arg("path")?;
                let name = arg("name")?;
                match self.writer.getxattr(p, name)? {
                    Some(value) => println!("{name}: {} bytes hex {}", value.len(), hex(&value)),
                    None => return Err(format!("getxattr: {name}: not found").into()),
                }
            }
            "listxattr" => {
                let p = arg("path")?;
                for (name, value) in self.writer.listxattr(p)? {
                    println!("{name}\t{}\t{}", value.len(), hex(&value));
                }
            }
            "removexattr" => {
                let p = arg("path")?;
                let name = arg("name")?;
                self.writer.removexattr(p, name)?;
                self.after_mutation()?;
            }
            "stat" => {
                let p = arg("path")?;
                self.stat(p)?;
            }
            "ls" => {
                let p = arg("path")?;
                let rows = self.writer.list_dir(p)?;
                for (name, ino, kind, size) in rows {
                    let kind = if kind == DT_DIR { "dir" } else { "file" };
                    println!("{name}\t{ino}\t{kind}\t{size}");
                }
            }
            "statfs" => {
                let st = self.writer.statfs();
                println!(
                    "statfs: total={} free={} pending={} reserve={} inodes={} free_inodes={}",
                    st.total_blocks,
                    st.free_blocks,
                    st.reserved_free,
                    st.metadata_reserve,
                    st.inodes,
                    st.free_inodes
                );
            }
            "quota-set" => {
                let kind = arg("kind")?;
                let quota_type = match kind {
                    "user" | "u" => ffs2_core::quota::QuotaType::User,
                    "group" | "g" => ffs2_core::quota::QuotaType::Group,
                    "project" | "p" => ffs2_core::quota::QuotaType::Project,
                    other => return Err(format!("quota-set: unknown kind {other}").into()),
                };
                let id: u64 = arg("id")?.parse().map_err(|_| "quota-set: bad id")?;
                let soft_bytes: u64 = arg("soft-bytes")?
                    .parse()
                    .map_err(|_| "quota-set: bad soft-bytes")?;
                let hard_bytes: u64 = arg("hard-bytes")?
                    .parse()
                    .map_err(|_| "quota-set: bad hard-bytes")?;
                let soft_inodes: u64 = arg("soft-inodes")?
                    .parse()
                    .map_err(|_| "quota-set: bad soft-inodes")?;
                let hard_inodes: u64 = arg("hard-inodes")?
                    .parse()
                    .map_err(|_| "quota-set: bad hard-inodes")?;
                let subject = ffs2_core::quota::QuotaSubject::new(quota_type, id);
                let st = self.writer.state_mut();
                st.quota_set(subject, soft_bytes, hard_bytes, soft_inodes, hard_inodes)?;
                st.refresh_quota_usage();
                drop(st);
                self.after_mutation()?;
            }
            "quota-remove" => {
                let kind = arg("kind")?;
                let quota_type = match kind {
                    "user" | "u" => ffs2_core::quota::QuotaType::User,
                    "group" | "g" => ffs2_core::quota::QuotaType::Group,
                    "project" | "p" => ffs2_core::quota::QuotaType::Project,
                    other => return Err(format!("quota-remove: unknown kind {other}").into()),
                };
                let id: u64 = arg("id")?.parse().map_err(|_| "quota-remove: bad id")?;
                let subject = ffs2_core::quota::QuotaSubject::new(quota_type, id);
                if !self.writer.state_mut().quota_remove(subject) {
                    return Err(format!("quota-remove: no {kind} quota for {id}").into());
                }
                self.after_mutation()?;
            }
            "quota-list" => {
                let st = self.writer.state();
                let mut rows: Vec<_> = st.quotas.iter().map(|(s, r)| (*s, *r)).collect();
                rows.sort_by_key(|(s, _)| (s.quota_type.as_u8(), s.id));
                for (subject, record) in rows {
                    println!(
                        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                        subject.quota_type.name(),
                        subject.id,
                        record.used_bytes,
                        record.used_inodes,
                        record.soft_bytes,
                        record.hard_bytes,
                        record.soft_inodes,
                        record.hard_inodes
                    );
                }
            }
            "quota-sync" => {
                let changed = self.writer.state_mut().refresh_quota_usage();
                self.after_mutation()?;
                println!("quota-sync: {changed} record(s) refreshed");
            }
            "dump" => self.dump(),
            "verify" => {
                let (blocks, bytes) = self.writer.verify()?;
                println!("verify: {blocks} data blocks, {bytes} bytes, checksums OK");
            }
            "repair-refcounts" => {
                if self.writer.dirty() != 0 {
                    return Err("repair-refcounts: commit the open transaction first".into());
                }
                let (changed, stats) = self.writer.repair_refcounts()?;
                self.commits += 1;
                println!(
                    "repair-refcounts: {changed} blocks recounted; gen {} seq {} slot {}",
                    stats.generation, stats.sequence, stats.slot
                );
                self.pending = 0;
            }
            "echo" => println!("{}", line.strip_prefix("echo ").unwrap_or("")),
            other => return Err(format!("unknown command {other}").into()),
        }
        Ok(())
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ffs2-write: ERROR: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> AppResult<()> {
    let args = parse_args()?;
    let opts = OpenOptions {
        repair_ring: args.repair_ring,
        policy: args.policy,
    };
    let writer = Writer::open(&args.image, opts)?;
    let sb = writer.superblock();
    if !args.quiet {
        println!(
            "ffs2-write: image {} gen {} seq {} free {}",
            args.image,
            sb.generation,
            sb.sequence,
            writer.statfs().free_blocks
        );
    }
    let mut runner = Runner {
        writer,
        batch: args.batch,
        pending: 0,
        explicit: false,
        quiet: args.quiet,
        commits: 0,
    };
    let text = match &args.script {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read script {path}: {e}"))?,
        None => {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .map_err(|e| format!("cannot read stdin: {e}"))?;
            s
        }
    };
    for (lineno, line) in text.lines().enumerate() {
        runner
            .run_line(line)
            .map_err(|e| AppError(format!("line {}: {e}", lineno + 1)))?;
    }
    // Commit anything left open at EOF.
    if runner.writer.dirty() != 0 || runner.pending > 0 {
        runner.do_commit()?;
    }
    let st = runner.writer.statfs();
    if !args.quiet {
        println!(
            "ffs2-write: done, {} commits, gen {} seq {}, free {} blocks, {} inodes",
            runner.commits,
            runner.writer.superblock().generation,
            runner.writer.superblock().sequence,
            st.free_blocks,
            st.inodes
        );
    }
    Ok(())
}
