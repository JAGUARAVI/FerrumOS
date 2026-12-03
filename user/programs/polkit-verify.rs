//! `polkit-verify`: bounded native shadow/Argon2id verification helper.
//!
//! Invoked by `/bin/polkit-agent` (and the test probe) through a private pipe:
//! argv[1] is the account name, stdin carries at most 128 password bytes.  It
//! runs in its own address space so the 31 MiB Argon2 work area does not
//! compete with a D-Bus service heap.  Exit 0 is success; any other status is
//! a denial or an unknown account.  It prints only the account/result, never
//! the password.
//!
//! Usage: polkit-verify USER  (password on stdin)

#![no_std]
#![no_main]

include!("../userlib.rs");

#[path = "../auth/mod.rs"]
mod auth;
#[path = "../authflow.rs"]
mod authflow;

use auth::argon2;
use auth::ct;
use authflow::*;

const MAX_PASSWORD: usize = 128;
const MAX_ACCOUNT: usize = 64;

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let Some(raw) = (unsafe { argv_get(argc, argv, 1) }) else {
        println!("POLKIT-VERIFY result=usage");
        return 2;
    };
    if raw.is_empty() || raw.len() >= MAX_ACCOUNT {
        println!("POLKIT-VERIFY result=bad-user");
        return 2;
    }
    let mut user = [0u8; MAX_ACCOUNT];
    user[..raw.len()].copy_from_slice(raw);
    println!("POLKIT-VERIFY-START user={}",
             core::str::from_utf8(&user[..raw.len()]).unwrap_or("?"));
    let Some(account) = lookup_account(&user[..raw.len()]) else {
        println!("POLKIT-VERIFY result=no-account");
        return 1;
    };
    println!("POLKIT-VERIFY-ACCOUNT ok");
    let mut password = [0u8; MAX_PASSWORD];
    let mut n = 0usize;
    println!("POLKIT-VERIFY-READ-BEGIN");
    while n < password.len() {
        let r = read(0, &mut password[n..]);
        if r < 0 {
            println!("POLKIT-VERIFY result=read-error");
            return 1;
        }
        if r == 0 {
            break;
        }
        n += r as usize;
    }
    println!("POLKIT-VERIFY-READ-DONE n={}", n);
    if n == 0 {
        println!("POLKIT-VERIFY result=empty");
        return 1;
    }
    let cfg = argon2::Config::new(argon2::GUEST_M_KIB, argon2::GUEST_T, argon2::GUEST_P);
    let words = match cfg.work_words() {
        Ok(w) => w,
        Err(_) => {
            ct::wipe_bytes(&mut password);
            println!("POLKIT-VERIFY result=profile");
            return 1;
        }
    };
    println!("POLKIT-VERIFY-MMAP-BEGIN bytes={} t_ms={}", words * 8, uptime());
    let mut mode = "eager";
    let mut addr = mmap(words * 8, PROT_READ | PROT_WRITE);
    if addr <= 0 {
        println!("POLKIT-VERIFY-MMAP-EAGER-FAIL err={}", addr);
        mode = "lazy";
        addr = mmap_lazy(words * 8, PROT_READ | PROT_WRITE);
    }
    if addr <= 0 {
        ct::wipe_bytes(&mut password);
        println!("POLKIT-VERIFY result=nomem mode={} err={}", mode, addr);
        return 1;
    }
    println!("POLKIT-VERIFY-MMAP ok mode={} bytes={} addr={}", mode, words * 8, addr);
    let work = unsafe { core::slice::from_raw_parts_mut(addr as *mut u64, words) };
    println!("POLKIT-VERIFY-ARGON-BEGIN t_ms={}", uptime());
    let state = verify_password(account.name(), &password[..n], work);
    println!("POLKIT-VERIFY-ARGON-DONE t_ms={}", uptime());
    argon2::wipe_work(work);
    ct::wipe_bytes(&mut password);
    munmap(addr as usize, words * 8);
    if verify_ok(state) {
        println!("POLKIT-VERIFY result=ok");
        0
    } else {
        println!("POLKIT-VERIFY result=denied");
        1
    }
}
