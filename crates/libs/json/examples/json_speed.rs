//! Parses and writes the items `bench/micro/responses-store.mts` wrote.
//!
//!   cargo run --release -p floway-json --example json_speed -- <dir>

use std::time::Instant;

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn main() {
    let dir = std::env::args().nth(1).expect("the directory with items.json");
    let text = std::fs::read_to_string(format!("{dir}/items.json")).expect("items.json is readable");
    let (mut parse, mut write) = (Vec::new(), Vec::new());
    for _ in 0..200 {
        let start = Instant::now();
        let value = floway_json::parse(&text).expect("items.json is JSON");
        parse.push(start.elapsed().as_secs_f64() * 1000.0);
        let start = Instant::now();
        std::hint::black_box(value.stringify().expect("nothing is spilled"));
        write.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "rust JSON ({:.2} MB): parse {:.2} ms, write {:.2} ms",
        text.len() as f64 / 1e6,
        median(parse),
        median(write)
    );
}
