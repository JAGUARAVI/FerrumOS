// htop: an interactive process and resource view for FerrumOS.
//
// This is a bounded native clone of the parts of htop that matter on this
// system: live process list, scheduler-share CPU%, state/priority/user,
// memory and /disk bars, scrolling, sort keys and a q exit.  It has no
// per-core view, RSS/PSS, tree, kill or mouse support because the native
// ABI does not expose those (SYS_PS returns ticks/state/prio, not RSS).
//
// CPU% is the share of scheduler ticks observed between two samples, not a
// hardware performance counter.  The kernel's idle task is excluded from the
// "busy" bar and all shares sum to 100% across the visible tasks.
//
// Keys: q/Ctrl-C quit, s cycle sort (cpu/pid/name), arrows select,
// PgUp/PgDn page, r redraw, ? help.
//
//   htop
//   htop --help

#![no_std]
#![no_main]

include!("../userlib.rs");
include!("../tui.rs");

const VERSION: &str = "0.1.3";
const MAX: usize = 128;

#[derive(Clone, Copy)]
struct Row {
    pid: u32,
    ppid: u32,
    ticks: u64,
    state: u8,
    user: u8,
    prio: u8,
    pct: u32,
    name: [u8; 32],
}

impl Row {
    const fn zeroed() -> Self {
        Row {
            pid: 0,
            ppid: 0,
            ticks: 0,
            state: 0,
            user: 0,
            prio: 0,
            pct: 0,
            name: [0; 32],
        }
    }
}

fn state_name(state: u8) -> &'static [u8] {
    match state {
        0 => b"unused",
        1 => b"ready",
        2 => b"run",
        3 => b"block",
        4 => b"sleep",
        5 => b"zombie",
        6 => b"stop",
        _ => b"?",
    }
}

fn state_color(state: u8) -> &'static [u8] {
    match state {
        1 => TUI_CYAN,
        2 => TUI_GREEN,
        3 => TUI_YELLOW,
        4 => TUI_DIM,
        5 => TUI_RED,
        6 => TUI_MAGENTA,
        _ => TUI_WHITE,
    }
}

fn row_name(row: &Row) -> &[u8] {
    name_bytes(&row.name)
}

fn row_less(a: &Row, b: &Row, sort: u8) -> bool {
    match sort {
        0 => {
            if a.pct != b.pct { a.pct > b.pct } else { a.ticks > b.ticks }
        }
        1 => a.pid < b.pid,
        _ => {
            let an = row_name(a);
            let bn = row_name(b);
            let n = an.len().min(bn.len());
            let mut i = 0usize;
            while i < n {
                if an[i] != bn[i] {
                    return an[i] < bn[i];
                }
                i += 1;
            }
            an.len() < bn.len()
        }
    }
}

fn sort_rows(rows: &mut [Row], sort: u8) {
    let mut i = 1usize;
    while i < rows.len() {
        let mut j = i;
        while j > 0 && row_less(&rows[j], &rows[j - 1], sort) {
            let t = rows[j];
            rows[j] = rows[j - 1];
            rows[j - 1] = t;
            j -= 1;
        }
        i += 1;
    }
}

fn draw_help(rows: usize, cols: usize) -> Option<TuiKey> {
    let w = cols.saturating_sub(8).min(60).max(30);
    let h = 10usize.min(rows.saturating_sub(2)).max(7);
    let left = (cols.saturating_sub(w)) / 2 + 1;
    let top = (rows.saturating_sub(h)) / 2 + 1;
    let bottom = top + h - 1;
    let right = left + w - 1;
    tui_out(TUI_BOLD);
    tui_out(TUI_CYAN);
    tui_box(top, left, bottom, right);
    tui_out(TUI_RESET);
    tui_move(top, left + 2);
    tui_out(TUI_BOLD);
    tui_out(b" FERRUMOS htop -- keys ");
    tui_out(TUI_RESET);
    let lines: [&[u8]; 5] = [
        b"q / Ctrl-C   quit and restore the terminal",
        b"s            cycle sort: cpu, pid, name",
        b"up / down    select a task",
        b"PgUp / PgDn  page the process list",
        b"r            redraw now",
    ];
    for (i, line) in lines.iter().enumerate() {
        if top + 2 + i >= bottom {
            break;
        }
        tui_move(top + 2 + i, left + 2);
        tui_out(TUI_WHITE);
        tui_out(line);
        tui_out(TUI_RESET);
    }
    tui_move(bottom.saturating_sub(1), left + 2);
    tui_out(TUI_DIM);
    tui_out(b"press any key to return");
    tui_out(TUI_RESET);
    tui_key(-1)
}

fn draw(
    rows: usize,
    cols: usize,
    si: &SysInfo,
    info_ok: bool,
    total_tasks: usize,
    runnable: u32,
    zombies: u32,
    busy: u64,
    mem_used: u64,
    disk_used: u64,
    disk_total: u64,
    entries: &[Row],
    sel: usize,
    top: usize,
    uptime_ms: u64,
    sort_label: &[u8],
) {
    if rows < 10 || cols < 46 {
        tui_row(1);
        tui_out(TUI_RED);
        tui_out(b"htop: terminal too small (need 46x10)");
        tui_out(TUI_RESET);
        tui_row(rows);
        tui_out(TUI_DIM);
        tui_out(b"q quit");
        tui_out(TUI_RESET);
        return;
    }

    let secs = uptime_ms / 1000;
    tui_row(1);
    tui_out(TUI_BOLD);
    tui_out(TUI_CYAN);
    tui_out(b" FERRUMOS htop ");
    tui_out(TUI_RESET);
    tui_out(TUI_DIM);
    tui_out(b"v");
    tui_out(VERSION.as_bytes());
    tui_out(TUI_RESET);
    let right = b"up ";
    let right_len = right.len() + 8 + 3 + 1 + 6 + 3 + 6;
    if cols > right_len + 22 {
        let col = cols.saturating_sub(right_len) + 1;
        tui_move(1, col);
        tui_out(TUI_DIM);
        tui_out(right);
        print_hms(secs);
        tui_out(b" | ");
        if info_ok {
            print_num(si.cpu_count as u64);
            tui_out(b" CPU");
        } else {
            tui_out(b"? CPU");
        }
        tui_out(b" | ");
        print_num(total_tasks as u64);
        tui_out(b" tasks");
        tui_out(TUI_RESET);
    }

    // Memory and disk bars.
    tui_row(2);
    tui_out(TUI_DIM);
    tui_out(b"Mem ");
    tui_out(TUI_RESET);
    let mem_pct = if info_ok && si.total_mem > 0 {
        si.total_mem.saturating_sub(si.free_mem).saturating_mul(100) / si.total_mem
    } else {
        0
    };
    let bar_w = if cols > 96 { 24 } else if cols > 70 { 16 } else { 10 };
    let used = bar(mem_pct, bar_w, b'#', b'.');
    tui_out(TUI_WHITE);
    tui_out(b" ");
    print_num(mem_used / (1024 * 1024));
    tui_out(b"/");
    if info_ok {
        print_num(si.total_mem / (1024 * 1024));
    } else {
        tui_out(b"?");
    }
    tui_out(b"M ");
    print_num(mem_pct);
    tui_out(b"%");
    tui_out(TUI_RESET);
    let disk_pct = if disk_total > 0 {
        disk_used.saturating_mul(100) / disk_total
    } else {
        0
    };
    let disk_room = cols as isize - (used as isize + 34);
    if disk_room > 22 {
        tui_out(b"  ");
        tui_out(TUI_DIM);
        tui_out(b"Disk ");
        tui_out(TUI_RESET);
        let dw = bar_w.min(disk_room as usize - 12);
        let _ = bar(disk_pct, dw, b'#', b'.');
        tui_out(TUI_WHITE);
        tui_out(b" ");
        print_num(disk_used / (1024 * 1024));
        tui_out(b"/");
        if disk_total > 0 {
            print_num(disk_total / (1024 * 1024));
        } else {
            tui_out(b"?");
        }
        tui_out(b"M ");
        print_num(disk_pct);
        tui_out(b"%");
        tui_out(TUI_RESET);
    }

    // Scheduler-share bar.  This is deliberately labelled "sched", not CPU
    // utilisation: it is the observed share of scheduler ticks, and the
    // native ABI has no per-core idle counters.
    tui_row(3);
    tui_out(TUI_DIM);
    tui_out(b"Sched ");
    tui_out(TUI_RESET);
    let _ = bar(busy, bar_w, b'#', b'.');
    tui_out(TUI_WHITE);
    tui_out(b" ");
    print_num(busy);
    tui_out(b"% busy  ");
    print_num(runnable as u64);
    tui_out(b"/");
    print_num(total_tasks as u64);
    tui_out(b" runnable  sort: ");
    tui_out(sort_label);
    tui_out(TUI_RESET);

    tui_row(4);
    tui_out(TUI_BOLD);
    tui_out(TUI_CYAN);
    tui_out(b"  PID USER PRI STAT   CPU%  TICKS COMMAND");
    tui_out(TUI_RESET);

    let footer = rows;
    let visible = footer.saturating_sub(6);
    let mut line = 5usize;
    let end = (top + visible).min(entries.len());
    while top + (line - 5) < end && line < footer {
        let idx = top + (line - 5);
        let e = &entries[idx];
        tui_row(line);
        if idx == sel {
            tui_out(b"\x1b[7m");
        }
        pad_num(e.pid as u64, 5);
        tui_out(b" ");
        tui_out(if e.user == 0 { TUI_DIM } else { TUI_WHITE });
        tui_out(if e.user == 0 { b"root" } else { b"user" });
        tui_out(TUI_RESET);
        tui_out(b" ");
        pad_num(e.prio as u64, 3);
        tui_out(b" ");
        tui_out(state_color(e.state));
        let st = state_name(e.state);
        tui_out(st);
        let mut pad = st.len();
        while pad < 6 {
            tui_out(b" ");
            pad += 1;
        }
        tui_out(TUI_RESET);
        tui_out(b" ");
        pad_num((e.pct / 10) as u64, 3);
        tui_out(b".");
        print_num((e.pct % 10) as u64);
        tui_out(b"% ");
        pad_num(e.ticks, 6);
        tui_out(b" ");
        tui_out(if idx == sel { b"\x1b[7m" } else { TUI_WHITE });
        let name = row_name(e);
        let used_cols = 1 + 5 + 1 + 4 + 1 + 3 + 1 + 6 + 1 + 5 + 1 + 6 + 1;
        let room = cols.saturating_sub(used_cols);
        tui_out(&name[..name.len().min(room)]);
        tui_out(TUI_RESET);
        line += 1;
    }
    while line < footer {
        tui_row(line);
        line += 1;
    }

    tui_row(footer);
    tui_out(TUI_DIM);
    tui_out(b"q quit  s sort  ^/v select  PgUp/PgDn page  r redraw  ? help");
    if zombies > 0 {
        tui_out(b"  ");
        tui_out(TUI_RED);
        print_num(zombies as u64);
        tui_out(b" zombie");
        if zombies != 1 { tui_out(b"s"); }
    }
    tui_out(TUI_RESET);
}

fn usage() -> i32 {
    println!("usage: htop [--help]");
    println!("  Interactive native process/resource view.");
    println!("  q/Ctrl-C quit, s sort, arrows select, PgUp/PgDn page.");
    println!("  CPU% is the observed share of scheduler ticks (idle excluded).");
    println!("  No RSS, per-core, tree, kill or mouse support in native ABI M1.");
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    for i in 1..argc {
        let a = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        if a == b"--help" || a == b"-h" {
            return usage();
        }
        if a == b"--version" {
            println!("htop {}", VERSION);
            return 0;
        }
        println!("htop: unknown argument (try --help)");
        return 2;
    }

    if !tui_enter() {
        println!("htop: requires a terminal");
        return 2;
    }

    let mut prev_pid = [0u32; MAX];
    let mut prev_ticks = [0u64; MAX];
    let mut prev_n = 0usize;
    let mut sel = 0usize;
    let mut top = 0usize;
    let mut sort = 0u8;
    let mut entries = [Row::zeroed(); MAX];
    let mut tasks = [PsEntry::zeroed(); MAX];

    loop {
        let (rows, cols) = tui_size();
        let mut si = SysInfo::zeroed();
        let info_ok = info(&mut si) >= 0;
        let ps_n = ps(&mut tasks);
        let n = if ps_n > 0 { (ps_n as usize).min(MAX) } else { 0 };

        let mut delta = [0u64; MAX];
        let mut total_delta = 0u64;
        let mut idle_delta = 0u64;
        let mut runnable = 0u32;
        let mut zombies = 0u32;
        let mut rn = 0usize;
        for i in 0..n {
            let t = &tasks[i];
            if t.state == 0 {
                continue;
            }
            let name = name_bytes(&t.name);
            if t.state == 5 {
                zombies += 1;
            }
            if t.state == 1 || t.state == 2 {
                runnable += 1;
            }
            let mut d = 0u64;
            let mut j = 0usize;
            while j < prev_n {
                if prev_pid[j] == t.pid {
                    if t.cpu_ticks >= prev_ticks[j] {
                        d = t.cpu_ticks - prev_ticks[j];
                    }
                    break;
                }
                j += 1;
            }
            delta[rn] = d;
            total_delta = total_delta.saturating_add(d);
            if name.starts_with(b"idle") {
                idle_delta = idle_delta.saturating_add(d);
            }
            entries[rn] = Row {
                pid: t.pid,
                ppid: t.ppid,
                ticks: t.cpu_ticks,
                state: t.state,
                user: t.user,
                prio: t.prio,
                pct: 0,
                name: t.name,
            };
            rn += 1;
        }
        for i in 0..rn {
            entries[i].pct = if total_delta > 0 {
                ((delta[i].saturating_mul(1000)) / total_delta) as u32
            } else {
                0
            };
        }
        sort_rows(&mut entries[..rn], sort);
        if sel >= rn {
            sel = rn.saturating_sub(1);
        }
        let visible = rows.saturating_sub(6).max(1);
        if sel < top {
            top = sel;
        } else if sel >= top + visible {
            top = sel + 1 - visible;
        }
        let max_top = rn.saturating_sub(visible);
        if top > max_top {
            top = max_top;
        }

        let mem_used = if info_ok {
            si.total_mem.saturating_sub(si.free_mem)
        } else {
            0
        };
        let mut mounts_buf = [MountInfo {
            point: [0; 64],
            source: [0; 24],
            kind: 0,
            rw: 0,
            _pad: [0; 2],
            refs: 0,
            free_bytes: 0,
            total_bytes: 0,
        }; 16];
        let mut disk_used = 0u64;
        let mut disk_total = 0u64;
        let mn = mounts(&mut mounts_buf);
        if mn > 0 {
            for m in &mounts_buf[..(mn as usize).min(mounts_buf.len())] {
                if m.point_str() == b"/disk" && m.total_bytes > 0 {
                    disk_total = m.total_bytes;
                    disk_used = m.total_bytes.saturating_sub(m.free_bytes);
                }
            }
        }
        let busy = if total_delta > 0 {
            ((total_delta.saturating_sub(idle_delta)) * 100 / total_delta) as u64
        } else {
            0
        };
        let sort_label: &[u8] = match sort {
            0 => b"cpu",
            1 => b"pid",
            _ => b"name",
        };
        draw(rows, cols, &si, info_ok, rn, runnable, zombies, busy,
             mem_used, disk_used, disk_total, &entries[..rn], sel, top,
             if info_ok { si.uptime_ms } else { uptime() }, sort_label);

        // Remember this sample for the next delta.
        prev_n = n;
        for i in 0..n {
            prev_pid[i] = tasks[i].pid;
            prev_ticks[i] = tasks[i].cpu_ticks;
        }

        match tui_key(1000) {
            Some(TuiKey::Char(b'q')) | Some(TuiKey::Char(3)) | Some(TuiKey::Eof) => break,
            Some(TuiKey::Char(b'?')) => {
                if draw_help(rows, cols).is_some() {
                    // any key returns
                }
            }
            Some(TuiKey::Char(b's')) => {
                sort = (sort + 1) % 3;
                sel = 0;
                top = 0;
            }
            Some(TuiKey::Up) => {
                if sel > 0 { sel -= 1; }
            }
            Some(TuiKey::Down) => {
                if sel + 1 < rn { sel += 1; }
            }
            Some(TuiKey::PgUp) => {
                sel = sel.saturating_sub(visible);
            }
            Some(TuiKey::PgDn) => {
                sel = (sel + visible).min(rn.saturating_sub(1));
            }
            Some(TuiKey::Home) => { sel = 0; }
            Some(TuiKey::End) => { sel = rn.saturating_sub(1); }
            Some(TuiKey::Char(b'r')) => {}
            _ => {}
        }
    }

    tui_leave();
    0
}
