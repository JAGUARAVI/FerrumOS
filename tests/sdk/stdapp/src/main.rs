use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;

fn main() {
    println!("STD hello from FerrumOS");
    let mut v: Vec<u64> = (0..1000u64).map(|i| i * 3).collect();
    v.sort_unstable();
    v.dedup();
    let total: u64 = v.iter().sum();
    println!("vec len={} total={}", v.len(), total);

    let mut s = String::from("hello");
    s.push_str(", std");
    println!("string={} len={}", s, s.len());

    let mut m: HashMap<String, u64> = HashMap::new();
    m.insert(String::from("alpha"), 1);
    m.insert(String::from("beta"), 2);
    let beta = m.get("beta").copied().unwrap_or(0);
    println!("hashmap len={} beta={}", m.len(), beta);

    let counter = Arc::new(Mutex::new(0u64));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let c = Arc::clone(&counter);
        handles.push(thread::spawn(move || {
            for _ in 0..250 {
                *c.lock().unwrap() += 1;
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    println!("threads counter={}", *counter.lock().unwrap());

    let path = "/disk/std-file.txt";
    fs::write(path, b"written by Rust std\n").unwrap();
    let text = fs::read_to_string(path).unwrap();
    println!("fs read: {}", text.trim());
    fs::remove_file(path).unwrap();
    println!("STD OK");
}
