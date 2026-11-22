// apitest: exercises the extended kernel API end to end.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn print_result(name: &str, ok: bool) {
    if ok {
        println!("  [ok]   {}", name);
    } else {
        println!("  [FAIL] {}", name);
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("apitest: pid={}", getpid());
    let mut pass = 0u32;
    let mut fail = 0u32;

    let mut mi = SysInfo::zeroed();
    let r = info(&mut mi);
    print_result("sysinfo", r == 0 && mi.total_mem > 0 && mi.uptime_ms > 0);
    if r == 0 && mi.total_mem > 0 { pass += 1 } else { fail += 1 }
    println!(
        "  info: {} MiB total, {} MiB free, {} tasks, {} cpus, uptime {} ms",
        mi.total_mem / 1024 / 1024,
        mi.free_mem / 1024 / 1024,
        mi.tasks,
        mi.cpu_count,
        mi.uptime_ms
    );

    let mut fi = FbInfo::zeroed();
    let r = fb_info(&mut fi);
    print_result("fb_info", r == 0 && fi.present != 0 && fi.width > 0);
    if r == 0 && fi.present != 0 && fi.width > 0 { pass += 1 } else { fail += 1 }
    println!("  fb: {}x{} pitch={} bpp={} masks={:x}/{:x}/{:x}", fi.width, fi.height, fi.pitch, fi.bpp, fi.red_mask, fi.green_mask, fi.blue_mask);

    let va = fb_map();
    print_result("fb_map", va > 0);
    if va > 0 { pass += 1 } else { fail += 1 }

    let addr = mmap(8192, 1);
    if addr > 0 {
        unsafe { core::ptr::write_bytes(addr as *mut u8, 0xA5, 8192) };
        let mut ok = true;
        for i in 0..8192 {
            if unsafe { *(addr as *const u8).add(i) } != 0xA5 {
                ok = false;
                break;
            }
        }
        print_result("mmap/munmap", ok && munmap(addr as usize, 8192) == 0);
        if ok { pass += 1 } else { fail += 1 }
    } else {
        print_result("mmap/munmap", false);
        fail += 1;
    }

    let mut fds = [0i32; 2];
    let r = pipe(&mut fds);
    if r == 0 {
        let w = write(fds[1] as usize, b"pipe-data");
        let mut buf = [0u8; 16];
        let rd = read(fds[0] as usize, &mut buf);
        close(fds[0] as usize);
        close(fds[1] as usize);
        let ok = w == 9 && rd == 9 && &buf[..9] == b"pipe-data";
        print_result("pipe read/write", ok);
        if ok { pass += 1 } else { fail += 1 }
    } else {
        print_result("pipe read/write", false);
        fail += 1;
    }

    let mut ents = [Dirent::zeroed(); 32];
    let n = readdir(b"/bin", &mut ents);
    let mut saw_hello = false;
    if n > 0 {
        for e in &ents[..n as usize] {
            if e.name_bytes() == b"hello" {
                saw_hello = true;
            }
        }
    }
    print_result("readdir /bin", n > 0 && saw_hello);
    if n > 0 && saw_hello { pass += 1 } else { fail += 1 }
    println!("  /bin entries: {}", n);

    let mut st = FsStat { size: 0, kind: 2, _pad: 0 };
    let r = stat_ex(b"/etc/motd", &mut st);
    print_result("stat /etc/motd", r == 0 && st.size > 0);
    if r == 0 && st.size > 0 { pass += 1 } else { fail += 1 }

    let mut tbuf = [0u8; 64];
    let n = time(&mut tbuf);
    print_result("rtc time", n > 0);
    if n > 0 {
        pass += 1;
        if let Ok(s) = core::str::from_utf8(&tbuf[..n as usize]) {
            println!("  time: {}", s.trim());
        }
    } else {
        fail += 1;
    }

    let mut psbuf = [PsEntry::zeroed(); 16];
    let n = ps(&mut psbuf);
    print_result("process list", n >= 2);
    if n >= 2 { pass += 1 } else { fail += 1 }

    let mut st2 = FsStat { size: 0, kind: 2, _pad: 0 };
    let r = mkdir(b"/tmp/apitest-dir");
    let w = write_file(b"/tmp/apitest-dir/f.txt", b"vfs syscall test");
    let r2 = stat_ex(b"/tmp/apitest-dir/f.txt", &mut st2);
    let u = unlink(b"/tmp/apitest-dir/f.txt");
    let u2 = unlink(b"/tmp/apitest-dir");
    let vfs_ok = r == 0 && w == 16 && r2 == 0 && st2.size == 16 && u == 0 && u2 == 0;
    print_result("mkdir/write_file/stat/unlink", vfs_ok);
    if vfs_ok { pass += 1 } else { fail += 1 }

    let mut rnd = [0u8; 32];
    let r = random(&mut rnd);
    print_result("random", r == 32 && rnd.iter().any(|&b| b != 0));
    if r == 32 && rnd.iter().any(|&b| b != 0) { pass += 1 } else { fail += 1 }

    let mut ev = [InputEvent {
        kind: 0,
        code: 0,
        scancode: 0,
        pressed: 0,
        buttons: 0,
        _pad: 0,
        dx: 0,
        dy: 0,
    }; 8];
    let n = input(&mut ev, 0);
    print_result("input poll", n >= 0);
    if n >= 0 { pass += 1 } else { fail += 1 }

    // Spawn a child with stdout redirected into a pipe and capture it.
    let mut pfds = [0i32; 2];
    if pipe(&mut pfds) == 0 {
        let pid = spawn(b"/bin/hello", pfds[1] as isize);
        close(pfds[1] as usize);
        if pid > 0 {
            let mut captured = [0u8; 512];
            let mut total = 0usize;
            loop {
                let n = read(pfds[0] as usize, &mut captured[total..]);
                if n <= 0 {
                    break;
                }
                total += n as usize;
                if total >= captured.len() {
                    break;
                }
            }
            let code = wait(pid as u32);
            close(pfds[0] as usize);
            let ok = code == 0 && total > 0;
            print_result("spawn + pipe + wait", ok);
            if ok { pass += 1 } else { fail += 1 }
            if let Ok(s) = core::str::from_utf8(&captured[..total]) {
                println!("--- captured child output ---");
                print!("{}", s);
                println!("-----------------------------");
            }
        } else {
            close(pfds[0] as usize);
            print_result("spawn + pipe + wait", false);
            fail += 1;
        }
    } else {
        print_result("spawn + pipe + wait", false);
        fail += 1;
    }

    // Clipboard: set/get round trip and an over-limit request is rejected.
    let clip = b"ferrum-clipboard";
    let cr = clipboard_set(clip);
    let mut cbuf = [0u8; 64];
    let cn = clipboard_get(&mut cbuf);
    let big = [0u8; 4097];
    let over = clipboard_set(&big);
    let ok = cr == clip.len() as isize
        && cn == cr
        && &cbuf[..cn as usize] == clip
        && over < 0;
    print_result("clipboard", ok);
    if ok { pass += 1 } else { fail += 1 }

    println!("apitest: {} passed, {} failed", pass, fail);
    if fail == 0 {
        println!("APITEST OK");
        0
    } else {
        println!("APITEST FAIL");
        1
    }
}
