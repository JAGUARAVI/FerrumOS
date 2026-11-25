// authprobe: parse the fixed M1 PAM-shaped service records and exercise the
// control evaluator with a fail-closed handler.
//
// Parser probe: it does not authenticate anyone.  The kernel
// credential/session/audit syscalls (native 98-101), setuid exec and
// login/su/passwd exist in the integrated image and are tested by
// `/bin/authpty`; this probe remains the bounded PAM-shaped parser/evaluator
// check.  Evaluation with a handler that ignores every module must deny,
// which is the intended fail-closed property.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[path = "../auth/mod.rs"]
mod auth;

use auth::pam;

const LOGIN_CONF: &[u8] = b"\
# FerrumOS M1 static login stack (parsed only; not executed yet)\n\
auth     required   unix\n\
account  required   unix\n\
account  required   loginuid\n\
password required   unix\n\
session  required   session\n\
session  optional   env FERRUM_SESSION=1\n";

const SU_CONF: &[u8] = b"\
auth     sufficient unix\n\
auth     required   deny\n\
account  required   unix\n\
password required   unix\n\
session  required   session\n";

const PASSWD_CONF: &[u8] = b"\
auth     required   unix\n\
account  required   unix\n\
password required   unix\n";

struct Blocked;

impl pam::Handler for Blocked {
    fn run(&mut self, _rule: &pam::Rule<'_>, _kind: pam::PamType) -> pam::Outcome {
        // No static module has a live credential/session backend in M1.
        pam::Outcome::Ignore
    }
}

fn parse_one(name: &str, conf: &[u8], expected: usize) -> bool {
    let mut rules = [pam::Rule::placeholder(); pam::MAX_RULES];
    match pam::parse(conf, &mut rules) {
        Ok(n) => {
            println!(
                "  {} parsed {} rule(s), expected {}",
                name,
                Dec(n as i64),
                Dec(expected as i64)
            );
            for rule in &rules[..n] {
                println!(
                    "    {} {} {}",
                    rule.kind.name(),
                    rule.control.name(),
                    rule.module.name()
                );
            }
            n == expected
        }
        Err(e) => {
            println!("  {} parse failed: {:?}", name, e);
            false
        }
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("authprobe: bounded PAM-shaped parser (no libpam, no dlopen)");
    let mut ok = true;
    ok &= parse_one("login", LOGIN_CONF, 6);
    ok &= parse_one("su", SU_CONF, 5);
    ok &= parse_one("passwd", PASSWD_CONF, 3);

    let mut rules = [pam::Rule::placeholder(); pam::MAX_RULES];
    let n = pam::parse(LOGIN_CONF, &mut rules).unwrap_or(0);
    let mut blocked = Blocked;
    let mut denied_all = true;
    for kind in [
        pam::PamType::Auth,
        pam::PamType::Account,
        pam::PamType::Password,
        pam::PamType::Session,
    ] {
        let result = pam::evaluate(&rules[..n], kind, &mut blocked);
        println!(
            "  {:?} with blocked modules => {:?}",
            kind, result
        );
        denied_all &= result == pam::StackResult::Denied;
    }
    ok &= denied_all;

    // Parser must reject an unknown module rather than ignore the line.
    let bad = b"auth required pam_unix.so\n";
    let mut tmp = [pam::Rule::placeholder(); pam::MAX_RULES];
    let rej = matches!(pam::parse(bad, &mut tmp), Err(pam::Error::BadModule));
    println!("  unknown module rejected: {}", rej);
    ok &= rej;

    println!("  BLOCKED {}", pam::GUEST_AUTH_BLOCK);
    if ok {
        println!("AUTHPROBE-OK (parser only; authentication not executed)");
        0
    } else {
        println!("AUTHPROBE-FAIL");
        1
    }
}
