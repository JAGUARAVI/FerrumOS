// shadowprobe: native self-test for the FerrumOS shadow/auth primitives.
//
// This is a primitives probe, not login.  It proves the clean-room
// BLAKE2b/Argon2id vectors, PHC round-trip/verify, shadow lock/expiry rules,
// strict parsing and a guest tmp+rename update.  The native ABI has no
// fsync/directory-fsync, so the guest update is *not* crash-durable evidence;
// FFS2 COW metadata is the current backstop.  The integrated image's
// login/su/passwd use these primitives; they are exercised separately by
// `/bin/authpty` and `make test-auth`.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[path = "../auth/mod.rs"]
mod auth;

use auth::argon2;
use auth::blake2b;
use auth::phc;
use auth::shadow;

const PASSWORD: &[u8] = b"ferrum-shadow-test";
const TEST_SALT: &[u8; 16] = b"ferrum-salt-0001";

struct TestHash {
    buf: [u8; phc::MAX_PHC_LEN],
    len: usize,
}

struct Harness {
    passed: usize,
    failed: usize,
}

impl Harness {
    fn check(&mut self, name: &str, ok: bool) {
        if ok {
            self.passed += 1;
            println!("  PASS {}", name);
        } else {
            self.failed += 1;
            println!("  FAIL {}", name);
        }
    }
}

fn hex_eq(bytes: &[u8], hex: &[u8]) -> bool {
    if bytes.len() * 2 != hex.len() {
        return false;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, &b) in bytes.iter().enumerate() {
        if HEX[(b >> 4) as usize] != hex[i * 2]
            || HEX[(b & 0xf) as usize] != hex[i * 2 + 1]
        {
            return false;
        }
    }
    true
}

fn read_file(path: &[u8], out: &mut [u8]) -> usize {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return 0;
    }
    let mut n = 0usize;
    while n < out.len() {
        let r = read(fd as usize, &mut out[n..]);
        if r <= 0 {
            break;
        }
        n += r as usize;
    }
    close(fd as usize);
    n
}

/// Monotonic milliseconds through the explicit native syscall (not the vDSO
/// ring-3 extrapolation) so the recorded Argon2 cost is also a small check of
/// the syscall clock path.
fn mono_ms() -> Option<u64> {
    let mut ts = Timespec::zeroed();
    if clock_gettime(CLOCK_MONOTONIC, &mut ts) != 0 {
        return None;
    }
    let sec = if ts.tv_sec > 0 { ts.tv_sec as u64 } else { 0 };
    let nsec = if ts.tv_nsec > 0 { ts.tv_nsec as u64 } else { 0 };
    Some(sec.saturating_mul(1000).saturating_add(nsec / 1_000_000))
}

fn blake2b_checks(h: &mut Harness) {
    let mut out = [0u8; 64];
    let ok = blake2b::hash(&mut out, b"abc").is_ok()
        && hex_eq(
            &out,
            b"ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923",
        );
    h.check("BLAKE2b-512 RFC 7693 \"abc\"", ok);

    let mut empty = [0u8; 64];
    let ok = blake2b::hash(&mut empty, b"").is_ok()
        && hex_eq(
            &empty,
            b"786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce",
        );
    h.check("BLAKE2b-512 empty", ok);

    // Streaming must equal one-shot across block boundaries.
    let mut long = [0u8; 400];
    for (i, b) in long.iter_mut().enumerate() {
        *b = (i * 7 + 3) as u8;
    }
    let mut one = [0u8; 64];
    let mut streamed = [0u8; 64];
    let mut st = match blake2b::Blake2b::new(64) {
        Ok(s) => s,
        Err(_) => {
            h.check("BLAKE2b streaming == one-shot", false);
            return;
        }
    };
    for chunk in long.chunks(17) {
        st.update(chunk);
    }
    let ok = blake2b::hash(&mut one, &long).is_ok()
        && st.finalize(&mut streamed).is_ok()
        && one == streamed;
    h.check("BLAKE2b streaming == one-shot", ok);
}

fn argon2_rfc_checks(h: &mut Harness) {
    // RFC 9106 section 5.3 Argon2id vector: m=32 KiB, t=3, p=4,
    // password/salt/secret/ad = 0x01*32 / 0x02*16 / 0x03*8 / 0x04*12.
    let password = [1u8; 32];
    let salt = [2u8; 16];
    let secret = [3u8; 8];
    let ad = [4u8; 12];
    let cfg = argon2::Config::new(32, 3, 4);
    let words = cfg.work_words().unwrap_or(0);
    let mut memory = [0u64; 32 * 128];
    let mut tag = [0u8; 32];
    let ok = words == memory.len()
        && argon2::argon2id(
            &mut tag,
            &password,
            &salt,
            &secret,
            &ad,
            cfg,
            &mut memory,
        )
        .is_ok()
        && hex_eq(
            &tag,
            b"0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659",
        );
    h.check("Argon2id RFC 9106 5.3 vector", ok);

    // Reference implementation test vector (CC0/Apache): Argon2id v19,
    // m=256 KiB, t=2, p=2, "password"/"somesalt".
    let cfg = argon2::Config::new(256, 2, 2);
    let mut memory = [0u64; 256 * 128];
    let mut tag = [0u8; 32];
    let ok = argon2::argon2id(
        &mut tag,
        b"password",
        b"somesalt",
        &[],
        &[],
        cfg,
        &mut memory,
    )
    .is_ok()
        && hex_eq(
            &tag,
            b"6d093c501fd5999645e0ea3bf620d7b8be7fd2db59c20d9fff9539da2bf57037",
        );
    h.check("Argon2id reference m=256,t=2,p=2 vector", ok);
}

fn phc_and_shadow_checks(h: &mut Harness) -> Option<TestHash> {
    let params = phc::Params {
        m_kib: argon2::GUEST_M_KIB,
        t: argon2::GUEST_T,
        p: argon2::GUEST_P,
    };
    let cfg = argon2::Config::new(params.m_kib, params.t, params.p);
    let words = match cfg.work_words() {
        Ok(w) => w,
        Err(_) => {
            h.check("guest Argon2 profile valid", false);
            return None;
        }
    };
    let bytes = words * 8;
    let addr = mmap(bytes, PROT_READ | PROT_WRITE);
    if addr <= 0 {
        h.check("mmap guest Argon2 work area", false);
        return None;
    }
    let work = unsafe { core::slice::from_raw_parts_mut(addr as *mut u64, words) };

    let mut phc_buf = [0u8; phc::MAX_PHC_LEN];
    let started = mono_ms();
    let phc_len = phc::hash_password(&mut phc_buf, PASSWORD, TEST_SALT, params, work);
    let elapsed_ms = match (started, mono_ms()) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a)),
        _ => None,
    };
    let phc_len = match phc_len {
        Ok(n) => n,
        Err(_) => {
            h.check("Argon2id guest hash", false);
            munmap(addr as usize, bytes);
            return None;
        }
    };
    h.check("Argon2id guest hash", true);
    match elapsed_ms {
        Some(ms) => println!(
            "  COST m={} KiB ({} MiB) t={} p={} tag={} B salt={} B, elapsed={} ms",
            params.m_kib,
            params.m_kib / 1024,
            params.t,
            params.p,
            phc::TAG_LEN,
            TEST_SALT.len(),
            ms
        ),
        None => println!(
            "  COST m={} KiB ({} MiB) t={} p={} tag={} B salt={} B, elapsed=clock-unavailable",
            params.m_kib,
            params.m_kib / 1024,
            params.t,
            params.p,
            phc::TAG_LEN,
            TEST_SALT.len()
        ),
    }
    let phc_str = match core::str::from_utf8(&phc_buf[..phc_len]) {
        Ok(s) => s,
        Err(_) => {
            h.check("PHC output is ASCII", false);
            munmap(addr as usize, bytes);
            return None;
        }
    };
    println!("  PHC {}", phc_str);
    let parsed = phc::parse(&phc_buf[..phc_len]);
    let ok = match &parsed {
        Ok(p) => {
            p.params() == params && p.salt() == TEST_SALT && p.tag().len() == phc::TAG_LEN
        }
        Err(_) => false,
    };
    h.check("PHC parse preserves m/t/p/salt/tag", ok);

    let ok = matches!(
        phc::verify(PASSWORD, &phc_buf[..phc_len], work),
        Ok(phc::Verify::Ok)
    );
    h.check("PHC verify correct password", ok);
    let ok = matches!(
        phc::verify(b"wrong password", &phc_buf[..phc_len], work),
        Ok(phc::Verify::Wrong)
    );
    h.check("PHC verify wrong password", ok);

    // Flip one tag character (still valid base64) and require a mismatch.
    let mut tampered = phc_buf;
    let last_dollar = tampered[..phc_len]
        .iter()
        .rposition(|&b| b == b'$')
        .unwrap_or(0);
    let idx = last_dollar + 1;
    if idx < phc_len {
        tampered[idx] = if tampered[idx] == b'A' { b'B' } else { b'A' };
    }
    let ok = matches!(
        phc::verify(PASSWORD, &tampered[..phc_len], work),
        Ok(phc::Verify::Wrong)
    );
    h.check("PHC verify tampered tag", ok);
    argon2::wipe_work(work);
    munmap(addr as usize, bytes);

    let entry = shadow::Entry::new("ferrum", phc_str);
    let ok = matches!(
        shadow::verify_password(&entry, PASSWORD, &mut [0u64; 1]),
        shadow::VerifyState::WorkTooSmall
    );
    h.check("shadow verify rejects undersized work area", ok);

    // Parse/aging/lock checks on fixed records (no hashing).
    let good = shadow::Entry {
        last_change: Some(20_000),
        min: Some(1),
        max: Some(90),
        warn: Some(7),
        inactive: Some(14),
        expire: None,
        ..entry
    };
    let ok = shadow::login_state(&good, 20_000) == shadow::LoginState::Ok;
    h.check("shadow login state Ok", ok);
    let ok = shadow::login_state(&good, 20_090) == shadow::LoginState::Ok;
    h.check("shadow password valid on expiry day", ok);
    let ok = shadow::login_state(&good, 20_091) == shadow::LoginState::PasswordExpired;
    h.check("shadow password expired after max", ok);
    let ok = shadow::login_state(&good, 20_104) == shadow::LoginState::PasswordExpired
        && shadow::login_state(&good, 20_105) == shadow::LoginState::Inactive;
    h.check("shadow inactive window", ok);
    let expired = shadow::Entry {
        expire: Some(20_000),
        ..good
    };
    let ok = shadow::login_state(&expired, 20_000) == shadow::LoginState::AccountExpired;
    h.check("shadow account expiry is UTC-day inclusive", ok);
    let must_change = shadow::Entry {
        last_change: Some(0),
        ..good
    };
    let ok = shadow::login_state(&must_change, 20_000) == shadow::LoginState::PasswordExpired;
    h.check("shadow lastchg=0 forces change", ok);
    let ok = !shadow::password_change_allowed(&good, 20_000)
        && shadow::password_change_allowed(&good, 20_001);
    h.check("shadow minimum age", ok);

    for (hash, state) in [
        ("!", shadow::HashState::Locked),
        ("!!", shadow::HashState::Locked),
        ("*", shadow::HashState::Disabled),
        ("", shadow::HashState::Empty),
        ("$6$rounds=5000$salt$hash", shadow::HashState::Unsupported),
        ("not-a-hash", shadow::HashState::Invalid),
    ] {
        let ok = shadow::hash_state(hash) == state;
        h.check("shadow hash state", ok);
    }

    let mut lockbuf = [0u8; 160];
    let n = shadow::lock_hash(phc_str, &mut lockbuf).unwrap_or(0);
    let ok = core::str::from_utf8(&lockbuf[..n])
        .map(|s| s.starts_with('!'))
        .unwrap_or(false)
        && shadow::hash_state(core::str::from_utf8(&lockbuf[..n]).unwrap_or("")) == shadow::HashState::Locked;
    h.check("shadow lock prefixes hash", ok);
    let mut locked_copy = [0u8; 160];
    locked_copy[..n].copy_from_slice(&lockbuf[..n]);
    let n = shadow::unlock_hash(
        core::str::from_utf8(&locked_copy[..n]).unwrap_or(""),
        &mut lockbuf,
    )
    .unwrap_or(0);
    let ok = core::str::from_utf8(&lockbuf[..n]).map(|s| s == phc_str).unwrap_or(false);
    h.check("shadow unlock restores hash", ok);
    let n = shadow::lock_hash("", &mut lockbuf).unwrap_or(0);
    let ok = &lockbuf[..n] == b"!!";
    h.check("shadow lock empty => !!", ok);
    let n = shadow::unlock_hash("!!", &mut lockbuf).unwrap_or(0);
    let ok = n == 0;
    h.check("shadow unlock !! => empty (still denies)", ok);

    let ok = shadow::check_mode_owner(0o100600, 0, 0).is_ok()
        && shadow::check_mode_owner(0o100644, 0, 0).is_err()
        && shadow::check_mode_owner(0o100600, 1000, 0).is_err();
    h.check("shadow mode/owner policy", ok);

    let mut line = [0u8; 256];
    let n = shadow::write_entry(&good, &mut line).unwrap_or(0);
    let ok = if let Ok(text) = core::str::from_utf8(&line[..n]) {
        match shadow::parse_line(text.trim_end_matches('\n')) {
            Ok(e) => {
                e.name == good.name
                    && e.hash == good.hash
                    && e.last_change == good.last_change
                    && e.max == good.max
                    && e.expire == good.expire
            }
            Err(_) => false,
        }
    } else {
        false
    };
    h.check("shadow writer/parser round-trip", ok);

    let mut file = [0u8; 512];
    let fentries = [good, shadow::Entry::new("locked", "!!")];
    let n = shadow::write_file(&fentries, &mut file).unwrap_or(0);
    let mut parsed_entries = [shadow::Entry::new("", ""); 8];
    let count = shadow::parse_file(&file[..n], &mut parsed_entries).unwrap_or(0);
    let ok = count == 2
        && shadow::find(&parsed_entries[..count], "ferrum")
            .map(|e| e.hash == good.hash)
            .unwrap_or(false);
    h.check("shadow file writer/parser round-trip", ok);

    Some(TestHash {
        buf: phc_buf,
        len: phc_len,
    })
}

fn guest_atomic_update(h: &mut Harness, entry: &shadow::Entry<'_>) {
    const TMP: &[u8] = b"/tmp/.ferrum-shadow.tmp";
    const FINAL: &[u8] = b"/tmp/.ferrum-shadow";
    let mut line = [0u8; 256];
    let n = match shadow::write_entry(entry, &mut line) {
        Ok(n) => n,
        Err(_) => {
            h.check("guest shadow serialization", false);
            return;
        }
    };
    let _ = unlink(TMP);
    let _ = unlink(FINAL);
    let created = write_file(TMP, &line[..n]);
    let ok = created >= 0 && chmod(TMP, 0o600) == 0;
    h.check("guest create 0600 shadow.tmp", ok);
    let mut readback = [0u8; 256];
    let rn = read_file(TMP, &mut readback);
    let ok = rn == n && readback[..rn] == line[..n];
    h.check("guest shadow.tmp contents complete", ok);
    let renamed = rename(TMP, FINAL) == 0;
    let rn = read_file(FINAL, &mut readback);
    let ok = renamed && rn == n && readback[..rn] == line[..n];
    h.check("guest tmp+rename replaces visible file", ok);
    println!(
        "  NOTE guest update used write+rename only: no fsync/dir-fsync syscall, \
         so durability on FFS2 is NOT proven; FFS2 COW metadata is the backstop"
    );
    println!("  NOTE native fstat has no mode/uid/gid, so mode/ownership is not guest-verified");
    let _ = unlink(FINAL);
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut h = Harness { passed: 0, failed: 0 };
    println!("shadowprobe: FerrumOS auth/shadow primitives");
    blake2b_checks(&mut h);
    argon2_rfc_checks(&mut h);
    let phc = phc_and_shadow_checks(&mut h);
    if let Some(phc) = phc {
        if let Ok(text) = core::str::from_utf8(&phc.buf[..phc.len]) {
            let realtime = clock_realtime_ns();
            let today = shadow::utc_day_from_unix_secs(realtime / 1_000_000_000);
            println!("  UTC day {} (CMOS/PIT realtime {} ns)", Dec(today as i64), Dec(realtime as i64));
            let entry = shadow::Entry {
                last_change: Some(today),
                ..shadow::Entry::new("ferrum", text)
            };
            guest_atomic_update(&mut h, &entry);
        }
    }
    // Explicitly do not claim login/auth execution.
    println!("  BLOCKED {}", auth::pam::GUEST_AUTH_BLOCK);
    println!(
        "shadowprobe: {} passed, {} failed",
        Dec(h.passed as i64),
        Dec(h.failed as i64)
    );
    if h.failed == 0 {
        println!("SHADOWPROBE-OK");
        0
    } else {
        println!("SHADOWPROBE-FAIL");
        1
    }
}
