# arity-arrays

Fixed, pointer-sized heap-packed, and gapped arrays over a generic arity, indexed without bounds checks.

`FixedArray<T, A>` is a full-width inline array (one slot per index); `PackedArray<T, A>` is a pointer-sized, heap-packed representation that stores only the present elements; `GappedArray<T, A>` is a pointer-sized, heap-backed representation with spare capacity and gaps that minimize mutation cost. All three are generic over the `Arity` trait, which pairs an index type with a bitmap backing and a `hybrid-array` size. Six concrete arities are provided: `Arity8`, `Arity16`, `Arity32`, `Arity64`, `Arity128`, and `Arity256`.

## Usage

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

## Memory layout

A 16-slot `FixedArray<Option<[u8; 32]>>` occupies a constant **528 bytes**
regardless of how many slots are filled, while `PackedArray` costs one pointer
when empty and `bitmap + occupancy × size_of::<T>` (plus header padding) when
populated. `GappedArray` follows the same formula but sizes its heap block to a
**capacity** rounded up to the next power of two (bounded by `A::LEN`) rather
than to the exact occupancy, and its header carries a second bitmap plus a
one-byte capacity exponent — so even at the power-of-two occupancies in the
table below (where the rounding is a no-op) it costs a few bytes more than
`PackedArray`, and a non-power-of-two occupancy pays the rounding difference on
top. Exact figures (handle + heap), computed by `cargo test --test
memory_report`:

### Cell A — Arity16 + [u8; 32]

| occupancy | `PackedArray` | `GappedArray` | `FixedArray` | `Box<[Option<T>]>` |
|----------:|------------:|------------:|-----------:|-----------------:|
| 0 | 8 | 8 | 528 | 544 |
| 1 | 42 | 46 | 528 | 544 |
| 4 | 138 | 142 | 528 | 544 |
| 8 | 266 | 270 | 528 | 544 |
| 16 | 522 | 526 | 528 | 544 |

## Capacity overflow

Every allocating operation on `PackedArray` or `GappedArray` requires
`size_of::<T>() * A::LEN <= isize::MAX`: `insert`, `Clone`, the `From`
conversions that build either type, and `GappedArray`'s
`with_capacity`/`reserve`. A `T` large enough to cross that bound (tens of
petabytes per element on 64-bit for `A::LEN == 256`) makes those operations
panic on the overflowing layout computation, mirroring `Vec::with_capacity`'s
overflow behavior — though the panic message text (`element layout overflow`
or `block layout overflow`) differs from `Vec`'s. This is unreachable for any
practical element type.

## Cargo features

| Feature | Default | Description |
| :--- | :---: | :--- |
| `8`, `16`, `32`, `64`, `128`, `256` | ✓ | Per-arity gating — compile only the `Arity{N}` markers you use. Forwards to the matching `arity-index`/`arity-bitmap` features. The hexary/16-ary shape — the trie child-storage layout used by the [Firewood](https://github.com/ava-labs/firewood) database — is `default-features = false, features = ["16"]`. |
| `serde` | | `Serialize`/`Deserialize` for `FixedArray` (a sequence of `LEN` elements) and for `PackedArray` and `GappedArray` (each a sequence of ascending `(index, value)` pairs, validated on decode). |
| `serde_with` | | Adds the [`Compact`] adapter (`#[serde_as(as = "Compact")]`) — a compact encoding for `PackedArray` and `GappedArray` (fixed little-endian bitmap + dense values). Implies `serde`. |
| `std` | | Forwards `std` to the optional std-capable dependencies; the crate is `no_std` + `alloc`. |

The arity features are **additive**. The test suite runs only under the default
(all-arity) feature set — run `cargo test`, not a per-arity `cargo test`.

### Serialization stability

The serde wire formats (the logical `(index, value)` form and the `Compact`
form) are locked by snapshot tests so any drift is a reviewable diff, but they
are **not yet guaranteed stable**: they may change before `1.0` if a production
consumer needs a different encoding. The `Compact` form is a canonical
little-endian encoding, independent of the in-memory representation.

[`Compact`]: https://docs.rs/arity-arrays/latest/arity_arrays/struct.Compact.html

## `no_std`

This crate is `#![no_std]` but requires `alloc` (heap allocation for `PackedArray` and `GappedArray`).

## MSRV

Minimum Supported Rust Version: **1.92**.

## Performance

Throughput is measured with [`criterion`](https://crates.io/crates/criterion)
(run via [`cargo-criterion`](https://crates.io/crates/cargo-criterion)) over the
two representative cells (Arity16 + 32-byte hash; Arity256 + 8-byte pointer
stand-in), comparing `PackedArray` against `GappedArray`, `FixedArray`,
`Box<[Option<T>]>`, `BTreeMap`, and `HashMap`. Reproduce all results with
`just bench`; refresh the tables below and the charts in `docs/bench/` with
`just bench-export <label>` then `just bench-charts <label>`.

The published numbers use the default `release`/`bench` profiles, without
link-time optimization. Downstream builds choose their own profile, so the hot
`get`/`insert`/`remove` path is tuned to be fast *without* LTO: every concrete
`arity-bitmap` `Bitmap`/`Raw` method it crosses into carries `#[inline]`, making
it cross-crate-inlinable without a whole-program pass. An opt-in `lto-probe`
profile (`cargo build --profile lto-probe`, or `just bench-lto`) runs fat
LTO — the strongest link-time pass available — purely to measure its ceiling
on that path: if fat LTO finds nothing to inline, no weaker LTO setting will
either. The committed codegen probe
([`examples/inline_probe.rs`](examples/inline_probe.rs), reproduce with `cargo
asm --profile lto-probe -p arity-arrays --all-features --example inline_probe
probe_packed_get`) confirms that on the hot `get` path, the `release` and
`lto-probe` builds both emit call-free code, so LTO adds no cross-crate
inlining there. Consumers who enable LTO in their own builds may still see
whole-program gains this narrow probe does not capture.

Pull requests get an automatic quick A/B comparison (base vs head, same runner) in the
job summary of their "Bench compare (PR)" check. Every push to `main` runs a
full-precision comparison against the previous commit. Compare two local captures the
same way with `just bench-compare <run> <baseline>`.

The `trie` bench (`cargo bench -p arity-arrays --bench trie`) additionally times
recursive `Clone`/`Drop` of a trie fixture with non-plain-old-data (non-POD)
node contents (`Edge` children owning a `Box`/`Arc` subtree) across all four
representations,
contrasting `FixedArray`'s full-width (`A::LEN`) per-node cost with `PackedArray`
(per live child) and `GappedArray` (per power-of-two capacity ≥ live count).

Absolute nanoseconds are machine-specific (these were captured on an AWS
Graviton5 CPU — EC2 `c9g.4xlarge`); the comparison *between* representations is
the durable signal.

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
> `get_hit_rand`/`get_miss_rand` variants (in the bench harness; they populate
> the tables at the next capture refresh) probe a pseudo-random slot each
> iteration; the accessed working set is small enough to stay L1-resident
> regardless of access order, so their higher latency isolates the realistic
> branch-unfavorable cost — a mispredicted branch and a serialized dependent
> load on the index before the payload access — rather than a cache effect.
> Relative ranking between representations holds in both — every container
> gets the same treatment — but the fixed-slot absolutes understate real-world
> latency.

Highlights (median latency):

<!-- bench:start -->
**Cell A (Arity16) single-op (median ns)**

| op | occ | BTreeMap | BoxArr | FixedArray | GappedArray | HashMap | PackedArray |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `get_hit` | 16 | 2.43 | 0.87 | 0.86 | 5.20 | 10.00 | 0.91 |
| `get_hit_rand` | 16 | 4.06 | 1.96 | 1.97 | 17.97 | 10.43 | 1.93 |
| `get_miss` | 12 | 5.17 | 0.87 | 0.86 | 0.61 | 8.37 | 0.47 |
| `get_miss_rand` | 12 | 4.91 | 1.96 | 1.97 | 1.83 | 8.98 | 1.83 |
| `insert_new` | 12 | 14.78 | 4.03 | 3.67 | 15.22 | 17.49 | 30.67 |
| `insert_replace` | 16 | 12.76 | 3.94 | 3.60 | 8.92 | 23.25 | 7.72 |
| `iter_present` | 16 | 13.90 | 9.05 | 8.60 | 15.22 | 15.64 | 11.03 |
| `remove` | 16 | 23.63 | 3.58 | 3.28 | 7.47 | 25.88 | 32.64 |

**Cell A (Arity16) workload (median ns)**

| op | BTreeMap | BoxArr | FixedArray | GappedArray | HashMap | PackedArray |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `build` | 170.22 | 25.41 | 35.07 | 307.91 | 648.43 | 294.35 |
| `build_collect` | 159.83 | – | – | 82.87 | 229.50 | 62.06 |
| `churn` | 3199.13 | 576.52 | 629.01 | 4204.19 | 3979.75 | 4627.27 |

**Cell B (Arity256) single-op (median ns)**

| op | occ | BTreeMap | BoxArr | FixedArray | GappedArray | HashMap | PackedArray |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `get_hit` | 256 | 6.63 | 0.79 | 0.78 | 22.41 | 9.69 | 3.33 |
| `get_hit_rand` | 256 | 9.66 | 1.89 | 1.86 | 23.22 | 10.26 | 4.68 |
| `get_miss` | 192 | 10.86 | 0.79 | 0.78 | 1.79 | 9.30 | 1.22 |
| `get_miss_rand` | 192 | 13.37 | 1.89 | 1.86 | 2.12 | 9.49 | 1.99 |
| `insert_new` | 192 | 28.37 | 3.26 | 4.17 | 54.25 | 26.44 | 61.09 |
| `insert_replace` | 256 | 16.12 | 2.77 | 3.68 | 24.86 | 24.79 | 5.61 |
| `iter_present` | 256 | 190.38 | 69.75 | 101.22 | 763.33 | 204.94 | 472.96 |
| `remove` | 256 | 20.65 | 3.18 | 4.05 | 26.10 | 27.44 | 56.36 |

**Cell B (Arity256) workload (median ns)**

| op | BTreeMap | BoxArr | FixedArray | GappedArray | HashMap | PackedArray |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| `build` | 4266.96 | 189.44 | 196.54 | 14883.41 | 10647.14 | 10226.32 |
| `build_collect` | 870.77 | – | – | 1396.70 | 2936.42 | 860.33 |
| `churn` | 30852.15 | 1294.12 | 1747.21 | 106417.49 | 40692.73 | 90471.29 |

**Conversion (median ns, max occupancy)**

| op | cell_a | cell_b |
| :--- | ---: | ---: |
| `pack` | 29.54 | 568.86 |
| `unpack` | 36.14 | 632.79 |

**Cell A (Arity16) construction (median ns, every occupancy)**

| occ | `builder` | `collect` | `from_bitmap_fn` | `insert` | `builder` vs `collect` (Δ%, + = slower) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 11.82 | 46.30 | 14.08 | 12.75 | -74.5% |
| 4 | 14.03 | 48.64 | 16.06 | 61.95 | -71.2% |
| 8 | 16.90 | 52.20 | 20.61 | 131.16 | -67.6% |
| 16 | 23.65 | 63.89 | 29.81 | 296.76 | -63.0% |

**Cell B (Arity256) construction (median ns, every occupancy)**

| occ | `builder` | `collect` | `from_bitmap_fn` | `insert` | `builder` vs `collect` (Δ%, + = slower) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 11.95 | 449.34 | 17.42 | 12.58 | -97.3% |
| 16 | 28.82 | 471.65 | 52.21 | 309.98 | -93.9% |
| 64 | 86.62 | 545.60 | 156.25 | 1486.84 | -84.1% |
| 128 | 176.65 | 665.44 | 310.93 | 3522.09 | -73.5% |
| 256 | 331.63 | 857.04 | 599.86 | 10373.00 | -61.3% |

**Trie arity16 clone (median ns)**

| store | Bushy | Chain | Realistic |
| :--- | ---: | ---: | ---: |
| `BTreeStore` | 344351.49 | 15730.36 | 1072105.65 |
| `FixedStore` | 445706.33 | 10575.66 | 1227455.14 |
| `GappedStore` | 282184.37 | 5972.38 | 432883.29 |
| `PackedStore` | 291282.15 | 6020.75 | 425003.81 |

**Trie arity16 drop (median ns)**

| store | Bushy | Chain | Realistic |
| :--- | ---: | ---: | ---: |
| `BTreeStore` | 165912.94 | 5749.01 | 439252.98 |
| `FixedStore` | 238549.57 | 4475.80 | 370843.12 |
| `GappedStore` | 172867.47 | 4788.75 | 315233.45 |
| `PackedStore` | 176320.90 | 4759.61 | 313798.10 |

**Trie arity256 clone (median ns)**

| store | Bushy | Chain | Realistic |
| :--- | ---: | ---: | ---: |
| `BTreeStore` | 335891.94 | 6182.43 | 782794.39 |
| `FixedStore` | 7392707.50 | 93511.22 | 10364928.62 |
| `GappedStore` | 394099.35 | 3977.08 | 635974.88 |
| `PackedStore` | 309411.27 | 2960.20 | 487511.41 |

**Trie arity256 drop (median ns)**

| store | Bushy | Chain | Realistic |
| :--- | ---: | ---: | ---: |
| `BTreeStore` | 165895.46 | 2754.71 | 439541.29 |
| `FixedStore` | 1701704.82 | 8865.02 | 2343724.00 |
| `GappedStore` | 174432.92 | 2867.68 | 352066.30 |
| `PackedStore` | 173651.15 | 2337.48 | 285882.74 |


<!-- bench:end -->

## License

MIT — see [LICENSE](../../LICENSE) or <https://opensource.org/licenses/MIT>.
