// Host test harness for user/browser/gzip.rs.
extern crate alloc;
use std::io::Read;

mod util {
    pub fn trim(mut s: &[u8]) -> &[u8] {
        while !s.is_empty() && matches!(s[0], b' ' | b'\t' | b'\r' | b'\n') {
            s = &s[1..];
        }
        while !s.is_empty() && matches!(s[s.len() - 1], b' ' | b'\t' | b'\r' | b'\n') {
            s = &s[..s.len() - 1];
        }
        s
    }
    pub fn eq_ci(a: &[u8], b: &[u8]) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b.iter())
                .all(|(x, y)| x.to_ascii_lowercase() == y.to_ascii_lowercase())
    }
}

static mut ARENA: [u8; 4 * 1024 * 1024] = [0; 4 * 1024 * 1024];

fn mmap(len: usize, _p: u32) -> isize {
    assert!(len <= unsafe { ARENA.len() });
    unsafe { core::ptr::addr_of_mut!(ARENA) as isize }
}

mod rt {
    pub fn mmap(len: usize, p: u32) -> isize {
        super::mmap(len, p)
    }
}

#[path = "../../user/browser/gzip.rs"]
mod gzip;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let kind = args.get(1).map(|s| s.as_str()).unwrap_or("gzip");
    let path = &args[2];
    let mut data = Vec::new();
    std::fs::File::open(path).unwrap().read_to_end(&mut data).unwrap();
    let expect_path = &args[3];
    let mut expect = Vec::new();
    std::fs::File::open(expect_path).unwrap().read_to_end(&mut expect).unwrap();
    let coding = match kind {
        "gzip" => gzip::Coding::Gzip,
        _ => gzip::Coding::Deflate,
    };
    match gzip::decode_body(coding, &data) {
        Ok(plain) => {
            if plain == &expect[..] {
                println!("OK {} -> {} bytes", data.len(), plain.len());
            } else {
                println!(
                    "MISMATCH got {} bytes want {}; first diff at {:?}",
                    plain.len(),
                    expect.len(),
                    plain.iter().zip(expect.iter()).position(|(a, b)| a != b)
                );
                std::process::exit(1);
            }
        }
        Err(e) => {
            println!("ERR {e}");
            std::process::exit(1);
        }
    }
}
