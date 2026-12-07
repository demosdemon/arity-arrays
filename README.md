# arity-arrays

Fixed-arity array storage indexed by bounds-check-free niche integers, with a
compact heap-packed sparse representation. Three small, `no_std` crates.

This workspace generalizes the hexary (16-ary) trie child-storage layout
introduced in [`ava-labs/firewood#2100`](https://github.com/ava-labs/firewood/pull/2100),
extending its single 16-wide layout to arbitrary power-of-two arities `N ∈ {8, 16, 32, 64, 128, 256}`.
Firewood's `main` branch now depends on `arity-arrays` directly (at `Arity16`)
in place of that in-tree implementation.

## Three representations

A branch node stores its children in a fixed array indexed by a small integer.
Three layouts are provided:

- **Full-width** (`FixedArray<T, A>`) — one slot per index, every slot
  materialized. Cheap random access, fixed size regardless of occupancy.
- **Packed** (`PackedArray<T, A>`) — only the present entries stored, addressed by
  a bitmap via rank-select. Pointer-sized (and zero-heap) when empty; heap cost
  proportional to occupancy.
- **Gapped** (`GappedArray<T, A>`) — heap-backed with spare capacity kept at a
  geometric (power-of-two) size and gaps between elements so deletes are always
  move-free and inserts minimize moves. It is the write-throughput corner: it
  trades memory for lower mutation cost.

The packed form is the memory-amplification mitigation from firewood#2100: a
16-slot `FixedArray<Option<[u8; 32]>>` occupies a constant **528 bytes**
regardless of how many slots are filled, while `PackedArray` costs one pointer
when empty and `bitmap + occupancy × size_of::<T>` (plus header padding) when
populated. Exact figures (handle + heap), computed by `cargo test --test
memory_report`:

### Cell A — Arity16 + [u8; 32]

| occupancy | `PackedArray` | `GappedArray` | `FixedArray` | `Box<[Option<T>]>` |
|----------:|------------:|------------:|-----------:|-----------------:|
| 0 | 8 | 8 | 528 | 544 |
| 1 | 42 | 46 | 528 | 544 |
| 4 | 138 | 142 | 528 | 544 |
| 8 | 266 | 270 | 528 | 544 |
| 16 | 522 | 526 | 528 | 544 |

All three rely on a **niche integer index** — a small type whose value is statically
known to be in `0..N`, which (a) makes `Option<Index>` one byte via niche
optimization and (b) lets the compiler elide bounds checks when indexing.

## Arity → index → bitmap

Each arity wires a niche index type to a bitmap backing of matching width:

| Arity `N` | Index type | `Option<Index>` | Bitmap backing |
| --------: | ---------- | --------------- | -------------- |
|         8 | `U3`       | 1 byte          | `u8`           |
|        16 | `U4`       | 1 byte          | `u16`          |
|        32 | `U5`       | 1 byte          | `u32`          |
|        64 | `U6`       | 1 byte          | `u64`          |
|       128 | `U7`       | 1 byte          | `u128`         |
|       256 | `u8`       | 2 bytes¹        | `U256`         |

¹ Arity-256 uses the native `u8` as its index. `u8`'s maximum (255) is already
`< 256`, so indexing a 256-element array elides the bounds check without a custom
type; `Option<u8>` is 2 bytes, but no `Option<u8>` is stored on a hot path, so
this costs nothing in practice.

The wiring is a compile-time guarantee: for every arity,
`Index::COUNT == LEN == Bitmap::WIDTH`.

## Throughput benchmarks

`just bench` runs both criterion benches via `cargo-criterion` (`cargo criterion
-p arity-arrays`; pass criterion args after `--`, e.g. `just bench --
--sample-size 50`). Export a run with `just bench-export <label>` and regenerate
the comparison tables below plus the SVG charts in `docs/bench/` with `just
bench-charts <label>`. `just bench-lto <args>` (e.g. `just bench-lto --save-baseline lto`) builds and
runs the throughput bench under the opt-in `lto-probe` profile; see
`crates/arity-arrays/README.md`'s Performance section for the codegen finding on
the hot `get` path.

`just bench-ab` measures what that profile actually buys. `lto-probe` moves two
knobs at once — `lto = "fat"` *and* `codegen-units = 1` — so comparing it against
the default profile cannot attribute a delta to link-time optimization;
`codegen-units = 1` is a sizeable effect on its own. The recipe adds a third arm
that moves only `codegen-units`, then runs all three interleaved as a palindrome
(`A B C C B A`) so that every arm shares the run's centroid and slow linear
thermal drift cancels within each pairwise differential. It reports three
contrasts — codegen-units alone, LTO's marginal effect, and the two combined —
and `--update-docs` republishes the tables below and the `docs/bench/` SVGs from
the default-profile arm. See `scripts/bench-ab.sh` for the full rationale.

Pull requests get an automatic quick A/B comparison (base vs head, same runner) in the
job summary of their "Bench compare (PR)" check. Every push to `main` runs a
full-precision comparison against the previous commit, and the "Bench compare (manual)"
workflow's `workflow_dispatch` inputs trigger an ad-hoc comparison between any two refs.
None of these commit anything — see `.github/workflows/bench-compare.yml`. Compare two
local captures the same way with `just bench-compare <run> <baseline>`.

Medians below were captured on an AWS Graviton5 CPU (EC2 `c9g.4xlarge`); absolute
nanoseconds are machine-specific, but the comparison between representations — and
against `usize`-keyed `BTreeMap`/`HashMap` — is the durable signal:

In the tables, `BoxArr` is a naive `Box<[Option<T>]>` baseline; the `*Store` rows
pair each representation (and a `BTreeMap` baseline) with a trie fixture; and the
trie shapes are Chain (deep), Bushy (broad), and Realistic (tapered).

> [!NOTE]
> Sub-10 ns single points sit near criterion's measurement floor, and the fast
> `BENCH_MODE=quick` configuration used for quick CI comparisons
> (`sample_size = 10`) widens their confidence intervals further. Do not gate a regression or make a
> fine-grained ranking claim on a single-digit-nanosecond delta without first
> re-running that specific group at criterion defaults. The coarse multi-×
> differences between representations sit well above this noise floor and are the
> durable signal.

> [!NOTE]
> `get_hit`/`get_miss` probe a fixed slot every iteration, so their numbers
> reflect a fully branch-predicted, L1-resident load — best case. The
> `get_hit_rand`/`get_miss_rand` variants probe a pseudo-random slot each
> iteration; the accessed working set is small enough to stay L1-resident
> regardless of access order, so their higher latency isolates the realistic
> branch-unfavorable cost — a mispredicted branch and a serialized dependent
> load on the index before the payload access — rather than a cache effect.
> Relative ranking between representations holds in both — every container
> gets the same treatment — but the fixed-slot absolutes understate real-world
> latency.

<!-- bench:start -->
**Cell A (Arity16) single-op (median ns)**

| op | occ | BTreeMap | BoxArr | FixedArray | GappedArray | HashMap | PackedArray |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `get_hit` | 16 | 2.43 | 0.87 | 0.86 | 5.20 | 9.97 | 0.91 |
| `get_hit_rand` | 16 | 4.04 | 1.96 | 1.97 | 17.99 | 10.38 | 1.93 |
| `get_miss` | 12 | 5.16 | 0.87 | 0.86 | 0.61 | 8.36 | 0.47 |
| `get_miss_rand` | 12 | 4.90 | 1.96 | 1.97 | 1.83 | 9.00 | 1.83 |
| `insert_new` | 12 | 14.29 | 4.01 | 3.60 | 15.32 | 17.73 | 30.55 |
| `insert_replace` | 16 | 12.47 | 3.96 | 3.60 | 8.95 | 23.69 | 7.66 |
| `iter_present` | 16 | 13.75 | 9.10 | 9.10 | 15.22 | 15.80 | 11.00 |
| `remove` | 16 | 22.52 | 3.62 | 3.29 | 7.51 | 25.89 | 32.21 |

**Cell A (Arity16) workload (median ns)**

| op | BTreeMap | BoxArr | FixedArray | GappedArray | HashMap | PackedArray |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `build` | 170.19 | 24.97 | 34.84 | 309.83 | 628.83 | 294.50 |
| `build_collect` | 160.34 | – | – | 78.87 | 247.20 | 47.77 |
| `churn` | 3212.39 | 579.48 | 626.41 | 4180.45 | 3996.62 | 4628.75 |

**Cell B (Arity256) single-op (median ns)**

| op | occ | BTreeMap | BoxArr | FixedArray | GappedArray | HashMap | PackedArray |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `get_hit` | 256 | 6.63 | 0.79 | 0.78 | 22.32 | 9.69 | 3.33 |
| `get_hit_rand` | 256 | 9.62 | 1.88 | 1.86 | 23.18 | 10.16 | 4.69 |
| `get_miss` | 192 | 10.85 | 0.79 | 0.78 | 1.73 | 8.35 | 1.22 |
| `get_miss_rand` | 192 | 15.60 | 1.88 | 1.85 | 2.07 | 9.58 | 1.98 |
| `insert_new` | 192 | 27.31 | 3.25 | 4.08 | 54.47 | 24.38 | 60.52 |
| `insert_replace` | 256 | 15.94 | 2.93 | 3.99 | 24.64 | 23.88 | 5.57 |
| `iter_present` | 256 | 192.16 | 69.68 | 101.13 | 762.64 | 204.18 | 472.32 |
| `remove` | 256 | 20.57 | 3.34 | 4.13 | 26.07 | 26.29 | 56.00 |

**Cell B (Arity256) workload (median ns)**

| op | BTreeMap | BoxArr | FixedArray | GappedArray | HashMap | PackedArray |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `build` | 4251.62 | 183.87 | 198.63 | 14799.13 | 9450.21 | 10379.05 |
| `build_collect` | 862.35 | – | – | 1379.12 | 3225.85 | 760.45 |
| `churn` | 34730.98 | 1304.31 | 1745.90 | 108149.25 | 40579.30 | 79681.89 |

**Conversion (median ns, max occupancy)**

| op | cell_a | cell_b |
| :--- | ---: | ---: |
| `pack` | 33.76 | 551.69 |
| `unpack` | 36.35 | 631.21 |

**Trie arity16 clone (median ns)**

| store | Bushy | Chain | Realistic |
| :--- | ---: | ---: | ---: |
| `BTreeStore` | 343400.77 | 15878.79 | 1077248.49 |
| `FixedStore` | 440922.93 | 10495.34 | 1229972.51 |
| `GappedStore` | 281463.89 | 5978.58 | 431216.35 |
| `PackedStore` | 288454.63 | 6049.09 | 423722.80 |

**Trie arity16 drop (median ns)**

| store | Bushy | Chain | Realistic |
| :--- | ---: | ---: | ---: |
| `BTreeStore` | 166638.00 | 5763.45 | 439726.62 |
| `FixedStore` | 280794.71 | 4475.14 | 372563.04 |
| `GappedStore` | 174171.47 | 4796.91 | 324860.06 |
| `PackedStore` | 177462.55 | 4769.38 | 318715.69 |

**Trie arity256 clone (median ns)**

| store | Bushy | Chain | Realistic |
| :--- | ---: | ---: | ---: |
| `BTreeStore` | 336325.64 | 6202.66 | 783944.26 |
| `FixedStore` | 7373108.17 | 93490.28 | 10341501.12 |
| `GappedStore` | 395751.73 | 3995.44 | 646537.72 |
| `PackedStore` | 310611.78 | 2979.60 | 457019.27 |

**Trie arity256 drop (median ns)**

| store | Bushy | Chain | Realistic |
| :--- | ---: | ---: | ---: |
| `BTreeStore` | 168513.24 | 2750.02 | 357242.75 |
| `FixedStore` | 1704147.55 | 8853.97 | 2396103.00 |
| `GappedStore` | 175211.14 | 2869.04 | 351831.22 |
| `PackedStore` | 174707.86 | 2331.80 | 289414.77 |


<!-- bench:end -->

`GappedArray` makes single-op deletes and gap-filling inserts cheap — deletes
never move elements, and an insert fills a nearby gap — at the cost of reads and
memory. Against `PackedArray`: `remove` is ~4× faster and `insert_new` ~2.4×
faster at Arity16 (`remove` ~2× faster, `insert_new` about even at Arity256).
But `get_hit` is ~6× slower at Arity16 and ~7× slower at Arity256 (it scans
past gaps), and on the aggregate build/churn workloads it runs ~15-70% slower. Reach for it when deletes
dominate; `PackedArray` is the better default.

> [!NOTE]
> The `remove`/`insert_*` single-op benches build a fresh container per iteration
> outside the timed region (`iter_batched_ref`) and drop it outside the timed
> region too, so each sample times only the operation, not container teardown.
> Earlier revisions dropped the container in-region, which taxed the heap-backed
> representations (Packed/Gapped/maps) asymmetrically against inline `FixedArray`.

A second bench, `cargo bench -p arity-arrays --bench trie`, measures recursive
`Clone` and `Drop` of a compressed-trie fixture whose children array is each
representation, with non-plain-old-data (non-POD) node contents (`Edge` children
owning a `Box`/`Arc` subtree, plus a boxed value). It isolates the per-element
clone/drop cost — where `FixedArray` touches all `A::LEN` slots per node,
`PackedArray` pays per live child, and `GappedArray` pays for its power-of-two
capacity (≥ the live count) — across Chain (deep), Bushy (broad), and Realistic
(tapered) shapes.

## Crates

In dependency order:

| Crate | Purpose |
| :--- | :--- |
| [`arity-index`](crates/arity-index) | Bounds-check-free niche integer index types (`U3`–`U7`, and `u8` for arity-256) with double-ended range iterators. A small, contained `unsafe` surface (niche constructors and range-iterator internals). No `alloc`. |
| [`arity-bitmap`](crates/arity-bitmap) | Fixed-width bitmaps (`u8`–`u128`, `U256`) indexed by the niche integers, with a double-ended set-bit iterator. **No `unsafe` operations** (`#![deny(unsafe_code)]`; its only `unsafe` is an audited private `unsafe impl` contract marker). No `alloc`. |
| [`arity-arrays`](crates/arity-arrays) | `FixedArray`, `PackedArray`, and `GappedArray` over the sealed `Arity` trait. The only crate that needs `alloc`; carries `unsafe` for all three representations — bounds-check-elided indexing in `FixedArray`, and the heap layouts of `PackedArray` and `GappedArray` — as does `arity-index`, for its niche/range internals. |
| [`arity-tries`](crates/arity-tries) | Path-compressed tries over the three arrays, generic over the node store and the hash scheme. No walk recurses on the call stack. Carries `unsafe` behind two invariants: the raw-pointer frame stack behind mutation and hashing, and the lifetime-erased handle chain behind lookup and iteration, each documented in its own module and both run under Miri. |

Splitting this way keeps the primitive types reusable and lets their tests run
without touching the allocator. `arity-bitmap` depends on `arity-index` so the
`Bitmap` trait speaks in the typed index rather than raw `usize` — which makes
every bit position statically `< WIDTH`, eliminating the shift-undefined-behavior
(UB) precondition entirely.

## Example

```rust
use arity_arrays::{Arity16, FixedArray, PackedArray};
use arity_arrays::index::U4;

let mut full = FixedArray::<Option<u32>, Arity16>::new();
full[U4::new_masked(1)] = Some(10);
full[U4::new_masked(9)] = Some(90);

// Pack: pointer-sized handle, two elements on the heap.
let packed = PackedArray::from(&full);
assert_eq!(packed.count(), 2);
assert_eq!(packed.get(U4::new_masked(9)), Some(&90));

let present: Vec<(u8, u32)> =
    packed.iter_present().map(|(i, &v)| (i.as_u8(), v)).collect();
assert_eq!(present, vec![(1, 10), (9, 90)]);

// Build straight from (index, value) pairs — no `full` array to populate by hand.
let collected: PackedArray<u32, Arity16> =
    [(U4::new_masked(1), 10), (U4::new_masked(9), 90)].into_iter().collect();

// Index a present slot (panics on an absent one, like a map).
assert_eq!(collected[U4::new_masked(9)], 90);

// Consume it back into (index, value) pairs, ascending.
let pairs: Vec<(u8, u32)> =
    collected.into_iter().map(|(i, v)| (i.as_u8(), v)).collect();
assert_eq!(pairs, vec![(1, 10), (9, 90)]);

// Build from a known count: one exact-size allocation, no full-width
// temporary, indices strictly ascending. A decoder of untrusted bytes
// propagates every rejection (count too large, index out of order or
// repeated, too few records) with `?`.
fn decode(
    count: usize,
    records: &[(u8, u32)],
) -> Result<PackedArray<u32, Arity16>, Box<dyn std::error::Error>> {
    let mut builder = PackedArray::builder(count).ok_or("count exceeds the arity")?;
    for &(raw, value) in records {
        let index = U4::try_new(raw).ok_or("index out of range")?;
        builder.push(index, value)?;
    }
    Ok(builder.finish()?)
}
let built = decode(2, &[(1, 10), (9, 90)]).expect("well-formed records");
assert_eq!(built.get(U4::new_masked(9)), Some(&90));
assert!(decode(2, &[(9, 90), (1, 10)]).is_err()); // out of order
assert!(decode(2, &[(1, 10)]).is_err()); // one record short

// Holding the present-slot bitmap first (bits 1 and 9 here), `from_bitmap_fn`
// calls its closure once per set bit, ascending; `try_from_bitmap_fn` takes a
// fallible closure and returns its first error.
let from_bits =
    PackedArray::<u32, Arity16>::from_bitmap_fn(0b10_0000_0010, |i| u32::from(i.as_u8()) * 10);
assert_eq!(from_bits, built);
```

## Cargo features

All four crates expose per-arity features `8`, `16`, `32`, `64`, `128`, `256`
(all default-on) so a consumer can compile only the widths it uses — e.g. the
hexary (firewood) shape is `default-features = false, features = ["16"]`. The
features are **additive** and safe to combine. The arrays crate additionally
offers `serde`, `serde_with` (the `Compact` adapter), and `std`; the tries
crate forwards each arity feature to the arrays crate and offers `std`. See
each crate's README for the full table.

> [!NOTE]
> The test suite runs only under the default (all-arity) feature set — run
> `cargo test`, not a per-arity `cargo test --no-default-features`. Feature
> gating is configuration, not logic, so the lean configurations are checked at
> the library-clippy level rather than re-run as a test matrix.

## Versioning and MSRV

These crates are not at a uniform version: `arity-arrays` and `arity-bitmap` are
**`0.2.0`**, `arity-index` is **`0.1.3`**, and `arity-tries` is an unpublished
**`0.1.0-alpha.1`** — the first three production-*worthy*, but
reserving the right to refine the API with real downstream use before a `1.0`
commitment. Under Cargo semver, each crate's `0.y.z` version means a breaking
change to that crate bumps its minor (`y`) version.

- `ethnum` is a **public dependency**, pulled in by the `256` feature: its `U256`
  is re-exported as the documented `arity_bitmap::U256`, the sole 256-bit backing.
  The supported surface is the `Bitmap` trait; `ethnum`'s inherent integer
  operations are reachable but not part of the stability guarantee. See the
  `arity-bitmap` README.
- The serde wire formats (the logical form and `Compact`) are snapshot-locked but
  **not yet guaranteed stable**: they may change before `1.0` if a production
  consumer's encoding needs differ.
- **Minimum Supported Rust Version (MSRV): 1.92.** MSRV bumps are documented as a
  minor-version event.

## License

MIT — see [LICENSE](LICENSE) or <https://opensource.org/licenses/MIT>.
