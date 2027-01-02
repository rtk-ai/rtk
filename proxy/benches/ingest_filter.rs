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

fn ingest_filter(c: &mut Criterion) {
    let rt = runtime();
    let f = filter();
    let mut g = c.benchmark_group("ingest_filter");
    for (name, big_every) in [("noop", 0), ("mixed", 4)] {
        g.bench_function(format!("{name}/cold"), |b| {
            b.iter_batched_ref(
                || {
                    let tag = format!("{name}-cold-{}", unique());
                    request(body(&history("Read", &tag, 60, big_every)))
                },
                |req| rt.block_on(f.on_request(black_box(req))),
                BatchSize::LargeInput,
            )
        });

        let tag = format!("{name}-warm");
        let base = history("Read", &tag, 60, big_every);
        rt.block_on(f.on_request(&mut request(body(&base))))
            .expect("prime");
        g.bench_function(format!("{name}/warm"), |b| {
            b.iter_batched_ref(
                || {
                    let mut h = base.clone();
                    h.extend(exchange("Read", &tag, 1000 + unique(), 30));
                    request(body(&h))
                },
                |req| rt.block_on(f.on_request(black_box(req))),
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
