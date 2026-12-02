//! Spawn `/bin/polkit-verify` (or the test image's `/disk/bin` copy) with the
//! password on a private pipe.  The helper owns the only 31 MiB Argon2 work
//! mapping, so a D-Bus service's 32 MiB native mmap arena is not exhausted by
//! the credential check.  The password never appears in argv/environment.

pub fn verify_via_helper(user: &[u8], password: &[u8]) -> bool {
    for path in [b"/disk/bin/polkit-verify".as_slice(), b"/bin/polkit-verify".as_slice()] {
        let mut fds = [0i32; 2];
        if crate::pipe(&mut fds) < 0 {
            return false;
        }
        let argv: [&[u8]; 2] = [b"polkit-verify", user];
        let pid = crate::spawn_ex(path, &argv, &[], fds[0] as isize, -1, -1);
        crate::close(fds[0] as usize);
        if pid <= 0 {
            crate::close(fds[1] as usize);
            continue;
        }
        let n = crate::write_all(fds[1] as usize, password);
        crate::close(fds[1] as usize);
        if n != password.len() {
            let _ = crate::wait(pid as u32);
            continue;
        }
        let status = crate::wait(pid as u32);
        if status == 0 {
            return true;
        }
    }
    false
}
