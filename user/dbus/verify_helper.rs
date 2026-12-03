//! Spawn `/bin/polkit-verify` (or the test image's `/disk/bin` copy) with the
//! password on a private pipe.  The helper owns the only 31 MiB Argon2 work
//! mapping, so a D-Bus service's 32 MiB native mmap arena is not exhausted by
//! the credential check.  The password never appears in argv/environment.

pub fn verify_via_helper(user: &[u8], password: &[u8]) -> bool {
    for path in [b"/disk/bin/polkit-verify".as_slice(), b"/bin/polkit-verify".as_slice()] {
        let shown = core::str::from_utf8(path).unwrap_or("?");
        let mut fds = [0i32; 2];
        if crate::pipe(&mut fds) < 0 {
            println!("POLKITPROBE-HELPER-PIPE-FAIL path={}", shown);
            return false;
        }
        let argv: [&[u8]; 2] = [b"polkit-verify", user];
        let pid = crate::spawn_ex_flags(path, &argv, &[], fds[0] as isize, -1, -1,
                                        crate::SPAWN_F_EXPLICIT_STDIO);
        crate::close(fds[0] as usize);
        if pid <= 0 {
            crate::close(fds[1] as usize);
            println!("POLKITPROBE-HELPER-SPAWN-FAIL path={} pid={}", shown, pid);
            continue;
        }
        println!("POLKITPROBE-HELPER-SPAWN path={} pid={}", shown, pid);
        let n = crate::write_all(fds[1] as usize, password);
        crate::close(fds[1] as usize);
        println!("POLKITPROBE-HELPER-WRITTEN n={}", n);
        if n != password.len() {
            println!("POLKITPROBE-HELPER-WRITE-FAIL n={} want={}", n,
                     password.len());
            let _ = crate::wait(pid as u32);
            continue;
        }
        println!("POLKITPROBE-HELPER-WAIT");
        let t0 = crate::uptime();
        let status = crate::wait(pid as u32);
        let dt = crate::uptime().saturating_sub(t0);
        println!("POLKITPROBE-HELPER-EXIT status={} dt_ms={}", status, dt);
        if status == 0 {
            return true;
        }
    }
    false
}
