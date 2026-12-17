//! Wall clock of `forward::apply` with the daemon's default chain. See
//! `request_path_alloc.rs` for the heap side.
//!
//!   cargo bench --bench request_path

mod common;

use axum::http::HeaderMap;
use common::*;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use rtk_proxy::AppState;
use rtk_proxy::forward::apply;
use rtk_proxy::model::Provider;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static UNIQUE: AtomicUsize = AtomicUsize::new(0);

fn request_path(c: &mut Criterion) {
    let rt = runtime();
    let st = rt.block_on(async { AppState::new(default_config()) });
    let headers = HeaderMap::new();
    let mut g = c.benchmark_group("forward_apply");

    g.bench_function("cold", |b| {
        b.iter_batched(
            || {
                wire(&history(
                    &format!("c{}", UNIQUE.fetch_add(1, Relaxed)),
                    60,
                    4,
                ))
            },
            |bytes| {
                rt.block_on(apply(
                    &st,
                    Provider::Anthropic,
                    "/v1/messages",
                    &headers,
                    bytes,
                ))
            },
            BatchSize::LargeInput,
        )
    });

    let base = history("w", 60, 4);
    rt.block_on(apply(
        &st,
        Provider::Anthropic,
        "/v1/messages",
        &headers,
        wire(&base),
    ));
    g.bench_function("warm", |b| {
        b.iter_batched(
            || {
                let mut h = base.clone();
                h.extend(exchange("w", 1000 + UNIQUE.fetch_add(1, Relaxed), 30));
                wire(&h)
            },
            |bytes| {
                rt.block_on(apply(
                    &st,
                    Provider::Anthropic,
                    "/v1/messages",
                    &headers,
                    bytes,
                ))
            },
            BatchSize::LargeInput,
        )
    });
    g.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(20);
    targets = request_path
}
criterion_main!(benches);
