//! Heap profile of the ingest filter on a realistic, growing Claude Code
//! conversation, measured with `dhat` (a maintained heap profiler, used here in
//! its `testing` mode: it counts every allocation and tracks the peak).
//!
//! Claude Code resends the whole history on every turn, so the filter sees the
//! SAME tool_result blocks again and again. This replays that: a cold pass over
//! an N-turn history, then a warm pass over the same history plus one more
//! exchange. Everything the test builds BEFORE the profiled call (the request
//! body) is outside the window, so the numbers are the filter's own cost.
//!
//! This file is its own bench binary, so the allocator override affects nothing
//! else. dhat records a backtrace per allocation, so wall-clock time is NOT
//! measured here; see `ingest_filter.rs`.
//!
//!   cargo bench --bench ingest_alloc
//!
//! `harness = false`: this is a plain `main` that prints the table and exits
//! non-zero if a guard below is violated, so `cargo bench` doubles as the check.

mod common;

use common::*;
use rtk_proxy::pipeline::Transform;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[derive(Debug, Clone, Copy)]
struct Heap {
    allocs: u64,
    bytes: u64,
    peak: usize,
}

fn profile(
    f: &rtk_proxy::pipeline::ingest_filter::IngestFilterTransform,
    body: serde_json::Value,
) -> Heap {
    let rt = runtime();
    let mut req = request(body);
    let _p = dhat::Profiler::builder().testing().build();
    rt.block_on(f.on_request(&mut req)).expect("on_request");
    let s = dhat::HeapStats::get();
    Heap {
        allocs: s.total_blocks,
        bytes: s.total_bytes,
        peak: s.max_bytes,
    }
}

fn show(label: &str, h: Heap) {
    println!(
        "{label:<28} {:>9} allocs {:>10.1} KiB allocated {:>9.1} KiB peak",
        h.allocs,
        h.bytes as f64 / 1024.0,
        h.peak as f64 / 1024.0,
    );
}

/// (cold, warm) for one workload.
fn workload(tag: &str, turns: usize, big_every: usize) -> (Heap, Heap) {
    let f = filter();
    let mut h = history(tag, turns, big_every);
    let cold = profile(&f, body(&h));
    h.extend(exchange(tag, turns, 30)); // next turn: same history + one more exchange
    let warm = profile(&f, body(&h));
    (cold, warm)
}

fn main() {
    println!("\n== ingest_filter heap, 60 exchanges, Balanced (1500 tok / 60 head / 20 tail) ==");

    let (cold, warm) = workload("noop", 60, 0);
    println!("-- nothing over the limit (no-op path)");
    show("cold (first request)", cold);
    show("warm (history resent +1)", warm);

    let (cold_m, warm_m) = workload("mixed", 60, 4);
    println!("-- every 4th result is 400 lines (truncated)");
    show("cold (first request)", cold_m);
    show("warm (history resent +1)", warm_m);

    // Regression guards; the table above is the thing to read. A no-op request
    // must not copy the history (60 blocks, ~120 KiB of text) and must not run
    // the tokenizer again for blocks it already counted. The one NEW exchange
    // is legitimately tokenized (~140 KiB of tokenizer scratch), so the bound
    // sits above that and far below the ~8.5 MiB the unmodified filter used.
    assert!(
        warm.bytes < 512 * 1024,
        "no-op warm pass allocated {} bytes: untouched blocks are being copied or re-tokenized",
        warm.bytes
    );
    assert!(
        warm_m.bytes < cold_m.bytes / 2,
        "warm pass ({} B) should cost well under half the cold pass ({} B): token counts are not reused",
        warm_m.bytes,
        cold_m.bytes
    );
}
