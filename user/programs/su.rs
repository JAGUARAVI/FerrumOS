// su: switch to another account after PAM authentication.
//
// `/disk/bin/su` is seeded 04755 root:root; the native exec transition applies
// the setuid bit (the VFS `nosuid` policy and no_new_privs suppress it).  The
// immutable login Principal is deliberately kept: only `login` creates a new
// login identity, matching the Linux loginuid/`su` distinction.
//
// Policy comes from `/etc/pam.d/su` through `/bin/pam-auth`, the same worker
// the display manager uses.  That makes the faillock/quality/account rules in
// that file real for su rather than a parallel shadow check.  The direct
// shadow verifier remains as the fallback when the PAM stack cannot be
// loaded (for example a minimal recovery image without /bin/pam-auth).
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
use authflow::*;

const MAX_PASSWORD: usize = 128;

/// Verify `password` for `account` through `/etc/pam.d/su`.
///
/// Returns `Ok(())` only when the PAM auth+account stack accepts.  A missing
/// worker returns `None` so the caller can fall back to the built-in verifier;
/// a present worker that rejects is a hard failure (`Err`), never a fallback:
/// that would bypass faillock and account policy.
fn pam_su_auth(account: &Account, password: &[u8]) -> Option<Result<(), (u32, &'static str)>> {
    if open(b"/disk/bin/pam-auth", O_RDONLY) < 0 {
        return None;
    }
    let res = run_pam(b"AUTHHEX", b"su", account.name(), password, b"", b"console", false);
    if res.ok {
        Some(Ok(()))
    } else if res.code == 0 && res.message_len == 0 {
        // The worker itself failed to start; treat it as absent so the
        // built-in path still works on a stripped image.
        None
    } else {
        Some(Err((res.code, pam_strerror(res.code))))
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut target = [0u8; MAX_ACCOUNT];
    let tn = if argc > 1 {
        match unsafe { argv_get(argc, argv, 1) } {
            Some(s) if s.starts_with(b"-") => 0,
            Some(s) if !s.is_empty() => {
                let n = s.len().min(target.len());
                target[..n].copy_from_slice(&s[..n]);
                n
            }
            _ => 0,
        }
    } else {
        0
    };
    let tname: &[u8] = if tn == 0 { b"root" } else { &target[..tn] };
    let Some(account) = lookup_account(tname) else {
        println!("su: unknown user");
        return 1;
    };
    let mut me = NativeCredV1::zeroed();
    if cred_get(&mut me) != 0 {
        println!("su: cannot read credentials");
        return 1;
    }
    // A non-root real caller must authenticate even though the setuid image
    // gives the process euid 0.  Root (real uid 0) may switch without a
    // password; su to the caller's own account is likewise pointless to gate.
    let needs_password = me.uid != 0 && me.uid != account.uid;
    if needs_password {
        let mut password = [0u8; MAX_PASSWORD];
        let pn = read_password(b"Password: ", &mut password);
        match pam_su_auth(&account, &password[..pn]) {
            Some(Ok(())) => {}
            Some(Err((code, text))) => {
                ct::wipe_bytes(&mut password);
                audit_note(AUDIT_SU_FAIL, account.uid, me.uid);
                if code == 10 {
                    println!("su: unknown account");
                } else {
                    println!("su: {}", text);
                }
                return 1;
            }
            None => {
                // No PAM worker: the built-in shadow verifier, as before.
                let cfg = argon2::Config::new(
                    argon2::GUEST_M_KIB,
                    argon2::GUEST_T,
                    argon2::GUEST_P,
                );
                let words = match cfg.work_words() {
                    Ok(w) => w,
                    Err(_) => {
                        println!("su: invalid hash profile");
                        return 1;
                    }
                };
                let addr = mmap(words * 8, PROT_READ | PROT_WRITE);
                if addr <= 0 {
                    println!("su: cannot allocate hash work area");
                    return 1;
                }
                let work = unsafe { core::slice::from_raw_parts_mut(addr as *mut u64, words) };
                let state = verify_password(account.name(), &password[..pn], work);
                argon2::wipe_work(work);
                ct::wipe_bytes(&mut password);
                munmap(addr as usize, words * 8);
                if !verify_ok(state) {
                    audit_note(AUDIT_SU_FAIL, account.uid, me.uid);
                    println!("su: {}", auth_error(state));
                    return 1;
                }
            }
        }
    }
    let mut groups = [0u32; 16];
    let ng = group_gids(account.name(), account.gid, &mut groups);
    audit_note(AUDIT_SU_OK, account.uid, me.uid);
    if switch_to_uid(&account, &groups[..ng]) != 0 {
        println!("su: credential transition refused");
        return 1;
    }
    let mut host = [0u8; 128];
    let hn = hostname(&mut host);
    exec_shell(&account, &host[..hn], b"-su")
}
