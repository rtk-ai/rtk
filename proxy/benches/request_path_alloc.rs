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

fn profile(
    rt: &tokio::runtime::Runtime,
    st: &AppState,
    bytes: axum::body::Bytes,
    what: &str,
) -> Heap {
    let headers = HeaderMap::new();
    let input_len = bytes.len();
    let (applied, heap) = measure(|| {
        rt.block_on(apply(
            st,
            Provider::Anthropic,
            "/v1/messages",
            &headers,
            bytes,
        ))
    });
    assert_ccr_compressed(&applied, input_len, what);
    heap
}

fn main() {
    let rt = runtime();
    let st = rt.block_on(async { AppState::new(default_config()) });
    println!(
        "\n== forward::apply, default chain, 60 `Bash` exchanges (CCR compresses), every 4th result 400 lines =="
    );
    let mut h = history("Bash", "rp", 60, 4);
    let size = wire(&h).len();
    let init = measure(|| rtk_proxy::tokenizer::count("warm up")).1;
    let cold = profile(&rt, &st, wire(&h), "cold");
    h.extend(exchange("Bash", "rp", 60, 30));
    let warm = profile(&rt, &st, wire(&h), "warm");
    println!("request body: {:.1} KiB", size as f64 / 1024.0);
    // Tokenizer start-up is its own row so the cold row is the request's cost.
    show("tokenizer init (one-time)", init);
    show("cold (first request)", cold);
    show("warm (history resent +1)", warm);
}
