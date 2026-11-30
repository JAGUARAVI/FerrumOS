//! `pam_motd.so`: present the administrator's message of the day.
//!
//! Files are read from the writable `/disk/etc` seed first and the read-only
//! initrd `/etc` second, matching the rest of the auth stack.  The module
//! emits the text through the PAM conversation (`PAM_TEXT_INFO`), which is
//! exactly how a login greeter/tty displays it.  `motd_dir` fragments are
//! read in VFS order and concatenated before the main file; no shell code is
//! executed and no unbounded file is read.
#![no_std]
#![no_main]

include!("../../userlib.rs");
#[path = "../types.rs"]
mod types;
include!("../module_common.rs");

use crate::types::*;

const MAX_MOTD: usize = 2048;
const MAX_FRAGMENTS: usize = 8;

fn read_file(path: &[u8], out: &mut [u8]) -> Option<usize> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let mut n = 0usize;
    while n < out.len() {
        let r = read(fd as usize, &mut out[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    close(fd as usize);
    if n == 0 { None } else { Some(n) }
}

unsafe fn say(pamh: *mut c_void, text: &[u8]) {
    let mut buf = [0u8; 2048];
    let n = text.len().min(buf.len() - 1);
    buf[..n].copy_from_slice(&text[..n]);
    let _ = pam_info(pamh, buf.as_ptr() as *const c_char);
}

unsafe fn show_dir(pamh: *mut c_void, dir: &[u8]) {
    let mut entries = [Dirent::zeroed(); MAX_FRAGMENTS];
    let n = readdir(dir, &mut entries);
    if n <= 0 {
        return;
    }
    let n = (n as usize).min(entries.len());
    let mut names: [[u8; 256]; MAX_FRAGMENTS] = [[0; 256]; MAX_FRAGMENTS];
    let mut lens = [0usize; MAX_FRAGMENTS];
    for i in 0..n {
        if entries[i].kind == 2 {
            continue; // symlinked fragments are not followed
        }
        let mut len = 0usize;
        while len < 255 && entries[i].name[len] != 0 {
            len += 1;
        }
        // A bounded insertion sort keeps the output stable even though the
        // VFS makes no ordering promise.
        let mut at = i;
        while at > 0 && names[at - 1][..lens[at - 1]] > entries[i].name[..len] {
            names[at] = names[at - 1];
            lens[at] = lens[at - 1];
            at -= 1;
        }
        names[at] = entries[i].name;
        lens[at] = len;
    }
    for i in 0..n {
        if lens[i] == 0 {
            continue;
        }
        let mut path = [0u8; 192];
        if dir.len() + 1 + lens[i] >= path.len() {
            continue;
        }
        path[..dir.len()].copy_from_slice(dir);
        path[dir.len()] = b'/';
        path[dir.len() + 1..dir.len() + 1 + lens[i]].copy_from_slice(&names[i][..lens[i]]);
        let plen = dir.len() + 1 + lens[i];
        let mut buf = [0u8; MAX_MOTD];
        if let Some(n) = read_file(&path[..plen], &mut buf) {
            say(pamh, &buf[..n]);
        }
    }
}

unsafe extern "C" fn open_session(
    pamh: *mut c_void,
    _flags: c_int,
    args: *mut *const c_char,
) -> c_int {
    let motd = arg(args, b"motd");
    let dir = arg(args, b"motd_dir");
    let mut buf = [0u8; MAX_MOTD];
    if let Some(path) = motd {
        let mut p = [0u8; 192];
        if path.len() < p.len() {
            p[..path.len()].copy_from_slice(path);
            if let Some(n) = read_file(&p[..path.len()], &mut buf) {
                say(pamh, &buf[..n]);
            }
        }
    } else {
        if let Some(n) = read_file(b"/disk/etc/motd", &mut buf) {
            say(pamh, &buf[..n]);
        } else if let Some(n) = read_file(b"/etc/motd", &mut buf) {
            say(pamh, &buf[..n]);
        }
        if let Some(d) = dir {
            if !d.is_empty() {
                show_dir(pamh, d);
            }
        } else {
            show_dir(pamh, b"/disk/etc/motd.d");
            show_dir(pamh, b"/etc/motd.d");
        }
    }
    PAM_SUCCESS
}

unsafe extern "C" fn ok(
    _pamh: *mut c_void,
    _flags: c_int,
    _args: *mut *const c_char,
) -> c_int {
    PAM_SUCCESS
}

#[no_mangle]
pub static FERRUM_PAM_MODULE_MOTD: PamModule = PamModule {
    name: b"pam_motd\0".as_ptr() as *const c_char,
    authenticate: Some(ok),
    setcred: Some(ok),
    acct_mgmt: Some(ok),
    open_session: Some(open_session),
    close_session: Some(ok),
    chauthtok: Some(ok),
};

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    0
}
