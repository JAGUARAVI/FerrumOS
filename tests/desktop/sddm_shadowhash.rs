// Host helper for the SDDM multi-user gate: produce one Argon2id PHC string
// with exactly the parameters and code the guest `pam_unix` verifies, so the
// second fixture account is a real credential and not a bypass.
//
// Usage: sddm-shadowhash <salt-hex> <password>
// Output: the `$argon2id$...` PHC string on stdout.

#[path = "../../user/auth/mod.rs"]
mod auth;

use auth::argon2;
use auth::phc;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: sddm-shadowhash <salt-hex> <password>");
        std::process::exit(2);
    }
    let salt = hex(&args[1]);
    let password = args[2].as_bytes();
    // Match the shipped seed profile: Argon2id v19, m=31 MiB, t=3, p=1.
    let params = phc::Params { m_kib: 31 * 1024, t: 3, p: 1 };
    let cfg = argon2::Config::new(params.m_kib, params.t, params.p);
    let need = cfg.work_words().expect("work size");
    let mut work = vec![0u64; need];
    let mut out = [0u8; phc::MAX_PHC_LEN];
    let n = phc::hash_password(&mut out, password, &salt, params, &mut work)
        .expect("hash");
    println!("{}", std::str::from_utf8(&out[..n]).expect("phc text"));
}

fn hex(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 2);
    let mut i = 0;
    while i + 1 < b.len() {
        let hi = (b[i] as char).to_digit(16).expect("hex") as u8;
        let lo = (b[i + 1] as char).to_digit(16).expect("hex") as u8;
        out.push(hi << 4 | lo);
        i += 2;
    }
    out
}
