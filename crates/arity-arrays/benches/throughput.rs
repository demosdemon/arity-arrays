//! Throughput benchmarks for `PackedArray` against the alternatives a consumer
//! would otherwise reach for. The bench bodies build on the shared support
//! module, which the `bench_internals` integration test also includes and
//! unit-tests.

#[path = "bench_mode.rs"]
mod mode;
#[path = "support.rs"]
mod support;

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::hint::black_box;

use arity_arrays::Arity;
use arity_arrays::Arity16;
use arity_arrays::Arity256;
use arity_arrays::FixedArray;
use arity_arrays::GappedArray;
use arity_arrays::PackedArray;
use criterion::BatchSize;
use criterion::BenchmarkId;
use criterion::Criterion;
use criterion::criterion_group;
use criterion::criterion_main;
use mode::configured_criterion;
use support::BenchContainer;
use support::BoxArr;
use support::ChurnOp;
use support::CollectBuild;
use support::OCC_A;
use support::OCC_B;
use support::Payload;
use support::RAND_SEQ_LEN;
use support::Route;
use support::build_route;
use support::churn_ops;
use support::prefix_bitmap;
use support::rand_slots;

// get_miss / insert_new need an absent slot, so they exclude the full point.
// The trailing non-power-of-two point (`12`, `192`) leaves spare capacity for
// GappedArray (`pow2_cap_for` rounds it up: cap 16 / 256), so the timed insert
// exercises the common hole-fill/shift path instead of only the grow branch the
// power-of-two points force. It is the sweep maximum, so the summary table
// reports the steady-state cost; the power-of-two points keep the grow path in
// the per-occupancy charts.
const OCC_A_PARTIAL: &[usize] = &[1, 4, 8, 12];
const OCC_B_PARTIAL: &[usize] = &[1, 16, 64, 128, 192];

// Present mid-rank slot: slots 0..occupancy are contiguous, so rank == slot and
// the mid-rank element is at slot occupancy/2.
const fn hit_index(occupancy: usize) -> usize {
    occupancy / 2
}
// First slot `fill` did not populate.
const fn miss_index(occupancy: usize) -> usize {
    occupancy
}

/// Registers the six single-op benches for one cell. `$cell` is the id-path
/// cell segment, `$ty` the payload, `$occ`/`$occ_partial` the occupancy slices,
/// and the trailing list the concrete container types swept.
macro_rules! single_op_benches {
    ($fn:ident, $cell:literal, $ty:ty, $occ:expr, $occ_partial:expr, [$($ctype:ty),+ $(,)?]) => {
        fn $fn(c: &mut Criterion) {
            {
                let mut g = c.benchmark_group(concat!("throughput/", $cell, "/get_hit"));
                $( for &occ in $occ {
                    let cont = <$ctype as BenchContainer<$ty>>::fill(occ);
                    let target = hit_index(occ);
                    g.bench_with_input(
                        BenchmarkId::new(<$ctype as BenchContainer<$ty>>::NAME, occ),
                        &occ,
                        |b, _| b.iter(|| black_box(cont.lookup(black_box(target)))),
                    );
                } )+
                g.finish();
            }
            {
                let mut g = c.benchmark_group(concat!("throughput/", $cell, "/get_miss"));
                $( for &occ in $occ_partial {
                    let cont = <$ctype as BenchContainer<$ty>>::fill(occ);
                    let target = miss_index(occ);
                    g.bench_with_input(
                        BenchmarkId::new(<$ctype as BenchContainer<$ty>>::NAME, occ),
                        &occ,
                        |b, _| b.iter(|| black_box(cont.lookup(black_box(target)))),
                    );
                } )+
                g.finish();
            }
            {
                let mut g = c.benchmark_group(concat!("throughput/", $cell, "/insert_replace"));
                $( for &occ in $occ {
                    let target = hit_index(occ);
                    g.bench_with_input(
                        BenchmarkId::new(<$ctype as BenchContainer<$ty>>::NAME, occ),
                        &occ,
                        |b, _| b.iter_batched_ref(
                            || <$ctype as BenchContainer<$ty>>::fill(occ),
                            |cont| black_box(cont.set(target, <$ty as Payload>::make(target))),
                            BatchSize::SmallInput,
                        ),
                    );
                } )+
                g.finish();
            }
            {
                let mut g = c.benchmark_group(concat!("throughput/", $cell, "/insert_new"));
                $( for &occ in $occ_partial {
                    let target = miss_index(occ);
                    g.bench_with_input(
                        BenchmarkId::new(<$ctype as BenchContainer<$ty>>::NAME, occ),
                        &occ,
                        |b, _| b.iter_batched_ref(
                            || <$ctype as BenchContainer<$ty>>::fill(occ),
                            |cont| black_box(cont.set(target, <$ty as Payload>::make(target))),
                            BatchSize::SmallInput,
                        ),
                    );
                } )+
                g.finish();
            }
            {
                let mut g = c.benchmark_group(concat!("throughput/", $cell, "/remove"));
                $( for &occ in $occ {
                    let target = hit_index(occ);
                    g.bench_with_input(
                        BenchmarkId::new(<$ctype as BenchContainer<$ty>>::NAME, occ),
                        &occ,
                        |b, _| b.iter_batched_ref(
                            || <$ctype as BenchContainer<$ty>>::fill(occ),
                            |cont| black_box(cont.del(target)),
                            BatchSize::SmallInput,
                        ),
                    );
                } )+
                g.finish();
            }
            {
                let mut g = c.benchmark_group(concat!("throughput/", $cell, "/iter_present"));
                $( for &occ in $occ {
                    let cont = <$ctype as BenchContainer<$ty>>::fill(occ);
                    g.bench_with_input(
                        BenchmarkId::new(<$ctype as BenchContainer<$ty>>::NAME, occ),
                        &occ,
                        |b, _| b.iter(|| black_box(black_box(&cont).fold())),
                    );
                } )+
                g.finish();
            }
        }
    };
}

/// Registers the two randomized-index get benches for one cell under
/// `throughput/<cell>/<op>`. Separate from `single_op_benches!` so neither
/// generated function trips `clippy::too_many_lines`. `$arity` bounds the
/// absent-slot range; the remaining parameters mirror `single_op_benches!`.
///
/// Unlike `get_hit`/`get_miss`, which probe one fixed slot every iteration,
/// these advance a cursor through a precomputed pseudo-random slot sequence, so
/// the branch predictor and cache cannot learn the access pattern.
macro_rules! single_op_rand_benches {
    ($fn:ident, $cell:literal, $ty:ty, $arity:ty, $occ:expr, $occ_partial:expr, [$($ctype:ty),+ $(,)?]) => {
        fn $fn(c: &mut Criterion) {
            {
                let mut g = c.benchmark_group(concat!("throughput/", $cell, "/get_hit_rand"));
                $( for &occ in $occ {
                    let cont = <$ctype as BenchContainer<$ty>>::fill(occ);
                    // Present slots are 0..occ; probe an unpredictable one each
                    // iteration instead of a fixed target, so the numbers reflect
                    // realistic (branch/cache-unfavorable) access.
                    let slots = rand_slots(0, occ);
                    g.bench_with_input(
                        BenchmarkId::new(<$ctype as BenchContainer<$ty>>::NAME, occ),
                        &occ,
                        |b, _| {
                            let mut cursor = 0usize;
                            b.iter(|| {
                                let target = slots[cursor & (RAND_SEQ_LEN - 1)];
                                cursor = cursor.wrapping_add(1);
                                black_box(cont.lookup(black_box(target)))
                            })
                        },
                    );
                } )+
                g.finish();
            }
            {
                let mut g = c.benchmark_group(concat!("throughput/", $cell, "/get_miss_rand"));
                let cap = <$arity as Arity>::LEN;
                $( for &occ in $occ_partial {
                    let cont = <$ctype as BenchContainer<$ty>>::fill(occ);
                    // Absent slots are [occ, cap); probe an unpredictable one each
                    // iteration.
                    let slots = rand_slots(occ, cap);
                    g.bench_with_input(
                        BenchmarkId::new(<$ctype as BenchContainer<$ty>>::NAME, occ),
                        &occ,
                        |b, _| {
                            let mut cursor = 0usize;
                            b.iter(|| {
                                let target = slots[cursor & (RAND_SEQ_LEN - 1)];
                                cursor = cursor.wrapping_add(1);
                                black_box(cont.lookup(black_box(target)))
                            })
                        },
                    );
                } )+
                g.finish();
            }
        }
    };
}

single_op_benches!(
    single_cell_a, "cell_a", [u8; 32], OCC_A, OCC_A_PARTIAL,
    [
        PackedArray<[u8; 32], Arity16>,
        GappedArray<[u8; 32], Arity16>,
        FixedArray<Option<[u8; 32]>, Arity16>,
        BoxArr<[u8; 32], Arity16>,
        BTreeMap<usize, [u8; 32]>,
        HashMap<usize, [u8; 32]>,
    ]
);

single_op_benches!(
    single_cell_b, "cell_b", u64, OCC_B, OCC_B_PARTIAL,
    [
        PackedArray<u64, Arity256>,
        GappedArray<u64, Arity256>,
        FixedArray<Option<u64>, Arity256>,
        BoxArr<u64, Arity256>,
        BTreeMap<usize, u64>,
        HashMap<usize, u64>,
    ]
);

single_op_rand_benches!(
    rand_cell_a, "cell_a", [u8; 32], Arity16, OCC_A, OCC_A_PARTIAL,
    [
        PackedArray<[u8; 32], Arity16>,
        GappedArray<[u8; 32], Arity16>,
        FixedArray<Option<[u8; 32]>, Arity16>,
        BoxArr<[u8; 32], Arity16>,
        BTreeMap<usize, [u8; 32]>,
        HashMap<usize, [u8; 32]>,
    ]
);

single_op_rand_benches!(
    rand_cell_b, "cell_b", u64, Arity256, OCC_B, OCC_B_PARTIAL,
    [
        PackedArray<u64, Arity256>,
        GappedArray<u64, Arity256>,
        FixedArray<Option<u64>, Arity256>,
        BoxArr<u64, Arity256>,
        BTreeMap<usize, u64>,
        HashMap<usize, u64>,
    ]
);

/// Registers `build` and `churn` for one cell under `throughput/<cell>/<op>`,
/// with no occupancy parameter (the macro sweeps the full arity).
macro_rules! workload_benches {
    ($fn:ident, $cell:literal, $ty:ty, $arity:ty, [$($ctype:ty),+ $(,)?]) => {
        fn $fn(c: &mut Criterion) {
            {
                let mut g = c.benchmark_group(concat!("throughput/", $cell, "/build"));
                let n = <$arity as Arity>::LEN;
                $(
                    // bench_function (no parameter) so the id is the exact
                    // four-segment `throughput/<cell>/build/<NAME>`. Using
                    // BenchmarkId::new(NAME, "") would append an empty segment.
                    g.bench_function(<$ctype as BenchContainer<$ty>>::NAME, |b| {
                        b.iter_with_large_drop(|| {
                            let mut cont = <$ctype as BenchContainer<$ty>>::empty();
                            for i in 0..n {
                                cont.set(i, <$ty as Payload>::make(i));
                            }
                            cont
                        })
                    });
                )+
                g.finish();
            }
            {
                let mut g = c.benchmark_group(concat!("throughput/", $cell, "/churn"));
                let ops = churn_ops::<$arity>();
                let half = <$arity as Arity>::LEN / 2;
                $(
                    g.bench_function(<$ctype as BenchContainer<$ty>>::NAME, |b| {
                        b.iter_batched(
                            || <$ctype as BenchContainer<$ty>>::fill(half),
                            |mut cont| {
                                for &(op, slot) in &ops {
                                    match op {
                                        ChurnOp::Remove => { black_box(cont.del(slot)); }
                                        ChurnOp::Insert => {
                                            black_box(cont.set(slot, <$ty as Payload>::make(slot)));
                                        }
                                    }
                                }
                                cont
                            },
                            BatchSize::SmallInput,
                        )
                    });
                )+
                g.finish();
            }
        }
    };
}

workload_benches!(
    workload_cell_a, "cell_a", [u8; 32], Arity16,
    [
        PackedArray<[u8; 32], Arity16>,
        GappedArray<[u8; 32], Arity16>,
        FixedArray<Option<[u8; 32]>, Arity16>,
        BoxArr<[u8; 32], Arity16>,
        BTreeMap<usize, [u8; 32]>,
        HashMap<usize, [u8; 32]>,
    ]
);

workload_benches!(
    workload_cell_b, "cell_b", u64, Arity256,
    [
        PackedArray<u64, Arity256>,
        GappedArray<u64, Arity256>,
        FixedArray<Option<u64>, Arity256>,
        BoxArr<u64, Arity256>,
        BTreeMap<usize, u64>,
        HashMap<usize, u64>,
    ]
);

/// Registers `build_collect` for one cell under
/// `throughput/<cell>/build_collect`: the same full-arity construction the
/// `build` group measures, but via the `FromIterator`/`collect` fast path the
/// sparse types' docs recommend over repeated `insert`. Swept only over the
/// representations that provide a bulk constructor — the sparse arrays and the
/// maps; `BoxArr` and `FixedArray<Option<T>>` have none, so they are absent
/// from the type list (and render as `–` in the workload table beside `build`).
macro_rules! build_collect_benches {
    ($fn:ident, $cell:literal, $ty:ty, $arity:ty, [$($ctype:ty),+ $(,)?]) => {
        fn $fn(c: &mut Criterion) {
            let mut g = c.benchmark_group(concat!("throughput/", $cell, "/build_collect"));
            let n = <$arity as Arity>::LEN;
            $(
                // bench_function (no parameter) so the id is the exact
                // four-segment `throughput/<cell>/build_collect/<NAME>`, matching
                // the sibling `build` group the workload table sets it beside.
                g.bench_function(<$ctype as BenchContainer<$ty>>::NAME, |b| {
                    b.iter_with_large_drop(|| {
                        <$ctype as CollectBuild<$ty>>::build_collect(black_box(n))
                    })
                });
            )+
            g.finish();
        }
    };
}

build_collect_benches!(
    build_collect_cell_a, "cell_a", [u8; 32], Arity16,
    [
        PackedArray<[u8; 32], Arity16>,
        GappedArray<[u8; 32], Arity16>,
        BTreeMap<usize, [u8; 32]>,
        HashMap<usize, [u8; 32]>,
    ]
);

build_collect_benches!(
    build_collect_cell_b, "cell_b", u64, Arity256,
    [
        PackedArray<u64, Arity256>,
        GappedArray<u64, Arity256>,
        BTreeMap<usize, u64>,
        HashMap<usize, u64>,
    ]
);

/// pack/unpack between a populated `FixedArray` and a `PackedArray`, swept by
/// occupancy per cell, under `throughput/convert/<op>`.
fn convert(c: &mut Criterion) {
    {
        let mut g = c.benchmark_group("throughput/convert/pack");
        for &occ in OCC_A {
            let src =
                <FixedArray<Option<[u8; 32]>, Arity16> as BenchContainer<[u8; 32]>>::fill(occ);
            g.bench_with_input(BenchmarkId::new("cell_a", occ), &occ, |b, _| {
                b.iter_with_large_drop(|| PackedArray::from(black_box(&src)));
            });
        }
        for &occ in OCC_B {
            let src = <FixedArray<Option<u64>, Arity256> as BenchContainer<u64>>::fill(occ);
            g.bench_with_input(BenchmarkId::new("cell_b", occ), &occ, |b, _| {
                b.iter_with_large_drop(|| PackedArray::from(black_box(&src)));
            });
        }
        g.finish();
    }
    {
        let mut g = c.benchmark_group("throughput/convert/unpack");
        for &occ in OCC_A {
            let src = <PackedArray<[u8; 32], Arity16> as BenchContainer<[u8; 32]>>::fill(occ);
            g.bench_with_input(BenchmarkId::new("cell_a", occ), &occ, |b, _| {
                b.iter_with_large_drop(|| {
                    FixedArray::<Option<[u8; 32]>, Arity16>::from(black_box(&src))
                });
            });
        }
        for &occ in OCC_B {
            let src = <PackedArray<u64, Arity256> as BenchContainer<u64>>::fill(occ);
            g.bench_with_input(BenchmarkId::new("cell_b", occ), &occ, |b, _| {
                b.iter_with_large_drop(|| {
                    FixedArray::<Option<u64>, Arity256>::from(black_box(&src))
                });
            });
        }
        g.finish();
    }
}

/// Four routes to the same `PackedArray` (slots `0..occ` present), swept by
/// occupancy per cell under `throughput/construct/<route>/<cell>/<occ>`. The
/// `from_bitmap_fn` route's bitmap is built outside the timed closure, because
/// that route's caller already holds one; the `builder` route assembles its
/// own bitmap through `push`, inside the timing.
fn construct(c: &mut Criterion) {
    let mut g = c.benchmark_group("throughput/construct");
    for &occ in OCC_A {
        let bm = prefix_bitmap::<Arity16>(occ);
        for route in Route::ALL {
            g.bench_with_input(
                BenchmarkId::new(route.name(), format!("cell_a/{occ}")),
                &occ,
                |b, &occ| {
                    b.iter_with_large_drop(|| {
                        build_route::<[u8; 32], Arity16>(route, black_box(occ), black_box(bm))
                    });
                },
            );
        }
    }
    for &occ in OCC_B {
        let bm = prefix_bitmap::<Arity256>(occ);
        for route in Route::ALL {
            g.bench_with_input(
                BenchmarkId::new(route.name(), format!("cell_b/{occ}")),
                &occ,
                |b, &occ| {
                    b.iter_with_large_drop(|| {
                        build_route::<u64, Arity256>(route, black_box(occ), black_box(bm))
                    });
                },
            );
        }
    }
    g.finish();
}

criterion_group!(
    name = benches;
    config = configured_criterion();
    targets = single_cell_a, single_cell_b, rand_cell_a, rand_cell_b,
              workload_cell_a, workload_cell_b,
              build_collect_cell_a, build_collect_cell_b, convert, construct
);
criterion_main!(benches);
