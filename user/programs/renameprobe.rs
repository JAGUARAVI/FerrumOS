// renameprobe: native SYS_RENAME on the memfs /tmp and FerrumFS /disk.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn read_back(path: &[u8], want: &[u8]) -> bool {
    let fd = open(path, 0);
    if fd < 0 {
        return false;
    }
    let mut buf = [0u8; 64];
    let n = read(fd as usize, &mut buf);
    close(fd as usize);
    n == want.len() as isize && &buf[..n as usize] == want
}

fn gone(path: &[u8]) -> bool {
    let fd = open(path, 0);
    if fd < 0 {
        true
    } else {
        close(fd as usize);
        false
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut fail = 0;

    // Memfs: same-directory rename.
    let old = b"/tmp/renameprobe-old";
    let new = b"/tmp/renameprobe-new";
    let _ = unlink(old);
    let _ = unlink(new);
    let want = b"rename-native-ok";
    if write_file(old, want) != want.len() as isize {
        println!("RENAMEPROBE tmp write failed");
        fail += 1;
    }
    let r = rename(old, new);
    if r != 0 {
        println!("RENAMEPROBE tmp rename -> {}", Dec(r as i64));
        fail += 1;
    }
    if !read_back(new, b"rename-native-ok") {
        println!("RENAMEPROBE tmp readback failed");
        fail += 1;
    }
    if !gone(old) {
        println!("RENAMEPROBE tmp old name still exists");
        fail += 1;
    }

    // FerrumFS: same-directory rename, content must survive.
    let dold = b"/disk/renameprobe-old.txt";
    let dnew = b"/disk/renameprobe-new.txt";
    let _ = unlink(dold);
    let _ = unlink(dnew);
    let dwant = b"rename-ferrumfs-ok";
    if write_file(dold, dwant) != dwant.len() as isize {
        println!("RENAMEPROBE disk write failed");
        fail += 1;
    }
    let r = rename(dold, dnew);
    if r != 0 {
        println!("RENAMEPROBE disk rename -> {}", Dec(r as i64));
        fail += 1;
    }
    if !read_back(dnew, b"rename-ferrumfs-ok") {
        println!("RENAMEPROBE disk readback failed");
        fail += 1;
    }
    if !gone(dold) {
        println!("RENAMEPROBE disk old name still exists");
        fail += 1;
    }

    if fail == 0 {
        println!("RENAMEPROBE OK");
        0
    } else {
        println!("RENAMEPROBE FAIL {}", Dec(fail as i64));
        1
    }
}
