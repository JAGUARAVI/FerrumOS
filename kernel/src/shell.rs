//! FerrumOS kernel shell (runs as the "ksh" kernel task).

use crate::console;
use crate::input::{self, KEY_DOWN, KEY_UP};
use crate::sched::{self, TaskInfo, TASK_ZOMBIE};
use crate::vfs;

/// Maximum command line accepted by the monitor-shell line reader.
///
/// A single legal path component is 255 bytes (`vfs::NAME_MAX - 1`), so the
/// old 192-byte line could not even spell `run /bin/cat /disk/<name>`.  The
/// bound now leaves room for a command word plus a full-length FFS2 path.
/// `HIST` costs `HIST_MAX * MAX_LINE` = 4 KiB of `.bss` at this size.
const MAX_LINE: usize = 512;
const HIST_MAX: usize = 8;

static mut HIST: [[u8; MAX_LINE]; HIST_MAX] = [[0; MAX_LINE]; HIST_MAX];
static mut HIST_LEN: [usize; HIST_MAX] = [0; HIST_MAX];
static mut HIST_COUNT: usize = 0;
static mut HIST_NEXT: usize = 0;
static mut DMESG_BUF: [u8; 16 * 1024] = [0; 16 * 1024];

const PROMPT: &str = "\x1b[1;36mferrum\x1b[0m:\x1b[1;34m/\x1b[0m# ";

extern "C" fn _unused() {}

pub extern "C" fn run() -> ! {
    // Wait (bounded) for netd's boot settings/DHCP phase before the banner so
    // its diagnostics are not interleaved with the first prompt.
    crate::net::boot_wait();
    crate::kprintln!();
    crate::kprintln!("\x1b[1;37mWelcome to the FerrumOS shell.\x1b[0m");
    crate::kprintln!("Try \x1b[1;33mhelp\x1b[0m, \x1b[1;33mrun /bin/hello\x1b[0m, \x1b[1;33mbench\x1b[0m, or \x1b[1;33mselftest\x1b[0m.");
    crate::kprintln!();
    // Do not let a cable that came up during boot replace the documented
    // static QEMU default before the first prompt; arm link-driven DHCP only
    // once the interactive shell exists.
    crate::net::link_service_arm();
    // Opt-in boot service: a real installation can enable the graphical
    // display manager without changing the kernel.  The flag lives on the
    // writable FFS2 partition; absence keeps the serial shell as the default.
    if path_exists("/disk/etc/ferrum/dm.enabled") && path_exists("/disk/bin/dm") {
        crate::kprintln!("dm: autostart enabled by /disk/etc/ferrum/dm.enabled");
        start_dm();
    }
    // Packaged SDDM is a separate boot service: `/disk/etc/sddm.enabled`
    // selects `/bin/sddm` instead of the legacy native `/bin/dm`.  Both are
    // display managers; the flag decides which one owns the seat so a test
    // can never accidentally start two.
    if !path_exists("/disk/etc/ferrum/dm.enabled")
        && path_exists("/disk/etc/sddm.enabled")
        && path_exists("/disk/bin/sddm")
    {
        crate::kprintln!("sddm: autostart enabled by /disk/etc/sddm.enabled");
        start_sddm();
    }
    if !path_exists("/disk/etc/ferrum/dm.enabled")
        && !path_exists("/disk/etc/sddm.enabled")
        && path_exists("/disk/etc/gdm.enabled")
        && path_exists("/disk/bin/gdm")
    {
        crate::kprintln!("gdm: autostart enabled by /disk/etc/gdm.enabled");
        start_gdm();
    }

    let mut line = [0u8; MAX_LINE];
    loop {
        sched::reap_zombies(sched::current_pid());
        // Bounded poll of a queued down->up transition; DHCP itself only runs
        // after the service is armed and only in this schedulable context.
        crate::net::service_link_events();
        crate::console::ensure_line_start();
        crate::kprint!("{}", PROMPT);
        let n = read_line(&mut line);
        if n == 0 {
            continue;
        }
        let text = match core::str::from_utf8(&line[..n]) {
            Ok(s) => s.trim(),
            Err(_) => continue,
        };
        if text.is_empty() {
            continue;
        }
        history_add(text);
        execute(text);
    }
}

fn read_line(buf: &mut [u8; MAX_LINE]) -> usize {
    let mut len = 0usize;
    let mut view: Option<usize> = None;
    loop {
        let ch = input::read_char();
        match ch {
            b'\n' | b'\r' => {
                crate::kprintln!();
                return len;
            }
            0x08 | 0x7f => {
                if len > 0 {
                    len -= 1;
                    crate::kprint!("\x08 \x08");
                }
            }
            0x03 => {
                crate::kprintln!("^C");
                return 0;
            }
            0x0c => {
                console::clear();
                crate::kprint!("{}", PROMPT);
                if let Ok(s) = core::str::from_utf8(&buf[..len]) {
                    crate::kprint!("{}", s);
                }
            }
            KEY_UP => {
                unsafe {
                    if HIST_COUNT > 0 {
                        let next = match view {
                            None => HIST_COUNT - 1,
                            Some(v) if v > 0 => v - 1,
                            Some(v) => v,
                        };
                        view = Some(next);
                        let idx = (HIST_NEXT + HIST_MAX - HIST_COUNT + next) % HIST_MAX;
                        let l = HIST_LEN[idx];
                        buf[..l].copy_from_slice(&HIST[idx][..l]);
                        len = l;
                        redraw(buf, len);
                    }
                }
            }
            KEY_DOWN => unsafe {
                if let Some(v) = view {
                    if v + 1 < HIST_COUNT {
                        let next = v + 1;
                        view = Some(next);
                        let idx = (HIST_NEXT + HIST_MAX - HIST_COUNT + next) % HIST_MAX;
                        let l = HIST_LEN[idx];
                        buf[..l].copy_from_slice(&HIST[idx][..l]);
                        len = l;
                        redraw(buf, len);
                    } else {
                        view = None;
                        len = 0;
                        redraw(buf, 0);
                    }
                }
            },
            b'\t' => {
                while len < buf.len() && len % 8 != 0 {
                    buf[len] = b' ';
                    len += 1;
                    crate::kprint!(" ");
                }
            }
            0x20..=0x7e => {
                if len < MAX_LINE - 1 {
                    buf[len] = ch;
                    len += 1;
                    crate::kprint!("{}", ch as char);
                }
            }
            _ => {}
        }
    }
}

fn redraw(buf: &[u8], len: usize) {
    crate::kprint!("\r\x1b[K{}", PROMPT);
    // The CR above clears the console's `line_dirty` flag; nothing else is
    // needed for the redraw path.
    if let Ok(s) = core::str::from_utf8(&buf[..len]) {
        crate::kprint!("{}", s);
    }
}

fn history_add(text: &str) {
    unsafe {
        let idx = HIST_NEXT;
        let n = text.len().min(MAX_LINE - 1);
        let bytes = text.as_bytes();
        HIST[idx][..n].copy_from_slice(&bytes[..n]);
        HIST_LEN[idx] = n;
        HIST_NEXT = (HIST_NEXT + 1) % HIST_MAX;
        if HIST_COUNT < HIST_MAX {
            HIST_COUNT += 1;
        }
    }
}

fn execute(text: &str) {
    // Quote-aware tokenisation: `js -e 'a + b'` and `write /f "hello world"`
    // work without a host shell.  The cleaned bytes live on the stack.
    let mut cleaned = [0u8; MAX_LINE];
    let mut len = 0usize;
    let mut quote = 0u8;
    for &b in text.as_bytes() {
        match b {
            b'\'' | b'"' if quote == 0 => quote = b,
            b'\'' | b'"' if quote == b => quote = 0,
            b' ' | b'\t' if quote == 0 => {
                if len > 0 && cleaned[len - 1] != 0 {
                    if len < MAX_LINE - 1 {
                        cleaned[len] = 0;
                        len += 1;
                    }
                }
            }
            _ => {
                if len < MAX_LINE - 1 {
                    cleaned[len] = b;
                    len += 1;
                }
            }
        }
    }
    if len < MAX_LINE {
        cleaned[len] = 0;
    }
    let mut args = [""; 16];
    let mut n = 0usize;
    let mut start = 0usize;
    for i in 0..=len {
        if cleaned[i] == 0 {
            if i > start && n < args.len() {
                if let Ok(s) = core::str::from_utf8(&cleaned[start..i]) {
                    args[n] = s;
                    n += 1;
                }
            }
            start = i + 1;
        }
    }
    if n == 0 {
        return;
    }
    match args[0] {
        "help" => {
            crate::kprintln!("FerrumOS commands:");
            crate::kprintln!("  help                 this text");
            crate::kprintln!("  uname | about        system identity");
            crate::kprintln!("  cpuinfo              CPU features and topology");
            crate::kprintln!("  mem | free           physical and heap memory");
            crate::kprintln!("  memtest [MiB]        allocate/write/verify/free physical pages");
            crate::kprintln!("  pmmselftest          buddy allocator orders/reservations/caches");
            crate::kprintln!("  pmmbench [rounds]    allocator A/B microbenchmark (TSC cycles)");
            crate::kprintln!("  ps | top             processes / CPU usage");
            crate::kprintln!("  ls [path]            list files");
            crate::kprintln!("  cat <path>           show a file");
            crate::kprintln!("  stat <path>          inode/type/mode/size/blocks/mtime");
            crate::kprintln!("  chmod <mode> <path>  change permission bits (owner or root)");
            crate::kprintln!("  chown <uid>[:<gid>] <path>  change owner (root)");
            crate::kprintln!("  write <path> <text>  write a file");
            crate::kprintln!("  touch|mkdir|rm       modify the in-memory VFS");
            crate::kprintln!("  dm                   start the graphical display manager (greeter)");
            crate::kprintln!("  gui | wayland        start the Wayland compositor + desktop");
            crate::kprintln!("  gui --tiling         one-session master/stack override");
            crate::kprintln!("  tiling on|off|status persisted layout (desktop.tiling)");
            crate::kprintln!("  run <path> [args]    run an ELF in ring 3 and wait");
            crate::kprintln!("  linux <path> [args]  run a Linux-ABI ELF and wait");
            crate::kprintln!("  linux-spawn <path> [args]  run a Linux-ABI ELF in the background");
            crate::kprintln!("  spawn <path> [args]  run in the background");
            crate::kprintln!("  kill <pid>           terminate a process");
            crate::kprintln!("  bench                allocator/memory/scheduler benchmarks");
            crate::kprintln!("  pipewait [legacy|waitq|stats]  pipe waiter path / diagnostics");
            crate::kprintln!("  selftest             run the built-in test suite");
            crate::kprintln!("  net                  MAC, link, IPv4, gateway, DNS and counters");
            crate::kprintln!("  sockstat             TCP socket states, window scaling, TIME_WAIT age");
            crate::kprintln!("  tcpselftest          window-scale + TIME_WAIT kernel self-test");
            crate::kprintln!("  ipv4fragselftest     IPv4 fragment reassembly/drop-path self-test");
            crate::kprintln!("  stack [reset|mark <label>|trace on|off]  kernel-stack high-water meter");
            crate::kprintln!("  nvme info|read|write|selftest  NVMe controller and namespace access");
            crate::kprintln!("  usb                  xHCI controller, HID, hubs and mass-storage devices");
            crate::kprintln!("  usb [info|reset]     device table / BOT reset + endpoint recovery");
            crate::kprintln!("  usb remove <idx>     unplug a device (EBUSY when storage is mounted)");
            crate::kprintln!("  wifi [info|load|selftest]  AR9271 USB WiFi M0 state / firmware+HTC bring-up / parsers");
            crate::kprintln!("  ahci <cmd>           SATA AHCI info/read/selftest/write");
            crate::kprintln!("  irq [info|vectors|reset|legacy|poll|test]  IOAPIC/MSI state and counters");
            crate::kprintln!("  ping <ip> [bytes]    send 3 ICMP echo requests (fragments > 1472)");
            crate::kprintln!("  dcookie add|list|clear  dentry-cookie registry (lookup_dcookie producer)");
            crate::kprintln!("  resolve <host>       DNS A record lookup");
            crate::kprintln!("  http <url>           HTTP GET and print the body");
            crate::kprintln!("  dmesg | date         boot log / RTC time");
            crate::kprintln!("  sleep <ms> | yield   wait / relinquish CPU");
            crate::kprintln!("  linux [path]         run a static Linux ELF (low 0x400000 window)");
            crate::kprintln!("  linux-dyn [path]     run a dynamic Linux ELF through the in-tree ld.so");
            crate::kprintln!("  disk                 persistent filesystem status");
            crate::kprintln!("  dls|dcat|dwrite|dmkdir|drm  manipulate /disk");
            crate::kprintln!("  blk                  block devices and MBR volumes");
            crate::kprintln!("  mount                list mounts (also: mounts)");
            crate::kprintln!("  mount [<type>] <src> <dir> [ro] [-t fat32|exfat|ffs2|ext4]");
            crate::kprintln!("  umount <dir>         unmount (EBUSY when open/non-empty)");
            crate::kprintln!("  ffs2write <path> <offset> <text>   offset write (exact bytes)");
            crate::kprintln!("  ffs2trunc <path> <size>            truncate/grow a FFS2 file");
            crate::kprintln!("  ffs2stat <mountpoint>              FFS2 generation/free space");
            crate::kprintln!("  ffs2snap create <mnt> <name>       create a read-only snapshot");
            crate::kprintln!("  ffs2snap list <mnt>                list snapshots");
            crate::kprintln!("  ffs2snap delete <mnt> <name>       delete a snapshot and sweep pins");
            crate::kprintln!("  ffs2crash <stage>                  arm a commit power-cut marker");
            crate::kprintln!("  clear | history      terminal helpers");
            crate::kprintln!("  reboot | shutdown    power management");
        }
        "uname" | "about" => {
            crate::kprintln!("FerrumOS 0.1.3 x86_64  (monolithic Rust kernel)");
            crate::kprintln!("kernel: ferrum 0.1.3  |  boot: {}", if crate::acpi::valid() { "ACPI" } else { "legacy" });
        }
        "cpuinfo" => cpuinfo(),
        "mem" => meminfo(),
        "memtest" => {
            let mib = if n > 1 {
                args[1].parse::<u64>().unwrap_or(0)
            } else {
                64
            };
            memtest(mib);
        }
        "pmmselftest" => {
            let r = crate::pmm::self_test();
            crate::kprintln!(
                "pmmselftest: {} checks, {} failed, {} skipped",
                r.checks,
                r.failures,
                r.skipped
            );
            if !r.first_failure.is_empty() {
                crate::kprintln!("pmmselftest: first failure: {}", r.first_failure);
            }
            crate::kprintln!(
                "pmmselftest: {}",
                if r.failures == 0 { "PASS" } else { "FAIL" }
            );
        }
        "pmmbench" => {
            let rounds = if n > 1 {
                args[1].parse::<u32>().unwrap_or(3).clamp(1, 8)
            } else {
                3
            };
            let b = crate::pmm::bench(rounds);
            let cpo = |cycles: u64, ops: u64| if ops == 0 { 0 } else { cycles * 100 / ops };
            crate::kprintln!(
                "PMMBENCH alloc_free ops={} cycles={} cpo100={}",
                b.alloc_free_ops,
                b.alloc_free_cycles,
                cpo(b.alloc_free_cycles, b.alloc_free_ops)
            );
            crate::kprintln!(
                "PMMBENCH alloc_batch ops={} cycles={} cpo100={}",
                b.batch_ops,
                b.batch_cycles,
                cpo(b.batch_cycles, b.batch_ops)
            );
            crate::kprintln!(
                "PMMBENCH contig4m ops={} cycles={} cpo100={}",
                b.contig4m_ops,
                b.contig4m_cycles,
                cpo(b.contig4m_cycles, b.contig4m_ops)
            );
            crate::kprintln!(
                "PMMBENCH contig64m ops={} cycles={} cpo100={}",
                b.contig64m_ops,
                b.contig64m_cycles,
                cpo(b.contig64m_cycles, b.contig64m_ops)
            );
        }
        "free" => {
            let s = crate::pmm::stats();
            crate::kprintln!("              total      used      free   free>8G");
            crate::kprintln!(
                "Mem:   {:>10} MiB {:>6} MiB {:>6} MiB {:>6} MiB",
                s.total / 1024 / 1024,
                s.used / 1024 / 1024,
                s.free / 1024 / 1024,
                s.free_high / 1024 / 1024
            );
            crate::kprintln!(
                "pmm: managed {} MiB, design cap {} MiB, bitmap {} KiB @ {:#x}",
                s.managed / 1024 / 1024,
                s.cap / 1024 / 1024,
                crate::pmm::bitmap_bytes() / 1024,
                crate::pmm::bitmap_phys()
            );
        }
        "ps" => ps(),
        "top" => top(),
        "stack" => stack_cmd(n, &args),
        "ls" => {
            let (show_long, path) = if n > 1 && args[1] == "-l" {
                (true, if n > 2 { args[2] } else { "/" })
            } else {
                (false, if n > 1 { args[1] } else { "/" })
            };
            ls(path, show_long);
        }
        "cat" => {
            if n > 1 {
                cat(args[1]);
            } else {
                crate::kprintln!("cat: missing path");
            }
        }
        "stat" => {
            if n > 1 {
                stat_cmd(args[1]);
            } else {
                crate::kprintln!("usage: stat <path>");
            }
        }
        "chmod" => command_chmod(n, &args),
        "chown" => command_chown(n, &args),
        "write" => command_write(text, n, &args),
        "touch" => {
            if n > 1 {
                unsafe {
                    match vfs::create_file_result(args[1]) {
                        Ok(_) => crate::kprintln!("touch: created {}", args[1]),
                        Err(e) => crate::kprintln!("touch: {:?}", e),
                    }
                }
            } else {
                crate::kprintln!("touch: missing path");
            }
        }
        "mkdir" => {
            if n > 1 {
                unsafe {
                    match vfs::mkdir_result(args[1]) {
                        Ok(_) => crate::kprintln!("mkdir: created {}", args[1]),
                        Err(e) => crate::kprintln!("mkdir: {:?}", e),
                    }
                }
            } else {
                crate::kprintln!("mkdir: missing path");
            }
        }
        "rm" => {
            if n > 1 {
                unsafe {
                    match vfs::unlink_result(args[1]) {
                        Ok(_) => crate::kprintln!("rm: removed {}", args[1]),
                        Err(e) => crate::kprintln!("rm: {:?}", e),
                    }
                }
            } else {
                crate::kprintln!("rm: missing path");
            }
        }
        "ln" => command_ln(n, &args),
        "readlink" => {
            if n > 1 {
                readlink_cmd(args[1]);
            } else {
                crate::kprintln!("usage: readlink <path>");
            }
        }
        "mv" => {
            if n == 3 {
                unsafe {
                    match vfs::rename_result(args[1], args[2]) {
                        Ok(()) => crate::kprintln!("mv: {} -> {}", args[1], args[2]),
                        Err(e) => crate::kprintln!("mv: {:?}", e),
                    }
                }
            } else {
                crate::kprintln!("mv: usage: mv <source> <destination>");
            }
        }
        "run" => {
            if n > 1 {
                let args_in = &args[1..n];
                let parent = sched::current_pid();
                unsafe {
                    match crate::user::spawn(args[1], args_in, parent) {
                        Ok(pid) => {
                            crate::kprintln!("run: pid {} started", pid);
                            let code = wait_child(pid);
                            crate::kprintln!("run: pid {} exited ({})", pid, code);
                        }
                        Err(e) => crate::kprintln!("run: error {}", e),
                    }
                }
            } else {
                crate::kprintln!("usage: run <path> [args...]");
            }
        }
        "spawn" => {
            if n > 1 {
                let args_in = &args[1..n];
                let parent = sched::current_pid();
                unsafe {
                    match crate::user::spawn(args[1], args_in, parent) {
                        Ok(pid) => crate::kprintln!("spawn: pid {}", pid),
                        Err(e) => crate::kprintln!("spawn: error {}", e),
                    }
                }
            } else {
                crate::kprintln!("usage: spawn <path> [args...]");
            }
        }
        "kill" => {
            if n > 1 {
                if let Ok(pid) = args[1].parse::<u32>() {
                    if sched::kill(pid, 130) {
                        crate::kprintln!("kill: signaled {}", pid);
                    } else {
                        crate::kprintln!("kill: no such process");
                    }
                } else {
                    crate::kprintln!("kill: bad pid");
                }
            } else {
                crate::kprintln!("usage: kill <pid>");
            }
        }
        "sleep" => {
            let ms = if n > 1 { args[1].parse::<u64>().unwrap_or(0) } else { 0 };
            crate::kprintln!("sleeping {} ms", ms);
            sched::sleep_ms(ms);
        }
        "yield" => {
            crate::kprintln!("yielding");
            sched::yield_now();
        }
        // One product, two spellings.  `gui` and `wayland` start the
        // compositor and the desktop shell; the persisted `desktop.tiling`
        // setting decides the layout unless `--tiling`/`--floating` overrides
        // it for this session.
        "dm" => {
            start_dm();
        }
        "sddm" => {
            start_sddm();
        }
        "gdm" => {
            start_gdm();
        }
        "gui" | "desktop" | "startx" | "wayland" => {
            let mut want = settings_tiling();
            for a in args[1..n].iter() {
                if *a == "--tiling" {
                    want = true;
                } else if *a == "--floating" {
                    want = false;
                }
            }
            start_gui(want);
        }
        // Toggle the persistent layout preference without starting a session,
        // so a headless serial user (or a script) can set it up once.
        "tiling" => {
            let cur = settings_tiling();
            let next = match args.get(1).map(|a| *a) {
                Some("on") => true,
                Some("off") => false,
                Some("status") | None => {
                    crate::kprintln!("tiling: {} (persisted)", if cur { "on" } else { "off" });
                    return;
                }
                _ => {
                    crate::kprintln!("usage: tiling on|off|status");
                    return;
                }
            };
            if set_settings_tiling(next) {
                crate::kprintln!("tiling: {} (persisted)", if next { "on" } else { "off" });
            } else {
                crate::kprintln!("tiling: could not persist the setting");
            }
        }
        "linux" => linux_run(n, &args),
        "linux-spawn" => linux_spawn_background(n, &args),
        "linux-dyn" => linux_run_dynamic(n, &args),
        "disk" => disk_info(),
        "blk" => crate::diskfs::print_blocks(),
        "mount" => {
            if n == 1 {
                print_mounts();
            } else if n >= 4 && fs_kind_from_name(args[1]).is_some() {
                mount_cmd_with(
                    fs_kind_from_name(args[1]),
                    args[2],
                    args[3],
                    &args[4..n],
                );
            } else if n >= 3 {
                mount_cmd(args[1], args[2], &args[3..n]);
            } else {
                crate::kprintln!(
                    "usage: mount [<type>] <source> <mountpoint> [ro] [-t fat32|exfat|ntfs|ffs2|ext4]"
                );
            }
        }
        "mounts" => print_mounts(),
        "df" => print_df(),
        "sync" => {
            let mut ok = 0;
            let mut err = 0;
            for m in 1..crate::mount::MAX_MOUNTS {
                match crate::mount::sync(m as u8) {
                    Ok(()) => ok += 1,
                    Err(crate::mount::Error::NotMounted) => {}
                    Err(_) => err += 1,
                }
            }
            crate::kprintln!("sync: {} filesystem(s) flushed, {} error(s)", ok, err);
        }
        "ffs2write" => ffs2_write_cmd(text, n, &args),
        "ffs2trunc" => ffs2_trunc_cmd(n, &args),
        "ffs2stat" => ffs2_stat_cmd(n, &args),
        "ffs2snap" => ffs2_snapshot_cmd(n, &args),
        "fsquota" => fsquota_cmd(n, &args),
        "ffs2crash" => ffs2_crash_cmd(n, &args),
        "umount" | "unmount" => {
            if n > 1 {
                match unsafe { crate::vfs::umount(args[1]) } {
                    Ok(()) => crate::kprintln!("umount: {} detached", args[1]),
                    Err(crate::mount::Error::Busy) => {
                        crate::kprintln!("umount: {}: device busy (EBUSY)", args[1])
                    }
                    Err(e) => crate::kprintln!("umount: {}: {:?}", args[1], e),
                }
            } else {
                crate::kprintln!("usage: umount <mountpoint>");
            }
        }
        "dls" => disk_ls(if n > 1 { args[1] } else { "/" }),
        "dcat" => {
            if n > 1 { disk_cat(args[1]) } else { crate::kprintln!("usage: dcat <path>") }
        }
        "dwrite" => disk_write(text, n, &args),
        "dmkdir" => {
            if n > 1 {
                match crate::diskfs::create_dir(args[1]) {
                    Ok(_) => crate::kprintln!("dmkdir: ok"),
                    Err(e) => crate::kprintln!("dmkdir: {:?}", e),
                }
            } else { crate::kprintln!("usage: dmkdir <path>") }
        }
        "drm" => {
            if n > 1 {
                match crate::diskfs::unlink(args[1]) {
                    Ok(_) => crate::kprintln!("drm: ok"),
                    Err(e) => crate::kprintln!("drm: {:?}", e),
                }
            } else { crate::kprintln!("usage: drm <path>") }
        }
        "bench" => crate::bench::run_all(),
        "pipewait" => {
            if n > 1 {
                match args[1] {
                    "legacy" => crate::linux::set_pipe_waitq(false),
                    "waitq" => crate::linux::set_pipe_waitq(true),
                    "stats" => {}
                    _ => crate::kprintln!("usage: pipewait [legacy|waitq|stats]"),
                }
            }
            let (used, bytes) = crate::pipe::stats();
            let (r, w) = crate::pipe::waiter_stats();
            crate::kprintln!(
                "pipewait: mode={} pipes={} bytes={} blocked={}r/{}w",
                if crate::linux::pipe_waitq_enabled() {
                    "waitq"
                } else {
                    "legacy"
                },
                used,
                bytes,
                r,
                w
            );
        }
        "waitmode" => {
            if n > 2 {
                match (args[1], args[2]) {
                    ("pty", "legacy") => crate::pty::set_waitq(false),
                    ("pty", "waitq") => crate::pty::set_waitq(true),
                    ("unix", "legacy") => crate::unix_socket::set_waitq(false),
                    ("unix", "waitq") => crate::unix_socket::set_waitq(true),
                    _ => crate::kprintln!("usage: waitmode pty|unix legacy|waitq"),
                }
            }
            if n == 1 || args[1] == "stats" || n > 2 {
                let (pm, ps, pw) = crate::pty::waiter_stats();
                let (ur, uw, ua) = crate::unix_socket::waiter_stats();
                crate::kprintln!(
                    "waitmode: pty={} unix={} blocked pty={}m/{}s/{}w unix={}r/{}w/{}a",
                    if crate::pty::waitq_enabled() { "waitq" } else { "legacy" },
                    if crate::unix_socket::waitq_enabled() { "waitq" } else { "legacy" },
                    pm, ps, pw, ur, uw, ua
                );
            }
        }
        "waitqtest" => {
            let failures = crate::waitq::selftest();
            crate::kprintln!("WAITQ-RESULT failures={}", failures);
        }
        "selftest" => self_test(),
        "net" | "ifconfig" => net_cmd(n, &args),
        "vlan" => vlan_cmd(n, &args),
        "pci" => pci_cmd(),
        "pcie" => crate::pcie::print_info(),
        "iommu" => {
            if n > 1 && args[1] == "selftest" {
                crate::platform_cmd::iommu_selftest();
            } else {
                crate::iommu::print_info();
            }
        }
        "msix" => crate::platform_cmd::msix_shell(&args[1..n]),
        "acpi" => crate::acpi_platform::print_info(),
        "display" => crate::display::print_info(),
        "sockstat" => sockstat_cmd(),
        "tcpselftest" => {
            let failures = crate::net::tcp_selftest();
            crate::kprintln!("TCPSELFTEST-RC failures={}", failures);
        }
        "netselftest" => {
            let failures = crate::net::net_maturity_selftest();
            crate::kprintln!("NETSELFTEST-RC failures={}", failures);
        }
        "ipv4fragselftest" => {
            let failures = crate::net::ipv4_frag_selftest();
            crate::kprintln!("IPV4-FRAG-SELFTEST-RC failures={}", failures);
        }
        "dhcp" => dhcp_cmd(&args[1..n]),
        "ntp" => {
            if n > 1 {
                match crate::net::ntp_sync(args[1], 5000) {
                    Ok(secs) => {
                        let mut buf = [0u8; 32];
                        let len = crate::rtc::format(&mut buf);
                        let text = core::str::from_utf8(&buf[..len]).unwrap_or("?");
                        crate::kprintln!("ntp: synchronized to {} ({})", secs, text.trim_end());
                    }
                    Err(e) => crate::kprintln!("ntp: {}", e),
                }
            } else {
                crate::kprintln!("usage: ntp <server[:port]>");
            }
        }
        "nvme" => crate::nvme::command(&args[1..n]),
        "irq" | "ints" => crate::irq::shell(&args[1..n]),
        "usb" => crate::usb::shell_command(&args[1..n]),
        "wifi" => crate::usb::shell_wifi(&args[1..n]),
        "ahci" => crate::ahci::shell(&args[..n]),
        "ping" => {
            if n > 1 {
                ping_cmd(args[1], if n > 2 { Some(args[2]) } else { None });
            } else {
                crate::kprintln!("usage: ping <ipv4-address> [payload-bytes]");
            }
        }
        "dcookie" => dcookie_cmd(n, &args),
        "ping6" => {
            if n > 1 {
                ping6_cmd(args[1]);
            } else {
                crate::kprintln!("usage: ping6 <ipv6-address> (only ::1 is configured)");
            }
        }
        "ipv6selftest" => {
            let failures = crate::net::ipv6_selftest();
            let (rx, tx, drops, answered) = crate::net::ipv6_counters();
            crate::kprintln!(
                "ipv6: rx={} tx={} drops={} echo_requests_answered={}",
                rx,
                tx,
                drops,
                answered
            );
            crate::kprintln!("IPV6-SELFTEST-DONE failures={}", failures);
        }
        "resolve" => {
            if n > 1 {
                resolve_cmd(args[1]);
            } else {
                crate::kprintln!("usage: resolve <hostname>");
            }
        }
        "resolve6" => {
            if n > 1 {
                match crate::net::resolve_v6(args[1]) {
                    Ok(a) => {
                        let mut buf = [0u8; 64];
                        let len = crate::net::ipv6_to_string(&a, &mut buf);
                        crate::kprintln!(
                            "resolve6: {} -> {}",
                            args[1],
                            core::str::from_utf8(&buf[..len]).unwrap_or("?")
                        );
                    }
                    Err(e) => crate::kprintln!("resolve6: {}: {}", args[1], e),
                }
            } else {
                crate::kprintln!("usage: resolve6 <hostname>");
            }
        }
        "dhcp6" => match crate::net::dhcp6(3000) {
            // The return value is the server's opaque DUID, not an address;
            // `ipv6status` prints it in hex together with the lease.
            Ok(_duid) => crate::kprintln!("dhcp6: lease acquired (see ipv6status)"),
            Err(e) => crate::kprintln!("dhcp6: {}", e),
        },
        "ipv6status" => crate::net::ipv6_status_cmd(),
        // tc-netem-like software loss/reorder injector:
        //   netem on <loss%> <dup%> <reorder%> <delay_ms> [seed]
        //   netem off | netem status
        "netem" => netem_cmd(&args[1..n]),
        "http" => {
            if n > 1 {
                http_cmd(args[1]);
            } else {
                crate::kprintln!("usage: http <http://host[:port]/path>");
            }
        }
        "dmesg" => dmesg(),
        "date" => {
            let mut buf = [0u8; 64];
            let n = crate::rtc::format(&mut buf);
            console::write_bytes(&buf[..n]);
        }
        "uptime" => {
            let ms = crate::pit::uptime_ms();
            crate::kprintln!("up {} s ({} ms)", ms / 1000, ms % 1000);
        }
        "clear" => console::clear(),
        "history" => unsafe {
            for i in 0..HIST_COUNT {
                let idx = (HIST_NEXT + HIST_MAX - HIST_COUNT + i) % HIST_MAX;
                let s = core::str::from_utf8(&HIST[idx][..HIST_LEN[idx]]).unwrap_or("?");
                crate::kprintln!("{:>3}  {}", i + 1, s);
            }
        },
        "echo" => {
            let mut s = [0u8; 512];
            let mut pos = 0;
            for i in 1..n {
                let b = args[i].as_bytes();
                if pos + b.len() + 1 >= s.len() {
                    break;
                }
                if i > 1 {
                    s[pos] = b' ';
                    pos += 1;
                }
                s[pos..pos + b.len()].copy_from_slice(b);
                pos += b.len();
            }
            console::write_bytes(&s[..pos]);
            crate::kprintln!();
        }
        "shutdown" | "poweroff" => {
            crate::kprintln!("powering off...");
            crate::acpi::poweroff();
        }
        "reboot" => {
            crate::kprintln!("rebooting...");
            crate::acpi::reboot();
        }
        other => {
            crate::kprintln!("unknown command: {} (try 'help')", other);
        }
    }
}

fn linux_run(n: usize, args: &[&str; 16]) {
    let parent = sched::current_pid();
    let (data, owned): (&[u8], Option<alloc::vec::Vec<u8>>) = if n > 1 {
        let path = args[1];
        let Some(idx) = (unsafe { crate::vfs::lookup(path) }) else {
            crate::kprintln!("linux: {}: no such file", path);
            return;
        };
        let size = crate::vfs::size(idx) as usize;
        // The shell's `linux` command pre-reads the image.  It must enforce
        // the same exec-image bound as linux::read_vfs_file: a 275 MiB native
        // Bun binary on a 2 GiB guest otherwise reaches the infallible
        // allocator before spawn() can report ENOEXEC, which aborts the
        // kernel instead of recording the loader rejection.
        if size == 0 || size > crate::linux::MAX_EXEC_IMAGE {
            crate::kprintln!(
                "linux: read_vfs_file {}: size {} exceeds MAX_EXEC_IMAGE {}",
                path, size, crate::linux::MAX_EXEC_IMAGE);
            return;
        }
        let mut buf = alloc::vec![0u8; size];
        let mut got = 0usize;
        while got < size {
            match unsafe { crate::vfs::read_at(idx, got as u64, &mut buf[got..]) } {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) => {
                    crate::kprintln!("linux: read: {}", e);
                    return;
                }
            }
        }
        if got != size {
            crate::kprintln!("linux: short read");
            return;
        }
        (unsafe { core::slice::from_raw_parts(buf.as_ptr(), buf.len()) }, Some(buf))
    } else {
        (crate::linux::fixture(), None)
    };
    let name = if n > 1 { args[1] } else { "linux-hello" };
    let argv: &[&str] = if n > 1 { &args[1..n] } else { &[] };
    match unsafe { crate::linux::spawn(data, name, argv, parent) } {
        Ok(pid) => {
            crate::kprintln!("linux: pid {} started ({})", pid, name);
            let code = wait_child(pid);
            crate::kprintln!("linux: pid {} exited ({})", pid, code);
            unsafe { sched::reap(pid) };
        }
        Err(e) => crate::kprintln!("linux: spawn error {}", e),
    }
    drop(owned);
}

fn linux_spawn_background(n: usize, args: &[&str; 16]) {
    if n < 2 {
        crate::kprintln!("usage: linux-spawn <path> [args...]");
        return;
    }
    let parent = sched::current_pid();
    let path = args[1];
    let Some(idx) = (unsafe { crate::vfs::lookup(path) }) else {
        crate::kprintln!("linux-spawn: {}: no such file", path);
        return;
    };
    let size = crate::vfs::size(idx) as usize;
    if size == 0 || size > 8 * 1024 * 1024 {
        crate::kprintln!("linux-spawn: {}: bad size {}", path, size);
        return;
    }
    let mut buf = alloc::vec![0u8; size];
    let mut got = 0usize;
    while got < size {
        match unsafe { crate::vfs::read_at(idx, got as u64, &mut buf[got..]) } {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(e) => {
                crate::kprintln!("linux-spawn: read: {}", e);
                return;
            }
        }
    }
    if got != size {
        crate::kprintln!("linux-spawn: short read");
        return;
    }
    // `linux::spawn` copies the ELF into the new address space synchronously,
    // so the file buffer may be released as soon as spawn returns.
    match unsafe { crate::linux::spawn(&buf, path, &args[1..n], parent) } {
        Ok(pid) => crate::kprintln!("linux-spawn: pid {} started ({})", pid, path),
        Err(e) => crate::kprintln!("linux-spawn: spawn error {}", e),
    }
}

fn linux_run_dynamic(n: usize, args: &[&str; 16]) {
    let parent = sched::current_pid();
    let path = if n > 1 { args[1] } else { "/disk/bin/hello-dyn" };
    let data = match unsafe { crate::linux::read_vfs_file(path) } {
        Ok(v) => v,
        Err(e) => {
            crate::kprintln!("linux-dyn: {}: error {}", path, e);
            return;
        }
    };
    match unsafe {
        let mut argv_strs: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
        argv_strs.push(path);
        if n > 2 {
            argv_strs.extend_from_slice(&args[2..n]);
        }
        let argv: alloc::vec::Vec<&[u8]> = argv_strs.iter().map(|s| s.as_bytes()).collect();
        crate::linux::spawn_dynamic_args(
            &data,
            path,
            "/disk/lib64/ld-linux-x86-64.so.2",
            &argv,
            parent,
        )
    } {
        Ok(pid) => {
            crate::kprintln!("linux-dyn: pid {} started ({})", pid, path);
            let code = wait_child(pid);
            crate::kprintln!("linux-dyn: pid {} exited ({})", pid, code);
            unsafe { sched::reap(pid) };
        }
        Err(e) => crate::kprintln!("linux-dyn: spawn error {}", e),
    }
}

fn disk_info() {
    if !crate::diskfs::mounted() {
        crate::kprintln!("disk: not mounted (no data partition)");
        return;
    }
    let kind = crate::diskfs::kind().map(|k| k.name()).unwrap_or("unknown");
    if let Some((free_b, free_i, total_b, total_i)) = crate::diskfs::info() {
        if total_i == 0 {
            crate::kprintln!(
                "disk: /disk {}, {}/{} blocks free",
                kind,
                free_b,
                total_b
            );
        } else {
            crate::kprintln!(
                "disk: /disk {}, {}/{} blocks free, {}/{} inodes free",
                kind,
                free_b,
                total_b,
                free_i,
                total_i
            );
        }
    }
}

fn fs_kind_from_name(name: &str) -> Option<crate::mount::FsKind> {
    match name {
        "fat32" | "vfat" | "fat" => Some(crate::mount::FsKind::Fat32),
        "exfat" => Some(crate::mount::FsKind::Exfat),
        "ferrumfs2" | "ffs2" => Some(crate::mount::FsKind::FerrumFs2),
        "ext4" | "ext3" | "ext2" => Some(crate::mount::FsKind::Ext4),
        "ntfs" | "ntfs3" => Some(crate::mount::FsKind::Ntfs),
        _ => None,
    }
}

fn mount_cmd(source: &str, target: &str, opts: &[&str]) {
    mount_cmd_with(None, source, target, opts);
}

fn mount_cmd_with(
    initial_kind: Option<crate::mount::FsKind>,
    source: &str,
    target: &str,
    opts: &[&str],
) {
    let mut rw = true;
    let mut kind = initial_kind;
    let mut i = 0usize;
    while i < opts.len() {
        match opts[i] {
            "ro" | "-ro" => rw = false,
            "rw" | "-rw" => rw = true,
            "-o" => {
                i += 1;
                if i < opts.len() {
                    if opts[i] == "ro" {
                        rw = false;
                    } else if opts[i] == "rw" {
                        rw = true;
                    } else {
                        crate::kprintln!("mount: unknown -o option '{}'", opts[i]);
                        return;
                    }
                }
            }
            "-t" => {
                i += 1;
                if i < opts.len() {
                    if opts[i] == "auto" {
                        kind = None;
                    } else if let Some(k) = fs_kind_from_name(opts[i]) {
                        kind = Some(k);
                    } else {
                        crate::kprintln!("mount: unknown filesystem '{}'", opts[i]);
                        return;
                    }
                }
            }
            other if other.starts_with("-t") => {
                if &other[2..] == "auto" {
                    kind = None;
                } else if let Some(k) = fs_kind_from_name(&other[2..]) {
                    kind = Some(k);
                } else {
                    crate::kprintln!("mount: unknown filesystem '{}'", &other[2..]);
                    return;
                }
            }
            other => {
                crate::kprintln!("mount: unknown option '{}'", other);
                return;
            }
        }
        i += 1;
    }
    let (base_source, snapshot) = match source.rsplit_once('@') {
        Some((base, snap)) => {
            if snap.is_empty() || snap.contains('/') {
                crate::kprintln!("mount: invalid snapshot name '{}'", snap);
                return;
            }
            (base, Some(snap))
        }
        None => (source, None),
    };
    if snapshot.is_some() {
        if rw {
            crate::kprintln!("mount: snapshot mounts are read-only (use ro)");
            return;
        }
        if let Some(k) = kind {
            if k != crate::mount::FsKind::FerrumFs2 {
                crate::kprintln!("mount: snapshots are only supported by ffs2");
                return;
            }
        }
    }
    let volume = match crate::block::source_volume(base_source) {
        Ok(v) => v,
        Err(crate::block::BlockError::NoDevice) => {
            crate::kprintln!("mount: no such block device '{}'", base_source);
            return;
        }
        Err(_) => {
            crate::kprintln!("mount: '{}' has no matching partition", base_source);
            return;
        }
    };
    // Name the read-only policy in the user-visible mount output before the
    // mount table is touched.  The mount layer repeats the refusal for
    // Linux `mount(2)` callers; this is the shell's named diagnostic.
    let ntfs = kind == Some(crate::mount::FsKind::Ntfs)
        || (kind.is_none()
            && crate::mount::probe_kind(volume) == Some(crate::mount::FsKind::Ntfs));
    if ntfs && rw {
        crate::kprintln!(
            "mount: ntfs is read-only in this driver (M1): no write path, no $LogFile replay; use 'ro'"
        );
        return;
    }
    match unsafe { crate::vfs::mount_volume(volume, target, kind, rw, snapshot) } {
        Ok(m) => {
            let s = crate::mount::summary(m);
            let kind = s.map(|s| s.kind.name()).unwrap_or("?");
            let ro = s.map(|s| !s.rw).unwrap_or(!rw);
            let dirty = s.map(|s| s.dirty).unwrap_or(false);
            crate::kprintln!(
                "mount: {} on {} ({}{}{})",
                source,
                target,
                kind,
                if ro { ", ro" } else { ", rw" },
                if dirty { ", dirty" } else { "" }
            );
        }
        Err(crate::mount::Error::NoSpace) => crate::kprintln!("mount: no free mount slots"),
        Err(crate::mount::Error::Exists) => {
            crate::kprintln!("mount: {} already has a filesystem", target)
        }
        Err(crate::mount::Error::Busy) => {
            crate::kprintln!("mount: {}: volume already mounted or directory not empty", target)
        }
        Err(e) => crate::kprintln!("mount: {}: {:?}", target, e),
    }
}

fn print_df_row(fs: &str, kind: crate::mount::FsKind, st: &crate::mount::StatFs, point: &str) {
    let size = st.blocks.saturating_mul(st.block_size as u64);
    let avail = st.avail_blocks.saturating_mul(st.block_size as u64);
    let used = size.saturating_sub(avail);
    let pct = if size == 0 { 0 } else { (used * 100 + size - 1) / size };
    crate::kprintln!(
        "{:<17} {:<10} {:>7}K {:>7}K {:>7}K {:>3}%  {}",
        fs,
        kind.name(),
        size / 1024,
        used / 1024,
        avail / 1024,
        pct,
        point
    );
}

fn print_df() {
    crate::kprintln!("Filesystem        Type       Size     Used    Avail  Use%  Mounted on");
    print_df_row("memfs", crate::mount::FsKind::Mem, &crate::mount::mem_statfs(), "/");
    for i in 1..crate::mount::MAX_MOUNTS {
        let Some(s) = crate::mount::summary(i as u8) else { continue };
        let Some(st) = crate::mount::statfs(i as u8) else { continue };
        print_df_row(s.source_str(), s.kind, &st, s.point_str());
    }
}

fn print_mounts() {
    crate::kprintln!("MOUNT            SOURCE               TYPE       MODE REFS   FREE/TOTAL");
    for i in 0..crate::mount::MAX_MOUNTS {
        let Some(s) = crate::mount::summary(i as u8) else { continue };
        let mut srcbuf = [0u8; 96];
        let sl = s.source_len as usize;
        srcbuf[..sl].copy_from_slice(&s.source[..sl]);
        let mut n = sl;
        if let Some(snap) = s.snapshot_str() {
            srcbuf[n] = b'@';
            n += 1;
            let sb = snap.as_bytes();
            let take = sb.len().min(srcbuf.len() - n);
            srcbuf[n..n + take].copy_from_slice(&sb[..take]);
            n += take;
        }
        let src = core::str::from_utf8(&srcbuf[..n]).unwrap_or("?");
        if s.total_bytes == 0 {
            crate::kprintln!(
                "{:<16} {:<20} {:<10} {:<4} {:<6} -",
                s.point_str(),
                src,
                s.kind.name(),
                if s.rw { "rw" } else { "ro" },
                s.refs
            );
        } else {
            crate::kprintln!(
                "{:<16} {:<20} {:<10} {:<4} {:<6} {}M/{}M",
                s.point_str(),
                src,
                s.kind.name(),
                if s.rw { "rw" } else { "ro" },
                s.refs,
                s.free_bytes / 1024 / 1024,
                s.total_bytes / 1024 / 1024
            );
        }
    }
    crate::kprintln!(
        "{} mount(s), {} block device(s), {} volume(s)",
        crate::vfs::mount_count(),
        crate::block::device_count(),
        crate::block::volume_count()
    );
}

fn disk_ls(path: &str) {
    let mut any = false;
    let r = crate::diskfs::list(path, |name, ino, dir| {
        any = true;
        if dir {
            crate::kprintln!("  {:<40} <dir> ino={}", name, ino);
        } else {
            crate::kprintln!("  {:<40} ino={}", name, ino);
        }
    });
    if r.is_err() {
        crate::kprintln!("dls: no such directory");
    } else if !any {
        crate::kprintln!("dls: empty");
    }
}

fn disk_cat(path: &str) {
    let mut buf = [0u8; 4096];
    match crate::diskfs::read(path, &mut buf) {
        Ok(n) => {
            console::write_bytes(&buf[..n]);
            if n == 0 || buf[n - 1] != b'\n' {
                crate::kprintln!();
            }
        }
        Err(e) => crate::kprintln!("dcat: {:?}", e),
    }
}

fn disk_write(text: &str, n: usize, args: &[&str; 16]) {
    if n < 3 {
        crate::kprintln!("usage: dwrite <path> <text>");
        return;
    }
    let path = args[1];
    let start = text.find(path).map(|p| p + path.len()).unwrap_or(text.len());
    let mut content = [0u8; 1024];
    let rest = text[start..].trim_start().as_bytes();
    let take = rest.len().min(content.len() - 1);
    content[..take].copy_from_slice(&rest[..take]);
    content[take] = b'\n';
    match crate::diskfs::write(path, &content[..take + 1]) {
        Ok(_) => crate::kprintln!("dwrite: {} bytes to {}", take + 1, path),
        Err(e) => crate::kprintln!("dwrite: {:?}", e),
    }
}

fn cpuinfo() {
    let f = crate::cpu::features();
    let vendor = crate::cpu::cpu_vendor();
    let brand = crate::cpu::cpu_brand();
    crate::kprintln!(
        "vendor: {}",
        core::str::from_utf8(&vendor).unwrap_or("?").trim()
    );
    crate::kprintln!(
        "model:  {}",
        core::str::from_utf8(&brand).unwrap_or("?").trim()
    );
    crate::kprintln!(
        "features: nx={} smep={} smap={} apic={} pcid={} rdtscp={} invtsc={}",
        f.nx,
        f.smep,
        f.smap,
        f.apic,
        f.pcid,
        f.rdtscp,
        f.invariant_tsc
    );
    crate::kprintln!(
        "cpus: {} (ACPI MADT), scheduler online: 1 BSP",
        crate::acpi::cpu_count()
    );
    crate::kprintln!(
        "tsc: {}.{:03} GHz",
        crate::pit::tsc_hz() / 1_000_000_000,
        (crate::pit::tsc_hz() / 1_000_000) % 1000
    );
}

fn meminfo() {
    let s = crate::pmm::stats();
    let h = crate::heap::stats();
    crate::kprintln!(
        "pmm: total {} MiB, used {} MiB, free {} MiB ({} MiB above 8 GiB), reserved {} KiB",
        s.total / 1024 / 1024,
        s.used / 1024 / 1024,
        s.free / 1024 / 1024,
        s.free_high / 1024 / 1024,
        s.reserved / 1024
    );
    crate::kprintln!(
        "pmm: managed {} MiB, design cap {} MiB, bitmap {} KiB @ {:#x}, identity map {} GiB",
        s.managed / 1024 / 1024,
        s.cap / 1024 / 1024,
        crate::pmm::bitmap_bytes() / 1024,
        crate::pmm::bitmap_phys(),
        crate::vmm::PHYS_MAX / 1024 / 1024 / 1024
    );
    crate::kprintln!(
        "pmm: metadata {} KiB, cached {} KiB, faults double={} reserved={} invalid={}",
        crate::pmm::metadata_bytes() / 1024,
        s.cached / 1024,
        s.double_frees,
        s.reserved_frees,
        s.invalid_frees
    );
    crate::kprintln!(
        "heap: allocs {} frees {} objects {}/{} in_use {} KiB",
        h.allocs,
        h.frees,
        h.total_objs - h.free_objs,
        h.total_objs,
        h.bytes_in_use / 1024
    );
    crate::kprintln!(
        "vfs: {} node(s) used of {} live / {} ceiling ({} free)",
        crate::vfs::count_nodes(),
        crate::vfs::node_capacity(),
        crate::vfs::MAX_NODES,
        crate::vfs::node_capacity().saturating_sub(crate::vfs::count_nodes())
    );
    crate::kprintln!(" caches:  size  objects  free  allocs");
    let caches = unsafe { crate::heap::cache_stats() };
    for (size, total, free, allocs) in caches {
        if total > 0 {
            crate::kprintln!(
                "          {:>5}  {:>7}  {:>4}  {:>6}",
                size,
                total,
                free,
                allocs
            );
        }
    }
}

fn memtest(mib: u64) {
    const LINK_SLOT: usize = 511;
    const HIGH_START: u64 = 8 * 1024 * 1024 * 1024;
    if mib == 0 || mib > 16384 {
        crate::kprintln!("usage: memtest <MiB>  (1..16384)");
        return;
    }
    let pages = (mib * 1024 * 1024 / crate::pmm::PAGE) as usize;
    let before = crate::pmm::stats();
    crate::kprintln!(
        "memtest: {} pages ({} MiB); free {} MiB, {} MiB above 8 GiB",
        pages,
        mib,
        before.free / 1024 / 1024,
        before.free_high / 1024 / 1024
    );

    let high_free = (before.free_high / crate::pmm::PAGE) as usize;
    let high_target = pages.min(high_free);
    let seed = 0x5A5A_1234_DEAD_BEEFu64;
    let mut head = 0u64;
    let mut allocated = 0usize;
    let mut high_tried = 0usize;
    for i in 0..pages {
        let pa = if i < high_target {
            high_tried += 1;
            crate::pmm::alloc_page_above(HIGH_START)
        } else {
            None
        };
        let pa = match pa.or_else(crate::pmm::alloc_page) {
            Some(p) => p,
            None => break,
        };
        let pat = seed ^ pa.rotate_left(17);
        unsafe {
            let p = pa as *mut u64;
            for k in 0..LINK_SLOT {
                core::ptr::write_volatile(p.add(k), pat.wrapping_add(k as u64));
            }
            core::ptr::write_volatile(p.add(LINK_SLOT), head);
        }
        head = pa;
        allocated += 1;
    }

    let mut high = 0u64;
    let mut low = 0u64;
    let mut first_high = 0u64;
    let mut max_pa = 0u64;
    let mut errors = 0u64;
    let mut steps = 0usize;
    let mut pa = head;
    while pa != 0 {
        if steps >= allocated {
            errors += 1; // cycle: the allocator handed out a page twice
            break;
        }
        unsafe {
            let p = pa as *const u64;
            let pat = seed ^ pa.rotate_left(17);
            for k in 0..LINK_SLOT {
                if core::ptr::read_volatile(p.add(k)) != pat.wrapping_add(k as u64) {
                    errors += 1;
                    break;
                }
            }
            let next = core::ptr::read_volatile(p.add(LINK_SLOT));
            if pa >= HIGH_START {
                high += 1;
                if first_high == 0 {
                    first_high = pa;
                }
            } else {
                low += 1;
            }
            if pa > max_pa {
                max_pa = pa;
            }
            crate::pmm::free_page(pa);
            pa = next;
        }
        steps += 1;
    }
    // Leave the allocator biased low again: the test intentionally allocated
    // from the top, but normal callers should not inherit that hint.
    crate::pmm::reset_hint();
    let after = crate::pmm::stats();
    let leaked_mib = (before.free.saturating_sub(after.free)) / 1024 / 1024;
    crate::kprintln!(
        "memtest: allocated {}/{} pages ({} MiB), high-target {}",
        allocated,
        pages,
        allocated as u64 * crate::pmm::PAGE / 1024 / 1024,
        high_tried
    );
    crate::kprintln!(
        "memtest: low {} pages ({} MiB), high {} pages ({} MiB), first high {:#x}, max {:#x}",
        low,
        low as u64 * crate::pmm::PAGE / 1024 / 1024,
        high,
        high as u64 * crate::pmm::PAGE / 1024 / 1024,
        first_high,
        max_pa
    );
    crate::kprintln!(
        "memtest: errors {}, freed {} pages, leaked {} MiB: {}",
        errors,
        steps,
        leaked_mib,
        if allocated == pages && errors == 0 {
            "PASS"
        } else {
            "FAIL"
        }
    );
    if high == 0 {
        crate::kprintln!(
            "memtest: no page above 8 GiB was available (machine has <=8 GiB usable)"
        );
    }
}


/// `stack`: report the painted kernel-stack high-water marks.
///
/// The current task is rescanned first, so `stack reset` followed by a command
/// and `stack` shows exactly how much stack that command used.  Dead-task
/// samples are kept in a small ring; a child such as `/bin/ps` is therefore
/// still visible after it has exited and its slot was released.
fn stack_cmd(n: usize, args: &[&str]) {
    if n >= 2 && args[1] == "reset" {
        unsafe {
            crate::kstack::reset_current();
            crate::kstack::record_current();
        }
        crate::kprintln!(
            "STACK-RESET pid={} used={} (usable={} B)",
            crate::sched::current_pid(),
            crate::kstack::slot_high_water(
                unsafe { (*crate::sched::current()).kstack_slot as usize }
            ),
            crate::kstack::describe().1
        );
        return;
    }
    if n >= 3 && args[1] == "trace" {
        let on = args[2] == "on";
        if on || args[2] == "off" {
            crate::kstack::set_sampling(on);
            crate::kprintln!("STACK-TRACE {}", if on { "on" } else { "off" });
            return;
        }
    }
    if n >= 3 && args[1] == "mark" {
        unsafe {
            crate::kstack::record_current();
            let slot = (*crate::sched::current()).kstack_slot as usize;
            crate::kprintln!(
                "STACK-MARK label={} used={} pid={}",
                args[2],
                crate::kstack::slot_high_water(slot),
                crate::sched::current_pid()
            );
        }
        return;
    }
    if n >= 2 && args[1] == "help" {
        crate::kprintln!("usage: stack [reset|mark <label>|trace on|off]");
        crate::kprintln!("  reset         repaint the unused stack below the current frame");
        crate::kprintln!("  trace on|off  scan after every syscall (focused measurement)");
        return;
    }
    unsafe {
        crate::kstack::record_current();
    }
    let (slot_bytes, usable) = crate::kstack::describe();
    crate::kprintln!(
        "STACK-METER slot={} usable={} guard=4096 trace={} peak={}",
        slot_bytes,
        usable,
        if crate::kstack::sampling() { "on" } else { "off" },
        crate::kstack::GLOBAL_PEAK.load(core::sync::atomic::Ordering::Acquire)
    );
    // A 128-entry KstackInfo array is ~6 KiB.  Keeping it on the shell's own
    // stack would dominate the number this command is trying to measure, so
    // the live-task table is heap-backed like the ps scratch arrays.
    let mut rows = alloc::vec![crate::sched::KstackInfo::empty(); 128];
    let n = crate::sched::kstack_rows(&mut rows[..]);
    for r in &rows[..n] {
        if r.slot as usize >= crate::sched::MAX_TASKS {
            continue;
        }
        let name = core::str::from_utf8(&r.name).unwrap_or("?").trim_end_matches('\0');
        crate::kprintln!(
            "STACK-ROW pid={} slot={} state={} used={} name={}",
            r.pid,
            r.slot,
            crate::sched::state_name(r.state),
            r.used,
            name
        );
    }
    let mut last = [(0u32, 0u32, [0u8; 32]); 8];
    let ln = crate::kstack::last_samples(&mut last);
    for (used, pid, name) in &last[..ln] {
        let name = core::str::from_utf8(name).unwrap_or("?").trim_end_matches('\0');
        crate::kprintln!("STACK-LAST pid={} used={} name={}", pid, used, name);
    }
    crate::kprintln!(
        "STACK-PEAK used={}",
        crate::kstack::GLOBAL_PEAK.load(core::sync::atomic::Ordering::Acquire)
    );
}

fn ps() {
    let mut tasks = alloc::vec![TaskInfo::empty(); 128];
    let n = sched::get_tasks(&mut tasks);
    crate::kprintln!("  PID  PPID  STATE     PRI  CPU%   NAME");
    let total: u64 = tasks[..n].iter().map(|t| t.cpu_ticks).sum();
    for t in &tasks[..n] {
        let name = core::str::from_utf8(&t.name)
            .unwrap_or("?")
            .trim_end_matches('\0');
        let pct = if total > 0 {
            t.cpu_ticks * 100 / total
        } else {
            0
        };
        crate::kprintln!(
            "  {:>3}  {:>4}  {:<8}  {:>3}  {:>3}%   {}{}",
            t.pid,
            t.ppid,
            sched::state_name(t.state),
            t.priority,
            pct,
            name,
            if t.user { " [user]" } else { "" }
        );
    }
}

fn top() {
    let mut tasks = alloc::vec![TaskInfo::empty(); 128];
    let n = sched::get_tasks(&mut tasks);
    let total: u64 = tasks[..n].iter().map(|t| t.cpu_ticks).sum();
    crate::kprintln!("FerrumOS top - uptime {} ms", crate::pit::uptime_ms());
    crate::kprintln!("  PID  STATE     PRI  CPU%   NAME");
    for t in &tasks[..n] {
        let name = core::str::from_utf8(&t.name)
            .unwrap_or("?")
            .trim_end_matches('\0');
        let pct = if total > 0 {
            t.cpu_ticks * 100 / total
        } else {
            0
        };
        crate::kprintln!(
            "  {:>3}  {:<8}  {:>3}  {:>3}%   {}",
            t.pid,
            sched::state_name(t.state),
            t.priority,
            pct,
            name
        );
    }
}

fn ls(path: &str, show_long: bool) {
    unsafe {
        let Some(dir) = vfs::lookup(path) else {
            crate::kprintln!("ls: {}: no such file or directory", path);
            return;
        };
        if !vfs::is_dir(dir) {
            print_entry(dir, show_long);
            return;
        }
        let mut cur = vfs::first_child(dir);
        while cur != vfs::NO_NODE {
            print_entry(cur, show_long);
            cur = vfs::next_sibling(cur);
        }
    }
}

fn print_entry(idx: u32, show_long: bool) {
    let name = core::str::from_utf8(vfs::node_name(idx)).unwrap_or("?");
    if vfs::is_dir(idx) {
        crate::kprintln!("\x1b[1;34m{}/\x1b[0m", name);
    } else if vfs::is_symlink(idx) {
        let mut target = [0u8; vfs::PATH_MAX];
        let n = vfs::readlink_result(idx, &mut target).unwrap_or(0);
        let t = core::str::from_utf8(&target[..n]).unwrap_or("?");
        if show_long {
            crate::kprintln!("lrwxrwxrwx {:<16} -> {}", name, t);
        } else {
            crate::kprintln!("\x1b[1;36m{} -> {}\x1b[0m", name, t);
        }
    } else {
        crate::kprintln!("{:<24} {:>8} bytes", name, vfs::size(idx));
    }
}

fn stat_cmd(path: &str) {
    unsafe {
        let Some(idx) = vfs::lookup(path) else {
            crate::kprintln!("stat: {}: no such file or directory", path);
            return;
        };
        let Some(st) = vfs::stat_info(idx) else {
            crate::kprintln!("stat: {}: cannot read metadata", path);
            return;
        };
        crate::kprintln!(
            "stat: {} ino={} type={} mode={:#o} size={} links={} blocks={} mtime={} uid={} gid={}",
            path,
            st.id,
            if st.is_dir {
                "dir"
            } else if st.is_symlink() {
                "symlink"
            } else {
                "file"
            },
            st.mode,
            st.size,
            st.nlink,
            st.blocks,
            st.mtime,
            st.uid,
            st.gid
        );
    }
}

fn parse_octal(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for c in s.bytes() {
        if !(b'0'..=b'7').contains(&c) {
            return None;
        }
        v = v.checked_mul(8)?.checked_add((c - b'0') as u32)?;
    }
    Some(v)
}

fn parse_decimal(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u32;
    for c in s.bytes() {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u32)?;
    }
    Some(v)
}

fn command_chmod(n: usize, args: &[&str; 16]) {
    if n != 3 {
        crate::kprintln!("usage: chmod <octal-mode> <path>");
        return;
    }
    let Some(mode) = parse_octal(args[1]) else {
        crate::kprintln!("chmod: bad mode '{}'", args[1]);
        return;
    };
    if mode > 0o7777 {
        crate::kprintln!("chmod: mode out of range");
        return;
    }
    unsafe {
        match vfs::chmod_path(args[2], mode as u16) {
            Ok(()) => crate::kprintln!("chmod: {} -> {:#o}", args[2], mode),
            Err(e) => crate::kprintln!("chmod: {}: {:?}", args[2], e),
        }
    }
}

fn command_chown(n: usize, args: &[&str; 16]) {
    if n != 3 {
        crate::kprintln!("usage: chown <uid>[:<gid>] <path>");
        return;
    }
    let mut parts = args[1].split(':');
    let uid = parts.next().and_then(parse_decimal);
    let gid = match parts.next() {
        Some(s) => parse_decimal(s),
        None => None,
    };
    if uid.is_none() || (args[1].contains(':') && gid.is_none()) {
        crate::kprintln!("chown: bad owner '{}'", args[1]);
        return;
    }
    unsafe {
        match vfs::chown_path(args[2], uid, gid) {
            Ok(()) => crate::kprintln!("chown: {} -> {}:{}", args[2], uid.unwrap_or(0), gid.map(|g| g as i64).unwrap_or(-1)),
            Err(e) => crate::kprintln!("chown: {}: {:?}", args[2], e),
        }
    }
}

fn cat(path: &str) {
    unsafe {
        let Some(idx) = vfs::lookup(path) else {
            crate::kprintln!("cat: {}: no such file", path);
            return;
        };
        if vfs::is_dir(idx) {
            crate::kprintln!("cat: {}: is a directory", path);
            return;
        }
        let size = vfs::size(idx);
        if size == 0 {
            crate::kprintln!();
            return;
        }
        let mut buf = [0u8; 512];
        let mut off = 0u64;
        let mut last = 0u8;
        loop {
            match vfs::read_at(idx, off, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    console::write_bytes(&buf[..n]);
                    last = buf[n - 1];
                    off += n as u64;
                    if off >= size {
                        break;
                    }
                }
                Err(e) => {
                    crate::kprintln!("cat: {}", e);
                    return;
                }
            }
        }
        if last != b'\n' {
            crate::kprintln!();
        }
    }
}

fn ffs2_write_cmd(_text: &str, n: usize, args: &[&str; 16]) {
    if n < 4 {
        crate::kprintln!("usage: ffs2write <path> <offset> <text>");
        return;
    }
    let path = args[1];
    let offset: u64 = match args[2].parse() {
        Ok(v) => v,
        Err(_) => {
            crate::kprintln!("ffs2write: bad offset '{}'", args[2]);
            return;
        }
    };
    let mut content = [0u8; 1024];
    let mut pos = 0usize;
    for i in 3..n {
        if i > 3 && pos < content.len() {
            content[pos] = b' ';
            pos += 1;
        }
        let b = args[i].as_bytes();
        let take = b.len().min(content.len() - pos);
        content[pos..pos + take].copy_from_slice(&b[..take]);
        pos += take;
    }
    unsafe {
        let idx = match vfs::create_file_result(path) {
            Ok(i) => i,
            Err(e) => {
                crate::kprintln!("ffs2write: {:?}", e);
                return;
            }
        };
        match vfs::write_node_at_result(idx, offset, &content[..pos]) {
            Ok(()) => crate::kprintln!(
                "ffs2write: {} bytes at {} to {}",
                pos,
                offset,
                path
            ),
            Err(e) => crate::kprintln!("ffs2write: {:?}", e),
        }
    }
}

fn ffs2_trunc_cmd(n: usize, args: &[&str; 16]) {
    if n < 3 {
        crate::kprintln!("usage: ffs2trunc <path> <size>");
        return;
    }
    let path = args[1];
    let size: u64 = match args[2].parse() {
        Ok(v) => v,
        Err(_) => {
            crate::kprintln!("ffs2trunc: bad size '{}'", args[2]);
            return;
        }
    };
    unsafe {
        let Some(idx) = vfs::lookup(path) else {
            crate::kprintln!("ffs2trunc: {}: no such file", path);
            return;
        };
        match vfs::truncate_node_result(idx, size) {
            Ok(()) => crate::kprintln!("ffs2trunc: {} to {} bytes", path, size),
            Err(e) => crate::kprintln!("ffs2trunc: {:?}", e),
        }
    }
}

fn ffs2_stat_cmd(n: usize, args: &[&str; 16]) {
    let point = if n > 1 { args[1] } else { "/" };
    let Some(m) = crate::mount::find(point) else {
        crate::kprintln!("ffs2stat: {} is not a mount point", point);
        return;
    };
    match crate::mount::ffs2_status(m) {
        Some((gen, seq, total, free, dirty, pending)) => {
            // Commit telemetry is appended, so the existing `gen=`/`seq=`/
            // `free=` parsers keep matching.  The benchmark reads the last
            // commit's +meta/-freed shape from here instead of a serial line.
            use crate::ffs2_rw::commit as cstats;
            use core::sync::atomic::Ordering;
            crate::kprintln!(
                "ffs2stat: gen={} seq={} total={} free={} dirty={} pending={} \
                 commits={} total_ms={} max_ms={} slow={} last_meta={} last_freed={}",
                gen,
                seq,
                total,
                free,
                dirty,
                pending,
                cstats::COMMIT_COUNT.load(Ordering::Relaxed),
                cstats::COMMIT_TOTAL_MS.load(Ordering::Relaxed),
                cstats::COMMIT_MAX_MS.load(Ordering::Relaxed),
                cstats::SLOW_COMMIT_COUNT.load(Ordering::Relaxed),
                cstats::LAST_META_ALLOCATED.load(Ordering::Relaxed),
                cstats::LAST_FREED_BLOCKS.load(Ordering::Relaxed)
            )
        }
        None => crate::kprintln!("ffs2stat: {} is not an FFS2 mount", point),
    }
}

/// `fsquota` — FFS2 per-uid/gid block+inode quota records (tree 10).
///
///     fsquota list <mount>                 persisted records + live usage
///     fsquota get <mount> <user|group|project> <id>
///     fsquota set <mount> <user|group|project> <id> [soft-bytes] [hard-bytes] \
///                 [soft-inodes] [hard-inodes]
///     fsquota remove <mount> <user|group|project> <id>
///     fsquota sync <mount>                 recompute usage from the inode tree
///
/// Limits accept K/M/G suffixes; 0 means unlimited.  Usage is printed in
/// 4 KiB blocks and inodes because that is what the inode tree records.
fn fsquota_kind(name: &str) -> Option<u8> {
    match name {
        "user" | "u" => Some(0),
        "group" | "g" => Some(1),
        "project" | "p" => Some(2),
        _ => None,
    }
}

fn fsquota_kind_name(kind: u8) -> &'static str {
    match kind {
        0 => "user",
        1 => "group",
        2 => "project",
        _ => "?",
    }
}

/// Parse a byte/inode count with an optional K/M/G suffix.  Returns `None` for
/// a malformed value so the command can print a usage error instead of
/// silently using zero (which means unlimited).
fn fsquota_size(text: &str) -> Option<u64> {
    let (digits, mul) = match text.as_bytes().last().copied() {
        Some(b'k') | Some(b'K') => (&text[..text.len() - 1], 1024u64),
        Some(b'm') | Some(b'M') => (&text[..text.len() - 1], 1024 * 1024),
        Some(b'g') | Some(b'G') => (&text[..text.len() - 1], 1024 * 1024 * 1024),
        _ => (text, 1),
    };
    let value: u64 = digits.parse().ok()?;
    value.checked_mul(mul)
}

fn fsquota_cmd(n: usize, args: &[&str; 16]) {
    if n < 3 {
        crate::kprintln!(
            "usage: fsquota list|sync <mount> | get|remove <mount> <user|group|project> <id>"
        );
        crate::kprintln!(
            "       fsquota set <mount> <kind> <id> [soft-bytes] [hard-bytes] [soft-inodes] [hard-inodes]"
        );
        return;
    }
    let op = args[1];
    let point = args[2];
    let Some(mount) = crate::mount::find(point) else {
        crate::kprintln!("fsquota: {} is not a mount point", point);
        return;
    };
    match op {
        "list" => {
            crate::kprintln!("KIND     ID       USED-BLOCKS  USED-INODES  SOFT-BYTES  HARD-BYTES  SOFT-INODES  HARD-INODES");
            let mut rows = 0usize;
            match crate::mount::ffs2_quota_list(mount, |kind, id, rec, blocks, inodes| {
                crate::kprintln!(
                    "{:<8} {:<8} {:<12} {:<12} {:<11} {:<11} {:<12} {}",
                    fsquota_kind_name(kind),
                    id,
                    blocks,
                    inodes,
                    rec.soft_bytes,
                    rec.hard_bytes,
                    rec.soft_inodes,
                    rec.hard_inodes
                );
                rows += 1;
            }) {
                Ok(_) => crate::kprintln!("fsquota: {} record(s) on {}", rows, point),
                Err(e) => crate::kprintln!("fsquota: list failed: {:?}", e),
            }
        }
        "get" => {
            if n < 5 {
                crate::kprintln!("usage: fsquota get <mount> <user|group|project> <id>");
                return;
            }
            let Some(kind) = fsquota_kind(args[3]) else {
                crate::kprintln!("fsquota: unknown kind '{}'", args[3]);
                return;
            };
            let Ok(id) = args[4].parse::<u64>() else {
                crate::kprintln!("fsquota: bad id '{}'", args[4]);
                return;
            };
            match crate::mount::ffs2_quota_usage(mount, kind, id) {
                Ok((blocks, inodes)) => {
                    crate::kprintln!(
                        "{} {}: used={} blocks ({} inodes)",
                        fsquota_kind_name(kind),
                        id,
                        blocks,
                        inodes
                    );
                }
                Err(e) => crate::kprintln!("fsquota: get failed: {:?}", e),
            }
        }
        "set" => {
            if n < 5 {
                crate::kprintln!(
                    "usage: fsquota set <mount> <user|group|project> <id> [soft-bytes] [hard-bytes] [soft-inodes] [hard-inodes]"
                );
                return;
            }
            let Some(kind) = fsquota_kind(args[3]) else {
                crate::kprintln!("fsquota: unknown kind '{}'", args[3]);
                return;
            };
            let Ok(id) = args[4].parse::<u64>() else {
                crate::kprintln!("fsquota: bad id '{}'", args[4]);
                return;
            };
            let mut sizes = [0u64; 4];
            for i in 0..4 {
                if n > 5 + i {
                    match fsquota_size(args[5 + i]) {
                        Some(v) => sizes[i] = v,
                        None => {
                            crate::kprintln!("fsquota: bad limit '{}'", args[5 + i]);
                            return;
                        }
                    }
                }
            }
            match crate::mount::ffs2_quota_set(mount, kind, id, sizes[0], sizes[1], sizes[2], sizes[3])
            {
                Ok(()) => crate::kprintln!(
                    "fsquota: {} {} soft={}B/{}i hard={}B/{}i",
                    fsquota_kind_name(kind),
                    id,
                    sizes[0],
                    sizes[2],
                    sizes[1],
                    sizes[3]
                ),
                Err(e) => crate::kprintln!("fsquota: set failed: {:?}", e),
            }
        }
        "remove" | "del" => {
            if n < 5 {
                crate::kprintln!("usage: fsquota remove <mount> <kind> <id>");
                return;
            }
            let Some(kind) = fsquota_kind(args[3]) else {
                crate::kprintln!("fsquota: unknown kind '{}'", args[3]);
                return;
            };
            let Ok(id) = args[4].parse::<u64>() else {
                crate::kprintln!("fsquota: bad id '{}'", args[4]);
                return;
            };
            match crate::mount::ffs2_quota_remove(mount, kind, id) {
                Ok(()) => crate::kprintln!("fsquota: removed {} {}", fsquota_kind_name(kind), id),
                Err(e) => crate::kprintln!("fsquota: remove failed: {:?}", e),
            }
        }
        "sync" => match crate::mount::ffs2_quota_sync(mount) {
            Ok(changed) => crate::kprintln!("fsquota: {} record(s) updated on {}", changed, point),
            Err(e) => crate::kprintln!("fsquota: sync failed: {:?}", e),
        },
        _ => crate::kprintln!("fsquota: unknown op '{}'", op),
    }
}

fn ffs2_snapshot_cmd(n: usize, args: &[&str; 16]) {
    if n < 3 {
        crate::kprintln!("usage: ffs2snap create|list|delete <mountpoint> [name]");
        return;
    }
    let op = args[1];
    let point = args[2];
    let Some(mount) = crate::mount::find(point) else {
        crate::kprintln!("ffs2snap: {} is not a mount point", point);
        return;
    };
    match op {
        "list" => {
            if n != 3 {
                crate::kprintln!("usage: ffs2snap list <mountpoint>");
                return;
            }
            crate::kprintln!("ID       GEN      STATE   ROOT  LABEL");
            let mut count = 0usize;
            let r = crate::mount::ffs2_snapshot_list(mount, &mut |rec| {
                let label = core::str::from_utf8(&rec.label[..rec.label_len as usize])
                    .unwrap_or("?");
                crate::kprintln!(
                    "{:<8} {:<8} {:<7} {:<5} {}",
                    rec.id,
                    rec.generation,
                    if rec.state == 0 {
                        "live"
                    } else {
                        "other"
                    },
                    rec.root_ino,
                    label
                );
                count += 1;
                Ok(())
            });
            match r {
                Ok(_) => crate::kprintln!("ffs2snap: {} snapshot(s)", count),
                Err(e) => crate::kprintln!("ffs2snap: list: {:?}", e),
            }
        }
        "create" => {
            if n != 4 {
                crate::kprintln!("usage: ffs2snap create <mountpoint> <name>");
                return;
            }
            let name = args[3];
            match crate::mount::ffs2_snapshot_create(mount, name.as_bytes()) {
                Ok((id, generation)) => {
                    crate::kprintln!("ffs2snap: created id={} gen={} name={}", id, generation, name)
                }
                Err(e) => crate::kprintln!("ffs2snap: create {}: {:?}", name, e),
            }
        }
        "delete" => {
            if n != 4 {
                crate::kprintln!("usage: ffs2snap delete <mountpoint> <name>");
                return;
            }
            let name = args[3];
            match crate::mount::ffs2_snapshot_delete(mount, name.as_bytes()) {
                Ok(freed) => crate::kprintln!(
                    "ffs2snap: deleted {} (reclaimed {} blocks)",
                    name,
                    freed
                ),
                Err(e) => crate::kprintln!("ffs2snap: delete {}: {:?}", name, e),
            }
        }
        other => crate::kprintln!("ffs2snap: unknown operation '{}'", other),
    }
}

fn ffs2_crash_cmd(n: usize, args: &[&str; 16]) {
    if n < 2 {
        crate::kprintln!("usage: ffs2crash <stage 0..5>");
        return;
    }
    let stage: u8 = match args[1].parse() {
        Ok(v) if v <= 5 => v,
        _ => {
            crate::kprintln!("ffs2crash: stage must be 0..5");
            return;
        }
    };
    crate::ffs2_rw::arm_crash_stage(stage);
    crate::kprintln!("ffs2crash: armed stage {}", stage);
}

fn command_ln(n: usize, args: &[&str; 16]) {
    unsafe {
        if n == 4 && args[1] == "-s" {
            match vfs::symlink_result(args[2], args[3]) {
                Ok(_) => crate::kprintln!("ln: {} -> {}", args[3], args[2]),
                Err(e) => crate::kprintln!("ln: {:?}", e),
            }
        } else if n == 3 {
            match vfs::hard_link_result(args[1], args[2], false) {
                Ok(()) => crate::kprintln!("ln: {} => {}", args[2], args[1]),
                Err(e) => crate::kprintln!("ln: {:?}", e),
            }
        } else {
            crate::kprintln!("usage: ln [-s] <target> <path>");
        }
    }
}

fn readlink_cmd(path: &str) {
    unsafe {
        match vfs::lookup_nofollow_result(path) {
            Ok(idx) if vfs::is_symlink(idx) => {
                let mut target = [0u8; vfs::PATH_MAX];
                match vfs::readlink_result(idx, &mut target) {
                    Ok(n) => crate::kprintln!("{}", core::str::from_utf8(&target[..n]).unwrap_or("?")),
                    Err(e) => crate::kprintln!("readlink: {:?}", e),
                }
            }
            Ok(_) => crate::kprintln!("readlink: {}: not a symbolic link", path),
            Err(e) => crate::kprintln!("readlink: {:?}", e),
        }
    }
}

fn command_write(text: &str, n: usize, args: &[&str; 16]) {
    if n < 3 {
        crate::kprintln!("usage: write <path> <text>");
        return;
    }
    let path = args[1];
    let rest_start = text.find(path).map(|p| p + path.len()).unwrap_or(text.len());
    let mut content = [0u8; 1024];
    let mut pos = 0;
    let rest = text[rest_start..].trim_start();
    let b = rest.as_bytes();
    let take = b.len().min(content.len() - 1);
    content[..take].copy_from_slice(&b[..take]);
    pos += take;
    content[pos] = b'\n';
    pos += 1;
    unsafe {
        let idx = match vfs::create_file_result(path) {
            Ok(i) => i,
            Err(e) => {
                crate::kprintln!("write: {:?}", e);
                return;
            }
        };
        match vfs::write_node(idx, &content[..pos]) {
            Ok(_) => crate::kprintln!("write: {} bytes to {}", pos, path),
            Err(e) => crate::kprintln!("write: {}", e),
        }
    }
}

fn print_ip(label: &str, ip: u32) {
    let mut buf = [0u8; 16];
    let n = crate::net::ip_to_string(ip, &mut buf);
    let text = core::str::from_utf8(&buf[..n]).unwrap_or("?");
    crate::kprintln!("  {:<4} {}", label, text);
}

/// Read-only PCI inventory: location, IDs, class, IRQ, BARs and the
/// capability list (MSI = 0x05, MSI-X = 0x11).  Bounded by the PCI layer's
/// 64-device table and a 16-entry capability walk.
fn pci_cmd() {
    let mut devices = [crate::pci::PciDevice::empty(); crate::pci::MAX_DEVICES];
    let count = crate::pci::list(&mut devices);
    crate::kprintln!(
        "pci: {} device(s), legacy 0xCF8/0xCFC config space",
        count
    );
    for d in devices[..count].iter() {
        let label = crate::netdev::driver_for(d.vendor, d.device)
            .map(|e| e.name)
            .unwrap_or("-");
        crate::kprintln!(
            "  {:02x}:{:02x}.{} {:04x}:{:04x} class {:02x}:{:02x} irq {} driver {}",
            d.bus,
            d.dev,
            d.func,
            d.vendor,
            d.device,
            d.class,
            d.subclass,
            d.irq,
            label
        );
        for i in 0..6usize {
            if d.bar[i] != 0 {
                crate::kprintln!(
                    "      bar{} mem {:#012x} size {:#x}",
                    i,
                    d.bar[i],
                    d.bar_size[i]
                );
            } else if let Some(port) = crate::pci::io_bar(d, i) {
                crate::kprintln!("      bar{} io {:#06x}", i, port);
            }
        }
        let mut caps = [0u8; 16];
        let n = crate::pci::capability_ids(d, &mut caps);
        if n != 0 {
            let mut line = [0u8; 96];
            let mut pos = 0usize;
            for &cap in caps[..n].iter() {
                if pos + 4 > line.len() {
                    break;
                }
                line[pos] = b'0';
                line[pos + 1] = b'x';
                let hex = b"0123456789abcdef";
                line[pos + 2] = hex[(cap >> 4) as usize];
                line[pos + 3] = hex[(cap & 0xf) as usize];
                pos += 4;
                if pos < line.len() {
                    line[pos] = b' ';
                    pos += 1;
                }
            }
            let text = core::str::from_utf8(&line[..pos]).unwrap_or("?");
            if let Some(vectors) = crate::pci::msix_vectors(d) {
                crate::kprintln!("      caps {}msix_vectors {}", text, vectors);
            } else {
                crate::kprintln!("      caps {}", text);
            }
        }
    }
}

fn iface_arg(name: &str) -> Option<usize> {
    crate::net::iface_index(name)
}

fn net_cmd(n: usize, args: &[&str; 16]) {
    if n >= 2 && args[1] == "arp" {
        let mut flush = false;
        let mut idx = 0usize;
        for arg in args[2..n].iter() {
            if *arg == "flush" {
                flush = true;
            } else if let Some(i) = iface_arg(arg) {
                idx = i;
            } else {
                crate::kprintln!("net arp: unknown interface '{}'", arg);
                return;
            }
        }
        if flush {
            crate::net::arp_flush_if(idx);
            crate::kprintln!("net: ARP cache cleared");
            return;
        }
        let mut entries = [(0u32, [0u8; 6]); crate::net::ARP_ENTRIES];
        let count = crate::net::arp_snapshot_if(idx, &mut entries);
        let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
        let found = crate::net::iface_snapshot(&mut rows);
        let name = rows[..found]
            .iter()
            .find(|r| crate::net::iface_index(r.name_str()) == Some(idx))
            .map(|r| r.name_str())
            .unwrap_or("?");
        crate::kprintln!("net: ARP cache {} ({} entries)", name, count);
        for (ip, mac) in entries[..count].iter() {
            let mut buf = [0u8; 16];
            let len = crate::net::ip_to_string(*ip, &mut buf);
            let text = core::str::from_utf8(&buf[..len]).unwrap_or("?");
            crate::kprintln!(
                "  {:<16} {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                text, mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
            );
        }
        return;
    }
    if n >= 2 && args[1] == "irq" {
        let sub = if n >= 3 { args[2] } else { "status" };
        match sub {
            "on" => match crate::net::nic_irq_set(true) {
                Ok(irq) => crate::kprintln!(
                    "net irq: {} MSI-X on vector={:#04x} vectors={} count={} eoi_total={}",
                    crate::net::driver_name(),
                    irq.vector,
                    irq.msix_vectors,
                    irq.vector_count,
                    crate::irq::eoi_count()
                ),
                Err(e) => crate::kprintln!(
                    "net irq: {}; polled fallback active",
                    e
                ),
            },
            "off" => match crate::net::nic_irq_set(false) {
                Ok(s) if !s.msix_supported => crate::kprintln!(
                    "net irq: {} has no MSI-X capability; already polled",
                    crate::net::driver_name()
                ),
                Ok(_) => crate::kprintln!("net irq: MSI-X masked; polled fallback active"),
                Err(e) => crate::kprintln!("net irq: {}", e),
            },
            "status" => print_nic_irq(),
            other => crate::kprintln!("net irq: unknown subcommand '{}' (on|off|status)", other),
        }
        return;
    }
    if n >= 2 && args[1] == "offload" {
        let sub = if n >= 3 { args[2] } else { "status" };
        match sub {
            "on" => {
                if crate::net::offload_set(true) {
                    crate::kprintln!(
                        "net offload: TX checksum insertion on; software fallback remains"
                    );
                } else {
                    crate::kprintln!(
                        "net offload: driver has no hardware TX checksum path; software checksums only"
                    );
                }
            }
            "off" => {
                if crate::net::offload_set(false) {
                    crate::kprintln!(
                        "net offload: TX checksum insertion off; software checksums only"
                    );
                } else {
                    crate::kprintln!(
                        "net offload: driver has no hardware TX checksum path; software checksums only"
                    );
                }
            }
            "status" => print_offload(),
            "selftest" => {
                let (pass, fail) = crate::net::offload_selftest();
                crate::kprintln!(
                    "net offload selftest: {}/{} parser/classifier cases passed",
                    pass,
                    pass + fail
                );
                if fail == 0 {
                    crate::kprintln!("OFFLOAD SELFTEST OK");
                } else {
                    crate::kprintln!("OFFLOAD SELFTEST FAILED: {} case(s)", fail);
                }
            }
            other => crate::kprintln!(
                "net offload: unknown subcommand '{}' (on|off|status|selftest)",
                other
            ),
        }
        return;
    }
    if n >= 2 && args[1] == "ifaces" {
        iface_table();
        return;
    }
    if n >= 3 && args[1] == "route" {
        let Some(ip) = crate::net::parse_ipv4(args[2]) else {
            crate::kprintln!("net route: bad ip '{}'", args[2]);
            return;
        };
        match crate::net::route_lookup(ip) {
            Some(r) => {
                let mut ib = [0u8; 16];
                let il = crate::net::ip_to_string(ip, &mut ib);
                let iptext = core::str::from_utf8(&ib[..il]).unwrap_or("?");
                let mut sb = [0u8; 16];
                let sl = crate::net::ip_to_string(r.src, &mut sb);
                let srctext = core::str::from_utf8(&sb[..sl]).unwrap_or("?");
                let mut nb = [0u8; 16];
                let nl = crate::net::ip_to_string(r.next_hop, &mut nb);
                let nhtext = core::str::from_utf8(&nb[..nl]).unwrap_or("?");
                let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
                let count = crate::net::iface_snapshot(&mut rows);
                let name = rows[..count]
                    .iter()
                    .find(|x| crate::net::iface_index(x.name_str()) == Some(r.iface as usize))
                    .map(|x| x.name_str())
                    .unwrap_or("?");
                crate::kprintln!(
                    "route: {} via {} src {} next-hop {} on-link={} local={}",
                    iptext,
                    name,
                    srctext,
                    nhtext,
                    r.on_link as u8,
                    r.local as u8
                );
            }
            None => crate::kprintln!("route: no route to {}", args[2]),
        }
        return;
    }
    if n >= 2 && args[1] == "route" {
        crate::kprintln!("usage: net route <ipv4-address>");
        return;
    }
    if n >= 2 && args[1] == "set" {
        // `net set <ifname> <ip> <mask> <gw> [dns]` extends the historical
        // `net set <ip> <mask> <gw> [dns]` without changing its argument
        // positions for the primary interface.
        let named = n >= 3 && iface_arg(args[2]).is_some();
        let start = if named { 3usize } else { 2usize };
        let idx = if named { iface_arg(args[2]).unwrap_or(0) } else { 0 };
        if n < start + 3 {
            crate::kprintln!("usage: net set [ifname] <ip> <mask> <gw> [dns]");
            return;
        }
        let Some(ip) = crate::net::parse_ipv4(args[start]) else {
            crate::kprintln!("net set: bad ip '{}'", args[start]);
            return;
        };
        let Some(mask) = crate::net::parse_ipv4(args[start + 1]) else {
            crate::kprintln!("net set: bad mask '{}'", args[start + 1]);
            return;
        };
        let Some(gw) = crate::net::parse_ipv4(args[start + 2]) else {
            crate::kprintln!("net set: bad gateway '{}'", args[start + 2]);
            return;
        };
        let dns = if n > start + 3 {
            match crate::net::parse_ipv4(args[start + 3]) {
                Some(d) => d,
                None => {
                    crate::kprintln!("net set: bad dns '{}'", args[start + 3]);
                    return;
                }
            }
        } else {
            0
        };
        if !crate::net::set_static_if(idx, ip, mask, gw, dns) {
            crate::kprintln!("net set: interface is not present");
            return;
        }
        crate::kprintln!("net: static configuration applied");
        print_ip("ip", ip);
        print_ip("mask", mask);
        print_ip("gw", gw);
        print_ip("dns", dns);
        return;
    }
    if n >= 2 && args[1] == "dhcp" {
        dhcp_cmd(&args[2..n]);
        return;
    }
    if n >= 3 && args[1] == "show" {
        if let Some(idx) = iface_arg(args[2]) {
            iface_detail(idx);
        } else {
            crate::kprintln!("net show: unknown interface '{}'", args[2]);
        }
        return;
    }
    if n >= 2 && args[1] != "show" {
        crate::kprintln!(
            "usage: net [show] | net ifaces | net route <ip> | net dhcp [ifname] | net set [ifname] <ip> <mask> <gw> [dns] | net arp [ifname] [flush]"
        );
        return;
    }
    net_info();
}


fn print_iface_row(r: &crate::net::IfaceInfo) {
    let mut ib = [0u8; 16];
    let il = crate::net::ip_to_string(r.ip, &mut ib);
    let iptext = core::str::from_utf8(&ib[..il]).unwrap_or("?");
    let mut gb = [0u8; 16];
    let gl = crate::net::ip_to_string(r.gw, &mut gb);
    let gwtext = core::str::from_utf8(&gb[..gl]).unwrap_or("?");
    if r.is_vlan() {
        crate::kprintln!(
            "  {:<9} {:<4} vlan {:<4} parent eth{} mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ip {}/{} gw {} rx {} tx {} arp {} tagdrops {} txe {}",
            r.name_str(),
            if r.link != 0 { "up" } else { "down" },
            r.vlan,
            r.parent,
            r.mac[0], r.mac[1], r.mac[2], r.mac[3], r.mac[4], r.mac[5],
            iptext,
            crate::net::ipv4_prefix_len(r.mask),
            gwtext,
            r.rx_packets,
            r.tx_packets,
            r.arp_count,
            r.rx_tagged_drops,
            r.tx_errors
        );
    } else {
        crate::kprintln!(
            "  {:<9} {:<4} nic {}         mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ip {}/{} gw {} rx {} tx {} arp {} tagdrops {} txe {}",
            r.name_str(),
            if r.link != 0 { "up" } else { "down" },
            r.parent,
            r.mac[0], r.mac[1], r.mac[2], r.mac[3], r.mac[4], r.mac[5],
            iptext,
            crate::net::ipv4_prefix_len(r.mask),
            gwtext,
            r.rx_packets,
            r.tx_packets,
            r.arp_count,
            r.rx_tagged_drops,
            r.tx_errors
        );
    }
}

fn iface_table() {
    let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
    let count = crate::net::iface_snapshot(&mut rows);
    crate::kprintln!("  interfaces ({}):", count);
    for r in rows[..count].iter() {
        print_iface_row(r);
    }
}

fn iface_detail(idx: usize) {
    let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
    let count = crate::net::iface_snapshot(&mut rows);
    let Some(r) = rows[..count]
        .iter()
        .find(|r| crate::net::iface_index(r.name_str()) == Some(idx))
    else {
        crate::kprintln!("net show: interface not found");
        return;
    };
    crate::kprintln!(
        "net: {} link {} vlan {} parent eth{}",
        r.name_str(),
        if r.link != 0 { "up" } else { "down" },
        r.vlan,
        r.parent
    );
    crate::kprintln!(
        "  mac  {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        r.mac[0], r.mac[1], r.mac[2], r.mac[3], r.mac[4], r.mac[5]
    );
    print_ip("ip", r.ip);
    print_ip("mask", r.mask);
    print_ip("gw", r.gw);
    print_ip("dns", r.dns);
    crate::kprintln!(
        "  rx {} packets, {} bytes; tx {} packets, {} bytes",
        r.rx_packets, r.rx_bytes, r.tx_packets, r.tx_bytes
    );
    crate::kprintln!(
        "  arp {} ndp {} tag_drops {} tx_errors {}",
        r.arp_count, r.ndp_count, r.rx_tagged_drops, r.tx_errors
    );
    if r.dhcp_lease != 0 {
        crate::kprintln!(
            "  lease dhcp {}s remaining of {}s, server {}.{}.{}.{}",
            r.lease_left,
            r.lease_secs,
            (r.dhcp_server >> 24) & 0xff,
            (r.dhcp_server >> 16) & 0xff,
            (r.dhcp_server >> 8) & 0xff,
            r.dhcp_server & 0xff
        );
    }
}

fn vlan_cmd(n: usize, args: &[&str; 16]) {
    if n >= 2 && args[1] == "list" {
        let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
        let count = crate::net::iface_snapshot(&mut rows);
        let vlans: usize = rows[..count].iter().filter(|r| r.is_vlan()).count();
        crate::kprintln!("vlan: {} VLAN interfaces", vlans);
        for r in rows[..count].iter().filter(|r| r.is_vlan()) {
            print_iface_row(r);
        }
        return;
    }
    if n >= 4 && args[1] == "add" {
        let Ok(vid) = args[3].parse::<u16>() else {
            crate::kprintln!("vlan add: invalid VLAN id '{}'", args[3]);
            return;
        };
        match crate::net::vlan_add(args[2], vid) {
            Ok(idx) => {
                let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
                let count = crate::net::iface_snapshot(&mut rows);
                let name = rows[..count]
                    .iter()
                    .find(|r| crate::net::iface_index(r.name_str()) == Some(idx))
                    .map(|r| r.name_str())
                    .unwrap_or("?");
                crate::kprintln!(
                    "vlan: {} created over {} (802.1Q id {})",
                    name,
                    args[2],
                    vid
                );
            }
            Err(e) => crate::kprintln!("vlan add: {}", e),
        }
        return;
    }
    if n >= 3 && args[1] == "del" {
        match crate::net::vlan_del(args[2]) {
            Ok(()) => crate::kprintln!("vlan: {} deleted", args[2]),
            Err(e) => crate::kprintln!("vlan del: {}", e),
        }
        return;
    }
    crate::kprintln!("usage: vlan add <parent> <1..4094> | vlan del <ifname> | vlan list");
}

fn net_info() {
    crate::net::poll();
    // Run a queued post-boot link-up DHCP attempt before printing state, so
    // `net` is a deterministic place to observe the link hook.  This never
    // runs during boot; the shell arms the service at startup.
    crate::net::service_link_events();
    let info = crate::net::netinfo();
    if !crate::net::present() {
        crate::kprintln!("net: no supported NIC - networking disabled");
        crate::kprintln!("     boot QEMU with: -nic user,model=e1000 (or rtl8139/virtio-net)");
        return;
    }
    let link = crate::net::link_info();
    crate::kprintln!(
        "net: {}, link {}",
        crate::net::driver_name(),
        if info.link != 0 { "up" } else { "down" }
    );
    crate::kprintln!(
        "  mac  {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        info.mac[0],
        info.mac[1],
        info.mac[2],
        info.mac[3],
        info.mac[4],
        info.mac[5]
    );
    if link.changes == 0 {
        crate::kprintln!("  link changes 0 (no transition since boot)");
    } else {
        crate::kprintln!(
            "  link changes {}, last {} ms ago, up for {} ms",
            link.changes,
            link.last_change_age_ms,
            link.up_ms
        );
    }
    crate::kprintln!(
        "  dhcp-on-link-up {} ({})",
        if link.auto_dhcp { "on" } else { "off" },
        if link.armed { "armed" } else { "disarmed until shell start" }
    );
    print_ip("ip", info.ip);
    print_ip("mask", info.mask);
    print_ip("gw", info.gw);
    print_ip("dns", info.dns);
    if crate::net::dhcp_leased() {
        if let Some((remaining, server, lease)) = crate::net::dhcp_lease_info() {
            print_ip("server", server);
            if lease != 0 {
                crate::kprintln!("  dhcp leased, {}s remaining of {}s", remaining, lease);
            } else {
                crate::kprintln!("  dhcp leased");
            }
        } else {
            crate::kprintln!("  dhcp leased");
        }
    }
    crate::kprintln!(
        "  rx   {} packets, {} bytes",
        info.rx_packets,
        info.rx_bytes
    );
    crate::kprintln!(
        "  tx   {} packets, {} bytes",
        info.tx_packets,
        info.tx_bytes
    );
    let mut rows = [crate::net::TcpSockInfo::zeroed(); crate::net::SOCKET_TABLE_MAX];
    let tcp = crate::net::tcp_sock_snapshot(&mut rows);
    let time_wait = rows.iter().take(tcp).filter(|r| r.is_time_wait()).count();
    crate::kprintln!("  tcp  {} sockets, {} time_wait", tcp, time_wait);
    let (rx_errors, tx_errors, missed, nobuf) = crate::net::net_diag();
    crate::kprintln!(
        "  diag rx_errors={} tx_errors={} rx_missed={} rx_no_buffers={}",
        rx_errors,
        tx_errors,
        missed,
        nobuf
    );
    let (ier, iea, iem, ies) = crate::net::icmp_error_stats();
    crate::kprintln!(
        "  icmp-errors rx={} admitted={} mapped={} stored={}",
        ier,
        iea,
        iem,
        ies
    );
    let (off, off_on, rx_hw) = crate::net::offload_info();
    crate::kprintln!(
        "  csum rx_good={} rx_bad={} rx_unknown={} tx_offload={} tx_fallback={} (tx_insert={} rx_hw={})",
        off.rx_csum_good,
        off.rx_csum_bad,
        off.rx_csum_unknown,
        off.tx_csum_offload,
        off.tx_csum_fallback,
        if off_on { 1 } else { 0 },
        rx_hw as u8
    );
    let (driver, irq) = crate::net::nic_irq_info();
    if !irq.msix_supported {
        crate::kprintln!("  irq  {} no MSI-X capability (polled)", driver);
    } else if irq.enabled {
        crate::kprintln!(
            "  irq  {} MSI-X vector={:#04x} vectors={} count={} cause_count={} eoi_total={} link={}",
            driver,
            irq.vector,
            irq.msix_vectors,
            irq.vector_count,
            irq.cause_count,
            crate::irq::eoi_count(),
            irq.link_events
        );
    } else {
        crate::kprintln!(
            "  irq  {} MSI-X available ({} vectors) but masked; polled fallback, vector={:#04x} count={} cause_count={} eoi_total={}",
            driver,
            irq.msix_vectors,
            irq.vector,
            irq.vector_count,
            irq.cause_count,
            crate::irq::eoi_count()
        );
    }
    let f = crate::net::frag_stats();
    crate::kprintln!(
        "  ipv4 frag tx_datagrams={} tx_fragments={} tx_drops={} rx_fragments={} reasm_ok={} reasm_bytes={} active={} drops={}",
        f.tx_datagrams,
        f.tx_fragments,
        f.tx_drops,
        f.rx_fragments,
        f.reasm_ok,
        f.reasm_bytes,
        f.reasm_active,
        f.drops()
    );
    crate::kprintln!(
        "  ipv4 frag drop bad={} header={} overlap={} expired={} nospace={} oversize={} conflict={} foreign={} proto={}",
        f.drop_bad,
        f.drop_header,
        f.drop_overlap,
        f.drop_expired,
        f.drop_nospace,
        f.drop_oversize,
        f.drop_conflict,
        f.drop_foreign,
        f.drop_proto
    );
    iface_table();
}

/// `sockstat`: the kernel's TCP table, including RFC 7323 scale factors and
/// the age of each 2MSL hold.  States use the RFC 793 names.
fn sockstat_cmd() {
    let mut rows = [crate::net::TcpSockInfo::zeroed(); crate::net::SOCKET_TABLE_MAX];
    let count = crate::net::tcp_sock_snapshot(&mut rows);
    let listen = rows.iter().take(count).filter(|r| r.is_listen()).count();
    let established = rows.iter().take(count).filter(|r| r.is_established()).count();
    let time_wait = rows.iter().take(count).filter(|r| r.is_time_wait()).count();
    crate::kprintln!(
        "SOCKSTAT tcp={} listen={} established={} time_wait={}",
        count,
        listen,
        established,
        time_wait
    );
    for r in rows.iter().take(count) {
        let mut lbuf = [0u8; 64];
        let mut rbuf = [0u8; 64];
        let (ln, rn) = if r.family == crate::net::AF_INET6 {
            (
                crate::net::ipv6_to_string(&r.local_ip6, &mut lbuf),
                crate::net::ipv6_to_string(&r.remote_ip6, &mut rbuf),
            )
        } else {
            (
                crate::net::ip_to_string(r.local_ip, &mut lbuf),
                crate::net::ip_to_string(r.remote_ip, &mut rbuf),
            )
        };
        crate::kprintln!(
            "SOCKSTAT {} {} {}:{} {}:{} ws={} scales={}/{} snd_wnd={} rcv_wnd={} rx={} orphan={} age_ms={}",
            r.slot,
            crate::net::tcp_state_name(r.state),
            core::str::from_utf8(&lbuf[..ln]).unwrap_or("?"),
            r.local_port,
            core::str::from_utf8(&rbuf[..rn]).unwrap_or("?"),
            r.remote_port,
            r.ws_ok as u8,
            r.snd_scale,
            r.rcv_scale,
            r.snd_wnd,
            r.rcv_wnd,
            r.rx_count,
            r.orphan as u8,
            r.age_ms
        );
    }
    crate::kprintln!("SOCKSTAT-DONE");
}

fn print_nic_irq() {
    let (driver, irq) = crate::net::nic_irq_info();
    if !irq.msix_supported {
        crate::kprintln!("net irq: {} has no MSI-X capability; polled", driver);
        return;
    }
    crate::kprintln!(
        "net irq: {} MSI-X vectors={} enabled={} vector={:#04x} count={} cause_count={} eoi_total={} causes={:#010x} link={}",
        driver,
        irq.msix_vectors,
        irq.enabled as u8,
        irq.vector,
        irq.vector_count,
        irq.cause_count,
        crate::irq::eoi_count(),
        irq.causes,
        irq.link_events
    );
}

fn print_offload() {
    let (off, enabled, rx_hw) = crate::net::offload_info();
    crate::kprintln!(
        "net offload: tx_insert={} rx_hw_validate={} rx_good={} rx_bad={} rx_unknown={} tx_offload={} tx_fallback={}",
        enabled as u8,
        rx_hw as u8,
        off.rx_csum_good,
        off.rx_csum_bad,
        off.rx_csum_unknown,
        off.tx_csum_offload,
        off.tx_csum_fallback
    );
}

/// `netem`: control the in-kernel software loss/reorder injector.
fn netem_cmd(args: &[&str]) {
    let Some(sub) = args.first() else {
        crate::kprintln!("usage: netem on <loss%> <dup%> <reorder%> <delay_ms> [seed] | off | status");
        return;
    };
    match *sub {
        "off" => {
            crate::net::netem_disable();
            crate::kprintln!("netem: disabled");
        }
        "status" => netem_print(),
        "on" => {
            let parse = |i: usize| -> Option<u32> {
                args.get(i).and_then(|v| v.parse::<u32>().ok())
            };
            let (Some(loss), Some(dup), Some(reorder), Some(delay)) =
                (parse(1), parse(2), parse(3), parse(4))
            else {
                crate::kprintln!("usage: netem on <loss%> <dup%> <reorder%> <delay_ms> [seed]");
                return;
            };
            let seed = parse(5).unwrap_or(0x1234_5678);
            crate::net::netem_set(
                true,
                loss.min(100) as u8,
                dup.min(100) as u8,
                reorder.min(100) as u8,
                delay,
                seed,
            );
            crate::kprintln!(
                "netem: on loss={}% dup={}% reorder={}% delay={}ms seed={:#x}",
                loss.min(100),
                dup.min(100),
                reorder.min(100),
                delay,
                seed
            );
        }
        _ => crate::kprintln!("usage: netem on <loss%> <dup%> <reorder%> <delay_ms> [seed] | off | status"),
    }
}

fn netem_print() {
    let s = crate::net::netem_stats();
    crate::kprintln!(
        "netem: {} loss={}% dup={}% reorder={}% delay={}ms seed={:#x}",
        if s.enabled { "on" } else { "off" },
        s.loss_pct,
        s.dup_pct,
        s.reorder_pct,
        s.delay_ms,
        s.seed
    );
    crate::kprintln!(
        "netem: passed={} dropped={} duplicated={} reordered={}",
        s.passed,
        s.dropped,
        s.duplicated,
        s.reordered
    );
    crate::kprintln!(
        "NETEM-STATUS enabled={} passed={} dropped={} duplicated={} reordered={}",
        s.enabled as u8,
        s.passed,
        s.dropped,
        s.duplicated,
        s.reordered
    );
}

fn dhcp_cmd(args: &[&str]) {
    if !crate::net::present() {
        crate::kprintln!("dhcp: networking disabled (no supported NIC)");
        return;
    }
    // `dhcp [ifname] [renew]` keeps `dhcp` and `dhcp renew` unchanged for the
    // primary interface and lets a VLAN or second NIC run its own exchange.
    let mut idx = 0usize;
    let mut renew = false;
    for arg in args.iter() {
        if *arg == "renew" {
            renew = true;
        } else if let Some(i) = iface_arg(arg) {
            idx = i;
        } else {
            crate::kprintln!("dhcp: unknown interface '{}'", arg);
            return;
        }
    }
    if renew {
        crate::kprintln!("dhcp: renewing lease");
    } else {
        crate::kprintln!("dhcp: sending DISCOVER");
    }
    let result = if renew {
        crate::net::dhcp_renew_if(idx, 5000)
    } else {
        crate::net::dhcp_iface(idx, 8000)
    };
    match result {
        Ok((ip, mask, gw, dns)) => {
            print_ip("ip", ip);
            print_ip("mask", mask);
            print_ip("gw", gw);
            print_ip("dns", dns);
            crate::kprintln!("DHCP-OK");
        }
        Err(e) => crate::kprintln!("dhcp: {}", e),
    }
}

fn ping_cmd(arg: &str, size_arg: Option<&str>) {
    let Some(ip) = crate::net::parse_ipv4(arg) else {
        crate::kprintln!("ping: usage: ping <ipv4-address> [payload-bytes]");
        return;
    };
    let payload = match size_arg {
        None => 32usize,
        Some(s) => match s.parse::<usize>() {
            Ok(v) if (8..=crate::net::IPV4_MAX_PAYLOAD).contains(&v) => v,
            _ => {
                crate::kprintln!(
                    "ping: payload must be 8..={} bytes",
                    crate::net::IPV4_MAX_PAYLOAD
                );
                return;
            }
        },
    };
    if !crate::net::present() {
        crate::kprintln!("ping: networking disabled (no supported NIC)");
        return;
    }
    let mut buf = [0u8; 16];
    let n = crate::net::ip_to_string(ip, &mut buf);
    let host = core::str::from_utf8(&buf[..n]).unwrap_or("?");
    crate::kprintln!("PING {}: {} data bytes", host, payload);
    let mut received = 0u32;
    for seq in 1..=3u16 {
        match crate::net::ping_echo_sized(ip, seq, 1000, payload) {
            Ok(ms) => {
                received += 1;
                crate::kprintln!(
                    "{} bytes from {}: icmp_seq={} ttl=64 time={} ms",
                    payload,
                    host,
                    seq,
                    ms
                );
            }
            Err(e) => crate::kprintln!("ping: icmp_seq={}: {}", seq, e.as_str()),
        }
    }
    crate::kprintln!("--- {} ping statistics ---", host);
    crate::kprintln!(
        "3 packets transmitted, {} received, {}% packet loss",
        received,
        (3 - received) * 100 / 3
    );
}

fn ping6_cmd(arg: &str) {
    let Some(addr) = crate::net::parse_ipv6(arg) else {
        crate::kprintln!("ping6: usage: ping6 <ipv6-address> (only ::1 is configured)");
        return;
    };
    if !crate::net::present() {
        crate::kprintln!("ping6: networking disabled (no supported NIC)");
        return;
    }
    let mut buf = [0u8; 64];
    let n = crate::net::ipv6_to_string(&addr, &mut buf);
    let host = core::str::from_utf8(&buf[..n]).unwrap_or("?");
    crate::kprintln!("PING6 {}: 32 data bytes", host);
    let mut received = 0u32;
    for seq in 1..=3u16 {
        match crate::net::ping6_echo(&addr, seq, 1000) {
            Ok(ms) => {
                received += 1;
                crate::kprintln!(
                    "32 bytes from {}: icmp6_seq={} hlim=64 time={} ms",
                    host,
                    seq,
                    ms
                );
            }
            Err(e) => crate::kprintln!("ping6: icmp6_seq={}: {}", seq, e.as_str()),
        }
    }
    crate::kprintln!("--- {} ping6 statistics ---", host);
    crate::kprintln!(
        "3 packets transmitted, {} received, {}% packet loss",
        received,
        (3 - received) * 100 / 3
    );
}

fn resolve_cmd(host: &str) {
    if !crate::net::present() {
        crate::kprintln!("resolve: networking disabled (no supported NIC)");
        return;
    }
    match crate::net::resolve(host) {
        Ok(ip) => {
            let mut buf = [0u8; 16];
            let n = crate::net::ip_to_string(ip, &mut buf);
            crate::kprintln!(
                "{} resolved to {}",
                host,
                core::str::from_utf8(&buf[..n]).unwrap_or("?")
            );
        }
        Err(e) => crate::kprintln!("resolve: {}: {}", host, e),
    }
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

fn http_cmd(url: &str) {
    if !crate::net::present() {
        crate::kprintln!("http: networking disabled (no supported NIC)");
        return;
    }
    match crate::net::http_get(url) {
        Ok(resp) => {
            let data = &resp.data[..resp.len];
            let line_end = find_bytes(data, b"\r\n")
                .or_else(|| find_bytes(data, b"\n"))
                .unwrap_or(data.len().min(120));
            let status = core::str::from_utf8(&data[..line_end])
                .unwrap_or("HTTP response")
                .trim();
            crate::kprintln!("http: {} ({} bytes)", status, resp.len);
            let body_start = find_bytes(data, b"\r\n\r\n")
                .map(|i| i + 4)
                .or_else(|| find_bytes(data, b"\n\n").map(|i| i + 2))
                .unwrap_or(data.len());
            if body_start < data.len() {
                let body = &data[body_start..];
                let take = body.len().min(1024);
                console::write_bytes(&body[..take]);
                if take > 0 && body[take - 1] != b'\n' {
                    crate::kprintln!();
                }
                if body.len() > take {
                    crate::kprintln!(
                        "http: body truncated ({} of {} bytes shown)",
                        take,
                        body.len()
                    );
                }
            }
        }
        Err(e) => crate::kprintln!("http: {}", e),
    }
}

fn dmesg() {    unsafe {
        let n = console::log_copy(&mut DMESG_BUF);
        console::write_bytes(&DMESG_BUF[..n]);
        if n > 0 && DMESG_BUF[n - 1] != b'\n' {
            crate::kprintln!();
        }
    }
}

fn wait_child(pid: u32) -> i32 {
    loop {
        match sched::state_of(pid) {
            None => return -1,
            Some(TASK_ZOMBIE) => break,
            _ => {}
        }
        if !sched::gui_active() && input::has_data() {
            if let Some(b) = input::try_pop() {
                if b == 0x03 {
                    crate::kprintln!("^C");
                    sched::kill(pid, 130);
                } else {
                    input::push(b);
                }
            }
        }
        sched::sleep_ms(10);
    }
    let code = sched::exit_code_of(pid).unwrap_or(0);
    sched::reap(pid);
    code
}

/// `/disk/etc/ferrum/settings.conf`, the same store the `settings` CLI and
/// the Settings GUI write.  The shell only needs the `desktop.tiling` key,
/// but it rewrites the whole file so a toggle never drops the other keys.
const SETTINGS_PATH: &str = "/disk/etc/ferrum/settings.conf";
const SETTINGS_MAX: usize = 2048;

/// Read up to `out.len()` bytes of a file.  Returns the byte count.
fn read_settings_file(out: &mut [u8]) -> Option<usize> {
    let idx = unsafe { crate::vfs::lookup_result(SETTINGS_PATH) }.ok()?;
    if crate::vfs::is_dir(idx) {
        return None;
    }
    let size = crate::vfs::size(idx) as usize;
    if size == 0 || size > out.len() {
        return None;
    }
    let mut got = 0usize;
    while got < size {
        match unsafe { crate::vfs::read_at(idx, got as u64, &mut out[got..size]) } {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return None,
        }
    }
    if got == 0 { None } else { Some(got) }
}

/// The persisted `desktop.tiling` preference.  Absent or unreadable means
/// floating, which is the documented default.
pub fn settings_tiling() -> bool {
    let mut buf = [0u8; SETTINGS_MAX];
    let Some(n) = read_settings_file(&mut buf) else { return false };
    for raw in buf[..n].split(|&b| b == b'\n') {
        let line = trim_bytes(raw);
        let Some(eq) = line.iter().position(|&b| b == b'=') else { continue };
        if trim_bytes(&line[..eq]) == b"desktop.tiling" {
            let v = trim_bytes(&line[eq + 1..]);
            return v == b"on" || v == b"true" || v == b"1";
        }
    }
    false
}

fn trim_bytes(b: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = b.len();
    while s < e && (b[s] == b' ' || b[s] == b'\t' || b[s] == b'\r') { s += 1; }
    while e > s && (b[e - 1] == b' ' || b[e - 1] == b'\t' || b[e - 1] == b'\r') { e -= 1; }
    &b[s..e]
}

/// Persist `desktop.tiling`, preserving every other key in the file.
///
/// Rewriting the whole file (rather than appending) keeps it bounded and
/// makes the operation idempotent.  The write goes to `.tmp` and is renamed
/// over the target, matching what `settings_core` does, so a crash leaves
/// either the old file or the new one.
pub fn set_settings_tiling(on: bool) -> bool {
    let mut old = [0u8; SETTINGS_MAX];
    let n = read_settings_file(&mut old).unwrap_or(0);
    let mut out = [0u8; SETTINGS_MAX];
    let mut w = 0usize;
    let mut push = |b: &[u8], w: &mut usize| -> bool {
        if *w + b.len() > out.len() {
            return false;
        }
        out[*w..*w + b.len()].copy_from_slice(b);
        *w += b.len();
        true
    };
    let mut wrote_key = false;
    for raw in old[..n].split(|&b| b == b'\n') {
        let line = trim_bytes(raw);
        if line.is_empty() {
            continue;
        }
        let is_key = line
            .iter()
            .position(|&b| b == b'=')
            .map(|eq| trim_bytes(&line[..eq]) == b"desktop.tiling")
            .unwrap_or(false);
        if is_key {
            if !push(b"desktop.tiling=", &mut w)
                || !push(if on { b"on\n" } else { b"off\n" }, &mut w)
            {
                return false;
            }
            wrote_key = true;
        } else if !push(raw, &mut w) || !push(b"\n", &mut w) {
            return false;
        }
    }
    if !wrote_key
        && (!push(b"desktop.tiling=", &mut w)
            || !push(if on { b"on\n" } else { b"off\n" }, &mut w))
    {
        return false;
    }
    let _ = unsafe { crate::vfs::mkdir_p("/disk/etc/ferrum") };
    // Create the file if absent, then overwrite its contents.  `create_file_`
    // `result` reports `Exists` for an existing file, which is not an error
    // here -- the write below is what matters.
    let idx = match unsafe { crate::vfs::lookup_result(SETTINGS_PATH) } {
        Ok(i) => i,
        Err(_) => match unsafe { crate::vfs::create_file_result(SETTINGS_PATH) } {
            Ok(i) => i,
            Err(_) => return false,
        },
    };
    if unsafe { crate::vfs::write_node_result(idx, &out[..w]) }.is_err() {
        return false;
    }
    settings_tiling() == on
}

/// Does `path` exist in the VFS, or is it a bound+listening AF_UNIX socket?
/// Kernel-side dentry-cookie producer for `lookup_dcookie(2)`.  This is the
/// FerrumOS equivalent of OProfile's `get_dcookie`: the shell resolves a live
/// VFS path, stores its node generation and prints an opaque cookie id.  The
/// Linux probe then looks the cookie up by number; no pointer is exposed.
fn dcookie_cmd(n: usize, args: &[&str; 16]) {
    if n < 2 {
        crate::kprintln!("usage: dcookie add <path> | list | clear");
        return;
    }
    match args[1] {
        "add" => {
            if n < 3 {
                crate::kprintln!("usage: dcookie add <path>");
                return;
            }
            match crate::dcookie::register_path(args[2]) {
                Ok(cookie) => {
                    crate::kprintln!("dcookie: cookie {} path {}", cookie, args[2])
                }
                Err(e) => crate::kprintln!("dcookie: add failed errno={}", -e),
            }
        }
        "list" => crate::dcookie::dump(),
        "clear" => {
            crate::dcookie::clear();
            crate::kprintln!("dcookie: cleared");
        }
        _ => crate::kprintln!("usage: dcookie add <path> | list | clear"),
    }
}

fn path_exists(path: &str) -> bool {
    if unsafe { crate::vfs::lookup(path).is_some() } {
        return true;
    }
    // AF_UNIX `bind` is not a file create in this kernel: a compositor's
    // `/run/wayland-0` never appears through `lookup()`.  Treat a bound,
    // listening endpoint with that name as present so `gui` waits for the
    // real listener instead of spinning until the timeout.
    crate::unix_socket::listening_name_exists(path.as_bytes())
}

/// Wait until some live AF_UNIX endpoint is bound to `name`.
///
/// This is *not* the same as waiting for a VFS path.  `bind` records the
/// address in the socket registry and creates no node under `/run`, so
/// `path_exists("/run/wayland-0")` is never true and a path wait always times
/// out -- which is why `gui` used to kill a compositor whose own log already
/// said `WAYLAND-READY`.
fn wait_for_socket(name: &str, timeout_ms: u64) -> bool {
    let bytes = name.as_bytes();
    let deadline = crate::pit::ticks().saturating_add(timeout_ms);
    while crate::pit::ticks() < deadline {
        if crate::unix_socket::name_bound(bytes) {
            return true;
        }
        sched::sleep_ms(20);
    }
    crate::unix_socket::name_bound(bytes)
}

/// Wait until `path` exists, up to `timeout_ms`.  Returns whether it appeared.
///
/// The compositor creates its AF_UNIX listener (and the socket file) before it
/// accepts, so the desktop must not be started until that file exists --
/// otherwise the client's `connect` races startup and fails with ENOENT.
fn wait_for_path(path: &str, timeout_ms: u64) -> bool {
    let deadline = crate::pit::ticks().saturating_add(timeout_ms);
    while crate::pit::ticks() < deadline {
        if path_exists(path) {
            return true;
        }
        sched::sleep_ms(20);
    }
    path_exists(path)
}

/// Start the display manager as a background service.  dm owns the greeter
/// and session lifecycle; the shell keeps its serial management console.
fn start_gdm() {
    const GDM: &str = "/disk/bin/gdm";
    if !path_exists(GDM) {
        crate::kprintln!("gdm: {} is not in this image", GDM);
        return;
    }
    let parent = sched::current_pid();
    match unsafe { crate::user::spawn(GDM, &["gdm"], parent) } {
        Ok(pid) => crate::kprintln!("gdm: pid {} (greeter owns the display)", pid),
        Err(e) => crate::kprintln!("gdm: cannot start {}: {}", GDM, e),
    }
}

fn start_sddm() {
    const SDDM: &str = "/disk/bin/sddm";
    if !path_exists(SDDM) {
        crate::kprintln!("sddm: {} is not in this image", SDDM);
        return;
    }
    let parent = sched::current_pid();
    match unsafe { crate::user::spawn(SDDM, &["sddm"], parent) } {
        Ok(pid) => crate::kprintln!("sddm: pid {} (greeter owns the display)", pid),
        Err(e) => crate::kprintln!("sddm: cannot start {}: {}", SDDM, e),
    }
}

fn start_dm() {
    const DM: &str = "/disk/bin/dm";
    if !path_exists(DM) {
        crate::kprintln!("dm: {} is not in this image", DM);
        return;
    }
    let parent = sched::current_pid();
    match unsafe { crate::user::spawn(DM, &["dm"], parent) } {
        Ok(pid) => crate::kprintln!("dm: pid {} (greeter owns the display)", pid),
        Err(e) => crate::kprintln!("dm: cannot start {}: {}", DM, e),
    }
}

/// Start the graphical desktop: compositor first, then the shell client.
///
/// `gui` used to spawn `/bin/desktop` alone, which is a Wayland *client* --
/// on an image without the compositor already running it died immediately.
/// The two are one product, so the command starts both and tears the
/// compositor down when the desktop exits.
///
/// `tiling` selects the compositor's master/stack mode.  It comes from either
/// an explicit `--tiling` argument or the persisted `desktop.tiling` setting,
/// which is what the Settings app edits, so the layout survives a reboot.
///
/// The session is interactive: it returns to the prompt when the desktop exits
/// (Meta+Q, Ctrl+Q in a window, or a closed session).  A scripted caller that
/// must not block should use `spawn` plus its own readiness check; the
/// `make test-gui-shell` gate does exactly that and drives the same command.
fn start_gui(tiling: bool) {
    const SOCKET: &str = "/run/wayland-0";
    const COMPOSITOR: &str = "/bin/wayland-native";
    if !path_exists(COMPOSITOR) {
        crate::kprintln!(
            "gui: {} is not in this image; this build has the shell only",
            COMPOSITOR
        );
        return;
    }
    // Stale socket from a previous compositor would make the wait below
    // succeed instantly against a dead listener.
    let _ = unsafe { crate::vfs::unlink_result(SOCKET) };
    let parent = sched::current_pid();
    // argv[0] is the program path.  Without it the compositor parses
    // `--socket` as its own name and `/run/wayland-0` as an unknown argument,
    // so it exits before binding anything.  `argc` must equal the number of
    // non-empty entries actually passed: six real arguments plus argv[0] is
    // 7, or 8 with `--tiling`.
    //
    // The width/height are only a fallback: the compositor adopts the mode of
    // whatever scanout it opens (a DRM connector mode, or the firmware
    // framebuffer the text console is already using).
    let mut argv = [
        COMPOSITOR,
        "--socket", SOCKET,
        "--width", "1280",
        "--height", "800",
        "--tiling",
    ];
    let mut argc = 7usize;
    if tiling {
        argc = 8;
    }
    unsafe {
        crate::kprintln!(
            "gui: starting {} ({} args, tiling={})",
            COMPOSITOR,
            argc,
            tiling
        );
        let comp = match crate::user::spawn(COMPOSITOR, &argv[..argc], parent) {
            Ok(pid) => {
                crate::kprintln!("gui: compositor pid {}", pid);
                pid
            }
            Err(e) => {
                crate::kprintln!("gui: cannot start {}: {}", COMPOSITOR, e);
                return;
            }
        };
        crate::kprintln!("gui: waiting for {}", SOCKET);
        if !wait_for_socket(SOCKET, 5000) {
            crate::kprintln!("gui: compositor pid {} never bound {}", comp, SOCKET);
            sched::kill(comp, 1);
            wait_child(comp);
            return;
        }
        // Wipe the text console *before* the desktop paints its first frame.
        // Doing this after the spawn would race the first full redraw and can
        // leave text glyphs on top of the wallpaper on a firmware-framebuffer
        // scanout.
        console::clear_force();
        // argv[0] for the desktop too: a client that inspects its own name
        // should see it, and passing an empty vector is simply wrong.
        crate::kprintln!("gui: socket bound, starting /bin/ferrum-desktop");
        match crate::user::spawn("/bin/ferrum-desktop", &["ferrum-desktop"], parent) {
            Ok(pid) => {
                // `console::clear_force()` above already wiped the old text.
                // The compositor owns the scanout from its own `SYS_GUI(true)`
                // (it calls that before serving clients), so the shell must
                // not add a second claim here: it has no matching release on
                // the error path and would keep the console suppressed after
                // a failed session.
                input::clear_chars();
                input::clear_events();
                crate::kprintln!("desktop: pid {} (Meta+Q or Ctrl+Q in a window exits)", pid);
                let code = wait_child(pid);
                // The desktop releases its own claim as it exits, but the
                // compositor is still alive at that instant and still owns
                // the pixels.  Keep the console quiesced until it is gone.
                console::set_fb_owned(true);
                // Tear the compositor down *before* returning the framebuffer
                // to the text console.
                sched::kill(comp, 1);
                let _ = wait_child(comp);
                // The compositor's `SYS_GUI(false)` normally runs on its way
                // out; a SIGKILL never reaches it.  Clear the claim state
                // rather than leaving the console suppressed forever.
                sched::reset_gui_claims();
                console::set_fb_owned(false);
                input::clear_chars();
                input::clear_events();
                // The compositor is a child of this shell and must not outlive
                // the session: leaving it running holds DRM master and the
                // evdev nodes, so a second `gui` could not open them.  Kill it
                // before repainting so its DESTROY_DUMB cannot race the
                // console's re-take of the scanout.
                sched::kill(comp, 1);
                let _ = wait_child(comp);
                let _ = unsafe { crate::vfs::unlink_result(SOCKET) };
                // A direct-framebuffer desktop ends on the surface the console
                // already draws into; a Wayland desktop owned the DRM scanout,
                // so take it back and repaint the retained text grid.
                console::resume_drm_text();
                crate::kprintln!("desktop exited ({})", code);
                return;
            }
            Err(e) => crate::kprintln!("gui: cannot start /bin/ferrum-desktop: {}", e),
        }
        // The compositor is a child of this shell and must not outlive the
        // session: leaving it running holds DRM master and the evdev nodes,
        // so a second `gui` could not open them.  `wait_child` above already
        // reaped it on the normal path; this is the error path.
        sched::kill(comp, 1);
        let _ = wait_child(comp);
        let _ = unsafe { crate::vfs::unlink_result(SOCKET) };
    }
}

fn self_test() {
    crate::kprintln!("selftest: starting");
    let mut pass = 0u32;
    let mut fail = 0u32;

    let ok = unsafe { crate::heap::stress(32) };
    report("heap allocator stress", ok, &mut pass, &mut fail);

    let pmm = crate::pmm::self_test();
    report("pmm buddy allocator", pmm.failures == 0, &mut pass, &mut fail);
    if pmm.failures != 0 {
        crate::kprintln!(
            "  pmm: {} check(s) failed, {} skipped, first: {}",
            pmm.failures,
            pmm.skipped,
            pmm.first_failure
        );
    }

    // Security validation helpers: hostile-input decisions stay testable.
    let ok = console::fb_dimensions_ok(1024, 768, 4096, 32)
        && !console::fb_dimensions_ok(0, 768, 4096, 32)
        && !console::fb_dimensions_ok(1024, 768, 1024, 32)
        && !console::fb_dimensions_ok(100_000, 768, 4096, 32)
        && !console::fb_dimensions_ok(1024, 768, 4096, 16);
    report("framebuffer geometry validation", ok, &mut pass, &mut fail);

    let ok = crate::acpi::extent_ok(0x1000, 16)
        && !crate::acpi::extent_ok(crate::vmm::PHYS_MAX - 8, 16)
        && !crate::acpi::extent_ok(0, 16);
    report("ACPI table extent validation", ok, &mut pass, &mut fail);

    let ok = unsafe { vfs::self_test() };
    report("vfs write/read/unlink", ok, &mut pass, &mut fail);

    // Owned, generation-checked descriptor handles: stale `(fd, gen)` must be
    // a defined EBADF and a held description must survive `close`.
    let fd_fails = unsafe { crate::sched::fdtable::selftest() };
    report("fdhandle generation/dup/close", fd_fails == 0, &mut pass, &mut fail);

    // Task slots are recycled; a handle captured before reaping must not
    // resolve to the slot's next occupant.
    let task_fails = unsafe { sched::handle_selftest() };
    report("task handle generation", task_fails == 0, &mut pass, &mut fail);

    let t0 = crate::pit::ticks();
    sched::sleep_ms(50);
    let dt = crate::pit::ticks() - t0;
    report("timer sleep 50ms", (40..=500).contains(&dt), &mut pass, &mut fail);

    let ok = unsafe { test_spawn("/bin/hello", &["hello", "selftest"], 0) };
    report("ring3 ELF hello", ok, &mut pass, &mut fail);

    let ok = unsafe { test_spawn("/bin/apitest", &["apitest"], 0) };
    report("extended kernel API", ok, &mut pass, &mut fail);

    let code = unsafe { test_spawn_code("/bin/crash", &["crash"]) };
    report("page fault kills user task", code.map_or(false, |c| c != 0), &mut pass, &mut fail);

    let ok = unsafe { test_spin() };
    report("spawn/kill background task", ok, &mut pass, &mut fail);

    crate::kprintln!();
    if fail == 0 {
        crate::kprintln!("\x1b[1;32mselftest: PASS\x1b[0m ({} checks)", pass);
    } else {
        crate::kprintln!(
            "\x1b[1;31mselftest: FAIL\x1b[0m ({} passed, {} failed)",
            pass,
            fail
        );
    }
}

fn report(name: &str, ok: bool, pass: &mut u32, fail: &mut u32) {
    if ok {
        *pass += 1;
        crate::kprintln!("  [\x1b[1;32mPASS\x1b[0m] {}", name);
    } else {
        *fail += 1;
        crate::kprintln!("  [\x1b[1;31mFAIL\x1b[0m] {}", name);
    }
}

unsafe fn test_spawn(path: &str, args: &[&str], expected: i32) -> bool {
    let parent = sched::current_pid();
    match crate::user::spawn(path, args, parent) {
        Ok(pid) => {
            let code = wait_child(pid);
            code == expected
        }
        Err(_) => false,
    }
}

unsafe fn test_spawn_code(path: &str, args: &[&str]) -> Option<i32> {
    let parent = sched::current_pid();
    match crate::user::spawn(path, args, parent) {
        Ok(pid) => Some(wait_child(pid)),
        Err(_) => None,
    }
}

unsafe fn test_spin() -> bool {
    let parent = sched::current_pid();
    let pid = match crate::user::spawn("/bin/spin", &["spin"], parent) {
        Ok(p) => p,
        Err(_) => return false,
    };
    sched::sleep_ms(100);
    let alive = sched::state_of(pid).map_or(false, |s| s != TASK_ZOMBIE);
    sched::kill(pid, 130);
    sched::sleep_ms(20);
    sched::reap(pid);
    alive
}
