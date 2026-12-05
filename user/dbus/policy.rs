//! Bounded D-Bus bus policy (`.busconfig` subset) for the native broker.
//!
//! The broker is a single-user M1 message bus, not a security boundary.  This
//! module implements the part of the dbus-daemon policy model that real
//! desktop services need: `<policy>` contexts selected by user or group and
//! ordered `allow`/`deny` rules for `own`, `send` and `receive`.
//!
//! Deliberately unsupported: `<include>`/`<includedir>`, `<auth>`,
//! `<servicedir>`, `<limit>`, `<standard_session_servicedirs>`, SELinux/AppArmor
//! labels, eavesdropping and `at_console`.  Unknown attributes and elements
//! are ignored, matching the "newer config on older daemon" rule.
//!
//! Rules are evaluated in file order; the last matching rule wins.  A rule
//! with no family attribute (`own`, `send_*`, `receive_*`) is a wildcard for
//! all three families.  If no rule matches, a session bus allows and a system
//! bus denies.  Group membership is read from the peer's live
//! `/proc/<pid>/status` (`Groups:`), so a task that dropped groups is seen
//! correctly; when `/proc` is unavailable the primary GID and `/etc/group`
//! membership by user name are used as a fallback.

#![allow(dead_code)]

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::os;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BusType {
    System,
    Session,
}

impl BusType {
    pub fn name(self) -> &'static str {
        match self {
            BusType::System => "system",
            BusType::Session => "session",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Own,
    Send,
    Receive,
}

pub struct Rule {
    pub allow: bool,
    /// `None` means every user (a `user="*"` context or no user attribute).
    pub uid: Option<u32>,
    /// `None` means every group.
    pub gid: Option<u32>,
    pub own: Option<String>,
    pub own_prefix: Option<String>,
    pub send_destination: Option<String>,
    pub send_interface: Option<String>,
    pub send_member: Option<String>,
    pub send_path: Option<String>,
    pub send_type: Option<u8>,
    pub receive_sender: Option<String>,
    pub receive_interface: Option<String>,
    pub receive_member: Option<String>,
    pub receive_path: Option<String>,
    pub receive_type: Option<u8>,
    /// `<allow eavesdrop="true"/>`: permits eavesdropping/monitor mode for the
    /// context.  The broker only grants it when a matching allow rule exists
    /// and no later deny rule overrides it.
    pub eavesdrop: Option<bool>,
    /// True when the rule carries no family attribute and therefore applies
    /// to own, send and receive.
    pub wildcard: bool,
    pub line: u32,
}

impl Rule {
    fn new(allow: bool, line: u32) -> Rule {
        Rule {
            allow,
            uid: None,
            gid: None,
            own: None,
            own_prefix: None,
            send_destination: None,
            send_interface: None,
            send_member: None,
            send_path: None,
            send_type: None,
            receive_sender: None,
            receive_interface: None,
            receive_member: None,
            receive_path: None,
            receive_type: None,
            eavesdrop: None,
            wildcard: false,
            line,
        }
    }

    fn has_family(&self) -> bool {
        self.own.is_some()
            || self.own_prefix.is_some()
            || self.send_destination.is_some()
            || self.send_interface.is_some()
            || self.send_member.is_some()
            || self.send_path.is_some()
            || self.send_type.is_some()
            || self.receive_sender.is_some()
            || self.receive_interface.is_some()
            || self.receive_member.is_some()
            || self.receive_path.is_some()
            || self.receive_type.is_some()
            || self.eavesdrop.is_some()
    }

    fn applies(&self, family: Family) -> bool {
        if self.wildcard {
            return true;
        }
        match family {
            Family::Own => self.own.is_some() || self.own_prefix.is_some(),
            Family::Send => {
                self.send_destination.is_some()
                    || self.send_interface.is_some()
                    || self.send_member.is_some()
                    || self.send_path.is_some()
                    || self.send_type.is_some()
            }
            Family::Receive => {
                self.receive_sender.is_some()
                    || self.receive_interface.is_some()
                    || self.receive_member.is_some()
                    || self.receive_path.is_some()
                    || self.receive_type.is_some()
            }
        }
    }

    fn applies_eavesdrop(&self) -> bool {
        self.eavesdrop.is_some()
    }
}

pub struct Policy {
    pub rules: Vec<Rule>,
    pub default_allow: bool,
    /// `<limit name="..." value="..."/>` entries from the bus config.  The
    /// broker applies the subset it can enforce honestly; unknown names are
    /// kept but ignored.
    pub limits: Vec<(String, u64)>,
    /// Parsed `/etc/passwd` names, used for numeric/name user contexts and
    /// the `/proc` fallback.
    users: Vec<(String, u32)>,
    /// Parsed `/etc/group`, used for group contexts and the `/proc` fallback.
    groups: Vec<(String, u32, Vec<String>)>,
}

impl Policy {
    /// Numeric value of a configured limit, if the config set one.
    pub fn limit(&self, name: &str) -> Option<u64> {
        self.limits
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| *v)
    }
    /// A limit clamped into `[min, max]` with `default` when unset.  Values
    /// that cannot be enforced are clamped rather than trusted.
    pub fn bounded_limit(&self, name: &str, default: u64, min: u64, max: u64) -> u64 {
        self.limit(name).unwrap_or(default).clamp(min, max)
    }
}

fn is_num(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn parse_num(s: &str) -> Option<u32> {
    if !is_num(s) {
        return None;
    }
    let mut v: u32 = 0;
    for b in s.bytes() {
        v = v.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(v)
}

fn split_fields(line: &str) -> Vec<&str> {
    line.split(':').collect()
}

fn load_users() -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let Ok(data) = os::read_file(b"/etc/passwd", 16 * 1024) else {
        return out;
    };
    let text = core::str::from_utf8(&data).unwrap_or("");
    for line in text.lines() {
        let f = split_fields(line);
        if f.len() < 3 {
            continue;
        }
        if let Some(uid) = parse_num(f[2]) {
            if out.len() < 64 {
                out.push((f[0].to_string(), uid));
            }
        }
    }
    out
}

fn load_groups() -> Vec<(String, u32, Vec<String>)> {
    let mut out = Vec::new();
    let Ok(data) = os::read_file(b"/etc/group", 16 * 1024) else {
        return out;
    };
    let text = core::str::from_utf8(&data).unwrap_or("");
    for line in text.lines() {
        let f = split_fields(line);
        if f.len() < 4 {
            continue;
        }
        let Some(gid) = parse_num(f[2]) else {
            continue;
        };
        let mut members = Vec::new();
        for m in f[3].split(',') {
            let m = m.trim();
            if !m.is_empty() && members.len() < 64 {
                members.push(m.to_string());
            }
        }
        if out.len() < 64 {
            out.push((f[0].to_string(), gid, members));
        }
    }
    out
}

/// Live supplementary groups for a peer task.  `/proc/<pid>/status` is the
/// kernel credential view; the fallback is deliberately labelled as file
/// data in the module comment.
pub fn groups_for(
    pid: u32,
    uid: u32,
    primary_gid: u32,
    users: &[(String, u32)],
    groups: &[(String, u32, Vec<String>)],
) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    out.push(primary_gid);
    let path = format!("/proc/{}/status", pid);
    if let Ok(data) = os::read_file(path.as_bytes(), 16 * 1024) {
        let text = core::str::from_utf8(&data).unwrap_or("");
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Groups:") {
                for tok in rest.split_whitespace() {
                    if let Some(g) = parse_num(tok) {
                        if out.len() < 32 && !out.contains(&g) {
                            out.push(g);
                        }
                    }
                }
            }
        }
        return out;
    }
    // `/proc` fallback: primary GID plus `/etc/group` membership by name.
    if let Some((name, _)) = users.iter().find(|(_, u)| *u == uid) {
        for (_, gid, members) in groups {
            if members.iter().any(|m| m == name) && !out.contains(gid) && out.len() < 32 {
                out.push(*gid);
            }
        }
    }
    out
}

impl Policy {
    pub fn load(bus_type: BusType, config: Option<&[u8]>) -> Result<Policy, &'static str> {
        let users = load_users();
        let groups = load_groups();
        let mut p = Policy {
            rules: Vec::new(),
            default_allow: matches!(bus_type, BusType::Session),
            limits: Vec::new(),
            users,
            groups,
        };
        match config {
            Some(data) => {
                p.parse_config(data)?;
                // A system config is deny-by-default when no rule matched.
                p.default_allow = matches!(bus_type, BusType::Session);
            }
            None => {
                if matches!(bus_type, BusType::System) {
                    // Built-in compatibility policy for the shipped image:
                    // root may own/send/receive; everyone else gets the
                    // session-like default deny from `default_allow=false`
                    // except the bus driver, which is always reachable for
                    // Hello/list/owner queries.
                    p.rules.push(make_allow("own", "*"));
                    p.rules.push(make_allow("send", "*"));
                    p.rules.push(make_allow("receive", "*"));
                    for r in p.rules.iter_mut() {
                        r.uid = Some(0);
                    }
                    p.rules.push(make_allow("send", "org.freedesktop.DBus"));
                    p.rules.push(make_allow("receive", "org.freedesktop.DBus"));
                }
            }
        }
        Ok(p)
    }

    fn parse_config(&mut self, data: &[u8]) -> Result<(), &'static str> {
        if data.len() > 128 * 1024 {
            return Err("config too large");
        }
        let text = core::str::from_utf8(data).map_err(|_| "config is not UTF-8")?;
        if !text.is_ascii() {
            // The scanner indexes bytes and slices tag text; rejecting
            // non-ASCII keeps malformed input out of string-boundary panics.
            return Err("config is not ASCII");
        }
        let (rules, limits) = parse_xml(text, &self.users, &self.groups)?;
        for r in rules {
            self.rules.push(r);
        }
        self.limits = limits;
        Ok(())
    }

    pub fn allow_own(&self, uid: u32, groups: &[u32], name: &str) -> bool {
        let mut decision = self.default_allow;
        for r in &self.rules {
            if !context_matches(r, uid, groups) || !r.applies(Family::Own) {
                continue;
            }
            let Some(pat) = &r.own else {
                if let Some(prefix) = &r.own_prefix {
                    let ok = name == prefix
                        || (name.starts_with(prefix.as_str())
                            && name.as_bytes().get(prefix.len()) == Some(&b'.'));
                    if ok {
                        decision = r.allow;
                    }
                } else if r.wildcard {
                    decision = r.allow;
                }
                continue;
            };
            if pat == "*" || pat == name {
                decision = r.allow;
            }
        }
        decision
    }

    pub fn allow_send(
        &self,
        uid: u32,
        groups: &[u32],
        dest: Option<&str>,
        dest_names: &[String],
        iface: &str,
        member: &str,
        path: &str,
        kind: u8,
    ) -> bool {
        let mut decision = self.default_allow;
        for r in &self.rules {
            if !context_matches(r, uid, groups) || !r.applies(Family::Send) {
                continue;
            }
            if let Some(t) = r.send_type {
                if t != kind {
                    continue;
                }
            }
            if let Some(v) = &r.send_interface {
                if v != "*" && v != iface {
                    continue;
                }
            }
            if let Some(v) = &r.send_member {
                if v != "*" && v != member {
                    continue;
                }
            }
            if let Some(v) = &r.send_path {
                if v != "*" && v != path {
                    continue;
                }
            }
            if let Some(v) = &r.send_destination {
                if v != "*" {
                    let mut hit = dest == Some(v.as_str());
                    if !hit {
                        hit = dest_names.iter().any(|n| n == v);
                    }
                    if !hit {
                        continue;
                    }
                }
            }
            decision = r.allow;
        }
        decision
    }

    pub fn allow_receive(
        &self,
        uid: u32,
        groups: &[u32],
        sender: &str,
        sender_names: &[String],
        iface: &str,
        member: &str,
        path: &str,
        kind: u8,
    ) -> bool {
        let mut decision = self.default_allow;
        for r in &self.rules {
            if !context_matches(r, uid, groups) || !r.applies(Family::Receive) {
                continue;
            }
            if let Some(t) = r.receive_type {
                if t != kind {
                    continue;
                }
            }
            if let Some(v) = &r.receive_interface {
                if v != "*" && v != iface {
                    continue;
                }
            }
            if let Some(v) = &r.receive_member {
                if v != "*" && v != member {
                    continue;
                }
            }
            if let Some(v) = &r.receive_path {
                if v != "*" && v != path {
                    continue;
                }
            }
            if let Some(v) = &r.receive_sender {
                if v != "*" && v != sender && !sender_names.iter().any(|n| n == v) {
                    continue;
                }
            }
            decision = r.allow;
        }
        decision
    }

    pub fn user_name(&self, uid: u32) -> Option<&str> {
        self.users.iter().find(|(_, u)| *u == uid).map(|(n, _)| n.as_str())
    }

    /// True when the peer's context may enter monitor mode.  A `session` bus
    /// has no privilege separation and defaults to allow; a `system` bus
    /// requires an explicit `<allow eavesdrop="true"/>` for the caller.
    pub fn allow_eavesdrop(&self, uid: u32, groups: &[u32]) -> bool {
        let mut decision = self.default_allow;
        for r in &self.rules {
            if !context_matches(r, uid, groups) || !r.applies_eavesdrop() {
                continue;
            }
            decision = r.allow && r.eavesdrop.unwrap_or(false);
        }
        decision
    }

    /// Groups for a peer at connection time.  See [`groups_for`].
    pub fn groups_for_peer(&self, pid: u32, uid: u32, primary_gid: u32) -> Vec<u32> {
        groups_for(pid, uid, primary_gid, &self.users, &self.groups)
    }
}

fn make_allow(field: &str, value: &str) -> Rule {
    let mut r = Rule::new(true, 0);
    match field {
        "own" => r.own = Some(value.to_string()),
        "send" => r.send_destination = Some(value.to_string()),
        "receive" => r.receive_sender = Some(value.to_string()),
        _ => {}
    }
    r
}

fn context_matches(r: &Rule, uid: u32, groups: &[u32]) -> bool {
    if let Some(u) = r.uid {
        if u != uid {
            return false;
        }
    }
    if let Some(g) = r.gid {
        if !groups.contains(&g) {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Minimal tag/attribute scanner.  It is not a general XML parser: D-Bus
// `.busconfig` is a small, well-formed subset and comments/attributes are the
// only syntax the policy needs.
// ---------------------------------------------------------------------------

struct Ctx {
    uid: Option<u32>,
    gid: Option<u32>,
}

fn resolve_user(name: &str, users: &[(String, u32)]) -> Option<u32> {
    if name == "*" {
        return None;
    }
    if let Some(v) = parse_num(name) {
        return Some(v);
    }
    users.iter().find(|(n, _)| n == name).map(|(_, u)| *u)
}

fn resolve_group(name: &str, groups: &[(String, u32, Vec<String>)]) -> Option<u32> {
    if name == "*" {
        return None;
    }
    if let Some(v) = parse_num(name) {
        return Some(v);
    }
    groups.iter().find(|(n, _, _)| n == name).map(|(_, g, _)| *g)
}

fn parse_attrs(s: &str) -> Option<Vec<(String, String)>> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] == b'/' || b[i] == b'>' {
            break;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'>' && b[i] != b'/' {
            i += 1;
        }
        let name = &s[start..i];
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] != b'=' {
            return None;
        }
        i += 1;
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || (b[i] != b'"' && b[i] != b'\'') {
            return None;
        }
        let quote = b[i];
        i += 1;
        let vstart = i;
        while i < b.len() && b[i] != quote {
            i += 1;
        }
        if i >= b.len() {
            return None;
        }
        let value = &s[vstart..i];
        i += 1;
        if out.len() >= 64 {
            return None;
        }
        out.push((name.to_string(), value.to_string()));
    }
    Some(out)
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

fn parse_xml(
    text: &str,
    users: &[(String, u32)],
    groups: &[(String, u32, Vec<String>)],
) -> Result<(Vec<Rule>, Vec<(String, u64)>), &'static str> {
    let mut rules: Vec<Rule> = Vec::new();
    let mut limits: Vec<(String, u64)> = Vec::new();
    let mut ctx: Option<Ctx> = None;
    let mut stack: Vec<Option<Ctx>> = Vec::new();
    let mut i = 0usize;
    let b = text.as_bytes();
    let mut line = 1u32;
    while i < b.len() {
        if b[i] == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        if text[i..].starts_with("<!--") {
            if let Some(end) = text[i + 4..].find("-->") {
                for c in text[i..i + 4 + end].bytes() {
                    if c == b'\n' {
                        line += 1;
                    }
                }
                i += 4 + end + 3;
                continue;
            }
            return Err("unterminated XML comment");
        }
        if text[i..].starts_with("<?") || text[i..].starts_with("<!") {
            match text[i..].find('>') {
                Some(end) => {
                    i += end + 1;
                    continue;
                }
                None => return Err("unterminated XML declaration"),
            }
        }
        let start = i + 1;
        let closing = b.get(start) == Some(&b'/');
        let name_start = if closing { start + 1 } else { start };
        let mut j = name_start;
        while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'>' && b[j] != b'/' {
            j += 1;
        }
        if j == name_start {
            return Err("empty XML tag");
        }
        let tag = &text[name_start..j];
        // Find the end of the tag while respecting quoted attribute values.
        let mut k = j;
        let mut quote = 0u8;
        while k < b.len() {
            let c = b[k];
            if quote != 0 {
                if c == quote {
                    quote = 0;
                }
            } else if c == b'"' || c == b'\'' {
                quote = c;
            } else if c == b'>' {
                break;
            }
            k += 1;
        }
        if k >= b.len() {
            return Err("unterminated XML tag");
        }
        let body = &text[j..k];
        let self_closing = body.trim_end().ends_with('/');
        let name = tag.trim_start_matches('/');
        let attrs = match parse_attrs(body) {
            Some(a) => a,
            None => return Err("malformed XML attributes"),
        };
        if !closing {
            if name == "policy" {
                let user = attr(&attrs, "user").and_then(|v| resolve_user(v, users));
                let group = attr(&attrs, "group").and_then(|v| resolve_group(v, groups));
                // An unknown non-wildcard user/group would make the context
                // dead; fail loudly rather than silently widening a policy.
                if attr(&attrs, "user").map(|v| v != "*").unwrap_or(false) && user.is_none() {
                    return Err("unknown user in policy context");
                }
                if attr(&attrs, "group").map(|v| v != "*").unwrap_or(false) && group.is_none() {
                    return Err("unknown group in policy context");
                }
                let c = Ctx {
                    uid: user,
                    gid: group,
                };
                stack.push(ctx);
                ctx = Some(c);
                if self_closing {
                    ctx = stack.pop().flatten();
                }
            } else if name == "allow" || name == "deny" {
                let allow = name == "allow";
                let mut r = Rule::new(allow, line);
                if let Some(c) = &ctx {
                    r.uid = c.uid;
                    r.gid = c.gid;
                }
                if let Some(v) = attr(&attrs, "own") {
                    r.own = Some(v.to_string());
                }
                if let Some(v) = attr(&attrs, "own_prefix") {
                    r.own_prefix = Some(v.to_string());
                }
                if let Some(v) = attr(&attrs, "send_destination") {
                    r.send_destination = Some(v.to_string());
                }
                if let Some(v) = attr(&attrs, "send_interface") {
                    r.send_interface = Some(v.to_string());
                }
                if let Some(v) = attr(&attrs, "send_member") {
                    r.send_member = Some(v.to_string());
                }
                if let Some(v) = attr(&attrs, "send_path") {
                    r.send_path = Some(v.to_string());
                }
                if let Some(v) = attr(&attrs, "send_type") {
                    r.send_type = dbus_type(v);
                    if r.send_type.is_none() {
                        return Err("unknown send_type");
                    }
                }
                if let Some(v) = attr(&attrs, "receive_sender") {
                    r.receive_sender = Some(v.to_string());
                }
                if let Some(v) = attr(&attrs, "receive_interface") {
                    r.receive_interface = Some(v.to_string());
                }
                if let Some(v) = attr(&attrs, "receive_member") {
                    r.receive_member = Some(v.to_string());
                }
                if let Some(v) = attr(&attrs, "receive_path") {
                    r.receive_path = Some(v.to_string());
                }
                if let Some(v) = attr(&attrs, "receive_type") {
                    r.receive_type = dbus_type(v);
                    if r.receive_type.is_none() {
                        return Err("unknown receive_type");
                    }
                }
                if let Some(v) = attr(&attrs, "eavesdrop") {
                    match v {
                        "true" => r.eavesdrop = Some(true),
                        "false" => r.eavesdrop = Some(false),
                        _ => return Err("eavesdrop must be true or false"),
                    }
                }
                r.wildcard = !r.has_family();
                if rules.len() >= 512 {
                    return Err("too many policy rules");
                }
                rules.push(r);
                if self_closing {
                    // no context change
                }
            } else if name == "limit" {
                // dbus config spells limits as <limit name="...">VALUE</limit>;
                // the value is element text, not an attribute.  Accept the
                // attribute form too for tolerance.
                let lname = attr(&attrs, "name");
                if let Some(lname) = lname {
                    let text_value = text[k + 1..]
                        .split('<')
                        .next()
                        .unwrap_or("")
                        .trim();
                    let lvalue = attr(&attrs, "value").unwrap_or(text_value);
                    if let Some(v) = parse_num(lvalue) {
                        if limits.len() >= 64 {
                            return Err("too many limit elements");
                        }
                        limits.push((lname.to_string(), v as u64));
                    } else {
                        return Err("limit value is not a number");
                    }
                }
            } else if self_closing {
                // ignored element
            } else if name == "busconfig" || name == "listen" || name == "servicedir" {
                // Structural elements we understand but do not need to act on.
            }
            // Unknown non-policy elements are ignored; no stack push.
        } else if name == "policy" {
            ctx = stack.pop().flatten();
        }
        i = k + 1;
    }
    if ctx.is_some() || !stack.is_empty() {
        return Err("unterminated policy element");
    }
    Ok((rules, limits))
}

fn dbus_type(name: &str) -> Option<u8> {
    match name {
        "method_call" => Some(crate::wire::TYPE_CALL),
        "method_return" => Some(crate::wire::TYPE_RETURN),
        "error" => Some(crate::wire::TYPE_ERROR),
        "signal" => Some(crate::wire::TYPE_SIGNAL),
        _ => None,
    }
}
