// wc: count lines, words and bytes in files or stdin.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[derive(Clone, Copy)]
struct Counts { lines: u64, words: u64, bytes: u64 }

fn count_fd(fd: usize, c: &mut Counts) -> bool {
    let mut buf = [0u8; 4096];
    let mut in_word = false;
    loop {
        let n = read(fd, &mut buf);
        if n < 0 {
            return false;
        }
        if n == 0 {
            return true;
        }
        let n = n as usize;
        c.bytes += n as u64;
        for &b in &buf[..n] {
            if b == b'\n' { c.lines += 1; }
            let ws = b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' || b == 0x0b || b == 0x0c;
            if ws {
                in_word = false;
            } else if !in_word {
                in_word = true;
                c.words += 1;
            }
        }
    }
}

fn print_counts(c: &Counts, name: Option<&[u8]>) {
    print!("{} {} {}", Dec(c.lines as i64), Dec(c.words as i64), Dec(c.bytes as i64));
    if let Some(n) = name {
        write_all(1, b" ");
        write_all(1, n);
    }
    write_all(1, b"\n");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut total = Counts { lines: 0, words: 0, bytes: 0 };
    let mut files = 0usize;
    for i in 1..argc {
        let name = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        if name.is_empty() || name == b"-" {
            let mut c = Counts { lines: 0, words: 0, bytes: 0 };
            if !count_fd(0, &mut c) {
                println!("wc: stdin: read failed");
                return 1;
            }
            print_counts(&c, None);
            total.lines += c.lines; total.words += c.words; total.bytes += c.bytes;
            files += 1;
            continue;
        }
        let fd = open(name, O_RDONLY);
        if fd < 0 {
            print!("wc: ");
            write_all(1, name);
            println!(": cannot open ({})", Dec(fd as i64));
            return 1;
        }
        let mut c = Counts { lines: 0, words: 0, bytes: 0 };
        let ok = count_fd(fd as usize, &mut c);
        close(fd as usize);
        if !ok {
            println!("wc: read failed");
            return 1;
        }
        print_counts(&c, Some(name));
        total.lines += c.lines; total.words += c.words; total.bytes += c.bytes;
        files += 1;
    }
    if files > 1 {
        print_counts(&total, Some(b"total"));
    }
    0
}
