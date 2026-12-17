//! Shared workload builders for the ingest-filter profile tests.
//! Each bench binary uses a different subset, hence the allow.
#![allow(dead_code)]

use rtk_proxy::model::{InterceptedRequest, Provider};
use rtk_proxy::pipeline::ingest_filter::IngestFilterTransform;
use rtk_proxy::pipeline::level::CompressionLevel;
use std::sync::{Arc, RwLock};

/// `n` lines of code-ish text, unique per `(seed, i)` so nothing dedups and
/// each workload starts with a cold token cache.
pub fn code(seed: &str, n: usize) -> String {
    (0..n)
        .map(|i| format!("    let value_{i} = compute(&ctx, {i}, \"{seed}-{i}\"); // step {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One user/assistant exchange: a `Read` call and its `tool_result`.
pub fn exchange(tag: &str, turn: usize, lines: usize) -> [serde_json::Value; 2] {
    let id = format!("toolu_{tag}_{turn}");
    [
        serde_json::json!({ "role": "assistant", "content": [
            { "type": "tool_use", "id": id, "name": "Read",
              "input": { "file_path": format!("/src/{tag}/{turn}.rs") } } ] }),
        serde_json::json!({ "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": id,
              "content": code(&format!("{tag}{turn}"), lines) } ] }),
    ]
}

/// `turns` exchanges; every `big_every`-th one is oversize (0 = none).
pub fn history(tag: &str, turns: usize, big_every: usize) -> Vec<serde_json::Value> {
    (0..turns)
        .flat_map(|t| {
            let big = big_every != 0 && t % big_every == 0;
            exchange(tag, t, if big { 400 } else { 30 })
        })
        .collect()
}

pub fn body(messages: &[serde_json::Value]) -> serde_json::Value {
    serde_json::json!({ "model": "claude-sonnet-4-5", "messages": messages })
}

pub fn filter() -> IngestFilterTransform {
    IngestFilterTransform::new(
        Arc::new(RwLock::new(CompressionLevel::Balanced)),
        Arc::new(RwLock::new(false)),
    )
}

pub fn request(body: serde_json::Value) -> InterceptedRequest {
    InterceptedRequest::for_pipeline(Provider::Anthropic, "/v1/messages".into(), body)
}

pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime")
}
