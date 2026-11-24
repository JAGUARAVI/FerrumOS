//! Strict Linux `/etc/shadow` nine-field parser/writer, account state, and an
//! atomic-update contract.
//!
//! Fields (Linux shadow(5)):
//!
//! `name:hash:lastchg:min:max:warn:inactive:expire:reserved`
//!
//! * `lastchg`, `min`, `max`, `warn`, `inactive`, `expire` are decimal UTC
//!   days since 1970-01-01, or empty.  `expire` is an absolute day; the
//!   others are day counts/offsets.
//! * `!` and `!!` are locked markers, `*` is a disabled hash, and an empty
//!   hash always denies.  A leading `!` in front of an Argon2id PHC string is
//!   a locked account that still has a hash.  Unknown `$...` schemes are
//!   parsed but classified `Unsupported` and deny.
//! * `reserved` must be empty in this M1 parser.
//!
//! Metadata policy: `/etc/shadow` must be regular, mode 0600, uid 0, gid 0,
//! with no granting ACL.  This module can check the mode/uid/gid triple but
//! cannot inspect ACLs; the VFS side must enforce "no granting ACL" (not yet
//! implemented in the kernel).
//!
//! Atomic update contract: [`atomic_replace`] implements the usual
//! create-temp -> write -> fsync(file) -> rename -> fsync(directory) order via
//! a caller-supplied [`Store`].  The host test implements this with
//! `open(O_CREAT|O_EXCL, 0600)`, `write`, `File::sync_all`, `rename`, and a
//! directory `sync_all`.  **The native FerrumOS ABI has no fsync/directory
//! fsync syscall yet, and no guest test has proven this order on FFS2**, so
//! no crash-durability claim is made for a guest update.  FFS2 COW metadata
//! is the current crash backstop, not a journal.

use crate::auth::phc;

pub const SHADOW_PATH: &str = "/etc/shadow";
pub const SHADOW_MODE: u32 = 0o600;
pub const SHADOW_UID: u32 = 0;
pub const SHADOW_GID: u32 = 0;
pub const MAX_NAME: usize = 32;
pub const MAX_HASH: usize = 128;
pub const MAX_LINE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    pub name: &'a str,
    pub hash: &'a str,
    pub last_change: Option<u32>,
    pub min: Option<u32>,
    pub max: Option<u32>,
    pub warn: Option<u32>,
    pub inactive: Option<u32>,
    pub expire: Option<u32>,
}

impl<'a> Entry<'a> {
    /// Construct an entry with an explicit hash and no aging fields.
    pub const fn new(name: &'a str, hash: &'a str) -> Self {
        Self {
            name,
            hash,
            last_change: None,
            min: None,
            max: None,
            warn: None,
            inactive: None,
            expire: None,
        }
    }

    pub fn with_hash(self, hash: &'a str) -> Self {
        Self { hash, ..self }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not exactly nine colon-separated fields.
    FieldCount,
    /// Empty, too long, or non-portable account name.
    BadName,
    /// Hash contains a control/space byte or is too long.
    BadHash,
    /// Numeric field is empty-but-required, non-decimal, or > u32::MAX.
    BadNumber,
    /// The reserved ninth field must be empty.
    ReservedNotEmpty,
    /// Duplicate account name in one file.
    Duplicate,
    /// Caller buffer is too small.
    BufferTooSmall,
    /// Input/output is not valid ASCII/UTF-8 text.
    NotText,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataError {
    Mode,
    Uid,
    Gid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashState {
    /// Parseable `$argon2id$v=19$...` hash (not locked).
    Argon2id,
    /// `!`, `!!`, `!<hash>`, ...
    Locked,
    /// `*` (and malformed `*...`), login disabled.
    Disabled,
    /// Empty password field: deny.
    Empty,
    /// A `$...` hash for another scheme: deny (no silent fallback).
    Unsupported,
    /// Not a recognisable crypt string: deny.
    Invalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginState {
    Ok,
    Locked,
    Disabled,
    EmptyHash,
    UnsupportedHash,
    InvalidHash,
    AccountExpired,
    /// Password aging says the password must be changed (or `lastchg == 0`).
    PasswordExpired,
    /// The post-expiry `inactive` window has also elapsed.
    Inactive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyState {
    Ok,
    Wrong,
    Locked,
    Disabled,
    EmptyHash,
    UnsupportedHash,
    InvalidHash,
    /// Work area smaller than the parsed cost.
    WorkTooSmall,
    /// Argon2 or PHC internals failed.
    HashError,
}

/// Parse one shadow line (no trailing newline).
pub fn parse_line(line: &str) -> Result<Entry<'_>, Error> {
    let mut fields = line.split(':');
    let name = fields.next().ok_or(Error::FieldCount)?;
    let hash = fields.next().ok_or(Error::FieldCount)?;
    let last = fields.next().ok_or(Error::FieldCount)?;
    let min = fields.next().ok_or(Error::FieldCount)?;
    let max = fields.next().ok_or(Error::FieldCount)?;
    let warn = fields.next().ok_or(Error::FieldCount)?;
    let inactive = fields.next().ok_or(Error::FieldCount)?;
    let expire = fields.next().ok_or(Error::FieldCount)?;
    let reserved = fields.next().ok_or(Error::FieldCount)?;
    if fields.next().is_some() {
        return Err(Error::FieldCount);
    }
    if !reserved.is_empty() {
        return Err(Error::ReservedNotEmpty);
    }
    validate_name(name)?;
    validate_hash(hash)?;
    Ok(Entry {
        name,
        hash,
        last_change: parse_opt_u32(last)?,
        min: parse_opt_u32(min)?,
        max: parse_opt_u32(max)?,
        warn: parse_opt_u32(warn)?,
        inactive: parse_opt_u32(inactive)?,
        expire: parse_opt_u32(expire)?,
    })
}

/// Parse a whole shadow file.  Blank lines are ignored; comments are not
/// recognised (Linux shadow files do not use them).  Duplicate names are
/// rejected rather than letting the first or last entry win silently.
pub fn parse_file<'a>(data: &'a [u8], out: &mut [Entry<'a>]) -> Result<usize, Error> {
    let text = core::str::from_utf8(data).map_err(|_| Error::NotText)?;
    let mut count = 0usize;
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.is_empty() {
            continue;
        }
        let entry = parse_line(line)?;
        if out[..count].iter().any(|e| e.name == entry.name) {
            return Err(Error::Duplicate);
        }
        if count >= out.len() {
            return Err(Error::BufferTooSmall);
        }
        out[count] = entry;
        count += 1;
    }
    Ok(count)
}

/// Linear lookup by exact account name.
pub fn find<'a, 'b>(entries: &'b [Entry<'a>], name: &str) -> Option<&'b Entry<'a>> {
    entries.iter().find(|e| e.name == name)
}

fn validate_name(name: &str) -> Result<(), Error> {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > MAX_NAME {
        return Err(Error::BadName);
    }
    let first = b[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return Err(Error::BadName);
    }
    for (i, &c) in b.iter().enumerate() {
        if i == b.len() - 1 && c == b'$' {
            continue;
        }
        if !(c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c == b'.') {
            return Err(Error::BadName);
        }
    }
    Ok(())
}

fn validate_hash(hash: &str) -> Result<(), Error> {
    if hash.len() > MAX_HASH {
        return Err(Error::BadHash);
    }
    for &c in hash.as_bytes() {
        if !(0x21..=0x7e).contains(&c) {
            return Err(Error::BadHash);
        }
    }
    Ok(())
}

fn parse_opt_u32(field: &str) -> Result<Option<u32>, Error> {
    if field.is_empty() {
        return Ok(None);
    }
    if field.len() > 10 || !field.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::BadNumber);
    }
    field.parse::<u32>().map(Some).map_err(|_| Error::BadNumber)
}

/// Classify a shadow hash field without doing any hashing.
pub fn hash_state(hash: &str) -> HashState {
    if hash.is_empty() {
        HashState::Empty
    } else if hash.starts_with('!') {
        HashState::Locked
    } else if hash.starts_with('*') {
        HashState::Disabled
    } else if hash.starts_with("$argon2id$") {
        match phc::parse(hash.as_bytes()) {
            Ok(_) => HashState::Argon2id,
            Err(_) => HashState::Invalid,
        }
    } else if hash.starts_with('$') {
        HashState::Unsupported
    } else {
        HashState::Invalid
    }
}

/// True for `!` / `!!`: locked and no usable hash to unlock to.
pub fn locked_without_hash(hash: &str) -> bool {
    hash == "!" || hash == "!!"
}

/// UTC day number from a Unix timestamp.  The caller obtains seconds from the
/// realtime clock (CMOS RTC in FerrumOS), not PIT uptime.
pub fn utc_day_from_unix_secs(secs: u64) -> u32 {
    (secs / 86_400).min(u32::MAX as u64) as u32
}

pub fn account_expired(entry: &Entry<'_>, today: u32) -> bool {
    match entry.expire {
        Some(expire) => today >= expire,
        None => false,
    }
}

/// Linux-style login state: account expiry first, then password aging.
///
/// `lastchg == 0` is the conventional "must change password" marker used by
/// `passwd -e`; it is reported as a password expiry.
pub fn login_state(entry: &Entry<'_>, today: u32) -> LoginState {
    match hash_state(entry.hash) {
        HashState::Locked => return LoginState::Locked,
        HashState::Disabled => return LoginState::Disabled,
        HashState::Empty => return LoginState::EmptyHash,
        HashState::Unsupported => return LoginState::UnsupportedHash,
        HashState::Invalid => return LoginState::InvalidHash,
        HashState::Argon2id => {}
    }
    if account_expired(entry, today) {
        return LoginState::AccountExpired;
    }
    if let Some(last) = entry.last_change {
        if last == 0 {
            return LoginState::PasswordExpired;
        }
        if let Some(max) = entry.max {
            let expiry = last.saturating_add(max);
            if today > expiry {
                if let Some(inactive) = entry.inactive {
                    if today > expiry.saturating_add(inactive) {
                        return LoginState::Inactive;
                    }
                }
                return LoginState::PasswordExpired;
            }
        }
    }
    LoginState::Ok
}

/// `passwd` for a non-root user: minimum-age enforcement.
pub fn password_change_allowed(entry: &Entry<'_>, today: u32) -> bool {
    match entry.last_change {
        None | Some(0) => true,
        Some(last) => match entry.min {
            Some(min) => today >= last.saturating_add(min),
            None => true,
        },
    }
}

/// Days until the password expires, if a finite maximum is configured and the
/// password has not already expired.
pub fn password_warn_days(entry: &Entry<'_>, today: u32) -> Option<u32> {
    let last = entry.last_change?;
    let max = entry.max?;
    if last == 0 {
        return Some(0);
    }
    let expiry = last.saturating_add(max);
    if today <= expiry {
        Some(expiry - today)
    } else {
        None
    }
}

/// Verify a password only against the hash field, without applying account
/// expiry (callers must also call [`login_state`]).  Uses constant-time tag
/// comparison inside `phc::verify`; the work area is wiped there.
pub fn verify_password(entry: &Entry<'_>, password: &[u8], work: &mut [u64]) -> VerifyState {
    match hash_state(entry.hash) {
        HashState::Locked => return VerifyState::Locked,
        HashState::Disabled => return VerifyState::Disabled,
        HashState::Empty => return VerifyState::EmptyHash,
        HashState::Unsupported => return VerifyState::UnsupportedHash,
        HashState::Invalid => return VerifyState::InvalidHash,
        HashState::Argon2id => {}
    }
    match phc::verify(password, entry.hash.as_bytes(), work) {
        Ok(phc::Verify::Ok) => VerifyState::Ok,
        Ok(phc::Verify::Wrong) => VerifyState::Wrong,
        Err(phc::Error::WorkTooSmall) => VerifyState::WorkTooSmall,
        Err(_) => VerifyState::HashError,
    }
}

/// Lock a hash field: empty becomes `!!` (locked, no password), an existing
/// hash gains a leading `!`, and an already locked field is copied unchanged.
pub fn lock_hash(hash: &str, out: &mut [u8]) -> Result<usize, Error> {
    validate_hash(hash)?;
    let need = if hash.is_empty() {
        2
    } else if hash.starts_with('!') {
        hash.len()
    } else {
        hash.len() + 1
    };
    if out.len() < need {
        return Err(Error::BufferTooSmall);
    }
    if hash.is_empty() {
        out[..2].copy_from_slice(b"!!");
        return Ok(2);
    }
    if hash.starts_with('!') {
        out[..hash.len()].copy_from_slice(hash.as_bytes());
        return Ok(hash.len());
    }
    out[0] = b'!';
    out[1..1 + hash.len()].copy_from_slice(hash.as_bytes());
    Ok(1 + hash.len())
}

/// Unlock a hash field by stripping all leading `!` markers.  `!!` becomes
/// empty (login still denies until a password is set), and `!*` becomes `*`
/// (still disabled) rather than silently enabling a disabled account.
pub fn unlock_hash(hash: &str, out: &mut [u8]) -> Result<usize, Error> {
    validate_hash(hash)?;
    let rest = hash.trim_start_matches('!');
    if out.len() < rest.len() {
        return Err(Error::BufferTooSmall);
    }
    out[..rest.len()].copy_from_slice(rest.as_bytes());
    Ok(rest.len())
}

/// Serialize one entry with a trailing newline.
pub fn write_entry(entry: &Entry<'_>, out: &mut [u8]) -> Result<usize, Error> {
    validate_name(entry.name)?;
    validate_hash(entry.hash)?;
    let mut pos = 0usize;
    append(out, &mut pos, entry.name.as_bytes())?;
    append(out, &mut pos, b":")?;
    append(out, &mut pos, entry.hash.as_bytes())?;
    append(out, &mut pos, b":")?;
    append_opt_u32(out, &mut pos, entry.last_change)?;
    append(out, &mut pos, b":")?;
    append_opt_u32(out, &mut pos, entry.min)?;
    append(out, &mut pos, b":")?;
    append_opt_u32(out, &mut pos, entry.max)?;
    append(out, &mut pos, b":")?;
    append_opt_u32(out, &mut pos, entry.warn)?;
    append(out, &mut pos, b":")?;
    append_opt_u32(out, &mut pos, entry.inactive)?;
    append(out, &mut pos, b":")?;
    append_opt_u32(out, &mut pos, entry.expire)?;
    append(out, &mut pos, b":\n")?;
    Ok(pos)
}

/// Serialize a complete shadow file.
pub fn write_file(entries: &[Entry<'_>], out: &mut [u8]) -> Result<usize, Error> {
    let mut pos = 0usize;
    for entry in entries {
        if pos >= out.len() {
            return Err(Error::BufferTooSmall);
        }
        let n = write_entry(entry, &mut out[pos..])?;
        pos += n;
    }
    Ok(pos)
}

fn append(out: &mut [u8], pos: &mut usize, bytes: &[u8]) -> Result<(), Error> {
    if *pos + bytes.len() > out.len() {
        return Err(Error::BufferTooSmall);
    }
    out[*pos..*pos + bytes.len()].copy_from_slice(bytes);
    *pos += bytes.len();
    Ok(())
}

fn append_opt_u32(out: &mut [u8], pos: &mut usize, value: Option<u32>) -> Result<(), Error> {
    let value = match value {
        Some(v) => v,
        None => return Ok(()),
    };
    let mut buf = [0u8; 10];
    let mut n = 0usize;
    let mut v = value;
    if v == 0 {
        return append(out, pos, b"0");
    }
    while v > 0 {
        buf[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    while n > 0 {
        n -= 1;
        append(out, pos, &buf[n..n + 1])?;
    }
    Ok(())
}

/// Check the `/etc/shadow` mode/owner policy.  `mode` may contain file type
/// bits; only permission bits (`0o7777`) are compared.
pub fn check_mode_owner(mode: u32, uid: u32, gid: u32) -> Result<(), MetadataError> {
    if mode & 0o7777 != SHADOW_MODE {
        return Err(MetadataError::Mode);
    }
    if uid != SHADOW_UID {
        return Err(MetadataError::Uid);
    }
    if gid != SHADOW_GID {
        return Err(MetadataError::Gid);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Atomic update contract
// ---------------------------------------------------------------------------

/// Filesystem operations needed for a durable shadow replace.
///
/// The expected implementation, in order:
/// 1. `create_temp`: open `shadow.tmp` with `O_CREAT|O_EXCL|O_WRONLY`,
///    mode 0600 (never follow an existing symlink).
/// 2. `write_temp`: write the complete new file.
/// 3. `sync_temp`: `fsync`/`fdatasync` the temporary file.
/// 4. `rename_temp`: `rename("shadow.tmp", "shadow")` (atomic replacement in
///    one directory).
/// 5. `sync_dir`: open the directory and `fsync` it so the rename survives a
///    power loss.
///
/// If any step before the rename fails, the caller removes the temporary so a
/// stale file is not left behind.  After the rename the new content is
/// visible; a directory-sync failure means durability is unknown, not that
/// the old file is intact.
pub trait Store {
    type Error;

    fn create_temp(&mut self, mode: u32) -> Result<(), Self::Error>;
    fn write_temp(&mut self, data: &[u8]) -> Result<(), Self::Error>;
    fn sync_temp(&mut self) -> Result<(), Self::Error>;
    fn rename_temp(&mut self) -> Result<(), Self::Error>;
    fn sync_dir(&mut self) -> Result<(), Self::Error>;
    fn remove_temp(&mut self);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicError<E> {
    Create(E),
    Write(E),
    Sync(E),
    Rename(E),
    /// Rename completed; directory durability is unknown.
    SyncDir(E),
}

/// Replace the shadow file using the order documented on [`Store`].
pub fn atomic_replace<S: Store>(store: &mut S, data: &[u8]) -> Result<(), AtomicError<S::Error>> {
    store
        .create_temp(SHADOW_MODE)
        .map_err(AtomicError::Create)?;
    if let Err(e) = store.write_temp(data) {
        store.remove_temp();
        return Err(AtomicError::Write(e));
    }
    if let Err(e) = store.sync_temp() {
        store.remove_temp();
        return Err(AtomicError::Sync(e));
    }
    if let Err(e) = store.rename_temp() {
        store.remove_temp();
        return Err(AtomicError::Rename(e));
    }
    if let Err(e) = store.sync_dir() {
        return Err(AtomicError::SyncDir(e));
    }
    Ok(())
}
