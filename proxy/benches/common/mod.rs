//! Shared workload builders and heap measurement for the proxy benches.
//! Each bench binary uses a different subset, hence the allow.
#![allow(dead_code)]

use rtk_proxy::model::{InterceptedRequest, Provider};
use rtk_proxy::pipeline::ingest_filter::ContextGuard;
use rtk_proxy::pipeline::ingest_filter::IngestFilterTransform;
use rtk_proxy::pipeline::level::CompressionLevel;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, RwLock};

/// A number never handed out before in this process, for tags that must not
/// share text (and so token-count cache entries) with an earlier iteration.
pub fn unique() -> usize {
    static N: AtomicUsize = AtomicUsize::new(0);
    N.fetch_add(1, Relaxed)
}

/// `n` lines of code-ish text, unique per `(seed, i)` so nothing dedups and
/// each workload starts with a cold token cache.
pub fn code(seed: &str, n: usize) -> String {
    (0..n)
        .map(|i| format!("    let value_{i} = compute(&ctx, {i}, \"{seed}-{i}\"); // step {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One user/assistant exchange: a `tool` call and its `tool_result`.
///
/// The tool name is not cosmetic. CCR sets its own floor per tool, and for
/// `Read` output the floor is `usize::MAX` (file reads are never compressed), so
/// a `Read` workload sends the request path past CCR's compress, store and render
/// work entirely. The ingest-filter benches do not care which tool it was; the
/// request-path ones must use a tool CCR compresses, e.g. `Bash`.
pub fn exchange(tool: &str, tag: &str, turn: usize, lines: usize) -> [serde_json::Value; 2] {
    let id = format!("toolu_{tag}_{turn}");
    let input = match tool {
        "Bash" => serde_json::json!({ "command": format!("cat /src/{tag}/{turn}.rs") }),
        _ => serde_json::json!({ "file_path": format!("/src/{tag}/{turn}.rs") }),
    };
    [
        serde_json::json!({ "role": "assistant", "content": [
            { "type": "tool_use", "id": id, "name": tool, "input": input } ] }),
        serde_json::json!({ "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": id,
              "content": code(&format!("{tag}-{turn}"), lines) } ] }),
    ]
}

/// `turns` exchanges of `tool`; every `big_every`-th one is oversize (0 = none).
pub fn history(tool: &str, tag: &str, turns: usize, big_every: usize) -> Vec<serde_json::Value> {
    (0..turns)
        .flat_map(|t| {
            let big = big_every != 0 && t % big_every == 0;
            exchange(tool, tag, t, if big { 400 } else { 30 })
        })
        .collect()
}

/// Fail loudly if CCR did not compress this request. `apply` returns the
/// original body untouched on any failure, so without this a workload that
/// bypasses CCR measures a pass-through and looks like a fast pipeline.
pub fn assert_ccr_compressed(a: &rtk_proxy::forward::Applied, input_len: usize, what: &str) {
    assert!(a.ccr_active, "{what}: CCR did not run");
    assert!(a.tokens_saved > 0, "{what}: CCR saved no tokens");
    assert!(
        a.body.len() < input_len,
        "{what}: body did not shrink ({} -> {} bytes)",
        input_len,
        a.body.len()
    );
}

pub fn body(messages: &[serde_json::Value]) -> serde_json::Value {
    serde_json::json!({ "model": "claude-sonnet-4-5", "messages": messages })
}

/// The Balanced level filter, with the context guard explicitly off so an
/// exported `RTK_PROXY_CONTEXT_GUARD_*` cannot change what is measured.
pub fn filter() -> IngestFilterTransform {
    IngestFilterTransform::with_guard(
        Arc::new(RwLock::new(CompressionLevel::Balanced)),
        Arc::new(RwLock::new(false)),
        ContextGuard {
            limit: 0,
            ratio: 0.95,
        },
    )
}

/// Heap totals for one profiled call (see [`measure`]).
#[derive(Debug, Clone, Copy)]
pub struct Heap {
    pub allocs: u64,
    pub bytes: u64,
    pub peak: usize,
}

/// Run `f` under a fresh dhat profiler (testing mode). Only meaningful in a
/// bench binary that installs `dhat::Alloc` as its global allocator. Anything
/// built before the call is outside the window.
pub fn measure<R>(f: impl FnOnce() -> R) -> (R, Heap) {
    let _profiler = dhat::Profiler::builder().testing().build();
    let out = f();
    let s = dhat::HeapStats::get();
    (
        out,
        Heap {
            allocs: s.total_blocks,
            bytes: s.total_bytes,
            peak: s.max_bytes,
        },
    )
}

pub fn show(label: &str, h: Heap) {
    println!(
        "{label:<28} {:>9} allocs {:>10.1} KiB allocated {:>9.1} KiB peak",
        h.allocs,
        h.bytes as f64 / 1024.0,
        h.peak as f64 / 1024.0,
    );
}

pub fn request(body: serde_json::Value) -> InterceptedRequest {
    InterceptedRequest::for_pipeline(Provider::Anthropic, "/v1/messages".into(), body)
}

pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime")
}

/// The daemon's default posture: CCR armed, cache-align and normalize on,
/// ingest filter off, usage and cache stores in memory.
pub fn default_config() -> rtk_proxy::config::Config {
    let mut config = rtk_proxy::config::Config {
        bind: "127.0.0.1:0".into(),
        anthropic_upstream: "https://api.anthropic.com".into(),
        openai_upstream: "https://api.openai.com".into(),
        ccr: true,
        cache_align: true,
        normalize: true,
        engine_methods: false,
        compression: "off".into(),
        pixel_compress: Default::default(),
        relay_borrowing: true,
        db: ":memory:".into(),
        icm_db: ":memory:".into(),
        icm_ttl_secs: 0,
        upstream_timeout_secs: 0,
        upstream_retries: 0,
    };
    // The daemon keeps both SQLite files on disk, where every commit pays a disk
    // sync that `:memory:` hides. `BENCH_DB_DIR=<empty dir>` measures that cost.
    // Use a fresh directory per run: entries left by an earlier run would turn
    // "new block" writes into no-op duplicates.
    if let Some(dir) = std::env::var("BENCH_DB_DIR").ok().filter(|d| !d.is_empty()) {
        config.db = format!("{dir}/usage.db");
        config.icm_db = format!("{dir}/icm.db");
    }
    config
}

/// Serialized request bytes, as they arrive off the wire.
pub fn wire(messages: &[serde_json::Value]) -> axum::body::Bytes {
    axum::body::Bytes::from(serde_json::to_vec(&body(messages)).expect("serialize"))
}
