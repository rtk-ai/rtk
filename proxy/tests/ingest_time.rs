//! Wall-clock cost of the ingest filter on a growing conversation. Separate
//! from `ingest_alloc.rs` because dhat's per-allocation backtraces distort time.
//!
//!   cargo test --release --test ingest_time -- --nocapture

mod common;

use common::*;
use rtk_proxy::pipeline::Transform;
use std::time::Instant;

fn time(
    f: &rtk_proxy::pipeline::ingest_filter::IngestFilterTransform,
    body: serde_json::Value,
) -> f64 {
    let rt = runtime();
    let mut req = request(body);
    let t = Instant::now();
    rt.block_on(f.on_request(&mut req)).expect("on_request");
    t.elapsed().as_secs_f64() * 1000.0
}

#[test]
fn ingest_filter_wall_clock() {
    println!("\n== ingest_filter time, 60 exchanges, Balanced ==");
    for (label, tag, big_every) in [
        ("no-op (nothing over limit)", "tnoop", 0),
        ("mixed (every 4th truncated)", "tmixed", 4),
    ] {
        let f = filter();
        let mut h = history(tag, 60, big_every);
        let cold = time(&f, body(&h));
        // Resend the history +1 exchange, several turns in a row, as the CLI does.
        let mut warm = Vec::new();
        for turn in 0..5 {
            h.extend(exchange(tag, 60 + turn, 30));
            warm.push(time(&f, body(&h)));
        }
        warm.sort_by(|a, b| a.total_cmp(b));
        println!(
            "{label:<30} cold {cold:>8.2} ms   warm (median of 5) {:>8.2} ms",
            warm[2]
        );
    }
}
