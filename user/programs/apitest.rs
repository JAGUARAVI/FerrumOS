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

    // `readdir` returns the directory in sibling order; a v2 `Dirent` is 272
    // bytes, so this 32-entry window is 8.5 KiB of stack and covers a stock
    // /etc with room to spare.  A directory larger than the window reports a
    // short count rather than silently pretending it was the whole listing.
    let mut ents = [Dirent::zeroed(); 32];
    let n = readdir(b"/etc", &mut ents);
    let mut saw_motd = false;
    let mut saw_passwd = false;
    if n > 0 {
        for e in &ents[..n as usize] {
            if e.name_bytes() == b"motd" {
                saw_motd = true;
            }
            if e.name_bytes() == b"passwd" {
                saw_passwd = true;
            }
        }
    }
    print_result("readdir /etc", n >= 2 && saw_motd && saw_passwd);
    if n >= 2 && saw_motd && saw_passwd { pass += 1 } else { fail += 1 }
    println!("  /etc entries: {}", n);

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

    // Native ABI v0.4: spawn_ex argv/envp/stdin/stdout + dup2 + file writes.
    {
        let mut inout = [0i32; 2];
        let mut outs = [0i32; 2];
        if pipe(&mut inout) == 0 && pipe(&mut outs) == 0 {
            let av: [&[u8]; 4] = [b"/bin/shtool", b"args", b"a", b"b"];
            let ev: [&[u8]; 1] = [b"ABI_TEST=yes"];
            let pid = spawn_ex(b"/bin/shtool", &av, &ev, inout[0] as isize,
                               outs[1] as isize, -1);
            close(inout[0] as usize);
            close(inout[1] as usize);
            close(outs[1] as usize);
            let mut cap = [0u8; 256];
            let mut total = 0usize;
            if pid > 0 {
                loop {
                    let n = read(outs[0] as usize, &mut cap[total..]);
                    if n <= 0 {
                        break;
                    }
                    total += n as usize;
                    if total >= cap.len() {
                        break;
                    }
                }
            }
            let code = if pid > 0 { wait(pid as u32) } else { -1 };
            close(outs[0] as usize);
            let text = core::str::from_utf8(&cap[..total]).unwrap_or("");
            let ok = code == 0 && text.contains("ARG[1]=args") && text.contains("ARG[3]=b");
            print_result("spawn_ex argv/stdout", ok);
            if ok { pass += 1 } else { fail += 1 }
        } else {
            print_result("spawn_ex argv/stdout", false);
            fail += 1;
        }

        let d = dup2(1, 7);
        let w = if d >= 0 { write(7, b"DUP2-OK\n") } else { -1 };
        close(7);
        print_result("dup2(1,7)", d == 7 && w == 8);
        if d == 7 && w == 8 { pass += 1 } else { fail += 1 }

        let path = b"/tmp/abi-write.txt";
        let fd = open(path, O_WRONLY | O_CREAT | O_TRUNC);
        let wr = if fd >= 0 { write(fd as usize, b"abi-file") } else { -1 };
        if fd >= 0 { close(fd as usize); }
        let fd = open(path, O_RDONLY);
        let mut fb = [0u8; 16];
        let rd = if fd >= 0 { read(fd as usize, &mut fb) } else { -1 };
        if fd >= 0 { close(fd as usize); }
        let fok = wr == 8 && rd == 8 && &fb[..8] == b"abi-file";
        print_result("open write/read file", fok);
        if fok { pass += 1 } else { fail += 1 }
        unlink(path);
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
