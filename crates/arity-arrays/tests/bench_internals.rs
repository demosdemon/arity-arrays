//! Unit tests for the shared bench support module. The `throughput` bench uses
//! `harness = false` (criterion), so its embedded `#[test]` functions would
//! never run under `cargo test`; the bench support is `#[path]`-included here
//! instead so its correctness is verified by a normal integration test target.
#![cfg(not(miri))]

#[path = "../benches/support.rs"]
mod support;

use std::collections::BTreeMap;
use std::collections::HashMap;

use arity_arrays::Arity;
use arity_arrays::Arity16;
use arity_arrays::Arity256;
use arity_arrays::FixedArray;
use arity_arrays::GappedArray;
use arity_arrays::PackedArray;
use arity_arrays::index::Niche;
use support::BenchContainer;
use support::BoxArr;
use support::ChurnOp;
use support::CollectBuild;
use support::OCC_A;
use support::OCC_B;
use support::Payload;
use support::Route;
use support::build_route;
use support::churn_len;
use support::churn_ops;
use support::masked_index;
use support::prefix_bitmap;
use support::rand_slots;

#[test]
fn masked_index_wraps_into_range() {
    // Arity16: low nibble.
    assert_eq!(masked_index::<Arity16>(17).as_usize(), 1);
    assert_eq!(masked_index::<Arity16>(15).as_usize(), 15);
    // Arity256: low byte.
    assert_eq!(masked_index::<Arity256>(256).as_usize(), 0);
    assert_eq!(masked_index::<Arity256>(255).as_usize(), 255);
}

#[test]
fn payload_fold_reads_whole_element() {
    // [0xAB; 32] folds to four identical chunks XORed → 0 for an even count.
    assert_eq!(<[u8; 32] as Payload>::make(0xAB).fold(), 0);
    // u64 folds to itself.
    assert_eq!(<u64 as Payload>::make(42).fold(), 42);
}

fn adapter_roundtrip<T: Payload + PartialEq + core::fmt::Debug, C: BenchContainer<T>>() {
    let mut c = C::fill(3); // slots 0,1,2 present
    assert_eq!(c.lookup(0), Some(&T::make(0)));
    assert_eq!(c.lookup(2), Some(&T::make(2)));
    assert_eq!(c.lookup(3), None);
    // set a new slot returns None; set a present slot returns the old value.
    assert_eq!(c.set(3, T::make(3)), None);
    assert_eq!(c.set(0, T::make(99)), Some(T::make(0)));
    // del a present slot returns it; del an absent slot returns None.
    assert_eq!(c.del(1), Some(T::make(1)));
    assert_eq!(c.del(1), None);
}

#[test]
fn adapters_behave_cell_a() {
    adapter_roundtrip::<[u8; 32], PackedArray<[u8; 32], Arity16>>();
    adapter_roundtrip::<[u8; 32], GappedArray<[u8; 32], Arity16>>();
    adapter_roundtrip::<[u8; 32], FixedArray<Option<[u8; 32]>, Arity16>>();
    adapter_roundtrip::<[u8; 32], BoxArr<[u8; 32], Arity16>>();
    adapter_roundtrip::<[u8; 32], BTreeMap<usize, [u8; 32]>>();
    adapter_roundtrip::<[u8; 32], HashMap<usize, [u8; 32]>>();
}

#[test]
fn adapters_behave_cell_b() {
    adapter_roundtrip::<u64, PackedArray<u64, Arity256>>();
    adapter_roundtrip::<u64, GappedArray<u64, Arity256>>();
    adapter_roundtrip::<u64, FixedArray<Option<u64>, Arity256>>();
    adapter_roundtrip::<u64, BoxArr<u64, Arity256>>();
    adapter_roundtrip::<u64, BTreeMap<usize, u64>>();
    adapter_roundtrip::<u64, HashMap<usize, u64>>();
}

fn collect_build_matches_fill<T, C>(n: usize)
where
    T: Payload + PartialEq + core::fmt::Debug,
    C: CollectBuild<T>,
{
    // `build_collect` must produce the same present set as `fill` for the same
    // `n`, so the `build` and `build_collect` benches time two routes to one
    // container. `n` is kept below the arity width so slot `n` is a valid
    // absent-slot probe for the bounded (masked) representations.
    let collected = C::build_collect(n);
    let filled = C::fill(n);
    for i in 0..n {
        assert_eq!(collected.lookup(i), Some(&T::make(i)), "slot {i} value");
        assert_eq!(collected.lookup(i), filled.lookup(i), "slot {i} differs");
    }
    assert_eq!(collected.lookup(n), None, "slot n must be absent");
    assert_eq!(filled.lookup(n), None, "slot n must be absent");
}

#[test]
fn collect_build_matches_fill_cell_a() {
    collect_build_matches_fill::<[u8; 32], PackedArray<[u8; 32], Arity16>>(8);
    collect_build_matches_fill::<[u8; 32], GappedArray<[u8; 32], Arity16>>(8);
    collect_build_matches_fill::<[u8; 32], BTreeMap<usize, [u8; 32]>>(8);
    collect_build_matches_fill::<[u8; 32], HashMap<usize, [u8; 32]>>(8);
}

#[test]
fn collect_build_matches_fill_cell_b() {
    collect_build_matches_fill::<u64, PackedArray<u64, Arity256>>(200);
    collect_build_matches_fill::<u64, GappedArray<u64, Arity256>>(200);
    collect_build_matches_fill::<u64, BTreeMap<usize, u64>>(200);
    collect_build_matches_fill::<u64, HashMap<usize, u64>>(200);
}

#[test]
fn fold_sums_present_values() {
    // fill(2) → values make(0), make(1); XOR fold over u64 = 0 ^ 1 = 1.
    let c = <PackedArray<u64, Arity256> as BenchContainer<u64>>::fill(2);
    assert_eq!(c.fold(), 1u64); // 0 ^ 1 = 1
}

#[test]
fn churn_ops_hold_half_occupancy() {
    // Simulate the sequence against a plain occupancy bitset and confirm it
    // never no-ops: every Remove hits a present slot, every Insert an absent
    // one, and occupancy oscillates around N/2.
    let ops = churn_ops::<Arity16>();
    let n = Arity16::LEN;
    assert_eq!(ops.len(), churn_len(n));
    let mut occupied = vec![false; n];
    for slot in occupied.iter_mut().take(n / 2) {
        *slot = true;
    }
    let mut count = n / 2;
    for (op, slot) in ops {
        assert!(slot < n);
        match op {
            ChurnOp::Remove => {
                assert!(occupied[slot], "remove must target a present slot");
                occupied[slot] = false;
                count -= 1;
            }
            ChurnOp::Insert => {
                assert!(!occupied[slot], "insert must target an absent slot");
                occupied[slot] = true;
                count += 1;
            }
        }
        assert!(
            count == n / 2 || count == n / 2 - 1,
            "occupancy stays near half"
        );
    }
}

#[test]
fn rand_slots_are_deterministic_and_in_range() {
    let first = rand_slots(4, 16);
    let second = rand_slots(4, 16);
    assert_eq!(
        first, second,
        "same range must yield the same deterministic sequence"
    );
    // The length needs no assertion: `rand_slots` returns
    // `[usize; RAND_SEQ_LEN]`, so the type carries it.
    assert!(
        first.iter().all(|&s| (4..16).contains(&s)),
        "every drawn slot must lie in [4, 16)"
    );
    // A non-trivial range must actually vary, not collapse to a constant.
    let distinct: std::collections::BTreeSet<usize> = first.iter().copied().collect();
    assert!(
        distinct.len() > 1,
        "sequence must vary across a 12-wide range"
    );
}

#[test]
fn bench_container_names_are_unique_and_nonempty() {
    // Every benched subject must have a distinct, non-empty NAME so the
    // criterion id path stays unambiguous. Listed per cell exactly as the
    // throughput bench sweeps them.
    let cell_a = [
        <PackedArray<[u8; 32], Arity16> as BenchContainer<[u8; 32]>>::NAME,
        <GappedArray<[u8; 32], Arity16> as BenchContainer<[u8; 32]>>::NAME,
        <FixedArray<Option<[u8; 32]>, Arity16> as BenchContainer<[u8; 32]>>::NAME,
        <BoxArr<[u8; 32], Arity16> as BenchContainer<[u8; 32]>>::NAME,
        <BTreeMap<usize, [u8; 32]> as BenchContainer<[u8; 32]>>::NAME,
        <HashMap<usize, [u8; 32]> as BenchContainer<[u8; 32]>>::NAME,
    ];
    for name in cell_a {
        assert!(!name.is_empty(), "NAME must be non-empty");
    }
    let mut deduped = cell_a.to_vec();
    deduped.sort_unstable();
    deduped.dedup();
    assert_eq!(
        deduped.len(),
        cell_a.len(),
        "NAMEs must be unique within a cell"
    );
}

fn routes_agree<T, A>(n: usize)
where
    T: Payload + PartialEq + core::fmt::Debug,
    A: Arity,
{
    // Every route must build the same array, so the `construct` benches
    // compare cost for one result. Check the `collect` array's contents
    // directly, so a defect shared by every route cannot pass, then compare
    // the other routes against it.
    let expected = build_route::<T, A>(Route::Collect, n, prefix_bitmap::<A>(n));
    assert_eq!(expected.count(), n, "collect route count at n = {n}");
    for i in 0..n {
        assert_eq!(
            expected.get(masked_index::<A>(i)),
            Some(&T::make(i)),
            "collect route slot {i} at n = {n}"
        );
    }
    for route in Route::ALL.into_iter().filter(|&r| r != Route::Collect) {
        let built = build_route::<T, A>(route, n, prefix_bitmap::<A>(n));
        assert_eq!(built.count(), n, "{} route count at n = {n}", route.name());
        assert_eq!(built, expected, "{} route differs at n = {n}", route.name());
    }
}

#[test]
fn construct_routes_build_identical_arrays() {
    for &n in OCC_A {
        routes_agree::<[u8; 32], Arity16>(n);
    }
    for &n in OCC_B {
        routes_agree::<u64, Arity256>(n);
    }
    // Pin the route labels: they form the criterion id segment recorded in
    // captures and carried by xtask's `BenchId::Construct`.
    assert_eq!(Route::ALL.map(Route::name), [
        "collect",
        "insert",
        "builder",
        "from_bitmap_fn"
    ]);
    assert_eq!(prefix_bitmap::<Arity256>(256).count_ones(), 256);
}
