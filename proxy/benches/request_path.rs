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

fn request_path(c: &mut Criterion) {
    let rt = runtime();
    let st = rt.block_on(async { AppState::new(default_config()) });
    let headers = HeaderMap::new();
    // Prove the workload exercises CCR before timing it: `apply` returns the body
    // unchanged on any failure, which would time a pass-through.
    {
        let probe = wire(&history("Bash", &format!("probe-{}", unique()), 60, 4));
        let len = probe.len();
        let applied = rt.block_on(apply(
            &st,
            Provider::Anthropic,
            "/v1/messages",
            &headers,
            probe,
        ));
        assert_ccr_compressed(&applied, len, "request_path workload");
    }
    let mut g = c.benchmark_group("forward_apply");

    g.bench_function("cold", |b| {
        b.iter_batched(
            || wire(&history("Bash", &format!("cold-{}", unique()), 60, 4)),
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

    let base = history("Bash", "w", 60, 4);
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
                h.extend(exchange("Bash", "w", 1000 + unique(), 30));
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
