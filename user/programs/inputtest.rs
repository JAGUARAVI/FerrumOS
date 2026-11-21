// inputtest: prints keyboard/mouse events for a few seconds.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("inputtest: move/click/type for 10 seconds");
    println!("inputtest: listening");
    let start = uptime();
    let mut keys = 0u32;
    let mut mice = 0u32;
    let mut abs = 0u32;
    let mut evs = [InputEvent {
        kind: 0,
        code: 0,
        scancode: 0,
        pressed: 0,
        buttons: 0,
        _pad: 0,
        dx: 0,
        dy: 0,
    }; 16];
    while uptime() < start + 10000 {
        let n = input(&mut evs, 100);
        if n <= 0 {
            continue;
        }
        for e in &evs[..n as usize] {
            match e.kind {
                EV_KEY => {
                    keys += 1;
                    println!(
                        "key code={} scan={} pressed={}",
                        Dec(e.code as i64),
                        Dec(e.scancode as i64),
                        Dec(e.pressed as i64)
                    );
                }
                EV_MOUSE => {
                    mice += 1;
                    println!(
                        "mouse dx={} dy={} buttons={}",
                        Dec(e.dx as i64),
                        Dec(e.dy as i64),
                        Dec(e.buttons as i64)
                    );
                }
                EV_MOUSE_ABS => {
                    abs += 1;
                    println!(
                        "mouse_abs x={} y={} buttons={}",
                        Dec(e.dx as i64),
                        Dec(e.dy as i64),
                        Dec(e.buttons as i64)
                    );
                }
                _ => {}
            }
        }
    }
    println!(
        "inputtest: {} key events, {} mouse events, {} abs events",
        Dec(keys as i64),
        Dec(mice as i64),
        Dec(abs as i64)
    );
    if keys > 0 || mice > 0 || abs > 0 {
        println!("INPUTTEST OK");
        0
    } else {
        println!("INPUTTEST EMPTY");
        1
    }
}
