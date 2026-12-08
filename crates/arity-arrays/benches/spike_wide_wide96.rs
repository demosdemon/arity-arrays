//! THROWAWAY SPIKE — not for merge. The `wide96` store of `spike_wide.rs`.

#[path = "spike_wide.rs"]
mod spike;

use criterion::Criterion;
use criterion::criterion_group;
use criterion::criterion_main;

fn run(c: &mut Criterion) {
    spike::spike(c, "wide96");
}

criterion_group! {
    name = benches;
    config = spike::mode::configured_criterion();
    targets = run
}
criterion_main!(benches);
