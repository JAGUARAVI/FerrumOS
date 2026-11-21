// hello: proves entry-state plumbing (argc/argv) and basic console output.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let pid = getpid();
    println!("hello from userland, pid={}, argc={}", Dec(pid as i64), Dec(argc as i64));

    for i in 0..argc {
        match unsafe { argv_get(argc, argv, i) } {
            Some(a) => {
                print!("  argv[{}] = ", Dec(i as i64));
                write_all(1, a);
                write_all(1, b"\n");
            }
            None => println!("  argv[{}] = <bad>", Dec(i as i64)),
        }
    }

    println!("hello: done");
    0
}
