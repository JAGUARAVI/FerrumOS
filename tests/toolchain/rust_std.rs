// In-guest rustc gate: std threads, Arc/Mutex, HashMap, Vec, String,
// iterator chains, trait objects and file I/O, linked by Clang+lld against
// the staged x86_64-unknown-linux-gnu std sysroot.
use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;

trait Shape {
    fn area(&self) -> u64;
}

struct Rect(u64, u64);

impl Shape for Rect {
    fn area(&self) -> u64 {
        self.0 * self.1
    }
}

fn main() {
    let mut names = HashMap::new();
    for (i, name) in ["alpha", "beta", "gamma"].iter().enumerate() {
        names.insert(*name, i + 1);
    }

    let squares: Vec<i64> = (1..=10).map(|x| x * x).collect();
    let total: i64 = squares.iter().sum();
    let text = format!("rust-std-{}", names["gamma"]);

    let counter = Arc::new(Mutex::new(0u64));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let c = Arc::clone(&counter);
        workers.push(thread::spawn(move || {
            for _ in 0..250 {
                *c.lock().unwrap() += 1;
            }
        }));
    }
    for w in workers {
        w.join().unwrap();
    }

    let path = "/disk/tc/out/rust_std_probe.txt";
    fs::write(path, b"written by in-guest rustc std\n").unwrap();
    let back = fs::read_to_string(path).unwrap();
    fs::remove_file(path).unwrap();

    let shapes: Vec<Box<dyn Shape>> = vec![Box::new(Rect(3, 4)), Box::new(Rect(5, 6))];
    let area: u64 = shapes.iter().map(|s| s.area()).sum();

    println!(
        "RUSTSTD {} beta={} squares={} total={} text={} threads={} file={} area={}",
        std::env::consts::ARCH,
        names["beta"],
        squares.len(),
        total,
        text,
        *counter.lock().unwrap(),
        back.trim(),
        area
    );
    println!("RUSTSTD OK");
    assert_eq!(total, 385);
    assert_eq!(*counter.lock().unwrap(), 1000);
    assert_eq!(area, 42);
    assert_eq!(back, "written by in-guest rustc std\n");
}
