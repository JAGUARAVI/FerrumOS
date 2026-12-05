// passwd: bounded shadow password change.
//
// `/disk/bin/passwd` is seeded 04755 root:root.  A non-root real caller must
// present the old password; real root may reset any account.  The new hash is
// Argon2id (m=31 MiB, t=3, p=1 in this TCG-tested profile, a fresh 16-byte
// CSPRNG salt) and is written through `shadow.tmp` + rename at 0600 root:root.
// The native ABI has no fsync, so this is not a power-loss durability claim.
//
// Password policy (`/etc/pam.d/passwd`: pam_pwquality's length/difok rules and
// pam_unix's `remember=N`) runs through `/bin/pam-auth` when it is present;
// the tool falls back to its own Argon2id writer on an image without the PAM
// stack so `passwd` still works in recovery.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[path = "../auth/mod.rs"]
mod auth;
#[path = "../authflow.rs"]
mod authflow;
include!("../pam/client.rs");

use auth::argon2;
use auth::ct;
use auth::phc;
use authflow::*;

const MAX_PASSWORD: usize = 128;

/// True when `/bin/pam-auth` exists (the full PAM policy is available).
fn have_pam_worker() -> bool {
    let fd = open(b"/disk/bin/pam-auth", O_RDONLY);
    if fd < 0 {
        return false;
    }
    close(fd as usize);
    true
}

/// Ask the PAM worker to change the password.  Returns `None` when the worker
/// is absent (fall back to the built-in writer), `Some(Ok(()))` on success and
/// `Some(Err((code, text)))` when policy rejected the change.
fn pam_change(account: &Account, old: &[u8], new: &[u8]) -> Option<Result<(), (u32, &'static str)>> {
    if !have_pam_worker() {
        return None;
    }
    let res = run_pam(b"CHPASS", b"passwd", account.name(), old, new, b"console", false);
    if res.ok {
        Some(Ok(()))
    } else if res.code == 0 && res.message_len == 0 {
        None
    } else {
        Some(Err((res.code, pam_strerror(res.code))))
    }
}

fn alloc_work() -> Option<(*mut u64, usize, usize)> {
    let cfg = argon2::Config::new(argon2::GUEST_M_KIB, argon2::GUEST_T, argon2::GUEST_P);
    let words = cfg.work_words().ok()?;
    let bytes = words * 8;
    let addr = mmap(bytes, PROT_READ | PROT_WRITE);
    if addr <= 0 {
        return None;
    }
    Some((addr as *mut u64, words, bytes))
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut me = NativeCredV1::zeroed();
    if cred_get(&mut me) != 0 {
        println!("passwd: cannot read credentials");
        return 1;
    }
    let account = if argc > 1 {
        let Some(name) = (unsafe { argv_get(argc, argv, 1) }) else {
            println!("passwd: bad argument");
            return 1;
        };
        match lookup_account(name) {
            Some(a) => a,
            None => {
                println!("passwd: unknown user");
                return 1;
            }
        }
    } else {
        match lookup_account_by_uid(me.uid) {
            Some(a) => a,
            None => {
                println!("passwd: no account for uid");
                return 1;
            }
        }
    };
    if me.euid != 0 && account.uid != me.uid {
        println!("passwd: permission denied");
        return 1;
    }

    let Some((work_ptr, words, bytes)) = alloc_work() else {
        println!("passwd: cannot allocate hash work area");
        return 1;
    };
    let work = unsafe { core::slice::from_raw_parts_mut(work_ptr, words) };

    let mut old = [0u8; MAX_PASSWORD];
    let mut on = 0usize;
    if me.uid != 0 {
        on = read_password(b"Current password: ", &mut old);
        let state = verify_password(account.name(), &old[..on], work);
        if !verify_ok(state) {
            ct::wipe_bytes(&mut old);
            println!("passwd: {}", auth_error(state));
            argon2::wipe_work(work);
            munmap(work_ptr as usize, bytes);
            return 1;
        }
    }

    let mut new1 = [0u8; MAX_PASSWORD];
    let mut new2 = [0u8; MAX_PASSWORD];
    let n1 = read_password(b"New password: ", &mut new1);
    let n2 = read_password(b"Retype new password: ", &mut new2);
    if n1 == 0 || n1 != n2 || new1[..n1] != new2[..n2] {
        ct::wipe_bytes(&mut new1);
        ct::wipe_bytes(&mut new2);
        ct::wipe_bytes(&mut old);
        println!("passwd: passwords do not match");
        argon2::wipe_work(work);
        munmap(work_ptr as usize, bytes);
        return 1;
    }
    // The PAM stack owns policy (quality, reuse) and writes the token through
    // pam_unix, so its own hashing must not run alongside the built-in one.
    match pam_change(&account, &old[..on], &new1[..n1]) {
        Some(Ok(())) => {
            ct::wipe_bytes(&mut old);
            ct::wipe_bytes(&mut new1);
            ct::wipe_bytes(&mut new2);
            argon2::wipe_work(work);
            munmap(work_ptr as usize, bytes);
            audit_note(AUDIT_PASSWD, account.uid, me.uid);
            println!("passwd: password updated");
            return 0;
        }
        Some(Err((_code, text))) => {
            ct::wipe_bytes(&mut old);
            ct::wipe_bytes(&mut new1);
            ct::wipe_bytes(&mut new2);
            argon2::wipe_work(work);
            munmap(work_ptr as usize, bytes);
            println!("passwd: {}", text);
            return 1;
        }
        None => {
            // No PAM worker: fall through to the built-in Argon2id writer.
        }
    }
    ct::wipe_bytes(&mut old);
    let mut phc_buf = [0u8; phc::MAX_PHC_LEN];
    let hash = hash_new_password(&new1[..n1], work, &mut phc_buf);
    argon2::wipe_work(work);
    munmap(work_ptr as usize, bytes);
    ct::wipe_bytes(&mut new1);
    ct::wipe_bytes(&mut new2);
    let Some(hn) = hash else {
        println!("passwd: hashing failed");
        return 1;
    };
    if !update_shadow(account.name(), &phc_buf[..hn]) {
        println!("passwd: shadow update failed");
        return 1;
    }
    ct::wipe_bytes(&mut phc_buf[..hn]);
    audit_note(AUDIT_PASSWD, account.uid, me.uid);
    println!("passwd: password updated");
    0
}
