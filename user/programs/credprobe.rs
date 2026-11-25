// credprobe: native credential/authority/session/audit gate (users M1a).
//
// The probe runs from the root shell.  It proves:
//   * `SYS_CRED GET` attaches a Principal + ProcessCred + ThreadCred and
//     reports an immutable audit identity and a root bootstrap authority;
//   * authority derivation is attenuating (rights/scope/expiry subsets) and
//     rejects amplification;
//   * `SYS_CRED SET` applies POSIX id changes, publishes them through the
//     vDSO, and does not allow an unprivileged process to set uid 0 without a
//     live SETUID authority;
//   * an authority survives a setuid change (the process was trusted before
//     dropping) and revocation invalidates it through the epoch;
//   * session create/get/leave and generation invalidation work;
//   * audit append/read is kernel-stamped, root/authority-gated, and reflects
//     kernel credential events;
//   * `SYS_PEERCRED` returns a precise ENOSYS for a valid native AF_UNIX
//     socket until the endpoint table exposes peer credentials.
//
// It intentionally ends as uid 1000 with every authority revoked.  The shell
// is a different process and is unaffected.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn check(name: &str, ok: bool) -> bool {
    if ok {
        println!("  [ok]   {}", name);
    } else {
        println!("  [FAIL] {}", name);
    }
    ok
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("credprobe: native credential/authority M1a");
    let mut ok = true;

    // --- credential GET ---------------------------------------------------
    let mut c = NativeCredV1::zeroed();
    let r = cred_get(&mut c);
    ok &= check(
        "cred get",
        r == 0
            && c.uid == 0
            && c.euid == 0
            && c.audit_id != 0
            && c.principal_id != 0
            && c.authority[0] != 0
            && c.revoke_epoch != 0,
    );
    let root_auth = c.authority[0];
    let audit_id = c.audit_id;
    let principal_id = c.principal_id;
    let epoch0 = c.revoke_epoch;
    println!(
        "credprobe: uid={} euid={} audit={:#x} principal={:#x} epoch={} auth0={:#x}",
        c.uid, c.euid, c.audit_id, c.principal_id, c.revoke_epoch, c.authority[0]
    );

    // --- fixed-size/versioned ABI checks ----------------------------------
    let mut badcred = NativeCredV1::zeroed();
    badcred.version = NATIVE_CRED_VERSION;
    badcred.size = NATIVE_CRED_SIZE - 1;
    let r = unsafe {
        syscall5(
            SYS_CRED,
            CRED_SET,
            &badcred as *const NativeCredV1 as usize,
            0,
            0,
            0,
        )
    };
    ok &= check("cred rejects bad size", r == EINVAL);

    let mut badauth = NativeAuthorityV1::zeroed();
    badauth.version = NATIVE_AUTHORITY_VERSION;
    badauth.size = NATIVE_AUTHORITY_SIZE - 1;
    let r = unsafe {
        syscall2(
            SYS_CRED,
            CRED_DERIVE,
            &mut badauth as *mut NativeAuthorityV1 as usize,
        )
    };
    ok &= check("authority rejects bad size", r == EINVAL);

    let mut badsess = NativeSessionV1::zeroed();
    badsess.version = NATIVE_SESSION_VERSION;
    badsess.size = NATIVE_SESSION_SIZE - 1;
    let r = unsafe {
        syscall5(
            SYS_SESSION,
            SESSION_JOIN,
            &mut badsess as *mut NativeSessionV1 as usize,
            0,
            0,
            0,
        )
    };
    ok &= check("session rejects bad size", r == EINVAL);

    let mut badev = NativeAuditEventV1::zeroed();
    badev.version = NATIVE_AUDIT_VERSION;
    badev.size = NATIVE_AUDIT_SIZE - 1;
    badev.kind = AUDIT_KIND_USER_BASE;
    let r = unsafe {
        syscall5(
            SYS_AUDIT,
            AUDIT_APPEND,
            &mut badev as *mut NativeAuditEventV1 as usize,
            0,
            0,
            0,
        )
    };
    ok &= check("audit rejects bad size", r == EINVAL);

    // --- authority attenuation -------------------------------------------
    let mut a = NativeAuthorityV1::zeroed();
    a.rights_lo = AUTH_RIGHT_VFS_READ | AUTH_RIGHT_VFS_WRITE;
    a.scope_kind = AUTH_SCOPE_ANY;
    let h_read = cred_derive(&mut a, root_auth);
    ok &= check(
        "authority derive subset",
        h_read > 0 && a.handle as isize == h_read && a.epoch == epoch0 as u64,
    );

    let mut bad = NativeAuthorityV1::zeroed();
    bad.rights_lo = AUTH_RIGHT_VFS_EXEC;
    ok &= check(
        "attenuation rejects rights",
        cred_derive(&mut bad, h_read as u32) == EACCES,
    );

    let now = clock_monotonic_ns();
    let mut p = NativeAuthorityV1::zeroed();
    p.rights_lo = AUTH_RIGHT_VFS_READ;
    p.expiry_ns = now.saturating_add(60_000_000_000);
    let h_exp = cred_derive(&mut p, root_auth);
    ok &= check("authority bounded expiry", h_exp > 0);

    let mut long = NativeAuthorityV1::zeroed();
    long.rights_lo = AUTH_RIGHT_VFS_READ;
    long.expiry_ns = now.saturating_add(120_000_000_000);
    ok &= check(
        "attenuation rejects expiry",
        cred_derive(&mut long, h_exp as u32) == EACCES,
    );

    let mut short = NativeAuthorityV1::zeroed();
    short.rights_lo = AUTH_RIGHT_VFS_READ;
    short.expiry_ns = now.saturating_add(30_000_000_000);
    ok &= check(
        "attenuation accepts shorter expiry",
        cred_derive(&mut short, h_exp as u32) > 0,
    );

    let mut past = NativeAuthorityV1::zeroed();
    past.rights_lo = AUTH_RIGHT_VFS_READ;
    // The kernel expiry check uses millisecond-resolution uptime and treats 0
    // as "never expires", so the probe must produce a nonzero timestamp that
    // is also safely behind any TSC extrapolation.  A 500 ms margin plus a
    // nonzero floor covers a probe that runs before one second of uptime.
    past.expiry_ns = now.saturating_sub(500_000_000).max(1);
    ok &= check(
        "expiry in past rejected",
        cred_derive(&mut past, root_auth) == EINVAL,
    );

    let mut scoped = NativeAuthorityV1::zeroed();
    scoped.rights_lo = AUTH_RIGHT_VFS_READ;
    scoped.scope_kind = AUTH_SCOPE_SESSION;
    scoped.scope_id = 7;
    let h_scope = cred_derive(&mut scoped, root_auth);
    ok &= check("authority scoped derive", h_scope > 0);
    let mut narrow = NativeAuthorityV1::zeroed();
    narrow.rights_lo = AUTH_RIGHT_VFS_READ;
    narrow.scope_kind = AUTH_SCOPE_INODE;
    narrow.scope_id = 7;
    ok &= check(
        "attenuation rejects scope",
        cred_derive(&mut narrow, h_scope as u32) == EACCES,
    );

    let mut list = [NativeAuthorityV1::zeroed(); 8];
    let n = cred_list(&mut list);
    let mut listed_read = false;
    if n > 0 {
        for e in &list[..n as usize] {
            if e.handle == h_read as u32 {
                listed_read = true;
            }
        }
    }
    ok &= check("authority list", n >= 5 && listed_read);

    // --- sessions ---------------------------------------------------------
    let mut s = NativeSessionV1::zeroed();
    ok &= check("session absent", session_get(&mut s) == ENOENT);

    let mut s = NativeSessionV1::zeroed();
    s.seat = 1;
    s.flags = SESSION_FLAG_INTERACTIVE;
    let r = session_join(&mut s, 0);
    ok &= check(
        "session create",
        r == 0
            && s.id != 0
            && s.generation != 0
            && s.audit_id == audit_id
            && s.uid == 0
            && s.state == SESSION_ACTIVE,
    );
    let sid = s.id;
    let sgen = s.generation;

    let mut g = NativeSessionV1::zeroed();
    ok &= check(
        "session get",
        session_get(&mut g) == 0
            && g.id == sid
            && g.generation == sgen
            && g.principal_id == principal_id & 0xff,
    );

    ok &= check("session leave", session_leave() == 0);
    let mut gone = NativeSessionV1::zeroed();
    ok &= check("session gone", session_get(&mut gone) == ENOENT);

    let mut s2 = NativeSessionV1::zeroed();
    s2.seat = 1;
    ok &= check(
        "session recreate",
        session_join(&mut s2, 0) == 0 && (s2.id != sid || s2.generation != sgen),
    );
    let _ = session_leave();
    let mut stale = NativeSessionV1::zeroed();
    stale.id = sid;
    stale.generation = sgen;
    ok &= check(
        "session stale generation",
        session_join(&mut stale, 0) == EINVAL,
    );

    // --- audit ------------------------------------------------------------
    let mut ev = NativeAuditEventV1::zeroed();
    ev.kind = AUDIT_KIND_USER_BASE + 7;
    ev.arg0 = 0xC0DE;
    let seq = audit_append(&mut ev, 0);
    ok &= check(
        "audit append",
        seq > 0
            && ev.seq == seq as u64
            && ev.audit_id == audit_id
            && ev.pid == getpid() as u32
            && ev.uid == 0,
    );

    let mut evs = [NativeAuditEventV1::zeroed(); 32];
    let n = audit_read(&mut evs, 0, 0);
    let mut self_seen = false;
    let mut derive_seen = false;
    let mut session_seen = false;
    if n > 0 {
        for e in &evs[..n as usize] {
            if e.seq == seq as u64 && e.arg0 == 0xC0DE && e.audit_id == audit_id {
                self_seen = true;
            }
            if e.kind == AUDIT_KIND_CRED_DERIVE {
                derive_seen = true;
            }
            if e.kind == AUDIT_KIND_SESSION_CREATE {
                session_seen = true;
            }
        }
    }
    ok &= check(
        "audit read/stamp",
        self_seen && derive_seen && session_seen,
    );

    // --- setuid projection and no escalation ------------------------------
    let mut set = NativeCredV1::zeroed();
    set.principal_id = principal_id;
    set.uid = 1000;
    set.euid = 1000;
    set.suid = 1000;
    set.gid = 1000;
    set.egid = 1000;
    set.sgid = 1000;
    set.umask = 0o077;
    set.flags = CRED_SET_UID | CRED_SET_GID | CRED_SET_UMASK;
    ok &= check("cred set ids", cred_set(&set, 0) == 0);

    let mut c1 = NativeCredV1::zeroed();
    ok &= check(
        "cred projection",
        cred_get(&mut c1) == 0
            && c1.uid == 1000
            && c1.euid == 1000
            && c1.fsuid == 1000
            && c1.gid == 1000
            && c1.egid == 1000
            && c1.fsgid == 1000
            && c1.umask == 0o077
            && c1.audit_id == audit_id
            && c1.principal_id == principal_id,
    );
    ok &= check(
        "vdso uid/gid projection",
        getuid() == 1000 && getgid() == 1000,
    );

    let mut esc = NativeCredV1::zeroed();
    esc.principal_id = principal_id;
    esc.uid = 0;
    esc.euid = 0;
    esc.suid = 0;
    esc.flags = CRED_SET_UID;
    ok &= check("cred no escalation", cred_set(&esc, 0) == EACCES);
    ok &= check(
        "attenuated authority cannot setuid",
        cred_set(&esc, h_read as u32) == EACCES,
    );

    // The root authority was acquired before the id drop; it survives the
    // POSIX transition and can restore root.  This is the native model: the
    // process held that authority, so the id change alone did not remove it.
    ok &= check(
        "authority survives setuid",
        cred_set(&esc, root_auth) == 0,
    );
    let mut c2 = NativeCredV1::zeroed();
    ok &= check(
        "authority restored root",
        cred_get(&mut c2) == 0 && c2.euid == 0,
    );

    // Drop again, then revoke.  Revocation must make the previously trusted
    // handle stale while leaving the process unprivileged.
    ok &= check("cred drop again", cred_set(&set, 0) == 0);
    let revoked = cred_revoke(h_read as u32, false);
    ok &= check("authority revoke", revoked >= 0);
    let mut c3 = NativeCredV1::zeroed();
    ok &= check(
        "revocation epoch",
        cred_get(&mut c3) == 0
            && c3.revoke_epoch != epoch0
            && c3.authority == [0; 4]
            && c3.euid == 1000,
    );
    let n = cred_list(&mut list);
    ok &= check("revocation list empty", n == 0);
    ok &= check(
        "revoked root authority fails",
        cred_set(&esc, root_auth) == EACCES,
    );
    ok &= check(
        "revoked read authority fails",
        cred_set(&esc, h_read as u32) == EACCES,
    );
    ok &= check(
        "no escalation after revoke",
        cred_set(&esc, 0) == EACCES,
    );
    let mut boot = NativeAuthorityV1::zeroed();
    boot.rights_lo = AUTH_RIGHT_VFS_READ;
    ok &= check(
        "unprivileged bootstrap denied",
        cred_derive(&mut boot, 0) == EACCES,
    );
    let mut switch = NativeCredV1::zeroed();
    switch.principal_id = principal_id ^ 0x8000_0000;
    ok &= check(
        "principal immutable",
        cred_set(&switch, 0) == EACCES,
    );
    let mut c4 = NativeCredV1::zeroed();
    ok &= check(
        "still unprivileged",
        cred_get(&mut c4) == 0 && c4.euid == 1000,
    );

    // --- denial paths while unprivileged ----------------------------------
    let mut one = [NativeAuditEventV1::zeroed(); 1];
    ok &= check("audit read denied", audit_read(&mut one, 0, 0) == EACCES);
    let mut e2 = NativeAuditEventV1::zeroed();
    e2.kind = AUDIT_KIND_USER_BASE;
    ok &= check("audit append denied", audit_append(&mut e2, 0) == EACCES);
    let mut s3 = NativeSessionV1::zeroed();
    s3.seat = 1;
    ok &= check("session denied", session_join(&mut s3, 0) == EACCES);

    // --- SYS_PEERCRED -----------------------------------------------------
    let mut sp = [0i32; 2];
    let sr = socketpair(AF_UNIX, SOCK_STREAM, 0, &mut sp);
    let mut peer_ok = false;
    if sr == 0 {
        let mut pc = NativePeerCredV1::zeroed();
        peer_ok = peercred(sp[0], &mut pc) == 0
            && pc.pid == getpid() as u32
            && pc.uid == 1000
            && pc.flags & PEER_FLAG_PRINCIPAL != 0
            && pc.audit_id != 0;
        let _ = close(sp[0] as usize);
        let _ = close(sp[1] as usize);
    }
    ok &= check("peercred self identity", peer_ok);
    let mut pc = NativePeerCredV1::zeroed();
    let mut pp = [0i32; 2];
    let pr = pipe(&mut pp);
    let mut peer_inval = false;
    if pr == 0 {
        peer_inval = peercred(pp[0], &mut pc) == EINVAL;
        let _ = close(pp[0] as usize);
        let _ = close(pp[1] as usize);
    }
    ok &= check("peercred non-socket", peer_inval);
    ok &= check("peercred bad fd", peercred(-1, &mut pc) == EBADF);

    if ok {
        println!("CREDPROBE-OK");
        0
    } else {
        println!("CREDPROBE-FAIL");
        1
    }
}
