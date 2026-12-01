// flex-opentui: a separate OpenTUI (Rust binding) implementation of the
// FerrumOS flex dashboard.  It runs as a Linux-ABI program because the
// upstream OpenTUI native archive is a Linux ELF; the shipping /bin/flex is
// still the native-ABI Rust TUI.
//
// Every labelled system value comes from the live guest: uname(2), /proc,
// and statvfs(2).  The moving signal line is decorative, exactly as in the
// native flex, and is labelled as such.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use opentui::prelude::*;

const VERSION: &str = "0.1.3";

const CYAN: Color = Color::rgb(0, 225, 255);
const MAGENTA: Color = Color::rgb(255, 45, 210);
const GREEN: Color = Color::rgb(60, 255, 150);
const YELLOW: Color = Color::rgb(255, 220, 70);
const DIM: Color = Color::rgb(120, 135, 150);
const WHITE: Color = Color::rgb(235, 245, 255);
const PANEL: Color = Color::rgb(12, 20, 32);

#[derive(Clone, Default)]
struct Snapshot {
    host: String,
    kernel: String,
    machine: String,
    uptime_s: u64,
    cpu: u32,
    tasks: u32,
    load: String,
    mem_total: u64,
    mem_free: u64,
    disk_total: u64,
    disk_free: u64,
    net_name: String,
    net_rx: u64,
    net_tx: u64,
    rss_kb: u64,
    warnings: Vec<String>,
}

fn cstr(field: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = field
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn read_file(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn parse_kb(text: &str, key: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            return rest
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok();
        }
    }
    None
}

fn cpu_count() -> u32 {
    let mut n = 0u32;
    if let Some(text) = read_file("/proc/cpuinfo") {
        for line in text.lines() {
            if line.starts_with("processor") {
                n += 1;
            }
        }
    }
    if n == 0 {
        std::thread::available_parallelism()
            .map(|v| v.get() as u32)
            .unwrap_or(1)
    } else {
        n
    }
}

fn task_count() -> u32 {
    let mut n = 0u32;
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .chars()
                .all(|c| c.is_ascii_digit())
            {
                n += 1;
            }
        }
    }
    n
}

fn uptime_seconds() -> u64 {
    read_file("/proc/uptime")
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .map(|v| v as u64)
        .unwrap_or(0)
}

fn load_display() -> String {
    read_file("/proc/loadavg")
        .and_then(|s| {
            let mut it = s.split_whitespace();
            Some(format!("{} {} {}", it.next()?, it.next()?, it.next()?))
        })
        .unwrap_or_else(|| "unavailable".to_string())
}

fn net_stats() -> (String, u64, u64) {
    let Some(text) = read_file("/proc/net/dev") else {
        return ("none".to_string(), 0, 0);
    };
    let mut best_name = String::from("none");
    let mut rx = 0u64;
    let mut tx = 0u64;
    for line in text.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() < 9 || name == "lo" {
            continue;
        }
        let rxb = fields[0].parse::<u64>().unwrap_or(0);
        let txb = fields[8].parse::<u64>().unwrap_or(0);
        best_name = name.to_string();
        rx = rxb;
        tx = txb;
        break;
    }
    (best_name, rx, tx)
}

fn disk_stats() -> (u64, u64) {
    let Ok(path) = std::ffi::CString::new("/disk") else {
        return (0, 0);
    };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return (0, 0);
    }
    let unit = if st.f_frsize != 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    (
        (st.f_blocks as u64).saturating_mul(unit),
        (st.f_bavail as u64).saturating_mul(unit),
    )
}

fn rss_kb() -> u64 {
    read_file("/proc/self/status")
        .and_then(|s| parse_kb(&s, "VmRSS:"))
        .unwrap_or(0)
}

fn gather() -> Snapshot {
    let mut s = Snapshot::default();
    unsafe {
        let mut uts: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut uts) == 0 {
            s.host = cstr(&uts.nodename);
            s.kernel = cstr(&uts.release);
            s.machine = cstr(&uts.machine);
        }
    }
    s.uptime_s = uptime_seconds();
    s.cpu = cpu_count();
    s.tasks = task_count();
    s.load = load_display();
    if let Some(mem) = read_file("/proc/meminfo") {
        s.mem_total = parse_kb(&mem, "MemTotal:").unwrap_or(0).saturating_mul(1024);
        s.mem_free = parse_kb(&mem, "MemAvailable:")
            .or_else(|| parse_kb(&mem, "MemFree:"))
            .unwrap_or(0)
            .saturating_mul(1024);
    }
    let (dt, df) = disk_stats();
    s.disk_total = dt;
    s.disk_free = df;
    let (name, rx, tx) = net_stats();
    s.net_name = name;
    s.net_rx = rx;
    s.net_tx = tx;
    s.rss_kb = rss_kb();

    if s.mem_total > 0 && pct(s.mem_free, s.mem_total) < 10 {
        s.warnings.push("memory pressure".to_string());
    }
    if s.disk_total > 0 && pct(s.disk_free, s.disk_total) < 10 {
        s.warnings.push("disk pressure".to_string());
    }
    if s.host.is_empty() {
        s.warnings.push("uname failed".to_string());
    }
    s
}

fn pct(part: u64, whole: u64) -> u64 {
    if whole == 0 {
        0
    } else {
        part.saturating_mul(100) / whole
    }
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = bytes;
    let mut u = 0usize;
    while v >= 1024 && u + 1 < UNITS.len() {
        v /= 1024;
        u += 1;
    }
    format!("{}{}", v, UNITS[u])
}


fn hms(secs: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

fn signal_line(frame: u64, free_pct: u64, width: usize) -> String {
    let ramp = [' ', '.', ':', '-', '=', '+', '*', '#', '%', '@'];
    let amp = 3 + (free_pct / 12) as usize;
    let mut out = String::with_capacity(width);
    for i in 0..width {
        let phase = ((frame * 3 + i as u64 * 5) % 64) as i64;
        let tri = if phase < 32 { phase } else { 64 - phase };
        let idx = ((tri as usize * amp / 32).min(ramp.len() - 1)) as usize;
        out.push(ramp[idx]);
    }
    out
}

fn main() -> opentui::Result<()> {
    let app = App::new(AppOptions::default())?;
    app.root().padding(1).gap(1);

    let initial = gather();

    let title = Text::new(&app, format!("OPENTUI // FERRUMOS {}", VERSION))
        .fg(MAGENTA)
        .bold();
    let subtitle = Text::new(&app, "Rust binding on the Linux ABI  //  native /bin/flex is unchanged")
        .fg(DIM);
    let header = View::new(&app)
        .row()
        .justify(Justify::SpaceBetween)
        .child(&title)
        .child(
            &Text::new(
                &app,
                format!(
                    "NODE {}",
                    if initial.host.is_empty() { "?" } else { &initial.host }
                ),
            )
            .fg(CYAN)
            .bold(),
        );

    let online = Text::new(&app, "S Y S T E M   O N L I N E")
        .fg(GREEN)
        .bold()
        .align(Alignment::Center);
    let online_row = View::new(&app).justify(Justify::Center).child(&online);

    let wordmark = Text::new(
        &app,
        "\
##   ## ###  ####  ####  ##  ##  ####  ####
##   ## ###  ## ## ## ## ##  ## ##  ## ##
####### ###  ####  ####  ##  ## ##  ## ####
##   ## ###  ## ## ## ## ##  ## ##  ##   ##
##   ## ###  ## ## ## ##  ####   ####  ####",
    )
    .fg(CYAN)
    .bold()
    .align(Alignment::Center);
    let wordmark_row = View::new(&app).justify(Justify::Center).child(&wordmark);

    let ident = Text::new(&app, format!("FerrumOS {}  //  FLEX  //  OpenTUI", VERSION)).fg(WHITE);
    let uptime = Text::new(&app, "loading").wrap(WrapMode::None).truncate(true);
    let cpu = Text::new(&app, "loading").wrap(WrapMode::None).truncate(true);
    let identity = View::new(&app)
        .row()
        .justify(Justify::SpaceBetween)
        .child(&ident)
        .child(&View::new(&app).row().gap(2).child(&uptime).child(&cpu));

    // Every panel line is one row.  The default word wrap made a long MEM /
    // DISK line two rows high, so Yoga overlapped the next child in an
    // 8-row bordered panel; wrap=none + truncate keeps the layout stable.
    let host = Text::new(&app, "loading").wrap(WrapMode::None).truncate(true);
    let kernel = Text::new(&app, "loading").wrap(WrapMode::None).truncate(true);
    let mem = Text::new(&app, "loading").wrap(WrapMode::None).truncate(true);
    let disk = Text::new(&app, "loading").wrap(WrapMode::None).truncate(true);
    let left = View::new(&app)
        .column()
        .height(8)
        .grow(1.0)
        .bg(PANEL)
        .border(BorderStyle::Rounded)
        .border_color(CYAN)
        .title(" SYSTEM ")
        .title_color(CYAN)
        .padding_x(1)
        .padding_y(1)
        .child(&host)
        .child(&kernel)
        .child(&mem)
        .child(&disk);

    let net_name = Text::new(&app, "loading").wrap(WrapMode::None).truncate(true);
    let net_io = Text::new(&app, "loading").wrap(WrapMode::None).truncate(true);
    let proc = Text::new(&app, "loading").wrap(WrapMode::None).truncate(true);
    let health = Text::new(&app, "loading").wrap(WrapMode::None).truncate(true);
    let right = View::new(&app)
        .column()
        .height(8)
        .grow(1.0)
        .bg(PANEL)
        .border(BorderStyle::Rounded)
        .border_color(MAGENTA)
        .title(" NET / HEALTH ")
        .title_color(MAGENTA)
        .padding_x(1)
        .padding_y(1)
        .child(&net_name)
        .child(&net_io)
        .child(&proc)
        .child(&health);

    let body = View::new(&app).row().height(8).gap(1).child(&left).child(&right);

    let signal = Text::new(&app, "loading")
        .fg(GREEN)
        .wrap(WrapMode::None)
        .truncate(true);
    let signal_box = View::new(&app)
        .column()
        .bg(PANEL)
        .border(BorderStyle::Rounded)
        .border_color(CYAN)
        .title(" SIGNAL // decorative ")
        .title_color(DIM)
        .padding_x(1)
        .height(3)
        .child(&signal);

    let footer = Text::new(&app, "loading")
        .fg(DIM)
        .wrap(WrapMode::None)
        .truncate(true);
    let footer_row = View::new(&app)
        .row()
        .justify(Justify::SpaceBetween)
        .child(&footer)
        .child(&Text::new(&app, "OpenTUI 0.9.12 / Rust").fg(DIM));

    app.root()
        .add(&header)
        .add(&subtitle)
        .add(&wordmark_row)
        .add(&online_row)
        .add(&identity)
        .add(&body)
        .add(&signal_box)
        .add(&footer_row);

    let paused = Rc::new(Cell::new(false));
    let frame = Rc::new(Cell::new(20u64));
    let glitch_until = Rc::new(Cell::new(0u64));
    let snapshot = Rc::new(RefCell::new(initial));

    let render = {
        let app_size = app.clone();
        let paused = paused.clone();
        let frame = frame.clone();
        let glitch_until = glitch_until.clone();
        let snapshot = snapshot.clone();
        let host = host.clone();
        let kernel = kernel.clone();
        let mem = mem.clone();
        let disk = disk.clone();
        let proc = proc.clone();
        let net_name = net_name.clone();
        let net_io = net_io.clone();
        let health = health.clone();
        let signal = signal.clone();
        let footer = footer.clone();
        let uptime = uptime.clone();
        let cpu = cpu.clone();
        move || {
            let s = snapshot.borrow();
            uptime.set_text(format!("UPTIME {}", hms(s.uptime_s)));
            cpu.set_text(format!("CPU {}", s.cpu));
            host.set_text(format!(
                "HOST    {}  {}",
                if s.host.is_empty() { "?" } else { &s.host },
                s.machine
            ));
            kernel.set_text(format!("KERNEL  {}", s.kernel));
            let mem_used = s.mem_total.saturating_sub(s.mem_free);
            let used_pct = pct(mem_used, s.mem_total);
            mem.set_text(format!(
                "MEM     {} free / {}  {}%",
                human(s.mem_free),
                human(s.mem_total),
                used_pct
            ));
            let disk_used_pct = pct(s.disk_total.saturating_sub(s.disk_free), s.disk_total);
            disk.set_text(format!(
                "DISK    {} free / {}  {}%",
                human(s.disk_free),
                human(s.disk_total),
                disk_used_pct
            ));
            net_name.set_text(format!("IFACE   {}  // /proc/net/dev", s.net_name));
            net_io.set_text(format!("NET     RX {}  TX {}", human(s.net_rx), human(s.net_tx)));
            proc.set_text(format!("PROC    {} tasks  load {}", s.tasks, s.load));
            if s.warnings.is_empty() {
                health
                    .set_text(format!("HEALTH  OK  RSS {}", human(s.rss_kb * 1024)))
                    .fg(GREEN);
            } else {
                health
                    .set_text(format!(
                        "HEALTH  WARN {}  RSS {}",
                        s.warnings.join(","),
                        human(s.rss_kb * 1024)
                    ))
                    .fg(YELLOW);
            }
            let (w, _) = app_size.size();
            let width = (w as usize).saturating_sub(8).clamp(20, 120);
            let glitch =
                frame.get() < glitch_until.get() || (frame.get() % 97 == 0 && frame.get() > 12);
            let mut line = signal_line(frame.get(), pct(s.mem_free, s.mem_total), width);
            if glitch {
                let mut chars: Vec<char> = line.chars().collect();
                for (i, ch) in chars.iter_mut().enumerate() {
                    if (i as u64 + frame.get()) % 11 == 0 {
                        *ch = '=';
                    } else if (i as u64 + frame.get()) % 17 == 0 {
                        *ch = '+';
                    }
                }
                line = chars.into_iter().collect();
            }
            signal.set_text(line);
            let p = if paused.get() { "PAUSED" } else { "RUNNING" };
            footer.set_text(format!(
                "[Q] DISCONNECT   [SPACE] {}   [G] GLITCH   //  {}",
                p,
                if glitch {
                    "SIGNAL DISTORTION"
                } else {
                    "TELEMETRY LIVE"
                }
            ));
        }
    };

    render();

    let last_gather = Rc::new(Cell::new(Instant::now()));
    let tick_count = Rc::new(Cell::new(0u64));
    {
        let snapshot = snapshot.clone();
        let frame = frame.clone();
        let paused = paused.clone();
        let last = last_gather.clone();
        let count = tick_count.clone();
        let render = render.clone();
        app.set_interval(Duration::from_millis(100), move |_cx| {
            if !paused.get() {
                frame.set(frame.get() + 1);
            }
            count.set(count.get() + 1);
            let now = Instant::now();
            if now.duration_since(last.get()) >= Duration::from_secs(1) {
                *snapshot.borrow_mut() = gather();
                last.set(now);
            }
            if count.get() % 2 == 0 {
                render();
            }
        });
    }

    app.on_key({
        let paused = paused.clone();
        let frame = frame.clone();
        let glitch_until = glitch_until.clone();
        let render = render.clone();
        move |cx, key| {
            if key.matches("q") || key.matches("ctrl+c") || key.matches("esc") {
                cx.quit();
            } else if key.matches("space") {
                paused.set(!paused.get());
                render();
            } else if key.matches("g") {
                glitch_until.set(frame.get() + 24);
                render();
            }
        }
    });

    app.run()
}
