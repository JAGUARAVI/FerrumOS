// flex: a full-screen, animated FerrumOS terminal dashboard.
//
// The visual language is deliberately in the spirit of a near-future hacker
// terminal: neon cyan/magenta, ASCII block lettering, glitch frames, a moving
// scan marker and a signal trace.  The animation is decorative; every
// labelled system value comes from the native ABI at run time (SYS_UNAME,
// SYS_INFO, SYS_CRED, SYS_SESSION, SYS_MOUNTS, SYS_NETCTL, SYS_NETINFO,
// SYS_PS, SYS_AUDIT).  No number is generated from the animation.
//
// Keys: q/Ctrl-C quit, space pause, g force a glitch burst.
//
//   flex
//   flex --help

#![no_std]
#![no_main]

include!("../userlib.rs");
include!("../tui.rs");

const VERSION: &str = "0.1.3";

const PALETTE: [&[u8]; 6] = [
    TUI_CYAN, TUI_MAGENTA, TUI_GREEN, TUI_YELLOW, TUI_BLUE, TUI_CYAN,
];

// 5x5 block glyphs, five bits per row.  Eight letters render in 47 columns.
const GLYPHS: [[u8; 5]; 8] = [
    [0b11111, 0b10000, 0b11110, 0b10000, 0b10000], // F
    [0b11111, 0b10000, 0b11110, 0b10000, 0b11111], // E
    [0b11110, 0b10001, 0b11110, 0b10010, 0b10001], // R
    [0b11110, 0b10001, 0b11110, 0b10010, 0b10001], // R
    [0b10001, 0b10001, 0b10001, 0b10001, 0b11111], // U
    [0b10001, 0b11011, 0b10101, 0b10001, 0b10001], // M
    [0b01110, 0b10001, 0b10001, 0b10001, 0b01110], // O
    [0b01111, 0b10000, 0b01110, 0b00001, 0b11110], // S
];

struct View {
    uname: [u8; 96],
    uname_len: usize,
    host: [u8; 64],
    host_len: usize,
    info_ok: bool,
    cpu: u32,
    tasks: u32,
    runnable: u32,
    zombies: u32,
    secs: u64,
    mem_total: u64,
    mem_free: u64,
    disk_free: u64,
    disk_total: u64,
    net_ok: bool,
    net_link: bool,
    net_ip: [u8; 4],
    net_mask: u32,
    net_dhcp: bool,
    net_lease: u32,
    net_rx: u64,
    net_tx: u64,
    cred_ok: bool,
    euid: u32,
    have_session: bool,
    session_id: u32,
    session_uid: u32,
    audit_n: isize,
    audit_kind: u32,
    warnings: u32,
    failures: u32,
    notes: u32,
}

fn put(s: &[u8]) {
    tui_out(s);
}

fn put_color(ansi: bool, code: &[u8]) {
    if ansi {
        tui_out(code);
    }
}

fn reset_color(ansi: bool) {
    if ansi {
        tui_out(TUI_RESET);
    }
}

fn put_num(v: u64) {
    print_num(v);
}

fn put_octets(v: [u8; 4]) {
    put_num(v[0] as u64); put(b".");
    put_num(v[1] as u64); put(b".");
    put_num(v[2] as u64); put(b".");
    put_num(v[3] as u64);
}

fn mask_bits(mask: u32) -> u32 {
    mask.to_be_bytes().iter().map(|b| b.count_ones()).sum()
}

fn pct(part: u64, whole: u64) -> u64 {
    if whole == 0 { 0 } else { part.saturating_mul(100) / whole }
}

fn begin(cols: usize, row: usize, ansi: bool) {
    let _ = cols;
    tui_move(row, 1);
    put_color(ansi, TUI_CYAN);
    put(b"|");
    reset_color(ansi);
    tui_move(row, 3);
}

fn end(cols: usize, row: usize, ansi: bool) {
    if cols < 2 {
        return;
    }
    put(b"\x1b[K");
    tui_move(row, cols);
    put_color(ansi, TUI_CYAN);
    put(b"|");
    reset_color(ansi);
}

fn center(row: usize, cols: usize, text: &[u8], ansi: bool, color: &[u8]) {
    if cols <= text.len() + 2 {
        return;
    }
    let x = (cols - text.len()) / 2 + 1;
    tui_move(row, x);
    put_color(ansi, color);
    put(text);
    reset_color(ansi);
}

fn border(rows: usize, cols: usize, ansi: bool) {
    tui_move(1, 1);
    put_color(ansi, TUI_CYAN);
    put(b"+");
    let mut i = 1;
    while i + 1 < cols {
        put(b"-");
        i += 1;
    }
    put(b"+");
    tui_move(rows, 1);
    put(b"+");
    let mut j = 1;
    while j + 1 < cols {
        put(b"-");
        j += 1;
    }
    put(b"+");
    reset_color(ansi);
}

fn label(ansi: bool, text: &[u8]) {
    put_color(ansi, TUI_DIM);
    put(text);
    reset_color(ansi);
}

fn draw_wordmark(row0: usize, cols: usize, frame: usize, ansi: bool, glitch: bool) {
    const W: usize = 47;
    if cols < W + 4 {
        center(row0 + 2, cols, b"F E R R U M O S", ansi, TUI_CYAN);
        return;
    }
    let base_x = (cols - W) / 2 + 1;
    let reveal = if frame < 12 { frame * 4 } else { W };
    let mut r = 0usize;
    while r < 5 {
        let row = row0 + r;
        tui_move(row, 1);
        put_color(ansi, TUI_CYAN);
        put(b"|");
        reset_color(ansi);
        let mut x = 2usize;
        while x < base_x {
            put(b" ");
            x += 1;
        }
        let mut letter = 0usize;
        while letter < 8 {
            let bits = GLYPHS[letter][r];
            let mut c = 0usize;
            while c < 5 {
                let pos = letter * 6 + c;
                if pos >= reveal {
                    put(b" ");
                    c += 1;
                    continue;
                }
                if (bits >> (4 - c)) & 1 != 0 {
                    let mut ch = b'#';
                    if glitch {
                        if (pos + frame + r * 3) % 11 == 0 {
                            ch = b'=';
                        } else if (pos + frame) % 17 == 0 {
                            ch = b'+';
                        }
                    }
                    put_color(ansi, PALETTE[(letter + frame / 4) % PALETTE.len()]);
                    put(&[ch]);
                    reset_color(ansi);
                } else {
                    put(b" ");
                }
                c += 1;
            }
            put(b" ");
            letter += 1;
        }
        put(b"\x1b[K");
        tui_move(row, cols);
        put_color(ansi, TUI_CYAN);
        put(b"|");
        reset_color(ansi);
        r += 1;
    }
}

fn draw_wave(row: usize, cols: usize, frame: usize, view: &View, ansi: bool) {
    if cols < 16 {
        return;
    }
    let width = cols.saturating_sub(8);
    let levels = b" .:-=+*#%@";
    let free_pct = if view.info_ok && view.mem_total > 0 {
        pct(view.mem_free, view.mem_total)
    } else {
        50
    };
    let amp = 3 + (free_pct / 12) + (view.runnable as u64) * 2;
    let mut i = 0usize;
    while i < width {
        let phase = ((frame * 3 + i * 5) % 64) as i64;
        let tri = if phase < 32 { phase } else { 64 - phase };
        let idx = ((tri as u64 * amp / 32).min(9)) as usize;
        let ch = levels[idx];
        let col = if idx >= 7 {
            TUI_MAGENTA
        } else if idx >= 4 {
            TUI_CYAN
        } else {
            TUI_GREEN
        };
        tui_move(row, 5 + i);
        put_color(ansi, col);
        put(&[ch]);
        reset_color(ansi);
        i += 1;
    }
}

fn draw_trace(row: usize, cols: usize, frame: usize, view: &View, ansi: bool) {
    if cols < 20 {
        return;
    }
    let mut h = (frame as u64)
        .wrapping_mul(2654435761)
        .wrapping_add(view.secs.wrapping_mul(31))
        .wrapping_add(view.net_rx.wrapping_mul(17))
        .wrapping_add(view.net_tx.wrapping_mul(13));
    tui_move(row, 5);
    put_color(ansi, TUI_DIM);
    put(b"0x");
    reset_color(ansi);
    let mut i = 0usize;
    let width = cols.saturating_sub(10);
    while i < width {
        if i > 0 && i % 3 == 0 {
            put(b" ");
        }
        if i % 3 == 2 {
            h = h.wrapping_mul(6364136223846793005).wrapping_add(1);
        }
        let byte = (h >> ((i % 8) * 8)) as u8;
        let hi = byte >> 4;
        let lo = byte & 0xf;
        let digits = b"0123456789abcdef";
        put_color(ansi, if i % 3 == 0 { TUI_MAGENTA } else { TUI_CYAN });
        put(&[digits[hi as usize]]);
        put(&[digits[lo as usize]]);
        reset_color(ansi);
        i += 1;
    }
}

fn draw_panel(row: usize, cols: usize, view: &View, ansi: bool, frame: usize) {
    let half = cols.saturating_sub(6) / 2;
    if half < 24 {
        return;
    }
    let mem_pct = if view.mem_total > 0 {
        pct(view.mem_total.saturating_sub(view.mem_free), view.mem_total)
    } else {
        0
    };
    let disk_pct = if view.disk_total > 0 {
        pct(view.disk_total.saturating_sub(view.disk_free), view.disk_total)
    } else {
        0
    };
    begin(cols, row, ansi);
    label(ansi, b"MEM ");
    let bw = (half.saturating_sub(20)).min(18);
    let _ = bar(mem_pct, bw, b'#', b'.');
    put_color(ansi, TUI_WHITE);
    put(b" ");
    put_num(view.mem_free / (1024 * 1024));
    put(b"/");
    put_num(view.mem_total / (1024 * 1024));
    put(b"M ");
    put_num(mem_pct);
    put(b"%");
    reset_color(ansi);
    tui_move(row, 3 + half + 2);
    label(ansi, b"DISK ");
    let _ = bar(disk_pct, bw, b'#', b'.');
    put_color(ansi, TUI_WHITE);
    put(b" ");
    put_num(view.disk_free / (1024 * 1024));
    put(b"/");
    put_num(view.disk_total / (1024 * 1024));
    put(b"M ");
    put_num(disk_pct);
    put(b"%");
    reset_color(ansi);
    end(cols, row, ansi);
    let _ = frame;
}

fn draw_network(row: usize, cols: usize, view: &View, ansi: bool) {
    begin(cols, row, ansi);
    label(ansi, b"NET ");
    if view.net_ok {
        put_color(ansi, if view.net_link { TUI_GREEN } else { TUI_RED });
        put(if view.net_link { b"UP " } else { b"DOWN " });
        reset_color(ansi);
        put_octets(view.net_ip);
        put(b"/");
        put_num(mask_bits(view.net_mask) as u64);
        put(if view.net_dhcp { b" DHCP " } else { b" STATIC " });
        put(b"RX ");
        put_num(view.net_rx);
        put(b" TX ");
        put_num(view.net_tx);
    } else {
        put(b"NO NIC");
    }
    end(cols, row, ansi);
}

fn draw_status(row: usize, cols: usize, view: &View, ansi: bool) {
    begin(cols, row, ansi);
    label(ansi, b"TASKS ");
    put_num(view.tasks as u64);
    put(b"  RUN ");
    put_num(view.runnable as u64);
    put(b"  ZOMBIE ");
    put_num(view.zombies as u64);
    put(b"  |  ");
    label(ansi, b"SESSION ");
    if view.have_session {
        put(b"id=");
        put_num(view.session_id as u64);
        put(b" uid=");
        put_num(view.session_uid as u64);
    } else {
        put(b"serial recovery");
    }
    put(b"  |  ");
    label(ansi, b"AUDIT ");
    put_num(if view.audit_n > 0 { view.audit_n as u64 } else { 0 });
    end(cols, row, ansi);
}

fn draw_health(row: usize, cols: usize, view: &View, ansi: bool) {
    begin(cols, row, ansi);
    label(ansi, b"HEALTH ");
    if view.warnings == 0 && view.failures == 0 {
        put_color(ansi, TUI_GREEN);
        put(b"OK");
        reset_color(ansi);
        if view.notes > 0 {
            put(b"  ");
            put_num(view.notes as u64);
            put(b" note");
            if view.notes != 1 { put(b"s"); }
        }
    } else {
        put_color(ansi, if view.failures > 0 { TUI_RED } else { TUI_YELLOW });
        put_num(view.warnings as u64);
        put(b" warning");
        if view.warnings != 1 { put(b"s"); }
        put(b", ");
        put_num(view.failures as u64);
        put(b" failure");
        if view.failures != 1 { put(b"s"); }
        reset_color(ansi);
    }
    put(b"  |  ");
    label(ansi, b"AUDIT ");
    if view.audit_n < 0 {
        put(b"unavailable");
    } else if view.audit_n == 0 {
        put(b"no credential/session events");
    } else {
        put(b"last event ");
        let kind: &[u8] = match view.audit_kind {
            1 => b"cred-attach",
            2 => b"cred-set",
            3 => b"cred-derive",
            4 => b"cred-revoke",
            5 => b"session-create",
            6 => b"session-join",
            7 => b"session-leave",
            0x1000..=0xffff => b"user",
            _ => b"other",
        };
        put(kind);
    }
    end(cols, row, ansi);
}

fn draw_footer(rows: usize, cols: usize, ansi: bool, paused: bool, glitch: bool) {
    let row = rows.saturating_sub(1);
    begin(cols, row, ansi);
    put_color(ansi, TUI_BOLD);
    put(b"[Q] DISCONNECT   [SPACE] ");
    put(if paused { b"RESUME " } else { b"PAUSE  " });
    put(b"  [G] GLITCH");
    reset_color(ansi);
    if paused {
        put_color(ansi, TUI_YELLOW);
        put(b"   // PAUSED");
        reset_color(ansi);
    } else if glitch {
        put_color(ansi, TUI_MAGENTA);
        put(b"   // SIGNAL DISTORTION");
        reset_color(ansi);
    }
    end(cols, row, ansi);
}

fn draw(rows: usize, cols: usize, frame: usize, view: &View, ansi: bool,
        paused: bool, glitch: bool) {
    border(rows, cols, ansi);
    // Title.
    tui_row(2);
    put_color(ansi, TUI_CYAN);
    put(b"|");
    reset_color(ansi);
    tui_move(2, 3);
    put_color(ansi, TUI_BOLD);
    put_color(ansi, TUI_MAGENTA);
    put(b"FLEX // FERRUMOS ");
    put(VERSION.as_bytes());
    reset_color(ansi);
    tui_move(2, cols.saturating_sub(26));
    put_color(ansi, TUI_DIM);
    put(b"NODE ");
    reset_color(ansi);
    if view.host_len > 0 {
        put(&view.host[..view.host_len.min(16)]);
    } else {
        put(b"ferrum");
    }
    tui_move(2, cols - 1);
    put_color(ansi, TUI_CYAN);
    put(b"|");
    reset_color(ansi);

    let compact = rows < 24 || cols < 70;
    if !compact {
        draw_wordmark(4, cols, frame, ansi, glitch);
        if frame < 12 {
            center(9, cols, b"S Y S T E M   B O O T", ansi, TUI_YELLOW);
        } else {
            center(9, cols, b"S Y S T E M   O N L I N E", ansi, TUI_GREEN);
        }
        // Title/identity strip.
        begin(cols, 10, ansi);
        put_color(ansi, TUI_WHITE);
        put(b"FerrumOS ");
        put(VERSION.as_bytes());
        put(b"  //  native ABI v2");
        reset_color(ansi);
        tui_move(10, cols.saturating_sub(30));
        put_color(ansi, TUI_DIM);
        put(b"UPTIME ");
        reset_color(ansi);
        print_hms(view.secs);
        put_color(ansi, TUI_DIM);
        put(b"  CPU ");
        reset_color(ansi);
        put_num(view.cpu as u64);
        end(cols, 10, ansi);
        draw_panel(12, cols, view, ansi, frame);
        draw_network(13, cols, view, ansi);
        draw_status(14, cols, view, ansi);
        draw_health(15, cols, view, ansi);
        // Signal box: top 16, waveform 17, trace 18, bottom 19, audit 20.
        let box_bottom = rows.saturating_sub(5);
        put_color(ansi, TUI_CYAN);
        tui_box(16, 3, box_bottom, cols.saturating_sub(2));
        reset_color(ansi);
        tui_move(16, 6);
        put_color(ansi, TUI_DIM);
        put(b" SIGNAL ");
        reset_color(ansi);
        let wave_row = 17.min(box_bottom.saturating_sub(1));
        draw_wave(wave_row, cols, frame, view, ansi);
        let trace_row = 18.min(box_bottom.saturating_sub(1));
        draw_trace(trace_row, cols, frame, view, ansi);
        let audit_row = box_bottom.saturating_add(1);
        begin(cols, audit_row, ansi);
        label(ansi, b"AUDIT FEED  ");
        if view.audit_n > 0 {
            put(b"last: ");
            let kind: &[u8] = match view.audit_kind {
                1 => b"cred-attach",
                2 => b"cred-set",
                3 => b"cred-derive",
                4 => b"cred-revoke",
                5 => b"session-create",
                6 => b"session-join",
                7 => b"session-leave",
                0x1000..=0xffff => b"user",
                _ => b"other",
            };
            put(kind);
            put(b"  //  ");
        }
        put(b"warning ");
        put_num(view.warnings as u64);
        put(b"  //  failure ");
        put_num(view.failures as u64);
        end(cols, audit_row, ansi);
    } else {
        // Narrow/short terminals: keep the identity and real values, drop the
        // large logo and signal box.
        center(4, cols, b"FERRUMOS", ansi, TUI_CYAN);
        center(5, cols, b"FLEX", ansi, TUI_MAGENTA);
        begin(cols, 6, ansi);
        put(b"FerrumOS ");
        put(VERSION.as_bytes());
        put(b"  native ABI v2");
        end(cols, 6, ansi);
        begin(cols, 7, ansi);
        put(b"up ");
        print_hms(view.secs);
        put(b"  CPU ");
        put_num(view.cpu as u64);
        put(b"  tasks ");
        put_num(view.tasks as u64);
        end(cols, 7, ansi);
        begin(cols, 8, ansi);
        label(ansi, b"MEM ");
        put_num(view.mem_free / (1024 * 1024));
        put(b"/");
        put_num(view.mem_total / (1024 * 1024));
        put(b"M  ");
        label(ansi, b"DISK ");
        put_num(view.disk_free / (1024 * 1024));
        put(b"/");
        put_num(view.disk_total / (1024 * 1024));
        put(b"M");
        end(cols, 8, ansi);
        draw_network(9, cols, view, ansi);
        draw_health(10, cols, view, ansi);
    }
    draw_footer(rows, cols, ansi, paused, glitch);
}

fn gather(view: &mut View) {
    let mut ubuf = [0u8; 128];
    let un = uname(&mut ubuf);
    view.uname_len = if un > 0 {
        let n = (un as usize).min(ubuf.len());
        let s = &ubuf[..n];
        let mut e = n.min(view.uname.len());
        while e > 0 && (s[e - 1] == b'\n' || s[e - 1] == b'\r') {
            e -= 1;
        }
        view.uname[..e].copy_from_slice(&s[..e]);
        e
    } else {
        0
    };
    let mut hbuf = [0u8; 64];
    view.host_len = match hostname_get(&mut hbuf) {
        Ok(n) if n > 0 => {
            let mut e = n.min(hbuf.len()).min(view.host.len());
            while e > 0 && (hbuf[e - 1] == b'\n' || hbuf[e - 1] == b'\r') {
                e -= 1;
            }
            view.host[..e].copy_from_slice(&hbuf[..e]);
            e
        }
        _ => 0,
    };
    let mut si = SysInfo::zeroed();
    view.info_ok = info(&mut si) >= 0;
    if view.info_ok {
        view.cpu = si.cpu_count;
        view.tasks = si.tasks;
        view.secs = si.uptime_ms / 1000;
        view.mem_total = si.total_mem;
        view.mem_free = si.free_mem;
    }
    let mut cred = NativeCredV1::zeroed();
    view.cred_ok = cred_get(&mut cred) >= 0;
    if view.cred_ok {
        view.euid = cred.euid;
    }
    let mut sess = NativeSessionV1::zeroed();
    view.have_session = session_get(&mut sess) >= 0 && sess.id != 0;
    if view.have_session {
        view.session_id = sess.id;
        view.session_uid = sess.uid;
    }
    let mut net = NetCtlResp::zeroed();
    view.net_ok = netctl_get(&mut net) >= 0 && net.err >= 0;
    if view.net_ok {
        view.net_link = net.link != 0;
        view.net_ip = net.ip_octets();
        view.net_mask = net.mask;
        view.net_dhcp = net.dhcp_leased != 0;
        view.net_lease = net.lease_remaining_s;
    }
    let mut ni = NetInfo::zeroed();
    if netinfo(&mut ni) >= 0 {
        view.net_rx = ni.rx_packets;
        view.net_tx = ni.tx_packets;
        if !view.net_ok {
            view.net_ip = ni.ip_octets();
            view.net_link = ni.link != 0;
        }
    }
    let mut m = [MountInfo {
        point: [0; 64], source: [0; 24], kind: 0, rw: 0, _pad: [0; 2],
        refs: 0, free_bytes: 0, total_bytes: 0,
    }; 16];
    let mn = mounts(&mut m);
    if mn > 0 {
        for e in &m[..(mn as usize).min(m.len())] {
            if e.point_str() == b"/disk" {
                view.disk_free = e.free_bytes;
                view.disk_total = e.total_bytes;
            }
        }
    }
    let mut tasks = [PsEntry::zeroed(); 128];
    let pn = ps(&mut tasks);
    view.runnable = 0;
    view.zombies = 0;
    if pn > 0 {
        for e in &tasks[..(pn as usize).min(tasks.len())] {
            if e.state == 1 || e.state == 2 { view.runnable += 1; }
            if e.state == 5 { view.zombies += 1; }
        }
    }
    let mut audit = [NativeAuditEventV1::zeroed(); 64];
    view.audit_n = audit_read(&mut audit, 0, 0);
    if view.audit_n > 0 {
        let n = (view.audit_n as usize).min(audit.len());
        view.audit_kind = audit[n - 1].kind;
    }
    view.warnings = 0;
    view.failures = 0;
    view.notes = 0;
    if !view.info_ok || !view.cred_ok { view.failures += 1; }
    if view.info_ok && view.mem_total > 0 && pct(view.mem_free, view.mem_total) < 10 {
        view.warnings += 1;
    }
    if view.disk_total > 0 && pct(view.disk_free, view.disk_total) < 10 {
        view.warnings += 1;
    }
    if view.zombies > 0 { view.warnings += 1; }
    if view.net_ok && !view.net_link { view.warnings += 1; }
    if view.net_ok && net.dhcp_failures > 0 { view.warnings += 1; }
    if view.cred_ok && view.euid == 0 { view.notes += 1; }
    if !view.have_session { view.notes += 1; }
}

fn usage() -> i32 {
    println!("usage: flex [--help]");
    println!("  Animated FerrumOS terminal dashboard (FLEX).");
    println!("  q/Ctrl-C quit, space pause, g glitch burst.");
    println!("  Status values come from the native syscalls; the animation does not.");
    println!("  --demo  render one complete frame without raw mode (for captures)");
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut demo = false;
    for i in 1..argc {
        let a = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        if a == b"--help" || a == b"-h" {
            return usage();
        }
        if a == b"--version" {
            println!("flex {}", VERSION);
            return 0;
        }
        if a == b"--demo" {
            demo = true;
            continue;
        }
        println!("flex: unknown argument (try --help)");
        return 2;
    }
    let ansi = env_lookup(b"NO_COLOR").is_none();
    if demo {
        let mut view = View {
            uname: [0; 96], uname_len: 0, host: [0; 64], host_len: 0,
            info_ok: false, cpu: 0, tasks: 0, runnable: 0, zombies: 0, secs: 0,
            mem_total: 0, mem_free: 0, disk_free: 0, disk_total: 0,
            net_ok: false, net_link: false, net_ip: [0; 4], net_mask: 0,
            net_dhcp: false, net_lease: 0, net_rx: 0, net_tx: 0,
            cred_ok: false, euid: 0, have_session: false, session_id: 0,
            session_uid: 0, audit_n: 0, audit_kind: 0, warnings: 0,
            failures: 0, notes: 0,
        };
        gather(&mut view);
        let (rows, cols) = tui_size();
        tui_clear();
        draw(rows, cols, 20, &view, ansi, false, false);
        tui_show_cursor();
        tui_out(b"\r\n");
        return 0;
    }
    if !tui_enter() {
        println!("flex: requires a terminal (run it in the desktop terminal or a PTY)");
        return 2;
    }
    let mut view = View {
        uname: [0; 96], uname_len: 0, host: [0; 64], host_len: 0,
        info_ok: false, cpu: 0, tasks: 0, runnable: 0, zombies: 0, secs: 0,
        mem_total: 0, mem_free: 0, disk_free: 0, disk_total: 0,
        net_ok: false, net_link: false, net_ip: [0; 4], net_mask: 0,
        net_dhcp: false, net_lease: 0, net_rx: 0, net_tx: 0,
        cred_ok: false, euid: 0, have_session: false, session_id: 0,
        session_uid: 0, audit_n: 0, audit_kind: 0, warnings: 0,
        failures: 0, notes: 0,
    };
    let mut frame = 0usize;
    let mut paused = false;
    let mut glitch_until = 0usize;
    let mut stats_tick = 0usize;
    gather(&mut view);
    loop {
        let (rows, cols) = tui_size();
        if stats_tick == 0 {
            gather(&mut view);
        }
        stats_tick = (stats_tick + 1) % 15;
        let glitch = frame < glitch_until
            || (frame % 97 == 0 && frame > 12);
        if !paused {
            frame = frame.wrapping_add(1);
        }
        draw(rows, cols, frame, &view, ansi, paused, glitch);
        match tui_key(80) {
            Some(TuiKey::Char(b'q')) | Some(TuiKey::Char(3))
            | Some(TuiKey::Esc) | Some(TuiKey::Eof) => break,
            Some(TuiKey::Char(b' ')) => paused = !paused,
            Some(TuiKey::Char(b'g')) => glitch_until = frame + 24,
            _ => {}
        }
    }
    tui_leave();
    0
}
