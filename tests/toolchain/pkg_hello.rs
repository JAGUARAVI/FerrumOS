// Installed-package rustc gate: std collections, threads, file I/O, math.
use std::collections::HashMap;
use std::fs;
use std::io::Write;

fn main() {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/disk/tc/out/pkg_rust.txt".to_string());
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for word in "alpha beta alpha gamma beta alpha".split_whitespace() {
        *counts.entry(word).or_insert(0) += 1;
    }
    let mut names: Vec<(&str, usize)> = counts.into_iter().collect();
    names.sort();

    let workers: Vec<_> = (0..3)
        .map(|k| {
            std::thread::spawn(move || (k..1000).map(|i| (i * i) as u64 % 97).sum::<u64>())
        })
        .collect();
    let thread_sum: u64 = workers.into_iter().map(|h| h.join().unwrap()).sum();

    let norm = (2.0_f64).sqrt();
    let line = format!(
        "PKGRUST arch={} counts={:?} thread_sum={} norm={:.6}",
        std::env::consts::ARCH,
        names,
        thread_sum,
        norm
    );
    let mut file = fs::File::create(&path).expect("create");
    file.write_all(line.as_bytes()).expect("write");
    drop(file);
    let back = fs::read_to_string(&path).expect("read");
    println!("{}", back.trim());
    println!("PKGRUST OK");

    let ok = back.trim() == line
        && thread_sum > 0
        && names == vec![("alpha", 3), ("beta", 2), ("gamma", 1)]
        && (norm - 1.414213).abs() < 1e-6;
    if !ok {
        std::process::exit(1);
    }
}
