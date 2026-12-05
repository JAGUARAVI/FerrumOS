// Host fixture generator for the writable `/disk/etc` auth seed.
//
// This is a *test fixture*, not a production credential database: every
// account in the image uses the documented test password `ferrum` and fixed
// salts so the image is reproducible.  Real `passwd` runs generate a fresh
// CSPRNG salt in the guest.
//
// Build/run: rustc --edition 2021 -O tests/auth/seed.rs -o build/auth-seed
//            build/auth-seed --out build/auth-etc
//
// Output:
//   etc/passwd   0644 root:root (root, ferrum, expired, pwexpired)
//   etc/group    0644 root:root
//   etc/shadow   0600 root:root (Argon2id v19, m=31 MiB, t=3, p=1)
//   etc/hostname 0644 root:root
//   etc/pam.d/{login,su,passwd,sshd,ferrum-dm,pamtest,...} 0644
//   etc/security/{limits.conf,securetty}, etc/{environment,login.defs,motd}
//   var/mail/ferrum 0664, var/log/lastlog 0644

#[path = "../../user/auth/mod.rs"]
mod auth;

use auth::argon2;
use auth::phc;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;

const PASSWORD: &[u8] = b"ferrum";
const LAST_CHANGE: u32 = 20_000; // fixed fixture date; max=99999 has no expiry

const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n\
ferrum:x:1000:1000:FerrumOS user:/home/ferrum:/bin/sh\n\
expired:x:1001:1001:Expired test account:/home/expired:/bin/sh\n\
pwexpired:x:1002:1002:Password-expired test account:/home/pwexpired:/bin/sh\n\
blocked:x:1003:1003:Blocked test account:/home/blocked:/bin/sh\n\
newuser:x:1004:1004:Never logged in before:/home/newuser:/bin/sh\n";
const GROUP: &str = "root:x:0:\n\
ferrum:x:1000:ferrum\n\
expired:x:1001:\n\
pwexpired:x:1002:\n\
blocked:x:1003:\n\
newuser:x:1004:\n\
wheel:x:10:ferrum,root\n\
floppy:x:25:\n\
audio:x:29:ferrum\n\
admins:x:1005:ferrum\n";
const HOSTNAME: &str = "ferrum\n";

struct Hash {
    text: [u8; phc::MAX_PHC_LEN],
    len: usize,
}

fn make_hash(salt: &[u8]) -> Hash {
    // Match the guest verification profile exactly (31 MiB under TCG); a
    // 64 MiB fixture hash would exceed the guest work area and make login fail
    // with WorkTooSmall before any password is checked.
    let cfg = argon2::Config::new(
        argon2::GUEST_M_KIB,
        argon2::GUEST_T,
        argon2::GUEST_P,
    );
    let words = cfg.work_words().expect("valid argon2 profile");
    let mut work = vec![0u64; words];
    let params = phc::Params {
        m_kib: argon2::GUEST_M_KIB,
        t: argon2::GUEST_T,
        p: argon2::GUEST_P,
    };
    let mut text = [0u8; phc::MAX_PHC_LEN];
    let len = phc::hash_password(&mut text, PASSWORD, salt, params, &mut work)
        .expect("argon2id hash");
    argon2::wipe_work(&mut work);
    Hash { text, len }
}

fn write_mode(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    fs::write(path, data)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut out = PathBuf::from("build/auth-etc");
    while let Some(a) = args.next() {
        match a.as_str() {
            "--out" => {
                out = PathBuf::from(args.next().unwrap_or_else(|| {
                    eprintln!("auth-seed: --out needs a directory");
                    process::exit(2);
                }))
            }
            _ => {
                eprintln!("auth-seed: unknown argument {a}");
                process::exit(2);
            }
        }
    }
    let etc = out.join("etc");
    if let Err(e) = fs::create_dir_all(etc.join("pam.d")) {
        eprintln!("auth-seed: {}: {e}", etc.display());
        process::exit(1);
    }
    let root = make_hash(b"ferrum-root-salt");
    let user = make_hash(b"ferrum-user-salt");
    let expired = make_hash(b"ferrum-expired-salt");
    let pwexpired = make_hash(b"ferrum-pwexpired-salt");
    let blocked = make_hash(b"ferrum-blocked-salt");
    let newuser = make_hash(b"ferrum-newuser-salt");
    let shadow = format!(
        "root:{}:{LAST_CHANGE}:0:99999:7:::\n\
ferrum:{}:{LAST_CHANGE}:0:99999:7:::\n\
expired:{}:{LAST_CHANGE}:0:99999:7::20005:\n\
pwexpired:{}:{LAST_CHANGE}:0:1:7:::\n\
blocked:{}:{LAST_CHANGE}:0:99999:7:::\n\
newuser:{}:{LAST_CHANGE}:0:99999:7:::\n",
        std::str::from_utf8(&root.text[..root.len]).unwrap(),
        std::str::from_utf8(&user.text[..user.len]).unwrap(),
        std::str::from_utf8(&expired.text[..expired.len]).unwrap(),
        std::str::from_utf8(&pwexpired.text[..pwexpired.len]).unwrap(),
        std::str::from_utf8(&blocked.text[..blocked.len]).unwrap(),
        std::str::from_utf8(&newuser.text[..newuser.len]).unwrap(),
    );
    let files: [(&str, &[u8], u32); 3] = [
        ("passwd", PASSWD.as_bytes(), 0o644),
        ("group", GROUP.as_bytes(), 0o644),
        ("shadow", shadow.as_bytes(), 0o600),
    ];
    for (name, data, mode) in files {
        let p = etc.join(name);
        if let Err(e) = write_mode(&p, data, mode) {
            eprintln!("auth-seed: {}: {e}", p.display());
            process::exit(1);
        }
    }
    let pam: [(&str, &str); 29] = [
        ("login", include_str!("../pam/pam.d/login")),
        ("su", include_str!("../pam/pam.d/su")),
        ("passwd", include_str!("../pam/pam.d/passwd")),
        ("sshd", include_str!("../pam/pam.d/sshd")),
        ("ferrum-dm", include_str!("../pam/pam.d/ferrum-dm")),
        ("ferrum-dm-x11", include_str!("../pam/pam.d/ferrum-dm-x11")),
        ("ferrum-sddm", include_str!("../pam/pam.d/ferrum-sddm")),
        ("pamtest", include_str!("../pam/pam.d/pamtest")),
        ("ferrum-auth", include_str!("../pam/pam.d/ferrum-auth")),
        ("ferrum-account", include_str!("../pam/pam.d/ferrum-account")),
        ("ferrum-password", include_str!("../pam/pam.d/ferrum-password")),
        ("pamlock", include_str!("../pam/pam.d/pamlock")),
        ("pamtty", include_str!("../pam/pam.d/pamtty")),
        ("pambad", include_str!("../pam/pam.d/pambad")),
        ("pamdeny", include_str!("../pam/pam.d/pamdeny")),
        ("pampermit", include_str!("../pam/pam.d/pampermit")),
        ("common-auth", include_str!("../pam/pam.d/common-auth")),
        ("common-account", include_str!("../pam/pam.d/common-account")),
        ("common-password", include_str!("../pam/pam.d/common-password")),
        ("common-session", include_str!("../pam/pam.d/common-session")),
        ("gdm-password", include_str!("../pam/pam.d/gdm-password")),
        ("sddm", include_str!("../pam/pam.d/sddm")),
        ("ferrum-sddm", include_str!("../pam/pam.d/ferrum-sddm")),
        ("polkit-1", include_str!("../pam/pam.d/polkit-1")),
        ("pamaccess", include_str!("../pam/pam.d/pamaccess")),
        ("pamtime", include_str!("../pam/pam.d/pamtime")),
        ("pamgroup", include_str!("../pam/pam.d/pamgroup")),
        ("pamhomedir", include_str!("../pam/pam.d/pamhomedir")),
        ("pamknown", include_str!("../pam/pam.d/pamknown")),
    ];
    // These are kept separate because the list above is at its bound.
    let pam_extra: [(&str, &str); 6] = [
        ("pamnologin", include_str!("../pam/pam.d/pamnologin")),
        ("pamdelay", include_str!("../pam/pam.d/pamdelay")),
        ("pamjump", include_str!("../pam/pam.d/pamjump")),
        ("pamjumpbad", include_str!("../pam/pam.d/pamjumpbad")),
        ("pamsubstack", include_str!("../pam/pam.d/pamsubstack")),
        ("pamhist", include_str!("../pam/pam.d/pamhist")),
    ];
    for (name, data) in pam {
        let p = etc.join("pam.d").join(name);
        if let Err(e) = write_mode(&p, data.as_bytes(), 0o644) {
            eprintln!("auth-seed: {}: {e}", p.display());
            process::exit(1);
        }
    }
    for (name, data) in pam_extra {
        let p = etc.join("pam.d").join(name);
        if let Err(e) = write_mode(&p, data.as_bytes(), 0o644) {
            eprintln!("auth-seed: {}: {e}", p.display());
            process::exit(1);
        }
    }
    let security = etc.join("security");
    if let Err(e) = fs::create_dir_all(&security) {
        eprintln!("auth-seed: {}: {e}", security.display());
        process::exit(1);
    }
    for (path, data) in [
        (security.join("limits.conf"), include_str!("../pam/limits.conf")),
        (security.join("securetty"), include_str!("../pam/securetty")),
        (security.join("access.conf"), include_str!("../pam/access.conf")),
        (security.join("time.conf"), include_str!("../pam/time.conf")),
        (security.join("group.conf"), include_str!("../pam/group.conf")),
        (etc.join("login.defs"), include_str!("../pam/login.defs")),
        (etc.join("environment"), include_str!("../pam/environment")),
        (etc.join("motd"), include_str!("../pam/motd")),
    ] {
        if let Err(e) = write_mode(&path, data.as_bytes(), 0o644) {
            eprintln!("auth-seed: {}: {e}", path.display());
            process::exit(1);
        }
    }
    let limits_d = security.join("limits.d");
    if let Err(e) = fs::create_dir_all(&limits_d) {
        eprintln!("auth-seed: {}: {e}", limits_d.display());
        process::exit(1);
    }
    {
        let p = limits_d.join("10-nofile.conf");
        if let Err(e) = write_mode(&p, include_str!("../pam/limits.d-nofile.conf").as_bytes(), 0o644) {
            eprintln!("auth-seed: {}: {e}", p.display());
            process::exit(1);
        }
    }
    // A skeleton directory proves pam_mkhomedir copies real files.
    let skel = etc.join("skel");
    if let Err(e) = fs::create_dir_all(&skel) {
        eprintln!("auth-seed: {}: {e}", skel.display());
        process::exit(1);
    }
    {
        let p = skel.join(".profile");
        if let Err(e) = write_mode(&p, b"# FerrumOS skeleton profile\nexport FERRUM_SKEL=1\n", 0o644) {
            eprintln!("auth-seed: {}: {e}", p.display());
            process::exit(1);
        }
    }
    let p = etc.join("hostname");
    if let Err(e) = write_mode(&p, HOSTNAME.as_bytes(), 0o644) {
        eprintln!("auth-seed: {}: {e}", p.display());
        process::exit(1);
    }
    let var = out.join("var");
    for (dir, path, data, mode) in [
        ("mail", "mail/ferrum", include_str!("../pam/mail-ferrum"), 0o664),
        ("log", "log/lastlog", include_str!("../pam/lastlog"), 0o644),
    ] {
        let d = var.join(dir);
        if let Err(e) = fs::create_dir_all(&d) {
            eprintln!("auth-seed: {}: {e}", d.display());
            process::exit(1);
        }
        let p = var.join(path);
        if let Err(e) = write_mode(&p, data.as_bytes(), mode) {
            eprintln!("auth-seed: {}: {e}", p.display());
            process::exit(1);
        }
    }
    println!(
        "auth-seed: {} (shadow {} bytes, argon2id m={} t={} p={}, test password documented)",
        etc.display(),
        shadow.len(),
        argon2::GUEST_M_KIB,
        argon2::GUEST_T,
        argon2::GUEST_P,
    );
}
