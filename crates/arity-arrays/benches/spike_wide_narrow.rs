//! THROWAWAY SPIKE — not for merge. The `narrow` store of `spike_wide.rs`.

#[path = "spike_wide.rs"]
mod spike;

use criterion::Criterion;
use criterion::criterion_group;
use criterion::criterion_main;

fn run(c: &mut Criterion) {
    spike::spike(c, "narrow");
}

criterion_group! {
    name = benches;
    config = spike::mode::configured_criterion();
    targets = run
}
criterion_main!(benches);
