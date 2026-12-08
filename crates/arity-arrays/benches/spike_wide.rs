//! THROWAWAY SPIKE — not for merge.
//!
//! Question: does keeping the child bitmap beside the pointer (a 16-byte
//! handle, headerless block) beat `PackedArray` (8-byte handle, bitmap in the
//! block header) on cold `get` hits, for a trie whose node is about 96 bytes?
//!
//! Model: a real owned trie of uniform fanout. Each node embeds the handle to
//! its children, so descending one level is `get` on a handle that was just
//! loaded as part of the parent element. Random root-to-leaf walks; the tree
//! is far larger than the cache, so the lower levels are cold.

//! This file is the shared body. Each store has its own bench target
//! (`spike_wide_narrow`, `spike_wide_wide`, `spike_wide_wide96`) that includes
//! it via `#[path]`, so every store is measured in its own process.

#[path = "bench_mode.rs"]
pub mod mode;

use std::hint::black_box;
use std::ptr::NonNull;

use arity_arrays::Arity16;
use arity_arrays::PackedArray;
use arity_arrays::bitmap::Bitmap;
use arity_arrays::index::U4;
use criterion::Criterion;
use criterion::Throughput;

/// Minimal wide packed handle: construction, `bitmap`, `get`, drop.
struct WidePacked<T> {
    data: NonNull<T>,
    bitmap: u16,
}

impl<T> WidePacked<T> {
    fn from_bitmap_fn(bitmap: u16, f: impl FnMut(U4) -> T) -> Self {
        // Allocate the exact block before producing any element, as
        // `PackedArray::from_bitmap_fn` does, so both stores lay their heap
        // out in the same (pre-order) sequence.
        let mut block = Vec::with_capacity(bitmap.count_ones() as usize);
        block.extend(bitmap.bits().map(f));
        let block = block.into_boxed_slice();
        let data = NonNull::new(Box::into_raw(block).cast::<T>()).expect("box is non-null");
        Self { data, bitmap }
    }

    #[inline]
    fn get(&self, index: U4) -> Option<&T> {
        if !self.bitmap.test(index) {
            return None;
        }
        let rank = self.bitmap.rank(index) as usize;
        // SAFETY: `index` is present, so `rank < count` and the slot is an
        // initialised element of the boxed slice `data` points at.
        Some(unsafe { &*self.data.as_ptr().add(rank) })
    }
}

impl<T> Drop for WidePacked<T> {
    fn drop(&mut self) {
        let count = self.bitmap.count_ones() as usize;
        let slice = std::ptr::slice_from_raw_parts_mut(self.data.as_ptr(), count);
        // SAFETY: `data` came from `Box::<[T]>::into_raw` of exactly `count`
        // elements and is dropped once.
        drop(unsafe { Box::from_raw(slice) });
    }
}

trait Store {
    const NAME: &'static str;
    type Arr<T>;
    /// Node payload after the handle.
    type Pad: Pad;
    fn build<T>(bitmap: u16, f: impl FnMut(U4) -> T) -> Self::Arr<T>;
    fn bitmap<T>(arr: &Self::Arr<T>) -> u16;
    fn get<T>(arr: &Self::Arr<T>, index: U4) -> Option<&T>;
}

trait Pad {
    fn fill(v: u64) -> Self;
    fn first(&self) -> u64;
}
impl<const N: usize> Pad for [u64; N] {
    fn fill(v: u64) -> Self {
        [v; N]
    }
    #[inline]
    fn first(&self) -> u64 {
        self[0]
    }
}

/// 8-byte handle + 88 bytes: a 96-byte node.
struct Narrow;
/// 16-byte handle + 88 bytes: a 104-byte node (the node grows by the handle).
struct Wide;
/// 16-byte handle + 80 bytes: a 96-byte node (the node absorbs the handle).
struct Wide96;

impl Store for Narrow {
    const NAME: &'static str = "PackedArray";
    type Arr<T> = PackedArray<T, Arity16>;
    type Pad = [u64; 11];
    fn build<T>(bitmap: u16, f: impl FnMut(U4) -> T) -> Self::Arr<T> {
        PackedArray::from_bitmap_fn(bitmap, f)
    }
    #[inline]
    fn bitmap<T>(arr: &Self::Arr<T>) -> u16 {
        arr.bitmap()
    }
    #[inline]
    fn get<T>(arr: &Self::Arr<T>, index: U4) -> Option<&T> {
        arr.get(index)
    }
}

impl Store for Wide {
    const NAME: &'static str = "WidePacked";
    type Arr<T> = WidePacked<T>;
    type Pad = [u64; 11];
    fn build<T>(bitmap: u16, f: impl FnMut(U4) -> T) -> Self::Arr<T> {
        WidePacked::from_bitmap_fn(bitmap, f)
    }
    #[inline]
    fn bitmap<T>(arr: &Self::Arr<T>) -> u16 {
        arr.bitmap
    }
    #[inline]
    fn get<T>(arr: &Self::Arr<T>, index: U4) -> Option<&T> {
        arr.get(index)
    }
}

impl Store for Wide96 {
    const NAME: &'static str = "WidePacked96";
    type Arr<T> = WidePacked<T>;
    type Pad = [u64; 10];
    fn build<T>(bitmap: u16, f: impl FnMut(U4) -> T) -> Self::Arr<T> {
        WidePacked::from_bitmap_fn(bitmap, f)
    }
    #[inline]
    fn bitmap<T>(arr: &Self::Arr<T>) -> u16 {
        arr.bitmap
    }
    #[inline]
    fn get<T>(arr: &Self::Arr<T>, index: U4) -> Option<&T> {
        arr.get(index)
    }
}

#[repr(C)]
struct Node<S: Store> {
    children: S::Arr<Self>,
    pad: S::Pad,
}

const fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn random_bitmap(rng: &mut u64, fanout: u32) -> u16 {
    let mut bm = 0u16;
    while bm.count_ones() < fanout {
        let slot = (splitmix(rng) & 0xFF) as u8;
        bm = bm.with_bit(U4::new_masked(slot));
    }
    bm
}

fn build<S: Store>(rng: &mut u64, fanout: u32, depth: u32) -> Node<S> {
    let bitmap = if depth == 0 {
        0
    } else {
        random_bitmap(rng, fanout)
    };
    let pad = S::Pad::fill(splitmix(rng));
    let children = S::build(bitmap, |_| build::<S>(rng, fanout, depth - 1));
    Node { children, pad }
}

/// One random root-to-leaf walk. Returns a value depending on every load.
#[inline]
fn walk<S: Store>(root: &Node<S>, rng: &mut u64) -> u64 {
    let mut node = root;
    loop {
        let bm = S::bitmap(&node.children);
        let count = bm.count_ones();
        if count == 0 {
            return node.pad.first();
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "reduced modulo count <= 16"
        )]
        let r = (splitmix(rng) % u64::from(count)) as u32;
        let index = bm.select(r).expect("r < count");
        node = S::get(&node.children, index).expect("selected index is present");
    }
}

fn shape<S: Store>(c: &mut Criterion, fanout: u32, depth: u32) {
    let mut seed = 0xA17E_A44A_u64;
    let root = build::<S>(&mut seed, fanout, depth);
    {
        // Independent walks: the out-of-order window overlaps successive walks,
        // so this measures throughput.
        let mut g = c.benchmark_group(format!("spike/walk/fanout{fanout}_depth{depth}"));
        g.throughput(Throughput::Elements(u64::from(depth)));
        let mut rng = 0x5EED_u64;
        g.bench_function(S::NAME, |b| {
            b.iter(|| black_box(walk::<S>(black_box(&root), &mut rng)));
        });
        g.finish();
    }
    {
        // Chained walks: each walk's path depends on the previous walk's leaf,
        // so nothing overlaps and this measures latency.
        let mut g = c.benchmark_group(format!("spike/walk_chained/fanout{fanout}_depth{depth}"));
        g.throughput(Throughput::Elements(u64::from(depth)));
        let mut rng = 0x5EED_u64;
        g.bench_function(S::NAME, |b| {
            b.iter(|| {
                let leaf = walk::<S>(black_box(&root), &mut rng);
                rng ^= leaf;
                black_box(leaf)
            });
        });
        g.finish();
    }
}

/// Run every shape for one store (`narrow`, `wide`, or `wide96`).
///
/// One store per process: building two trees in one process lets the second
/// reuse the first's freed blocks in free-list order, which changes its memory
/// locality.
///
/// # Panics
///
/// Panics on an unknown `store` or a malformed `SPIKE_SHAPES`.
pub fn spike(c: &mut Criterion, store: &str) {
    // (fanout, depth): node counts ~5.6M, ~2.4M, ~0.8M, ~12.2M, ~1.1M, ~17.9M.
    // Fanout 15 against 16 separates varying bitmaps from the constant
    // `0xFFFF` of a full node. `SPIKE_SHAPES=f:d,f:d` overrides the list.
    let shapes: Vec<(u32, u32)> = std::env::var("SPIKE_SHAPES").map_or_else(
        |_| vec![(4, 11), (8, 7), (15, 5), (15, 6), (16, 5), (16, 6)],
        |v| {
            v.split(',')
                .map(|p| {
                    let (f, d) = p.split_once(':').expect("f:d");
                    (f.parse().expect("fanout"), d.parse().expect("depth"))
                })
                .collect()
        },
    );
    for (fanout, depth) in shapes {
        match store {
            "narrow" => shape::<Narrow>(c, fanout, depth),
            "wide" => shape::<Wide>(c, fanout, depth),
            "wide96" => shape::<Wide96>(c, fanout, depth),
            other => panic!("unknown store {other:?}"),
        }
    }
}
