//! Host reference renderer for the Blitz/FerrumOS prototype.
//!
//! Usage: `blitz-ferrum HTML OUT.ppm [WIDTH] [HEIGHT]`

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: {} HTML OUT.ppm [WIDTH] [HEIGHT]", args[0]);
        std::process::exit(2);
    }
    let width = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(640);
    let height = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(480);

    match blitz_ferrum::render_html_file(&args[1], &args[2], width, height) {
        Ok((w, h)) => println!("BLITZ-RENDER-OK {w}x{h} {}", args[2]),
        Err(e) => {
            eprintln!("BLITZ-RENDER-ERR {e}");
            std::process::exit(1);
        }
    }
}
