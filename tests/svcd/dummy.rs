// svcd test fixture: a real native service with observable output.
//
// Modes (argv[1]):
//   tick [MS] [CODE]  print one marker, sleep in 20 ms chunks, exit CODE
//   hold              print one marker and sleep until signalled
//   spam [LINES]      print enough output to force log truncation, then exit
//   (none)            print one marker and exit 0
//
// The supervisor passes SVCD_SERVICE=<name>, which is included in every
// marker so a shared /tmp/svcd log makes the service identity unambiguous.
#![no_std]
#![no_main]

include!("../../user/userlib.rs");

fn parse_u64(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut v = 0u64;
    let mut i = 0usize;
    while i < s.len() {
        if !s[i].is_ascii_digit() {
            return None;
        }
        v = v.saturating_mul(10).saturating_add((s[i] - b'0') as u64);
        i += 1;
    }
    Some(v)
}

fn sleep_chunks(ms: u64) {
    let mut left = ms;
    while left > 0 {
        let chunk = left.min(20);
        let _ = sleep(chunk);
        left -= chunk;
    }
}

fn out_marker(name: &[u8], mode: &[u8], extra: &[u8]) {
    write_all(1, b"SVC-DUMMY name=");
    write_all(1, name);
    write_all(1, b" pid=");
    print!("{}", Dec(getpid() as i64));
    write_all(1, b" mode=");
    write_all(1, mode);
    if !extra.is_empty() {
        write_all(1, b" arg=");
        write_all(1, extra);
    }
    write_all(1, b"\n");
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let name = env_lookup(b"SVCD_SERVICE").unwrap_or(b"unset");
    let mode = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"default");
    let extra = unsafe { argv_get(argc, argv, 2) }.unwrap_or(b"");
    out_marker(name, mode, extra);

    if mode == b"hold" {
        loop {
            sleep_chunks(100);
        }
    }
    if mode == b"tick" {
        let ms = parse_u64(extra).unwrap_or(500);
        let code = unsafe { argv_get(argc, argv, 3) }
            .and_then(parse_u64)
            .unwrap_or(0) as i32;
        sleep_chunks(ms);
        return code;
    }
    if mode == b"spam" {
        let lines = parse_u64(extra).unwrap_or(200);
        let mut line = [b'x'; 160];
        let tag = b"SVC-SPAM ";
        line[..tag.len()].copy_from_slice(tag);
        let mut n = 0u64;
        while n < lines {
            write_all(1, &line);
            write_all(1, b"\n");
            n += 1;
        }
        sleep_chunks(50);
        return 0;
    }
    0
}
