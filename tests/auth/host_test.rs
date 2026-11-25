// Host-only test harness for user/auth (no QEMU, no guest syscalls).
//
// Build/run with tests/auth/run.sh.  Covers:
// * BLAKE2b RFC 7693 vectors and streaming.
// * Argon2id RFC 9106 section 5.3 plus reference-implementation Argon2id
//   vectors (P-H-C/phc-winner-argon2 src/test.c).
// * PHC parse/format/policy/constant-time verify.
// * Strict shadow parsing, lock/expiry/min-age, writer round-trip, mode policy.
// * Atomic tmp+rename with real fsync/rename on the host and failure injection.
// * Bounded PAM-shaped parser and control-machine semantics with a mock.
//
// The host filesystem executes real fsync+rename.  The guest native ABI has
// no fsync, so this harness does not turn the guest path into durable evidence.

#[path = "../../user/auth/mod.rs"]
mod auth;

use auth::argon2;
use auth::blake2b;
use auth::ct;
use auth::pam;
use auth::phc;
use auth::shadow;

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process;
use std::time::Instant;

const KNOWN_PHC: &str = "$argon2id$v=19$m=65536,t=2,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc";
const KNOWN_TAG_HEX: &str =
    "09316115d5cf24ed5a15a31a3ba326e5cf32edc24702987c02b6566f61913cf7";
const TEST_PASSWORD: &[u8] = b"ferrum-shadow-test";
const TEST_SALT: &[u8; 16] = b"ferrum-salt-0001";

struct Harness {
    passed: usize,
    failed: usize,
}

impl Harness {
    fn new() -> Self {
        Self {
            passed: 0,
            failed: 0,
        }
    }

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

fn hex_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    assert_eq!(b.len() % 2, 0, "odd hex length");
    let mut out = Vec::with_capacity(b.len() / 2);
    for pair in b.chunks(2) {
        let hi = (pair[0] as char).to_digit(16).expect("hex hi") as u8;
        let lo = (pair[1] as char).to_digit(16).expect("hex lo") as u8;
        out.push((hi << 4) | lo);
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn check_blake2b(h: &mut Harness) {
    let cases: [(&str, &[u8], &str); 3] = [
        (
            "empty",
            b"",
            "786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce",
        ),
        (
            "abc",
            b"abc",
            "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923",
        ),
        (
            "quick brown fox",
            b"The quick brown fox jumps over the lazy dog",
            "a8add4bdddfd93e4877d2746e62817b116364a1fa7bc148d95090bc7333b3673f82401cf7aa2e4cb1ecd90296e3f14cb5413f8ed77be73045b13914cdcd6a918",
        ),
    ];
    for (name, msg, expected) in cases {
        let mut out = [0u8; 64];
        let ok = blake2b::hash(&mut out, msg).is_ok() && hex_encode(&out) == expected;
        h.check(&format!("BLAKE2b-512 RFC 7693 {}", name), ok);
    }

    let mut long = Vec::new();
    for i in 0..1000 {
        long.push((i * 31 + 7) as u8);
    }
    let mut one = [0u8; 64];
    let mut streamed = [0u8; 64];
    let mut st = blake2b::Blake2b::new(64).expect("blake2b state");
    for chunk in long.chunks(37) {
        st.update(chunk);
    }
    let ok = blake2b::hash(&mut one, &long).is_ok()
        && st.finalize(&mut streamed).is_ok()
        && one == streamed;
    h.check("BLAKE2b streaming == one-shot across blocks", ok);
}

fn check_argon2(h: &mut Harness) {
    let password = [1u8; 32];
    let salt = [2u8; 16];
    let secret = [3u8; 8];
    let ad = [4u8; 12];
    let cfg = argon2::Config::new(32, 3, 4);
    let mut pre = [0u8; 64];
    let ok = argon2::initial_hash(&password, &salt, &secret, &ad, 32, cfg, &mut pre).is_ok()
        && hex_encode(&pre)
            == "2889de487eb42ae500c0007ed9252f1069eadec40d5765b485de6dc2437a67b8546a2f0acc1a0882db8fcf74714b472e94df421a5da1112ffa11434370a1e997";
    h.check("Argon2id RFC 9106 5.3 pre-hash digest", ok);

    let mut work = vec![0u64; cfg.work_words().expect("rfc work")];
    let mut tag = [0u8; 32];
    let ok = argon2::argon2id(
        &mut tag,
        &password,
        &salt,
        &secret,
        &ad,
        cfg,
        &mut work,
    )
    .is_ok()
        && hex_encode(&tag)
            == "0d640df58d78766c08c037a34a8b53c9d01ef0452d75b65eb52520e96b01e659";
    h.check("Argon2id RFC 9106 5.3 tag", ok);

    // P-H-C/phc-winner-argon2 src/test.c Argon2id v19 cases.
    let cases: [(&str, u32, u32, u32, &[u8], &[u8], &str); 4] = [
        (
            "reference m=65536,t=2,p=1",
            65536,
            2,
            1,
            b"password",
            b"somesalt",
            "09316115d5cf24ed5a15a31a3ba326e5cf32edc24702987c02b6566f61913cf7",
        ),
        (
            "reference m=65536,t=4,p=1",
            65536,
            4,
            1,
            b"password",
            b"somesalt",
            "9025d48e68ef7395cca9079da4c4ec3affb3c8911fe4f86d1a2520856f63172c",
        ),
        (
            "reference m=256,t=2,p=2",
            256,
            2,
            2,
            b"password",
            b"somesalt",
            "6d093c501fd5999645e0ea3bf620d7b8be7fd2db59c20d9fff9539da2bf57037",
        ),
        (
            "reference m=65536,t=2,p=1 different password",
            65536,
            2,
            1,
            b"differentpassword",
            b"somesalt",
            "0b84d652cf6b0c4beaef0dfe278ba6a80df6696281d7e0d2891b817d8c458fde",
        ),
    ];
    for (name, m, t, p, pw, s, expected) in cases {
        let cfg = argon2::Config::new(m, t, p);
        let mut work = vec![0u64; cfg.work_words().expect("work")];
        let mut tag = [0u8; 32];
        let ok = argon2::argon2id(&mut tag, pw, s, &[], &[], cfg, &mut work).is_ok()
            && hex_encode(&tag) == expected;
        h.check(&format!("Argon2id {}", name), ok);
    }

    // Work-area sizing and parameter validation are fail-closed.
    let cfg = argon2::Config::new(64, 2, 1);
    let mut tiny = [0u64; 16];
    let mut tag = [0u8; 32];
    let ok = matches!(
        argon2::argon2id(&mut tag, b"p", b"12345678", &[], &[], cfg, &mut tiny),
        Err(argon2::Error::WorkTooSmall)
    );
    h.check("Argon2id rejects undersized work area", ok);
    let ok = argon2::Config::new(7, 1, 1).validate().is_err()
        && argon2::Config::new(64, 0, 1).validate().is_err()
        && argon2::Config::new(64, 1, 0).validate().is_err();
    h.check("Argon2id rejects invalid m/t/p", ok);
}

fn check_phc(h: &mut Harness) {
    let parsed = match phc::parse(KNOWN_PHC.as_bytes()) {
        Ok(p) => p,
        Err(e) => {
            h.check("PHC parse known reference string", false);
            println!("    parse error: {:?}", e);
            return;
        }
    };
    h.check(
        "PHC parse known reference string",
        parsed.params().m_kib == 65536
            && parsed.params().t == 2
            && parsed.params().p == 1
            && parsed.salt() == b"somesalt"
            && parsed.tag() == hex_decode(KNOWN_TAG_HEX).as_slice(),
    );

    let mut formatted = [0u8; phc::MAX_PHC_LEN];
    let n = phc::format(
        &mut formatted,
        parsed.params(),
        parsed.salt(),
        parsed.tag(),
    )
    .unwrap_or(0);
    let ok = core::str::from_utf8(&formatted[..n]).ok() == Some(KNOWN_PHC);
    h.check("PHC format matches known reference string", ok);

    let cfg = argon2::Config::new(65536, 2, 1);
    let mut work = vec![0u64; cfg.work_words().expect("work")];
    let ok = matches!(
        phc::verify(b"password", KNOWN_PHC.as_bytes(), &mut work),
        Ok(phc::Verify::Ok)
    );
    h.check("PHC verify known reference password", ok);
    let ok = matches!(
        phc::verify(b"passwore", KNOWN_PHC.as_bytes(), &mut work),
        Ok(phc::Verify::Wrong)
    );
    h.check("PHC verify known reference wrong password", ok);

    let bad: [(&str, &[u8]); 11] = [
        ("missing version", b"$argon2id$m=65536,t=2,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc"),
        ("wrong version", b"$argon2id$v=16$m=65536,t=2,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc"),
        ("unknown parameter", b"$argon2id$v=19$m=65536,t=2,p=1,x=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc"),
        ("duplicate parameter", b"$argon2id$v=19$m=65536,m=65536,t=2,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc"),
        ("padded salt", b"$argon2id$v=19$m=65536,t=2,p=1$c29tZXNhbHQ=$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc"),
        ("trailing field", b"$argon2id$v=19$m=65536,t=2,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc$"),
        ("short tag", b"$argon2id$v=19$m=65536,t=2,p=1$c29tZXNhbHQ$AAAA"),
        ("tiny memory", b"$argon2id$v=19$m=1,t=2,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc"),
        ("too many passes", b"$argon2id$v=19$m=65536,t=11,p=1$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc"),
        ("too many lanes", b"$argon2id$v=19$m=65536,t=2,p=9$c29tZXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc"),
        ("non-ASCII", b"$argon2id$v=19$m=65536,t=2,p=1$c29t\xffXNhbHQ$CTFhFdXPJO1aFaMaO6Mm5c8y7cJHAph8ArZWb2GRPPc"),
    ];
    for (name, bytes) in bad {
        h.check(
            &format!("PHC rejects {}", name),
            phc::parse(bytes).is_err(),
        );
    }
    h.check("constant-time eq equal", ct::eq(b"abc", b"abc"));
    h.check(
        "constant-time eq differing",
        !ct::eq(b"abc", b"abd") && !ct::eq(b"abc", b"ab"),
    );
}

fn sample_hash() -> &'static str {
    // A fixed valid PHC string; hashing it is not needed for parser tests.
    KNOWN_PHC
}

fn check_shadow(h: &mut Harness) {
    let line = format!(
        "ferrum:{}:20000:1:90:7:14:30000:",
        sample_hash()
    );
    let entry = match shadow::parse_line(&line) {
        Ok(e) => e,
        Err(e) => {
            h.check("shadow parse nine-field line", false);
            println!("    parse error: {:?}", e);
            return;
        }
    };
    h.check(
        "shadow parse nine-field line",
        entry.name == "ferrum"
            && entry.hash == sample_hash()
            && entry.last_change == Some(20000)
            && entry.min == Some(1)
            && entry.max == Some(90)
            && entry.warn == Some(7)
            && entry.inactive == Some(14)
            && entry.expire == Some(30000),
    );

    let file = format!(
        "\nferrum:{}:20000:1:90:7:14:30000:\nlocked:!!:::::::\r\n",
        sample_hash()
    );
    let mut entries = [shadow::Entry::new("", ""); 8];
    let n = shadow::parse_file(file.as_bytes(), &mut entries).unwrap_or(0);
    let ok = n == 2
        && entries[0].name == "ferrum"
        && entries[1].name == "locked"
        && entries[1].hash == "!!";
    h.check("shadow parse file blank/CRLF lines", ok);
    let ok = shadow::find(&entries[..n], "locked")
        .map(|e| e.hash == "!!")
        .unwrap_or(false)
        && shadow::find(&entries[..n], "absent").is_none();
    h.check("shadow lookup exact name", ok);

    let bad: [(&str, &[u8]); 10] = [
        ("eight fields", b"a:x:1:2:3:4:5:6"),
        ("ten fields", b"a:x:1:2:3:4:5:6:7:8"),
        ("reserved non-empty", b"a:x:1:2:3:4:5:6:x"),
        ("bad lastchg", b"a:x:1x:2:3:4:5:6:"),
        ("u32 overflow", b"a:x:4294967296:2:3:4:5:6:"),
        ("bad name leading digit", b"9a:x:1:2:3:4:5:6:"),
        ("bad name colon impossible", b"a b:x:1:2:3:4:5:6:"),
        ("bad hash space", b"a:x y:1:2:3:4:5:6:"),
        ("comment line", b"# not allowed"),
        ("empty name", b":x:1:2:3:4:5:6:"),
    ];
    for (name, data) in bad {
        let text = core::str::from_utf8(data).unwrap_or("");
        let ok = if name == "comment line" {
            let mut one = [shadow::Entry::new("", ""); 4];
            shadow::parse_file(data, &mut one).is_err()
        } else {
            shadow::parse_line(text).is_err()
        };
        h.check(&format!("shadow rejects {}", name), ok);
    }
    let dup = format!(
        "a:{}:1:2:3:4:5:6:\na:{}:1:2:3:4:5:6:\n",
        sample_hash(),
        sample_hash()
    );
    let mut one = [shadow::Entry::new("", ""); 4];
    h.check(
        "shadow rejects duplicate names",
        matches!(
            shadow::parse_file(dup.as_bytes(), &mut one),
            Err(shadow::Error::Duplicate)
        ),
    );

    for (hash, state) in [
        ("!", shadow::HashState::Locked),
        ("!!", shadow::HashState::Locked),
        ("!$argon2id$v=19$bad", shadow::HashState::Locked),
        ("*", shadow::HashState::Disabled),
        ("*$argon2id$", shadow::HashState::Disabled),
        ("", shadow::HashState::Empty),
        ("$6$salt$hash", shadow::HashState::Unsupported),
        ("$argon2id$v=16$m=65536,t=2,p=1$c29tZXNhbHQ$AAAA", shadow::HashState::Invalid),
        ("plain", shadow::HashState::Invalid),
    ] {
        h.check(
            &format!("shadow hash state {:?}", hash),
            shadow::hash_state(hash) == state,
        );
    }
    h.check(
        "shadow locked-without-hash",
        shadow::locked_without_hash("!") && shadow::locked_without_hash("!!")
            && !shadow::locked_without_hash("!x"),
    );

    let good = shadow::Entry {
        name: "ferrum",
        hash: sample_hash(),
        last_change: Some(20000),
        min: Some(1),
        max: Some(90),
        warn: Some(7),
        inactive: Some(14),
        expire: Some(30000),
    };
    h.check(
        "shadow login Ok",
        shadow::login_state(&good, 20000) == shadow::LoginState::Ok,
    );
    h.check(
        "shadow maximum age expires after boundary day",
        shadow::login_state(&good, 20090) == shadow::LoginState::Ok
            && shadow::login_state(&good, 20091) == shadow::LoginState::PasswordExpired,
    );
    h.check(
        "shadow inactive window follows password expiry",
        shadow::login_state(&good, 20104) == shadow::LoginState::PasswordExpired
            && shadow::login_state(&good, 20105) == shadow::LoginState::Inactive,
    );
    let expired = shadow::Entry {
        expire: Some(20000),
        ..good
    };
    h.check(
        "shadow account expiry is inclusive UTC day",
        shadow::login_state(&expired, 19999) == shadow::LoginState::Ok
            && shadow::login_state(&expired, 20000) == shadow::LoginState::AccountExpired,
    );
    let forced = shadow::Entry {
        last_change: Some(0),
        ..good
    };
    h.check(
        "shadow lastchg=0 forces a change",
        shadow::login_state(&forced, 20000) == shadow::LoginState::PasswordExpired,
    );
    for (hash, state) in [
        ("!!", shadow::LoginState::Locked),
        ("*", shadow::LoginState::Disabled),
        ("", shadow::LoginState::EmptyHash),
        ("$6$x", shadow::LoginState::UnsupportedHash),
        ("bogus", shadow::LoginState::InvalidHash),
    ] {
        let e = shadow::Entry {
            hash,
            ..good
        };
        h.check(
            &format!("shadow login denies {:?}", hash),
            shadow::login_state(&e, 20000) == state,
        );
    }
    h.check(
        "shadow minimum age",
        !shadow::password_change_allowed(&good, 20000)
            && shadow::password_change_allowed(&good, 20001),
    );
    h.check(
        "shadow warn days",
        shadow::password_warn_days(&good, 20083) == Some(7)
            && shadow::password_warn_days(&good, 20091).is_none(),
    );
    h.check(
        "shadow UTC day conversion",
        shadow::utc_day_from_unix_secs(0) == 0
            && shadow::utc_day_from_unix_secs(86_399) == 0
            && shadow::utc_day_from_unix_secs(86_400) == 1,
    );

    let mut lock = [0u8; shadow::MAX_HASH + 1];
    let n = shadow::lock_hash(sample_hash(), &mut lock).unwrap_or(0);
    let locked_owned = core::str::from_utf8(&lock[..n]).unwrap_or("").to_string();
    let locked = locked_owned.as_str();
    let ok = locked.starts_with('!')
        && &locked[1..] == sample_hash()
        && shadow::hash_state(locked) == shadow::HashState::Locked;
    h.check("shadow lock prefixes hash", ok);
    let n = shadow::unlock_hash(locked, &mut lock).unwrap_or(0);
    h.check(
        "shadow unlock restores hash",
        core::str::from_utf8(&lock[..n]).ok() == Some(sample_hash()),
    );
    let n = shadow::lock_hash("", &mut lock).unwrap_or(0);
    h.check("shadow lock empty => !!", &lock[..n] == b"!!");
    let n = shadow::unlock_hash("!!", &mut lock).unwrap_or(0);
    h.check("shadow unlock !! => empty", n == 0);
    let n = shadow::unlock_hash("!*", &mut lock).unwrap_or(0);
    h.check("shadow unlock !* keeps disabled *", &lock[..n] == b"*");

    let expected = format!("ferrum:{}:20000:1:90:7:14:30000:\n", sample_hash());
    let mut out = [0u8; 512];
    let n = shadow::write_entry(&good, &mut out).unwrap_or(0);
    h.check(
        "shadow writer exact nine-field line",
        core::str::from_utf8(&out[..n]).ok() == Some(expected.as_str()),
    );
    let mut round = [shadow::Entry::new("", ""); 4];
    let count = shadow::parse_file(&out[..n], &mut round).unwrap_or(0);
    h.check(
        "shadow writer/parser round-trip",
        count == 1 && round[0].max == Some(90) && round[0].hash == sample_hash(),
    );

    h.check(
        "shadow mode/owner policy",
        shadow::check_mode_owner(0o100600, 0, 0).is_ok()
            && shadow::check_mode_owner(0o100400, 0, 0).is_err()
            && shadow::check_mode_owner(0o100640, 0, 0).is_err()
            && shadow::check_mode_owner(0o104600, 0, 0).is_err()
            && shadow::check_mode_owner(0o100600, 1000, 0).is_err()
            && shadow::check_mode_owner(0o100600, 0, 1000).is_err(),
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailStage {
    Create,
    Write,
    Sync,
    Rename,
    SyncDir,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Create,
    Write,
    Sync,
    Rename,
    SyncDir,
    Remove,
}

struct StdStore {
    dir: PathBuf,
    tmp: PathBuf,
    target: PathBuf,
    file: Option<File>,
    fail: Option<FailStage>,
    trace: Vec<Stage>,
}

impl StdStore {
    fn new(dir: &Path, fail: Option<FailStage>) -> Self {
        Self {
            dir: dir.to_path_buf(),
            tmp: dir.join(".shadow.tmp"),
            target: dir.join("shadow"),
            file: None,
            fail,
            trace: Vec::new(),
        }
    }

    fn inject(stage: FailStage) -> io::Error {
        io::Error::new(io::ErrorKind::Other, format!("injected {:?}", stage))
    }
}

impl shadow::Store for StdStore {
    type Error = io::Error;

    fn create_temp(&mut self, mode: u32) -> io::Result<()> {
        self.trace.push(Stage::Create);
        if self.fail == Some(FailStage::Create) {
            return Err(Self::inject(FailStage::Create));
        }
        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&self.tmp)?;
        self.file = Some(f);
        Ok(())
    }

    fn write_temp(&mut self, data: &[u8]) -> io::Result<()> {
        self.trace.push(Stage::Write);
        if self.fail == Some(FailStage::Write) {
            return Err(Self::inject(FailStage::Write));
        }
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "no temp file"))?
            .write_all(data)
    }

    fn sync_temp(&mut self) -> io::Result<()> {
        self.trace.push(Stage::Sync);
        if self.fail == Some(FailStage::Sync) {
            return Err(Self::inject(FailStage::Sync));
        }
        self.file
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "no temp file"))?
            .sync_all()
    }

    fn rename_temp(&mut self) -> io::Result<()> {
        self.trace.push(Stage::Rename);
        if self.fail == Some(FailStage::Rename) {
            return Err(Self::inject(FailStage::Rename));
        }
        self.file = None;
        fs::rename(&self.tmp, &self.target)
    }

    fn sync_dir(&mut self) -> io::Result<()> {
        self.trace.push(Stage::SyncDir);
        if self.fail == Some(FailStage::SyncDir) {
            return Err(Self::inject(FailStage::SyncDir));
        }
        File::open(&self.dir)?.sync_all()
    }

    fn remove_temp(&mut self) {
        self.trace.push(Stage::Remove);
        self.file = None;
        let _ = fs::remove_file(&self.tmp);
    }
}

fn check_atomic(h: &mut Harness) {
    let base = std::env::temp_dir().join(format!("ferrum-auth-host-{}", process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("temp dir");
    fs::write(base.join("shadow"), b"old-shadow-content\n").expect("old shadow");
    fs::set_permissions(base.join("shadow"), fs::Permissions::from_mode(0o600))
        .expect("chmod old");

    let new = b"ferrum:$argon2id$v=19$m=256,t=2,p=1$c29tZXNhbHQ$AAAA:1:2:3:4:5:6:\n";
    let mut store = StdStore::new(&base, None);
    let res = shadow::atomic_replace(&mut store, new);
    let content = fs::read(base.join("shadow")).unwrap_or_default();
    let mode = fs::metadata(base.join("shadow"))
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0);
    h.check(
        "atomic replace real fsync+rename updates content",
        res.is_ok() && content == new,
    );
    h.check(
        "atomic replace leaves mode 0600 and no temp",
        mode == 0o600 && !base.join(".shadow.tmp").exists(),
    );
    h.check(
        "atomic replace step order",
        store.trace
            == [
                Stage::Create,
                Stage::Write,
                Stage::Sync,
                Stage::Rename,
                Stage::SyncDir,
            ],
    );

    // A sync failure before rename must leave the old file intact and clean up
    // the temporary.  Use a fresh base so the previous successful replace does
    // not mask the check.
    let base2 = std::env::temp_dir().join(format!("ferrum-auth-host-fail-{}", process::id()));
    let _ = fs::remove_dir_all(&base2);
    fs::create_dir_all(&base2).expect("temp dir 2");
    fs::write(base2.join("shadow"), b"old-shadow-content\n").expect("old shadow 2");
    let mut store = StdStore::new(&base2, Some(FailStage::Sync));
    let res = shadow::atomic_replace(&mut store, new);
    let content = fs::read(base2.join("shadow")).unwrap_or_default();
    h.check(
        "atomic sync failure leaves old file and removes temp",
        matches!(res, Err(shadow::AtomicError::Sync(_)))
            && content == b"old-shadow-content\n"
            && !base2.join(".shadow.tmp").exists(),
    );

    let base3 = std::env::temp_dir().join(format!("ferrum-auth-host-ren-{}", process::id()));
    let _ = fs::remove_dir_all(&base3);
    fs::create_dir_all(&base3).expect("temp dir 3");
    fs::write(base3.join("shadow"), b"old-shadow-content\n").expect("old shadow 3");
    let mut store = StdStore::new(&base3, Some(FailStage::Rename));
    let res = shadow::atomic_replace(&mut store, new);
    let content = fs::read(base3.join("shadow")).unwrap_or_default();
    h.check(
        "atomic rename failure leaves old file and removes temp",
        matches!(res, Err(shadow::AtomicError::Rename(_)))
            && content == b"old-shadow-content\n"
            && !base3.join(".shadow.tmp").exists(),
    );

    let base4 = std::env::temp_dir().join(format!("ferrum-auth-host-dir-{}", process::id()));
    let _ = fs::remove_dir_all(&base4);
    fs::create_dir_all(&base4).expect("temp dir 4");
    fs::write(base4.join("shadow"), b"old-shadow-content\n").expect("old shadow 4");
    let mut store = StdStore::new(&base4, Some(FailStage::SyncDir));
    let res = shadow::atomic_replace(&mut store, new);
    let content = fs::read(base4.join("shadow")).unwrap_or_default();
    h.check(
        "atomic directory-sync failure keeps renamed content (durability unknown)",
        matches!(res, Err(shadow::AtomicError::SyncDir(_))) && content == new,
    );

    println!(
        "  NOTE host euid={} (uid 0 ownership policy is unit-tested with synthetic triples only)",
        host_euid()
    );

    for dir in [base, base2, base3, base4] {
        let _ = fs::remove_dir_all(dir);
    }
}

// Host-only helper: the test runs as an ordinary user on this bench, so it
// cannot make a file owned by uid 0.  The ownership policy is therefore
// checked with synthetic mode/uid/gid triples, not by chown here.
fn host_euid() -> u32 {
    if let Ok(s) = fs::read_to_string("/proc/self/status") {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(tok) = rest.split_whitespace().next() {
                    return tok.parse().unwrap_or(1000);
                }
            }
        }
    }
    1000
}

struct Mock {
    outcomes: VecDeque<pam::Outcome>,
    calls: usize,
}

impl Mock {
    fn new(outcomes: &[pam::Outcome]) -> Self {
        Self {
            outcomes: outcomes.iter().copied().collect(),
            calls: 0,
        }
    }
}

impl pam::Handler for Mock {
    fn run(&mut self, _rule: &pam::Rule<'_>, _kind: pam::PamType) -> pam::Outcome {
        self.calls += 1;
        self.outcomes.pop_front().unwrap_or(pam::Outcome::Ignore)
    }
}

fn parse_pam<'a>(text: &'a str) -> Result<(Vec<pam::Rule<'a>>, usize), pam::Error> {
    let mut rules = [pam::Rule::placeholder(); pam::MAX_RULES];
    let n = pam::parse(text.as_bytes(), &mut rules)?;
    let mut v = Vec::with_capacity(n);
    v.extend_from_slice(&rules[..n]);
    Ok((v, n))
}

fn eval(text: &str, outcomes: &[pam::Outcome]) -> (pam::StackResult, usize) {
    let (rules, n) = parse_pam(text).expect("pam fixture");
    let mut mock = Mock::new(outcomes);
    let result = pam::evaluate(&rules[..n], pam::PamType::Auth, &mut mock);
    (result, mock.calls)
}

fn check_pam(h: &mut Harness) {
    let login = include_str!("pam.d/login");
    let su = include_str!("pam.d/su");
    let passwd = include_str!("pam.d/passwd");

    let (rules, n) = parse_pam(login).expect("login parse");
    h.check(
        "pam login fixture parses six rules",
        n == 6
            && rules[0].kind == pam::PamType::Auth
            && rules[0].control == pam::Control::Required
            && rules[0].module == pam::Module::Unix
            && rules[5].module == pam::Module::Env
            && rules[5].arg(0).map(|a| a.key) == Some("FERRUM_SESSION")
            && rules[5].arg(0).and_then(|a| a.value) == Some("1"),
    );
    let (_, n) = parse_pam(su).expect("su parse");
    h.check("pam su fixture parses five rules", n == 5);
    let (_, n) = parse_pam(passwd).expect("passwd parse");
    h.check("pam passwd fixture parses three rules", n == 3);

    let all_modules = "\
auth required unix
auth required deny
auth required permit
session optional env FERRUM_SESSION=1
session optional limits nproc=10
account required loginuid
password required unix
session required session
";
    let (rules, n) = parse_pam(all_modules).expect("all modules parse");
    h.check(
        "pam recognises every static module and all four types",
        n == 8
            && rules.iter().any(|r| r.module == pam::Module::Unix)
            && rules.iter().any(|r| r.module == pam::Module::Deny)
            && rules.iter().any(|r| r.module == pam::Module::Permit)
            && rules.iter().any(|r| r.module == pam::Module::Env)
            && rules.iter().any(|r| r.module == pam::Module::Limits)
            && rules.iter().any(|r| r.module == pam::Module::Loginuid)
            && rules.iter().any(|r| r.module == pam::Module::Session)
            && rules.iter().any(|r| r.kind == pam::PamType::Auth)
            && rules.iter().any(|r| r.kind == pam::PamType::Account)
            && rules.iter().any(|r| r.kind == pam::PamType::Password)
            && rules.iter().any(|r| r.kind == pam::PamType::Session),
    );

    let bad: [(&str, pam::Error); 11] = [
        ("unknown type", pam::Error::BadType),
        ("unknown control", pam::Error::BadControl),
        ("unknown module", pam::Error::BadModule),
        ("too many args", pam::Error::TooManyArgs),
        ("unknown unix arg", pam::Error::UnknownArg),
        ("env without value", pam::Error::MissingArgValue),
        ("limits non-numeric", pam::Error::MissingArgValue),
        ("duplicate rule", pam::Error::DuplicateName),
        ("bad arg key", pam::Error::BadArg),
        ("value too long", pam::Error::ArgTooLong),
        ("line too long", pam::Error::LineTooLong),
    ];
    let mut long = String::new();
    for _ in 0..pam::MAX_LINE + 1 {
        long.push('a');
    }
    let long_line = format!("session optional env {}='x' ", long);
    let cases: [(&str, &str); 11] = [
        ("unknown type", "authx required unix\n"),
        ("unknown control", "auth require unix\n"),
        ("unknown module", "auth required pam_unix.so\n"),
        (
            "too many args",
            "auth required unix nullok nullok nullok nullok nullok\n",
        ),
        ("unknown unix arg", "auth required unix foo=bar\n"),
        ("env without value", "session optional env\n"),
        ("limits non-numeric", "session optional limits nproc=x\n"),
        ("duplicate rule", "auth required unix\nauth required unix\n"),
        ("bad arg key", "auth required unix bad/key\n"),
        (
            "value too long",
            "session optional env A=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        ),
        ("line too long", long_line.as_str()),
    ];
    for ((name, text), (_, err)) in cases.iter().zip(bad.iter()) {
        let mut rules = [pam::Rule::placeholder(); pam::MAX_RULES];
        let got = pam::parse(text.as_bytes(), &mut rules);
        h.check(
            &format!("pam rejects {}", name),
            got == Err(*err),
        );
    }

    let cases: [(&str, &str, &[pam::Outcome], pam::StackResult, usize); 9] = [
        (
            "required success",
            "auth required unix\n",
            &[pam::Outcome::Success],
            pam::StackResult::Granted,
            1,
        ),
        (
            "required failure",
            "auth required unix\n",
            &[pam::Outcome::Failure],
            pam::StackResult::Denied,
            1,
        ),
        (
            "requisite failure short-circuits",
            "auth requisite deny\nauth required permit\n",
            &[pam::Outcome::Failure, pam::Outcome::Success],
            pam::StackResult::Denied,
            1,
        ),
        (
            "sufficient success short-circuits",
            "auth sufficient permit\nauth required deny\n",
            &[pam::Outcome::Success, pam::Outcome::Failure],
            pam::StackResult::Granted,
            1,
        ),
        (
            "sufficient after required failure cannot grant",
            "auth required deny\nauth sufficient permit\n",
            &[pam::Outcome::Failure, pam::Outcome::Success],
            pam::StackResult::Denied,
            2,
        ),
        (
            "subject optional success grants",
            "auth optional permit\n",
            &[pam::Outcome::Success],
            pam::StackResult::Granted,
            1,
        ),
        (
            "all optional failures deny",
            "auth optional deny\n",
            &[pam::Outcome::Failure],
            pam::StackResult::Denied,
            1,
        ),
        (
            "ignored modules fail closed",
            "auth required unix\n",
            &[pam::Outcome::Ignore],
            pam::StackResult::Denied,
            1,
        ),
        (
            "required success plus optional failure grants",
            "auth required unix\nauth optional deny\n",
            &[pam::Outcome::Success, pam::Outcome::Failure],
            pam::StackResult::Granted,
            2,
        ),
    ];
    for (name, text, outcomes, expected, calls) in cases {
        let (result, got_calls) = eval(text, outcomes);
        h.check(
            &format!("pam control semantics: {}", name),
            result == expected && got_calls == calls,
        );
    }
    let mut none = [pam::Rule::placeholder(); 4];
    let mut mock = Mock::new(&[]);
    h.check(
        "pam empty stack denies",
        pam::parse(b"", &mut none) == Ok(0)
            && pam::evaluate(&[], pam::PamType::Auth, &mut mock) == pam::StackResult::Denied,
    );
    h.check(
        "pam guest execution is explicitly blocked",
        pam::GUEST_AUTH_BLOCK.contains("blocked"),
    );
}

fn check_production_pipeline(h: &mut Harness) {
    // Guest-representative profile: 31 MiB fits the current native mmap
    // window; 64 MiB is parsed/accepted but cannot be allocated in one native
    // mapping yet.  Record both timings.
    let guest = phc::Params {
        m_kib: argon2::GUEST_M_KIB,
        t: argon2::GUEST_T,
        p: argon2::GUEST_P,
    };
    let cfg = argon2::Config::new(guest.m_kib, guest.t, guest.p);
    let mut work = vec![0u64; cfg.work_words().expect("guest work")];
    let mut phc_buf = [0u8; phc::MAX_PHC_LEN];
    let t0 = Instant::now();
    let n = phc::hash_password(&mut phc_buf, TEST_PASSWORD, TEST_SALT, guest, &mut work);
    let guest_ms = t0.elapsed().as_millis();
    let phc_text = n
        .ok()
        .and_then(|n| core::str::from_utf8(&phc_buf[..n]).ok())
        .unwrap_or("");
    let entry = shadow::Entry {
        name: "ferrum",
        hash: phc_text,
        last_change: Some(20_000),
        min: None,
        max: None,
        warn: None,
        inactive: None,
        expire: None,
    };
    let expected = format!(
        "$argon2id$v=19$m={},t={},p={}$",
        guest.m_kib, guest.t, guest.p
    );
    h.check(
        "guest profile PHC header/cost begins with expected prefix",
        phc_text.starts_with(&expected),
    );
    let ok = matches!(
        shadow::verify_password(&entry, TEST_PASSWORD, &mut work),
        shadow::VerifyState::Ok
    ) && matches!(
        shadow::verify_password(&entry, b"wrong", &mut work),
        shadow::VerifyState::Wrong
    );
    h.check("guest profile shadow verify correct/wrong", ok);
    h.check(
        "guest profile shadow login state Ok",
        shadow::login_state(&entry, 20_000) == shadow::LoginState::Ok,
    );

    // 64 MiB policy profile on the host (this is host evidence only).
    let prod = phc::Params {
        m_kib: argon2::RECOMMENDED_M_KIB,
        t: argon2::RECOMMENDED_T,
        p: argon2::RECOMMENDED_P,
    };
    let cfg = argon2::Config::new(prod.m_kib, prod.t, prod.p);
    let mut work64 = vec![0u64; cfg.work_words().expect("prod work")];
    let t0 = Instant::now();
    let n64 = phc::hash_password(&mut phc_buf, TEST_PASSWORD, TEST_SALT, prod, &mut work64);
    let prod_ms = t0.elapsed().as_millis();
    let ok = n64.is_ok()
        && matches!(
            phc::verify(TEST_PASSWORD, &phc_buf[..n64.unwrap_or(0)], &mut work64),
            Ok(phc::Verify::Ok)
        );
    h.check("64 MiB policy profile hash/verify on host", ok);
    println!(
        "  COST guest argon2id m={} KiB ({} MiB), t={}, p={}: {} ms host; policy m={} KiB ({} MiB), t={}, p={}: {} ms host",
        guest.m_kib,
        guest.m_kib / 1024,
        guest.t,
        guest.p,
        guest_ms,
        prod.m_kib,
        prod.m_kib / 1024,
        prod.t,
        prod.p,
        prod_ms
    );
}

fn main() {
    let mut h = Harness::new();
    println!("== BLAKE2b ==");
    check_blake2b(&mut h);
    println!("== Argon2id ==");
    check_argon2(&mut h);
    println!("== PHC ==");
    check_phc(&mut h);
    println!("== shadow ==");
    check_shadow(&mut h);
    println!("== atomic update ==");
    check_atomic(&mut h);
    println!("== PAM-shaped stack ==");
    check_pam(&mut h);
    println!("== production pipeline ==");
    check_production_pipeline(&mut h);
    println!(
        "auth host tests: {} passed, {} failed",
        h.passed, h.failed
    );
    if h.failed != 0 {
        process::exit(1);
    }
}
