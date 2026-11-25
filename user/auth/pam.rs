//! Bounded native PAM-shaped configuration parser and control evaluator.
//!
//! This is deliberately **not** libpam: there is no `.so` module ABI, no
//! `dlopen`, no `pam_exec`, no `include`/`substack`, and no arbitrary control
//! expressions.  The accepted `/etc/pam.d/{login,su,passwd}` subset is:
//!
//! ```text
//! type     control     module     [key[=value]]...
//! auth     required    unix
//! account  required    unix
//! session  optional    env        FERRUM_SESSION=1
//! ```
//!
//! * types: `auth`, `account`, `password`, `session`
//! * controls: `required`, `requisite`, `sufficient`, `optional`
//! * modules: `unix`, `deny`, `permit`, `env`, `limits`, `loginuid`, `session`
//! * at most 4 arguments per rule, 64 rules per file, 512 bytes per line.
//!
//! Module execution is not implemented in this pass.  `unix` needs a live
//! shadow file and password entry; `limits`/`loginuid`/`session` need the
//! kernel credential/session API, which does not exist yet.  The evaluator
//! takes a caller-supplied [`Handler`], is host-tested with a mock, and
//! **fails closed** when a handler returns `Ignore` or when a type has no
//! rules.  `authprobe` exercises parsing with a fixed record and explicitly
//! reports that guest authentication is blocked.

pub const MAX_RULES: usize = 64;
pub const MAX_ARGS: usize = 4;
pub const MAX_LINE: usize = 512;
pub const MAX_ARG_KEY: usize = 32;
pub const MAX_ARG_VALUE: usize = 64;

/// Services this parser is intended for.  The file path is the caller's
/// responsibility because `/etc` is not writable in M1.
pub const SERVICES: [&str; 3] = ["login", "su", "passwd"];

/// Reason printed by probes and used by future login code until the kernel
/// credential/session path exists.  Do not turn this into a success message.
pub const GUEST_AUTH_BLOCK: &str = "guest PAM stack execution blocked: this is a bounded parser/evaluator with host tests only; login/su/passwd call shadow directly, and there is no libpam/dlopen/.so module ABI";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PamType {
    Auth,
    Account,
    Password,
    Session,
}

impl PamType {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auth" => Some(Self::Auth),
            "account" => Some(Self::Account),
            "password" => Some(Self::Password),
            "session" => Some(Self::Session),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Account => "account",
            Self::Password => "password",
            Self::Session => "session",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Required,
    Requisite,
    Sufficient,
    Optional,
}

impl Control {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "required" => Some(Self::Required),
            "requisite" => Some(Self::Requisite),
            "sufficient" => Some(Self::Sufficient),
            "optional" => Some(Self::Optional),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Requisite => "requisite",
            Self::Sufficient => "sufficient",
            Self::Optional => "optional",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Module {
    Unix,
    Deny,
    Permit,
    Env,
    Limits,
    Loginuid,
    Session,
}

impl Module {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unix" => Some(Self::Unix),
            "deny" => Some(Self::Deny),
            "permit" => Some(Self::Permit),
            "env" => Some(Self::Env),
            "limits" => Some(Self::Limits),
            "loginuid" => Some(Self::Loginuid),
            "session" => Some(Self::Session),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Unix => "unix",
            Self::Deny => "deny",
            Self::Permit => "permit",
            Self::Env => "env",
            Self::Limits => "limits",
            Self::Loginuid => "loginuid",
            Self::Session => "session",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arg<'a> {
    pub key: &'a str,
    pub value: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub struct Rule<'a> {
    pub kind: PamType,
    pub control: Control,
    pub module: Module,
    args: [Option<Arg<'a>>; MAX_ARGS],
    nargs: usize,
}

impl<'a> Rule<'a> {
    /// Placeholder for fixed-size rule arrays before parsing.  It is a valid
    /// rule value but carries no authority; always replace it via [`parse`].
    pub const fn placeholder() -> Self {
        Self {
            kind: PamType::Auth,
            control: Control::Required,
            module: Module::Deny,
            args: [None; MAX_ARGS],
            nargs: 0,
        }
    }

    pub fn args(&self) -> &[Option<Arg<'a>>] {
        &self.args[..self.nargs]
    }

    pub fn arg(&self, i: usize) -> Option<Arg<'a>> {
        if i < self.nargs {
            self.args[i]
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NotText,
    LineTooLong,
    TooManyRules,
    TooManyArgs,
    ArgTooLong,
    BadType,
    BadControl,
    BadModule,
    BadArg,
    UnknownArg,
    MissingArgValue,
    DuplicateName,
}

/// Parse one bounded service file.  Blank lines and full-line `#` comments
/// are ignored.  Inline comments are not special; `#` inside a token is
/// rejected by argument validation (or by module parsing for the first three
/// fields).  No rules at all is accepted by the parser and denied by
/// [`evaluate`].
pub fn parse<'a>(data: &'a [u8], out: &mut [Rule<'a>]) -> Result<usize, Error> {
    let text = core::str::from_utf8(data).map_err(|_| Error::NotText)?;
    let mut count = 0usize;
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.len() > MAX_LINE {
            return Err(Error::LineTooLong);
        }
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if count >= out.len() || count >= MAX_RULES {
            return Err(Error::TooManyRules);
        }
        let mut tokens = line.split_ascii_whitespace();
        let kind = PamType::parse(tokens.next().ok_or(Error::BadType)?).ok_or(Error::BadType)?;
        let control =
            Control::parse(tokens.next().ok_or(Error::BadControl)?).ok_or(Error::BadControl)?;
        let module =
            Module::parse(tokens.next().ok_or(Error::BadModule)?).ok_or(Error::BadModule)?;
        let mut args = [None; MAX_ARGS];
        let mut nargs = 0usize;
        for token in tokens {
            if nargs >= MAX_ARGS {
                return Err(Error::TooManyArgs);
            }
            let arg = parse_arg(token)?;
            args[nargs] = Some(arg);
            nargs += 1;
        }
        validate_module_args(module, &args[..nargs])?;
        for previous in &out[..count] {
            if previous.kind == kind
                && previous.module == module
                && previous.control == control
                && same_args(previous, &args[..nargs])
            {
                return Err(Error::DuplicateName);
            }
        }
        out[count] = Rule {
            kind,
            control,
            module,
            args,
            nargs,
        };
        count += 1;
    }
    Ok(count)
}

fn parse_arg(token: &str) -> Result<Arg<'_>, Error> {
    if token.len() > MAX_ARG_KEY + 1 + MAX_ARG_VALUE {
        return Err(Error::ArgTooLong);
    }
    let (key, value) = match token.split_once('=') {
        Some((k, v)) => (k, Some(v)),
        None => (token, None),
    };
    if key.is_empty() || key.len() > MAX_ARG_KEY {
        return Err(Error::BadArg);
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(Error::BadArg);
    }
    if let Some(v) = value {
        if v.len() > MAX_ARG_VALUE
            || !v.bytes().all(|b| (0x21..=0x7e).contains(&b))
        {
            return Err(Error::BadArg);
        }
    }
    Ok(Arg { key, value })
}

fn validate_module_args(module: Module, args: &[Option<Arg<'_>>]) -> Result<(), Error> {
    match module {
        Module::Env | Module::Limits if args.is_empty() => {
            return Err(Error::MissingArgValue);
        }
        _ => {}
    }
    for arg in args.iter().flatten() {
        validate_module_arg(module, *arg)?;
    }
    Ok(())
}

fn validate_module_arg(module: Module, arg: Arg<'_>) -> Result<(), Error> {
    match module {
        Module::Unix => match (arg.key, arg.value) {
            ("nullok" | "try_first_pass" | "use_first_pass", None) => Ok(()),
            _ => Err(Error::UnknownArg),
        },
        Module::Env => {
            // env NAME=value (and optionally NAME only).  The key is checked
            // by parse_arg; the executor is responsible for NAME.
            if arg.value.is_none() {
                return Err(Error::MissingArgValue);
            }
            Ok(())
        }
        Module::Limits => match arg.key {
            "nproc" | "nofile" | "core" | "nice" => match arg.value {
                Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => Ok(()),
                _ => Err(Error::MissingArgValue),
            },
            _ => Err(Error::UnknownArg),
        },
        Module::Deny | Module::Permit | Module::Loginuid | Module::Session => {
            Err(Error::UnknownArg)
        }
    }
}

fn same_args(rule: &Rule<'_>, args: &[Option<Arg<'_>>]) -> bool {
    if rule.nargs != args.len() {
        return false;
    }
    for (a, b) in rule.args().iter().zip(args.iter()) {
        match (*a, *b) {
            (Some(a), Some(b)) if a.key == b.key && a.value == b.value => {}
            (None, None) => {}
            _ => return false,
        }
    }
    true
}

/// A module's result.  `Ignore` means "no decision"; a stack that only
/// ignores its rules fails closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failure,
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackResult {
    Granted,
    Denied,
}

pub trait Handler {
    fn run(&mut self, rule: &Rule<'_>, kind: PamType) -> Outcome;
}

/// Evaluate the Linux-PAM control semantics for one type:
/// * `requisite` failure stops with denial;
/// * `sufficient` success stops with grant unless a prior required failed;
/// * a `required` failure poisons the stack but evaluation continues;
/// * optional failures are neutral, but all-optional/all-failed is denial;
/// * no matching rules, or no success, denies.
pub fn evaluate<H: Handler>(rules: &[Rule<'_>], kind: PamType, handler: &mut H) -> StackResult {
    let mut any = false;
    let mut required_failed = false;
    let mut success = false;
    for rule in rules {
        if rule.kind != kind {
            continue;
        }
        any = true;
        let outcome = handler.run(rule, kind);
        match (rule.control, outcome) {
            (_, Outcome::Ignore) => {}
            (Control::Requisite, Outcome::Failure) => return StackResult::Denied,
            (Control::Required, Outcome::Failure) => required_failed = true,
            (Control::Sufficient, Outcome::Success) => {
                if !required_failed {
                    return StackResult::Granted;
                }
                success = true;
            }
            (_, Outcome::Success) => success = true,
            (_, Outcome::Failure) => {}
        }
    }
    if !any || required_failed || !success {
        StackResult::Denied
    } else {
        StackResult::Granted
    }
}
