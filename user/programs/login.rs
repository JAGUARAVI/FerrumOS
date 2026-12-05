// login: native shadow/Argon2id console login.
//
// Runs from the console shell (the console is unauthenticated root by design;
// login is the explicit way to enter a user identity).  It reads
// `/disk/etc/shadow`, prompts once, creates a kernel session, asks the kernel
// for a fresh login Principal, and execs the account shell with an
// environment built only from the authenticated account and configured
// hostname.  Inherited USER/LOGNAME/HOME/SHELL/HOSTNAME are never trusted.
//
// Authentication and account policy run through `/etc/pam.d/login` via
// `/bin/pam-auth` when it is present (securetty, faillock, shadow, nologin,
// plus pam_systemd's logind session for the session hold).  The built-in
// shadow verifier remains as the fallback for a recovery image without the
// PAM stack.
//
// Honest gaps: /etc is still the read-only initrd (auth uses /disk/etc), the
// native ABI has no fsync and no chdir, and there is no utmp/wtmp or VT.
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

/// `pam_authenticate` + `pam_acct_mgmt` (+ the session hold) for `login`.
///
/// `None` means the worker is absent, so the caller uses the built-in shadow
/// verifier.  A present worker that rejects is final: falling back would
/// bypass securetty, faillock and `/etc/nologin`.
fn pam_login_auth(account: &Account, password: &[u8]) -> Option<Result<PamResult, (u32, &'static str)>> {
    let fd = open(b"/disk/bin/pam-auth", O_RDONLY);
    if fd < 0 {
        return None;
    }
    close(fd as usize);
    let res = run_pam(b"AUTHHEX", b"login", account.name(), password, b"", b"console", true);
    if res.ok {
        Some(Ok(res))
    } else if res.code == 0 && res.message_len == 0 {
        None
    } else {
        Some(Err((res.code, pam_strerror(res.code))))
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut name = [0u8; MAX_ACCOUNT];
    let n = if argc > 1 {
        match unsafe { argv_get(argc, argv, 1) } {
            Some(s) if !s.is_empty() => {
                let k = s.len().min(name.len());
                name[..k].copy_from_slice(&s[..k]);
                k
            }
            _ => 0,
        }
    } else {
        write_all(1, b"login: ");
        read_line_plain(&mut name)
    };
    if n == 0 {
        println!("login: empty user name");
        return 1;
    }
    let Some(account) = lookup_account(&name[..n]) else {
        println!("login: unknown user");
        return 1;
    };

    let mut password = [0u8; MAX_PASSWORD];
    let pn = read_password(b"Password: ", &mut password);

    let mut pam_session: Option<PamResult> = None;
    match pam_login_auth(&account, &password[..pn]) {
        Some(Ok(res)) => {
            ct::wipe_bytes(&mut password);
            pam_session = Some(res);
        }
        Some(Err((_code, text))) => {
            ct::wipe_bytes(&mut password);
            audit_note(AUDIT_LOGIN_FAIL, account.uid, 1);
            println!("login: {}", text);
            return 1;
        }
        None => {
            // No PAM worker: the built-in shadow verifier.
            let cfg = argon2::Config::new(argon2::GUEST_M_KIB, argon2::GUEST_T, argon2::GUEST_P);
            let words = match cfg.work_words() {
                Ok(w) => w,
                Err(_) => {
                    println!("login: invalid hash profile");
                    return 1;
                }
            };
            let addr = mmap(words * 8, PROT_READ | PROT_WRITE);
            if addr <= 0 {
                println!("login: cannot allocate hash work area");
                return 1;
            }
            let work = unsafe { core::slice::from_raw_parts_mut(addr as *mut u64, words) };
            let state = verify_password(account.name(), &password[..pn], work);
            argon2::wipe_work(work);
            ct::wipe_bytes(&mut password);
            munmap(addr as usize, words * 8);
            if !verify_ok(state) {
                audit_note(AUDIT_LOGIN_FAIL, account.uid, 1);
                println!("login: {}", auth_error(state));
                return 1;
            }
        }
    }

    // The kernel only lets a privileged identity create a session; create it
    // here and let `CRED_SET_PRINCIPAL` rebind it to the authenticated user.
    if !start_session(0) {
        println!("login: cannot create session");
        return 1;
    }
    let mut groups = [0u32; 16];
    let ng = group_gids(account.name(), account.gid, &mut groups);
    audit_note(AUDIT_LOGIN_OK, account.uid, ng as u32);
    let rc = switch_to_login(&account, &groups[..ng]);
    if rc != 0 {
        println!("login: credential transition refused ({})", Dec(rc as i64));
        if let Some(mut held) = pam_session {
            release(&mut held);
        }
        return 1;
    }
    // The worker's PAM session (and pam_systemd's logind record) stays open
    // across the exec: the request pipe is inherited by the account shell, so
    // the worker sees EOF and closes the session when the shell and its
    // descendants exit.  Releasing here would close the record immediately.
    let _ = &pam_session;
    if let Some(mut held) = pam_session.take() {
        // `exec_shell` never returns; leak the pipe deliberately so the
        // session outlives this image.
        core::mem::forget(held);
    }
    let mut host = [0u8; 128];
    let hn = hostname(&mut host);
    exec_shell(&account, &host[..hn], b"-sh")
}
