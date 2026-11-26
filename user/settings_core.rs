// FerrumOS settings store shared by the native `settings` CLI and the
// Settings GUI.  Included after `userlib.rs`:
//
//     include!("../userlib.rs");
//     include!("../settings_core.rs");
//
// Storage: `/disk/etc/ferrum/settings.conf`, a bounded key=value file.  Writes
// go to `settings.conf.tmp`, are mode-adjusted, then renamed over the target
// so a crash leaves either the old or the new file.  The kernel's `netd` boot
// hook parses the same keys (bounded subset) for hostname/net.mode; `theme`
// is owned by userland.
//
// This module performs no authentication and is not a security boundary: the
// serial console and the M1 desktop run as root.

pub const SETTINGS_DIR: &[u8] = b"/disk/etc/ferrum";
pub const SETTINGS_PATH: &[u8] = b"/disk/etc/ferrum/settings.conf";
pub const SETTINGS_TMP: &[u8] = b"/disk/etc/ferrum/settings.conf.tmp";
pub const SETTINGS_MAX_BYTES: usize = 2048;
pub const SETTINGS_FILE_MODE: u32 = 0o644;
pub const SETTINGS_DEFAULT_THEME: &[u8] = b"ferrum";

pub const NET_MODE_DHCP: u8 = 0;
pub const NET_MODE_STATIC: u8 = 1;

const fn cstr<const N: usize>(src: &[u8]) -> [u8; N] {
    let mut out = [0u8; N];
    let mut i = 0;
    while i < src.len() && i < N {
        out[i] = src[i];
        i += 1;
    }
    out
}

/// Stable key list (order is the serialization order); the GUI can render
/// these rows directly.
pub const SETTINGS_KEYS: [&[u8]; 8] = [
    b"hostname",
    b"net.mode",
    b"net.ip",
    b"net.prefix",
    b"net.gw",
    b"net.dns",
    b"theme",
    b"desktop.tiling",
];

#[derive(Clone, Copy)]
pub struct Settings {
    pub hostname: [u8; 64],
    pub hostname_len: usize,
    /// `NET_MODE_DHCP` or `NET_MODE_STATIC`.
    pub net_mode: u8,
    /// Network-order IPv4 words (same as `NetInfo`/`NetCtlResp`).
    pub ip: u32,
    pub prefix: u8,
    pub gw: u32,
    pub dns: u32,
    pub theme: [u8; 32],
    pub theme_len: usize,
    /// Compositor layout mode the desktop asks for at startup: `false` is the
    /// floating default, `true` starts the compositor in master/stack tiling.
    /// Persisted so the layout survives a reboot instead of needing
    /// `--tiling` on a hand-typed command line.
    pub desktop_tiling: bool,
}

impl Settings {
    pub const fn defaults() -> Self {
        Settings {
            hostname: cstr::<64>(b"ferrum"),
            hostname_len: 6,
            net_mode: NET_MODE_DHCP,
            ip: 0x0a00_020f,
            prefix: 24,
            gw: 0x0a00_0202,
            dns: 0x0a00_0203,
            theme: cstr::<32>(SETTINGS_DEFAULT_THEME),
            theme_len: 6,
            desktop_tiling: false,
        }
    }

    pub fn hostname(&self) -> &[u8] {
        &self.hostname[..self.hostname_len]
    }

    pub fn theme(&self) -> &[u8] {
        &self.theme[..self.theme_len]
    }

    pub fn mode_name(&self) -> &'static [u8] {
        if self.net_mode == NET_MODE_STATIC {
            b"static"
        } else {
            b"dhcp"
        }
    }

    /// Set one key from its textual value.  Unknown keys, invalid hostnames,
    /// malformed addresses and out-of-range prefixes are rejected.
    pub fn set(&mut self, key: &[u8], value: &[u8]) -> bool {
        match key {
            b"hostname" => {
                if !valid_hostname(value) {
                    return false;
                }
                self.hostname = [0; 64];
                self.hostname[..value.len()].copy_from_slice(value);
                self.hostname_len = value.len();
                true
            }
            b"net.mode" => {
                if value == b"dhcp" {
                    self.net_mode = NET_MODE_DHCP;
                    true
                } else if value == b"static" {
                    self.net_mode = NET_MODE_STATIC;
                    true
                } else {
                    false
                }
            }
            b"net.ip" => match parse_ipv4(value) {
                Some(ip) if ip != 0 => {
                    self.ip = ip;
                    true
                }
                _ => false,
            },
            b"net.prefix" => match parse_prefix(value) {
                Some(p) if p >= 1 && p <= 32 => {
                    self.prefix = p;
                    true
                }
                _ => false,
            },
            b"net.gw" => match parse_ipv4(value) {
                Some(ip) => {
                    self.gw = ip;
                    true
                }
                None => false,
            },
            b"net.dns" => match parse_ipv4(value) {
                Some(ip) => {
                    self.dns = ip;
                    true
                }
                None => false,
            },
            b"desktop.tiling" => {
                if value == b"on" || value == b"true" || value == b"1" {
                    self.desktop_tiling = true;
                    true
                } else if value == b"off" || value == b"false" || value == b"0" {
                    self.desktop_tiling = false;
                    true
                } else {
                    false
                }
            }
            b"theme" => {
                if !valid_theme(value) {
                    return false;
                }
                self.theme = [0; 32];
                self.theme[..value.len()].copy_from_slice(value);
                self.theme_len = value.len();
                true
            }
            _ => false,
        }
    }

    /// Copy a key's textual value into `out`; returns the length or `None`
    /// for an unknown key / too-small buffer.
    pub fn get(&self, key: &[u8], out: &mut [u8]) -> Option<usize> {
        match key {
            b"hostname" => copy_out(self.hostname(), out),
            b"net.mode" => copy_out(self.mode_name(), out),
            b"net.ip" => Some(format_ip(self.ip, out)),
            b"net.prefix" => Some(push_dec(self.prefix as u32, out, 0)),
            b"net.gw" => Some(format_ip(self.gw, out)),
            b"net.dns" => Some(format_ip(self.dns, out)),
            b"theme" => copy_out(self.theme(), out),
            b"desktop.tiling" => copy_out(if self.desktop_tiling { b"on" } else { b"off" }, out),
            _ => None,
        }
    }

    pub fn mask(&self) -> u32 {
        ipv4_mask(self.prefix)
    }
}

pub struct SettingsLoad {
    pub settings: Settings,
    /// True when `settings.conf` was opened and parsed.
    pub found: bool,
    /// Open/read error (`0` when missing counts as defaults, not failure).
    pub err: isize,
    /// The file exceeded `SETTINGS_MAX_BYTES`; the prefix was parsed.
    pub truncated: bool,
}

/// Parse a store buffer into defaults + key overrides.  Invalid lines are
/// ignored (a corrupt value must not make the system unbootable).
pub fn parse_settings(data: &[u8]) -> Settings {
    let mut s = Settings::defaults();
    for raw in data.split(|&b| b == b'\n') {
        let line = trim_ascii(raw);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let Some(eq) = line.iter().position(|&b| b == b'=') else {
            continue;
        };
        let key = trim_ascii(&line[..eq]);
        let value = trim_ascii(&line[eq + 1..]);
        let _ = s.set(key, value);
    }
    s
}

/// Load `/disk/etc/ferrum/settings.conf`.  Missing file means defaults.
pub fn load_settings() -> SettingsLoad {
    let mut buf = [0u8; SETTINGS_MAX_BYTES];
    let fd = open(SETTINGS_PATH, O_RDONLY);
    if fd < 0 {
        return SettingsLoad {
            settings: Settings::defaults(),
            found: false,
            err: fd,
            truncated: false,
        };
    }
    let mut got = 0usize;
    let mut truncated = false;
    loop {
        if got == buf.len() {
            // Probe one byte to distinguish exactly-full from overlong.
            let mut probe = [0u8; 1];
            let r = read(fd as usize, &mut probe);
            if r > 0 {
                truncated = true;
            }
            break;
        }
        let r = read(fd as usize, &mut buf[got..]);
        if r < 0 {
            close(fd as usize);
            return SettingsLoad {
                settings: Settings::defaults(),
                found: false,
                err: r,
                truncated: false,
            };
        }
        if r == 0 {
            break;
        }
        got += r as usize;
    }
    close(fd as usize);
    SettingsLoad {
        settings: parse_settings(&buf[..got]),
        found: true,
        err: 0,
        truncated,
    }
}

/// Serialize into `out`.  Returns the used length, or `None` when the buffer
/// is too small (the caller should treat that as an internal error).
pub fn serialize_settings(s: &Settings, out: &mut [u8]) -> Option<usize> {
    // Worst case: 46-byte header + 64-byte hostname + 32-byte theme + six
    // numeric lines is under 300 bytes.
    if out.len() < 320 {
        return None;
    }
    let mut n = 0usize;
    macro_rules! put {
        ($bytes:expr) => {{
            let b: &[u8] = $bytes;
            if n + b.len() > out.len() {
                return None;
            }
            out[n..n + b.len()].copy_from_slice(b);
            n += b.len();
        }};
    }
    put!(b"# FerrumOS settings (managed by /bin/settings)\n");
    put!(b"hostname=");
    put!(s.hostname());
    put!(b"\nnet.mode=");
    put!(s.mode_name());
    put!(b"\nnet.ip=");
    n += format_ip(s.ip, &mut out[n..]);
    put!(b"\nnet.prefix=");
    n += push_dec(s.prefix as u32, &mut out[n..], 0);
    put!(b"\nnet.gw=");
    n += format_ip(s.gw, &mut out[n..]);
    put!(b"\nnet.dns=");
    n += format_ip(s.dns, &mut out[n..]);
    put!(b"\ntheme=");
    put!(s.theme());
    put!(b"\ndesktop.tiling=");
    put!(if s.desktop_tiling { b"on" } else { b"off" });
    put!(b"\n");
    Some(n)
}

/// Atomically persist the store: write `settings.conf.tmp`, chmod 0644 and
/// rename it over `settings.conf`.  Directory `/disk/etc/ferrum` is created
/// (mode 0755) when missing.
pub fn save_settings(s: &Settings) -> isize {
    let r = mkdir(SETTINGS_DIR);
    if r < 0 {
        return r;
    }
    let mut buf = [0u8; SETTINGS_MAX_BYTES];
    let Some(n) = serialize_settings(s, &mut buf) else {
        return EINVAL;
    };
    let r = write_file(SETTINGS_TMP, &buf[..n]);
    if r < 0 {
        return r;
    }
    if r as usize != n {
        let _ = unlink(SETTINGS_TMP);
        return EINVAL;
    }
    let r = chmod(SETTINGS_TMP, SETTINGS_FILE_MODE);
    if r < 0 {
        let _ = unlink(SETTINGS_TMP);
        return r;
    }
    let r = rename(SETTINGS_TMP, SETTINGS_PATH);
    if r < 0 {
        let _ = unlink(SETTINGS_TMP);
        return r;
    }
    0
}

// ---------------------------------------------------------------------------
// Small parsing/formatting helpers (no allocation)
// ---------------------------------------------------------------------------

pub fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = s {
        if *first == b' ' || *first == b'\t' || *first == b'\r' {
            s = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = s {
        if *last == b' ' || *last == b'\t' || *last == b'\r' {
            s = rest;
        } else {
            break;
        }
    }
    s
}

pub fn valid_hostname(value: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.iter().all(|&b| {
            b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.'
        })
}

pub fn valid_theme(value: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.iter().all(|&b| (0x21..=0x7e).contains(&b))
}

/// Same policy as the kernel's `SYS_NETCTL SET`: a non-zero unicast address,
/// a contiguous mask, and a unicast-or-zero gateway/DNS.  The CLI checks it
/// before persisting so an invalid static configuration cannot survive a
/// reboot.
pub fn valid_static_ipv4(ip: u32, mask: u32, gw: u32, dns: u32) -> bool {
    let unicast = |a: u32| {
        let first = (a >> 24) as u8;
        a != 0 && first != 127 && !(224..=239).contains(&first)
    };
    let mask_ok = mask != 0 && {
        let inv = !mask;
        inv & inv.wrapping_add(1) == 0
    };
    unicast(ip) && mask_ok && (gw == 0 || unicast(gw)) && (dns == 0 || unicast(dns))
}

pub fn parse_ipv4(value: &[u8]) -> Option<u32> {
    let mut parts = [0u8; 4];
    let mut count = 0usize;
    let mut current = 0u16;
    let mut digits = 0u8;
    for &b in value {
        if b == b'.' {
            if digits == 0 || count >= 3 {
                return None;
            }
            parts[count] = current.min(255) as u8;
            if current > 255 {
                return None;
            }
            count += 1;
            current = 0;
            digits = 0;
        } else if b.is_ascii_digit() {
            if digits >= 3 {
                return None;
            }
            current = current * 10 + (b - b'0') as u16;
            digits += 1;
        } else {
            return None;
        }
    }
    if digits == 0 || count != 3 || current > 255 {
        return None;
    }
    parts[3] = current as u8;
    Some(u32::from_be_bytes(parts))
}

pub fn parse_prefix(value: &[u8]) -> Option<u8> {
    if value.is_empty() || value.len() > 2 {
        return None;
    }
    let mut n = 0u16;
    for &b in value {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n * 10 + (b - b'0') as u16;
    }
    if n <= 32 {
        Some(n as u8)
    } else {
        None
    }
}

/// Format an IPv4 word as dotted decimal; returns the written length.
pub fn format_ip(ip: u32, out: &mut [u8]) -> usize {
    let o = ip.to_be_bytes();
    let mut n = 0usize;
    for (i, part) in o.iter().enumerate() {
        let mut tmp = [0u8; 3];
        let len = push_dec(*part as u32, &mut tmp, 0);
        let need = if i != 0 { 1 + len } else { len };
        if n + need > out.len() {
            return n;
        }
        if i != 0 {
            out[n] = b'.';
            n += 1;
        }
        out[n..n + len].copy_from_slice(&tmp[..len]);
        n += len;
    }
    n
}

/// Decimal formatting without allocation.  `min_width` pads with leading
/// zeros (used for prefix values); returns the written length.
pub fn push_dec(mut v: u32, out: &mut [u8], min_width: usize) -> usize {
    let mut tmp = [0u8; 10];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    let digits = tmp.len() - i;
    let pad = min_width.saturating_sub(digits);
    let total = pad + digits;
    if out.len() < total {
        return 0;
    }
    for slot in out[..pad].iter_mut() {
        *slot = b'0';
    }
    out[pad..total].copy_from_slice(&tmp[i..]);
    total
}

fn copy_out(value: &[u8], out: &mut [u8]) -> Option<usize> {
    if out.len() < value.len() {
        return None;
    }
    out[..value.len()].copy_from_slice(value);
    Some(value.len())
}
