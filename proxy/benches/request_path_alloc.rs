//! Heap profile of `forward::apply`, the code every proxied request goes
//! through with the daemon's default chain (parse, ingest filter, cache-align,
//! normalize, CCR, context analysis, re-serialize). Same method as
//! `ingest_alloc.rs`: dhat in testing mode, the request bytes built before the
//! profiled window.
//!
//!   cargo bench --bench request_path_alloc

mod common;

use axum::http::HeaderMap;
use common::*;
use rtk_proxy::AppState;
use rtk_proxy::forward::apply;
use rtk_proxy::model::Provider;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

#[derive(Clone, Copy)]
struct Heap {
    allocs: u64,
    bytes: u64,
    peak: usize,
}

fn profile(rt: &tokio::runtime::Runtime, st: &AppState, bytes: axum::body::Bytes) -> Heap {
    let headers = HeaderMap::new();
    let _p = dhat::Profiler::builder().testing().build();
    let out = rt.block_on(apply(
        st,
        Provider::Anthropic,
        "/v1/messages",
        &headers,
        bytes,
    ));
    let s = dhat::HeapStats::get();
    drop(out);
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

fn main() {
    let rt = runtime();
    let st = rt.block_on(async { AppState::new(default_config()) });
    println!(
        "\n== forward::apply, default chain (CCR on), 60 exchanges, every 4th result 400 lines =="
    );
    let mut h = history("rp", 60, 4);
    let size = wire(&h).len();
    let cold = profile(&rt, &st, wire(&h));
    h.extend(exchange("rp", 60, 30));
    let warm = profile(&rt, &st, wire(&h));
    println!("request body: {:.1} KiB", size as f64 / 1024.0);
    show("cold (first request)", cold);
    show("warm (history resent +1)", warm);
}
