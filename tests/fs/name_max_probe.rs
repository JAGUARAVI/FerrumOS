// name_max_probe: prove the 255-byte name limit end to end through the native
// ABI, independent of the host-fixture names the Python driver checks with
// `ls`/`cat`.
//
// The VFS used to cache 63 usable name bytes while FerrumFS2 stored 255, so a
// host-created long name listed as an unopenable prefix.  This probe declares
// both wire strides itself (v2 272-byte `Dirent`, legacy 80-byte v1) and uses
// raw `SYS_READDIR` numbers so the same binary builds against a pre-fix tree
// and reports FAIL markers there, rather than failing to compile.
//
// Checks:
//   * a 200-byte and a 255-byte component create, list at full length through
//     the v2 stride, and read back through a 512-byte path argument;
//   * a 256-byte component create returns `ENAMETOOLONG` (-36);
//   * a legacy 80-byte `readdir` of a directory holding a long name returns
//     `ENAMETOOLONG` instead of writing a truncated record;
//   * `/disk` lists the host-fixture 200-'a' and 255-'b' names at full length.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

/// 272-byte v2 record (kernel `Dirent`).
#[repr(C)]
#[derive(Clone, Copy)]
struct D2 {
    name: [u8; 256],
    kind: u8,
    version: u8,
    _pad: [u8; 2],
    node: u32,
    size: u64,
}

impl D2 {
    const fn zeroed() -> Self {
        D2 {
            name: [0; 256],
            kind: 0,
            version: 0,
            _pad: [0; 2],
            node: 0,
            size: 0,
        }
    }
    fn name_bytes(&self) -> &[u8] {
        let n = self.name.iter().position(|&b| b == 0).unwrap_or(256);
        &self.name[..n]
    }
}

/// Legacy 80-byte v1 record.
#[repr(C)]
#[derive(Clone, Copy)]
struct D1 {
    name: [u8; 64],
    kind: u8,
    version: u8,
    _pad: [u8; 2],
    node: u32,
    size: u64,
}

const NR_READDIR: usize = 16;
/// `SYS_READDIR` `max` flag selecting the 272-byte stride.
const V2: usize = 1 << 31;
const ENAMETOOLONG_: isize = -36;

static mut PASS: u32 = 0;
static mut FAIL: u32 = 0;

fn ok(name: &[u8]) {
    unsafe { PASS += 1 }
    write_all(1, b"NAMEMAX-OK ");
    write_all(1, name);
    write_all(1, b"\n");
}

fn bad(name: &[u8], why: &[u8]) {
    unsafe { FAIL += 1 }
    write_all(1, b"NAMEMAX-FAIL ");
    write_all(1, name);
    write_all(1, b" ");
    write_all(1, why);
    write_all(1, b"\n");
}

fn check(name: &[u8], cond: bool, why: &[u8]) {
    if cond {
        ok(name);
    } else {
        bad(name, why);
    }
}

fn v2_readdir(path: &[u8], out: &mut [D2]) -> isize {
    unsafe {
        syscall4(
            NR_READDIR,
            path.as_ptr() as usize,
            path.len(),
            out.as_mut_ptr() as usize,
            out.len() | V2,
        )
    }
}

fn v1_readdir(path: &[u8], out: &mut [D1]) -> isize {
    unsafe {
        syscall4(
            NR_READDIR,
            path.as_ptr() as usize,
            path.len(),
            out.as_mut_ptr() as usize,
            out.len(),
        )
    }
}

/// Build `dir` + "/" + `name` into `out`; returns the length, or None.
fn join(dir: &[u8], name: &[u8], out: &mut [u8; 512]) -> Option<usize> {
    let need = dir.len() + 1 + name.len();
    if dir.is_empty() || name.is_empty() || need >= out.len() {
        return None;
    }
    out[..dir.len()].copy_from_slice(dir);
    let mut at = dir.len();
    if out[at - 1] != b'/' {
        out[at] = b'/';
        at += 1;
    }
    out[at..at + name.len()].copy_from_slice(name);
    Some(at + name.len())
}

fn fill(buf: &mut [u8; 256], byte: u8, len: usize) {
    let mut i = 0;
    while i < len {
        buf[i] = byte;
        i += 1;
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("NAMEMAX-PROBE start");
    let dir = b"/disk/namemax-dir";
    let _ = rmdir(dir);
    let mk = mkdir(dir);
    check(
        b"mkdir",
        mk == 0 || mk == -17,
        b"cannot create /disk/namemax-dir",
    );

    let mut nm200 = [0u8; 256];
    fill(&mut nm200, b'a', 200);
    let mut nm255 = [0u8; 256];
    fill(&mut nm255, b'b', 255);

    let mut p = [0u8; 512];
    // 200-byte create + exact path read back.
    let created200 = match join(dir, &nm200[..200], &mut p) {
        Some(n) => write_file(&p[..n], b"namemax-200") == 11,
        None => false,
    };
    check(
        b"create-200",
        created200,
        b"a 200-byte component did not create a file",
    );

    let mut read200 = false;
    if let Some(n) = join(dir, &nm200[..200], &mut p) {
        let fd = open(&p[..n], O_RDONLY);
        if fd >= 0 {
            let mut buf = [0u8; 16];
            let r = read(fd as usize, &mut buf);
            let _ = close(fd as usize);
            read200 = r == 11 && &buf[..11] == b"namemax-200";
        }
    }
    check(
        b"read-200",
        read200,
        b"the 200-byte path did not read its contents back",
    );

    // 255-byte create (the FFS2/VFS maximum).
    let created255 = match join(dir, &nm255[..255], &mut p) {
        Some(n) => write_file(&p[..n], b"x") == 1,
        None => false,
    };
    check(
        b"create-255",
        created255,
        b"a 255-byte component did not create a file",
    );

    let mut read255 = false;
    if let Some(n) = join(dir, &nm255[..255], &mut p) {
        let fd = open(&p[..n], O_RDONLY);
        if fd >= 0 {
            let mut one = [0u8; 2];
            let r = read(fd as usize, &mut one);
            let _ = close(fd as usize);
            read255 = r == 1 && one[0] == b'x';
        }
    }
    check(
        b"read-255",
        read255,
        b"the 255-byte path did not read its contents back",
    );

    // v2 listing must carry both names at full length.
    let mut seen200 = false;
    let mut seen255 = false;
    {
        let mut ents = [D2::zeroed(); 8];
        let n = v2_readdir(dir, &mut ents);
        if n >= 0 {
            for e in &ents[..(n as usize).min(ents.len())] {
                let name = e.name_bytes();
                if name.len() == 200 && name == &nm200[..200] {
                    seen200 = true;
                }
                if name.len() == 255 && name == &nm255[..255] {
                    seen255 = true;
                }
            }
        }
    }
    check(
        b"v2-lists-full-length",
        seen200 && seen255,
        b"v2 readdir did not return the full 200/255-byte names",
    );

    // Legacy 80-byte stride over the same directory must fail loudly.
    {
        let mut ents = [D1 {
            name: [0; 64],
            kind: 0,
            version: 0,
            _pad: [0; 2],
            node: 0,
            size: 0,
        }; 8];
        let r = v1_readdir(dir, &mut ents);
        check(
            b"v1-refused",
            r == ENAMETOOLONG_,
            b"legacy v1 readdir of long names did not return ENAMETOOLONG",
        );
        print!("NAMEMAX-DIAG v1-readdir={}\n", Dec(r as i64));
    }

    // 256 bytes is one past the limit and must be refused at creation.
    let mut nm256 = [b'c'; 256];
    for b in nm256.iter_mut() {
        *b = b'c';
    }
    let refused = match join(dir, &nm256[..], &mut p) {
        Some(n) => open(&p[..n], O_WRONLY | O_CREAT) == ENAMETOOLONG_,
        None => false,
    };
    check(
        b"create-256-refused",
        refused,
        b"a 256-byte create did not return ENAMETOOLONG",
    );

    // `/disk` itself must list the host-fixture 200-'a' name (`a` x200 plus
    // ".txt") and 255-'b' name at full length; their presence at that length
    // is what the pre-fix tree truncates to 63 bytes.
    let mut host200 = false;
    let mut host255 = false;
    {
        let mut ents = [D2::zeroed(); 64];
        let n = v2_readdir(b"/disk", &mut ents);
        if n >= 0 {
            for e in &ents[..(n as usize).min(ents.len())] {
                let name = e.name_bytes();
                if name.len() >= 200 && name[..200].iter().all(|&c| c == b'a') {
                    host200 = true;
                }
                if name.len() == 255 && name.iter().all(|&c| c == b'b') {
                    host255 = true;
                }
            }
        }
        print!(
            "NAMEMAX-DIAG disk-entries={} host200={} host255={}\n",
            Dec(n as i64),
            Dec(host200 as i64),
            Dec(host255 as i64)
        );
    }
    check(
        b"disk-shows-host-names",
        host200 && host255,
        b"/disk did not list the 200/255-byte host-created names in full",
    );

    // Clean up the probe's own entries so a rerun starts clean.
    for name in [&nm200[..200], &nm255[..255]] {
        if let Some(n) = join(dir, name, &mut p) {
            let _ = unlink(&p[..n]);
        }
    }
    let _ = rmdir(dir);

    print!(
        "NAMEMAX-RESULT pass={} fail={}\n",
        Dec(unsafe { PASS as i64 }),
        Dec(unsafe { FAIL as i64 })
    );
    if unsafe { FAIL } == 0 {
        println!("NAMEMAX-RESULT PASS");
        0
    } else {
        println!("NAMEMAX-RESULT FAIL");
        1
    }
}
