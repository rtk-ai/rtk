//! Wall-clock cost of `IngestFilterTransform::on_request` on a growing Claude
//! Code conversation (60 exchanges, `Balanced`), measured with criterion.
//!
//! * `cold`: a history never seen before (first request of a session).
//! * `warm`: the previous turn's history resent plus ONE new exchange, which is
//!   what every later turn looks like. The new exchange is unique per
//!   iteration, so its tokenization is always included.
//!
//! Heap numbers live in `ingest_alloc.rs` (dhat distorts time, so the two are
//! separate binaries).
//!
//!   cargo bench --bench ingest_filter

mod common;

use common::*;
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use rtk_proxy::pipeline::Transform;
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// Unique suffix so no two iterations share text (and so token-cache entries).
static UNIQUE: AtomicUsize = AtomicUsize::new(0);

fn ingest_filter(c: &mut Criterion) {
    let rt = runtime();
    let f = filter();
    let mut g = c.benchmark_group("ingest_filter");
    for (name, big_every) in [("noop", 0), ("mixed", 4)] {
        g.bench_function(format!("{name}/cold"), |b| {
            b.iter_batched(
                || {
                    let tag = format!("{name}c{}", UNIQUE.fetch_add(1, Relaxed));
                    request(body(&history(&tag, 60, big_every)))
                },
                |mut req| rt.block_on(f.on_request(black_box(&mut req))),
                BatchSize::LargeInput,
            )
        });

        let tag = format!("{name}w");
        let base = history(&tag, 60, big_every);
        rt.block_on(f.on_request(&mut request(body(&base))))
            .expect("prime");
        g.bench_function(format!("{name}/warm"), |b| {
            b.iter_batched(
                || {
                    let mut h = base.clone();
                    h.extend(exchange(&tag, 1000 + UNIQUE.fetch_add(1, Relaxed), 30));
                    request(body(&h))
                },
                |mut req| rt.block_on(f.on_request(black_box(&mut req))),
                BatchSize::LargeInput,
            )
        });
    }
    g.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(20);
    targets = ingest_filter
}
criterion_main!(benches);
