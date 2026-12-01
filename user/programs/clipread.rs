// clipread: print the bounded native system clipboard for diagnostics/tests.
//
// The webview and desktop applications share the kernel text clipboard
// (SYS_CLIPBOARD_SET/GET 43/44).  The markers make an exact round-trip easy to
// inspect from the serial console without inventing a second clipboard.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut buf = [0u8; 4096];
    let n = clipboard_get(&mut buf);
    if n < 0 {
        println!("CLIPREAD-ERROR {}", Dec(n as i64));
        return 1;
    }
    let n = n as usize;
    println!("CLIPREAD-BEGIN len={}", Dec(n as i64));
    write_all(1, &buf[..n]);
    write_all(1, b"\n");
    println!("CLIPREAD-END");
    0
}
