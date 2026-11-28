// In-guest rustc gate: std HashMap/Vec/iterators/println, linked by Clang+lld.
use std::collections::HashMap;

fn main() {
    let mut names = HashMap::new();
    for (i, name) in ["alpha", "beta", "gamma"].iter().enumerate() {
        names.insert(*name, i + 1);
    }
    let sum: i64 = (1..=1000).map(|x| x * x).sum();
    let mut v: Vec<i64> = (0..10).map(|x| x * 3).collect();
    v.sort_by(|a, b| b.cmp(a));
    println!(
        "RUST {} beta={} sum={} max={}",
        std::env::consts::ARCH,
        names["beta"],
        sum,
        v[0]
    );
    println!("RUST-OK");
    assert_eq!(sum, 332833500);
    assert_eq!(names["beta"], 2);
    assert_eq!(v[0], 27);
}
