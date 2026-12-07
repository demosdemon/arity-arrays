//! [`PackedArray`]: a pointer-sized, heap-packed array storing only present
//! elements, addressed by bitmap rank-select.

use alloc::alloc::alloc;
use alloc::alloc::dealloc;
use alloc::alloc::handle_alloc_error;
use core::convert::Infallible;
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ops::Index;
use core::ptr::NonNull;

use arity_bitmap::Bitmap;

use crate::Arity;
use crate::FixedArray;
use crate::raw::alloc_layout;

/// Header of the heap block: the bitmap followed (after alignment padding) by
/// the element array. `#[repr(C)]` makes `data` the canonical element-array
/// address.
#[repr(C)]
struct Inner<A: Arity, T> {
    bitmap: A::Bitmap,
    /// Zero-sized address anchor for the trailing element array; obtain the
    /// base with `&raw mut (*p).data` (RFC 2582).
    data: [T; 0],
}

/// A pointer-sized, heap-packed array over arity `A`, storing only the present
/// elements.
///
/// `None` ↔ empty (no allocation). `Some(ptr)` ↔ a heap block sized to exactly
/// the present elements. The `NonNull` null-pointer niche makes this type the
/// size of a pointer for every `A`.
///
/// `Ord` and `PartialOrd` are intentionally **not** implemented: like
/// [`GappedArray`](crate::GappedArray), a sparse occupancy map has no canonical
/// total order, and adding them later is non-breaking.
///
/// # Safety
///
/// Invariant upheld by every constructor and mutator: when `self.0` is
/// `Some(ptr)`, `ptr` points to a live allocation from
/// `alloc_layout::<Inner<A, T>, T>(count)` whose `bitmap` field is initialised
/// with `bitmap != A::Bitmap::ZERO`, and whose `count == bitmap.count_ones()`
/// element slots are all initialised in ascending slot (rank) order. When
/// `self.0` is `None`, there is no allocation. The `unsafe` reads throughout
/// this module rely on this invariant.
///
/// The `bitmap != ZERO` invariant is documented rather than encoded with a
/// `NonZero` bitmap field. firewood's `DenseChildren` used `NonZeroU16` for a
/// static non-zero guarantee, but that is dropped here for every arity to keep
/// `A::Bitmap` and the `Inner` layout uniform (`U256` has no `NonZero`
/// counterpart). The pointer-niche that makes this type pointer-sized lives on
/// the outer `NonNull`, not the bitmap, so the size guarantee does not depend
/// on the bitmap being `NonZero`.
///
/// # Capacity overflow
///
/// Every allocating operation — `insert`, `Clone`, and every `From` conversion
/// that builds a `PackedArray` — requires
/// `size_of::<T>() * A::LEN <= isize::MAX`. `builder` allocates only for a
/// non-zero `count` and computes its block layout from that `count` (at most
/// `A::LEN`), so it requires only `size_of::<T>() * count <= isize::MAX`. A
/// `T` large enough to cross these bounds (tens of petabytes per element on
/// 64-bit for `A::LEN == 256`) makes those operations panic on capacity
/// overflow — mirroring `Vec::with_capacity`'s overflow behavior, though the
/// panic message text differs (see `alloc_layout`). This is unreachable for
/// any practical element type.
pub struct PackedArray<T, A: Arity>(
    Option<NonNull<Inner<A, T>>>,
    PhantomData<alloc::boxed::Box<T>>,
);

impl_size_witness!(PackedArray);

/// Base address of the element array within an `Inner` allocation.
///
/// # Safety
/// `inner` must point to a live allocation from [`alloc_uninit`] or
/// [`alloc_block`]. The header `bitmap` need not be initialised: only the
/// `data` field address is computed, through a raw place expression that
/// neither reads the header nor forms a reference to it.
///
/// Note: for `PackedArray`'s header — a single `bitmap` field ahead of the
/// zero-sized `data` anchor — this field offset always equals the element-array
/// offset `alloc_layout` computes. With one preceding field,
/// `offset_of!(Inner, data)` is already a multiple of `align_of::<T>()`, so
/// `alloc_layout`'s pad-to-`align_of::<T>()` adds nothing before the elements.
/// (The two *can* diverge for a multi-field header: `GappedArray`'s trailing
/// `cap_exp` byte gives its `Inner<Arity16, u8>` field offset 5 vs layout
/// offset 6 — see `GappedArray`'s `data_ptr`.) Every element access goes
/// through this function regardless, and `alloc_uninit` `debug_assert!`s the
/// block is sized to at least `offset_of!(Inner, data) + n * size_of::<T>()` —
/// a forward guard should the header ever gain trailing padding.
unsafe fn data_ptr<A: Arity, T>(inner: NonNull<Inner<A, T>>) -> *mut T {
    // SAFETY: `inner` is valid per the precondition; `#[repr(C)]` places `data`
    // at the correct offset, so `&raw mut (*p).data` cast to `*mut T` is the
    // element-array base.
    unsafe { (&raw mut (*inner.as_ptr()).data).cast::<T>() }
}

/// Allocates an uninitialised heap block for `count` elements: neither the
/// header nor any element slot is written. Returns the base `Inner`.
///
/// Together with [`alloc_block`] (which adds the header write) this is the
/// single definition of the block layout: every block allocation goes through
/// it, and [`FreeOnDrop`] frees with the same `alloc_layout` call.
///
/// Callers: [`alloc_block`], and [`PackedArray::builder`], whose
/// [`PackedBuilder`] fills the element slots first and writes the header in
/// [`finish`](PackedBuilder::finish), once the bitmap is complete.
///
/// # Safety
/// `count` must be `> 0` (an allocated `PackedArray` is never empty; see the
/// type-level `bitmap != ZERO` invariant). Before the block is observed as a
/// `PackedArray`, the caller must write the header `bitmap` (with
/// `bitmap.count_ones() == count`) and initialise all `count` element slots.
/// The caller owns the allocation and frees it with
/// `alloc_layout::<Inner<A, T>, T>(count)`.
unsafe fn alloc_uninit<A: Arity, T>(count: usize) -> NonNull<Inner<A, T>> {
    let layout = alloc_layout::<Inner<A, T>, T>(count);
    // SAFETY: `layout.size() > 0` unconditionally (the `Inner<A, T>` header
    // alone is non-zero-sized); `alloc` returns null on failure, handled
    // below.
    let Some(raw) = NonNull::new(unsafe { alloc(layout) }) else {
        handle_alloc_error(layout)
    };
    // Forward guard (debug-only): all element access goes through `data_ptr`,
    // so the block must cover `offset_of!(Inner, data) + count *
    // size_of::<T>()`. `alloc_layout` already bounded `count *
    // size_of::<T>()` by `isize::MAX` via `Layout::array`, so the product
    // cannot overflow here.
    debug_assert!(
        core::mem::offset_of!(Inner<A, T>, data) + count * core::mem::size_of::<T>()
            <= layout.size(),
        "data_ptr region must fit within the alloc_layout block",
    );
    raw.cast::<Inner<A, T>>()
}

/// Allocates a heap block for `count` elements and writes the header `bitmap`,
/// leaving the `count` element slots uninitialised. Returns the base `Inner`.
///
/// This is [`alloc_uninit`] plus the header write, the layout/header protocol
/// shared by every block-allocating operation that knows its bitmap before
/// filling: the three constructors (`From<FixedArray>`, `From<&FixedArray>`,
/// `Clone`), plus `insert`'s grow path and `remove`'s shrink path.
/// [`PackedBuilder`] learns its bitmap one push at a time, so it calls
/// `alloc_uninit` directly and writes the header in `finish`.
///
/// # Safety
/// `count` must be `> 0` (an allocated `PackedArray` is never empty; see the
/// type-level `bitmap != ZERO` invariant) and equal to `bitmap.count_ones()`.
/// The caller must initialise all `count` element slots before any read, and
/// owns the allocation thereafter (dropping the elements and deallocating with
/// `alloc_layout::<Inner<A, T>, T>(count)`).
unsafe fn alloc_block<A: Arity, T>(bitmap: A::Bitmap, count: usize) -> NonNull<Inner<A, T>> {
    // SAFETY: `count > 0` per this function's precondition; the header is
    // written next, and the element slots are the caller's to initialise.
    let inner = unsafe { alloc_uninit::<A, T>(count) };
    // SAFETY: `inner` is freshly allocated and sized for `Inner<A, T>`; writing
    // the bitmap initialises the header before any element.
    unsafe { (&raw mut (*inner.as_ptr()).bitmap).write(bitmap) };
    inner
}

/// Deallocates a block from [`alloc_uninit`] (or [`alloc_block`]) when
/// dropped, and does nothing else: it neither reads the header nor drops any
/// element.
///
/// Every cleanup path that drops elements in place creates this guard
/// **before** the `drop_in_place`: if an element destructor panics, the slice
/// drop glue still drops the remaining elements, and unwinding then runs this
/// guard, so the block is freed rather than leaked. A bare `dealloc` after the
/// `drop_in_place` would be skipped by the unwind.
///
/// # Invariant
/// Safe code can construct this guard, but its `Drop` is sound only when every
/// construction site guarantees that `ptr` is a live block from
/// [`alloc_uninit`] or [`alloc_block`] that the guard now owns exclusively for
/// deallocation (nothing else frees it), and that `count` is that
/// allocation's element count — the value passed to `alloc_uninit` — not the
/// number of elements still live in it.
struct FreeOnDrop<A: Arity, T> {
    ptr: NonNull<Inner<A, T>>,
    count: usize,
}

impl<A: Arity, T> Drop for FreeOnDrop<A, T> {
    fn drop(&mut self) {
        // SAFETY: every constructor of this guard passes a live block from
        // `alloc_uninit::<A, T>(self.count)` that it owns; this is the block's
        // sole deallocation, with the layout it was allocated with.
        unsafe {
            dealloc(
                self.ptr.as_ptr().cast(),
                alloc_layout::<Inner<A, T>, T>(self.count),
            );
        };
    }
}

/// Drop guard for the fill phase of a block allocated by [`alloc_block`] or
/// [`alloc_uninit`]. When dropped it drops the `initialized` leading elements
/// and frees the block; it never reads the header, so the header may still be
/// unwritten.
///
/// The `Clone` impl and `From<&FixedArray<Option<T>, A>>` use this guard
/// because both run user code (`T::clone`) mid-fill, which can panic and leave
/// a partially-initialised block; they `core::mem::forget` it once the fill
/// completes. [`PackedBuilder`]'s `Drop` constructs one and drops it at once,
/// on ordinary control flow, to clean up a build that was abandoned or
/// finished short.
///
/// The owned `From<FixedArray<Option<T>, A>>` conversion only moves values out
/// of `Some` and drops `None`s — neither runs user code — so it fills
/// unguarded. The in-place mutators (`insert`/`remove`) need no such guard
/// either — their element relocation is `ptr::copy` of bits, which runs no
/// user code and so cannot panic mid-way, and their only fallible step
/// (allocation) happens before any moves occur.
///
/// Its `Drop` impl creates a [`FreeOnDrop`] **before** dropping the
/// initialised prefix, so an element destructor that panics still frees the
/// block. In the two fill callers the guard runs only while unwinding from a
/// `T::clone` panic, where a second panic from an element destructor aborts.
/// The ordering matters for `PackedBuilder`, which drops the guard on ordinary
/// control flow; there a panicking destructor would otherwise skip the
/// deallocation and leak the block.
struct FillGuard<A: Arity, T> {
    inner: NonNull<Inner<A, T>>,
    initialized: usize,
    capacity: usize,
}

impl<A: Arity, T> Drop for FillGuard<A, T> {
    fn drop(&mut self) {
        let _free = FreeOnDrop::<A, T> {
            ptr: self.inner,
            count: self.capacity,
        };
        // SAFETY: `inner` is a live allocation from `alloc_layout::<Inner<A,
        // T>, T>(capacity)` owned by this guard; its `initialized` leading
        // elements are initialised. `drop_in_place` over the slice drops each
        // exactly once (and drops the rest if one panics), then `_free`
        // deallocates as this scope returns or unwinds.
        unsafe {
            let dp = data_ptr(self.inner);
            core::ptr::drop_in_place(core::ptr::slice_from_raw_parts_mut(dp, self.initialized));
        }
    }
}

impl<T, A: Arity> PackedArray<T, A> {
    /// Creates an empty `PackedArray` (no allocation).
    #[must_use]
    pub const fn new() -> Self {
        Self(None, PhantomData)
    }

    /// Starts building an array of exactly `count` elements, pushed in
    /// strictly ascending index order; see [`PackedBuilder`].
    ///
    /// Returns `None` if and only if `count > A::LEN`, a count no array of
    /// this arity can hold. A `count` of `0` allocates nothing, and the
    /// builder finishes as an empty array. Otherwise the block for `count`
    /// elements is allocated here, once, and each [`push`](PackedBuilder::push)
    /// writes straight into its next slot: no full-width
    /// `FixedArray<Option<T>, A>` temporary (which
    /// [`collect`](PackedArray::from_iter) stages through) and no
    /// reallocation per element (which repeated [`insert`](Self::insert)
    /// performs).
    ///
    /// # Panics
    ///
    /// Panics on capacity overflow, if `size_of::<T>() * count > isize::MAX` —
    /// see the type-level note.
    ///
    /// # Examples
    ///
    /// A decoder that reads a count and then that many `(index, value)`
    /// records, treating a count wider than the arity, an out-of-order or
    /// repeated index, or a short record list as corruption:
    ///
    /// ```
    /// use arity_arrays::Arity16;
    /// use arity_arrays::PackedArray;
    /// use arity_arrays::index::U4;
    /// use arity_arrays::packed::FinishError;
    /// use arity_arrays::packed::PushError;
    ///
    /// #[derive(Debug)]
    /// enum DecodeError {
    ///     TooMany(usize),
    ///     BadIndex(u8),
    ///     Push(PushError<u32>),
    ///     Finish(FinishError),
    /// }
    ///
    /// impl From<PushError<u32>> for DecodeError {
    ///     fn from(e: PushError<u32>) -> Self {
    ///         Self::Push(e)
    ///     }
    /// }
    ///
    /// impl From<FinishError> for DecodeError {
    ///     fn from(e: FinishError) -> Self {
    ///         Self::Finish(e)
    ///     }
    /// }
    ///
    /// fn decode(
    ///     count: usize,
    ///     records: &[(u8, u32)],
    /// ) -> Result<PackedArray<u32, Arity16>, DecodeError> {
    ///     let mut builder = PackedArray::builder(count).ok_or(DecodeError::TooMany(count))?;
    ///     for &(raw, value) in records {
    ///         let index = U4::try_new(raw).ok_or(DecodeError::BadIndex(raw))?;
    ///         builder.push(index, value)?;
    ///     }
    ///     Ok(builder.finish()?)
    /// }
    ///
    /// let p = decode(2, &[(3, 30), (9, 90)]).expect("well-formed");
    /// assert_eq!(p.get(U4::new_masked(9)), Some(&90));
    ///
    /// assert!(matches!(decode(17, &[]), Err(DecodeError::TooMany(17))));
    /// assert!(matches!(decode(2, &[(9, 90), (3, 30)]), Err(DecodeError::Push(_))));
    /// assert!(matches!(decode(2, &[(3, 30)]), Err(DecodeError::Finish(_))));
    /// ```
    #[must_use]
    pub fn builder(count: usize) -> Option<PackedBuilder<T, A>> {
        if count > A::LEN {
            return None;
        }
        let inner = if count == 0 {
            None
        } else {
            // SAFETY: `count > 0` on this branch. The builder's invariant
            // tracks the initialised slots, and `finish` writes the header
            // (with `count_ones() == count`) only once all `count` slots are
            // initialised; otherwise `Drop` frees the block.
            Some(unsafe { alloc_uninit::<A, T>(count) })
        };
        Some(PackedBuilder {
            inner,
            bitmap: A::Bitmap::ZERO,
            last: None,
            len: 0,
            count,
            _owns: PhantomData,
        })
    }

    /// Creates an array with an element at each set bit of `bitmap`, the
    /// element at index `i` being `f(i)`.
    ///
    /// Calls `f` exactly once per set bit, in ascending index order, and
    /// never for an empty bitmap. This serves a caller that holds the set of
    /// present indices before the values, such as a decoder of a compact form
    /// that writes the present-slot bitmap ahead of the values, or a walk of a
    /// proof's child mask. It is built over [`builder`](Self::builder) with
    /// `count = bitmap.count_ones()`, so it allocates one exact-size block (or
    /// nothing for an empty bitmap) and writes each value straight into it.
    /// For a fallible `f`, use [`try_from_bitmap_fn`](Self::try_from_bitmap_fn).
    ///
    /// # Panics
    ///
    /// If `f` panics, the panic propagates, and the values `f` already produced
    /// are dropped and the block is freed during unwinding. Panics on capacity
    /// overflow, as [`builder`](Self::builder) does. Otherwise does not panic
    /// on its own: the [`Bitmap`] contract guarantees `count_ones() <= A::LEN`
    /// and that `bits()` yields each of the `count_ones()` set bits once,
    /// ascending, so the internal `expect`s cannot fire.
    ///
    /// # Examples
    ///
    /// ```
    /// use arity_arrays::Arity16;
    /// use arity_arrays::PackedArray;
    /// use arity_arrays::index::U4;
    ///
    /// // Bits 2 and 9 are set.
    /// let p = PackedArray::<u32, Arity16>::from_bitmap_fn(0b10_0000_0100, |i| {
    ///     u32::from(i.as_u8()) * 10
    /// });
    /// assert_eq!(p.count(), 2);
    /// assert_eq!(p.get(U4::new_masked(2)), Some(&20));
    /// assert_eq!(p.get(U4::new_masked(9)), Some(&90));
    /// ```
    #[must_use]
    pub fn from_bitmap_fn(bitmap: A::Bitmap, mut f: impl FnMut(A::Index) -> T) -> Self {
        let Ok(array) = Self::try_from_bitmap_fn(bitmap, |i| Ok::<T, Infallible>(f(i)));
        array
    }

    /// Creates an array with an element at each set bit of `bitmap`, taking
    /// the element at index `i` from the `Ok` value of `f(i)`.
    ///
    /// The fallible form of [`from_bitmap_fn`](Self::from_bitmap_fn): `f` is
    /// called once per set bit, in ascending index order, until it first
    /// returns `Err`, and is never called for an empty bitmap.
    ///
    /// # Errors
    ///
    /// Returns the first `Err` that `f` returns, without calling `f` again.
    /// The values it already produced are dropped and the block is freed.
    ///
    /// # Panics
    ///
    /// If `f` panics, the panic propagates, and the values `f` already produced
    /// are dropped and the block is freed during unwinding. Panics on capacity
    /// overflow, as [`builder`](Self::builder) does. Otherwise does not panic
    /// on its own: the [`Bitmap`] contract guarantees `count_ones() <= A::LEN`
    /// and that `bits()` yields each of the `count_ones()` set bits once,
    /// ascending, so the internal `expect`s cannot fire.
    ///
    /// # Examples
    ///
    /// A decoder of a compact form that stores the present-slot bitmap first,
    /// then one value per set bit in ascending index order, treating too few
    /// or too many values as corruption:
    ///
    /// ```
    /// use arity_arrays::Arity16;
    /// use arity_arrays::PackedArray;
    /// use arity_arrays::index::U4;
    ///
    /// fn decode(bitmap: u16, values: &[u32]) -> Result<PackedArray<u32, Arity16>, &'static str> {
    ///     let mut values = values.iter().copied();
    ///     let array =
    ///         PackedArray::try_from_bitmap_fn(bitmap, |_| values.next().ok_or("too few values"))?;
    ///     if values.next().is_some() {
    ///         return Err("too many values");
    ///     }
    ///     Ok(array)
    /// }
    ///
    /// // Bits 2 and 9 are set.
    /// let p = decode(0b10_0000_0100, &[20, 90]).expect("one value per set bit");
    /// assert_eq!(p.get(U4::new_masked(9)), Some(&90));
    ///
    /// assert_eq!(decode(0b10_0000_0100, &[20]), Err("too few values"));
    /// assert_eq!(decode(0b10_0000_0100, &[20, 90, 0]), Err("too many values"));
    /// ```
    pub fn try_from_bitmap_fn<E>(
        bitmap: A::Bitmap,
        mut f: impl FnMut(A::Index) -> Result<T, E>,
    ) -> Result<Self, E> {
        let mut builder = Self::builder(bitmap.count_ones() as usize)
            .expect("`Bitmap` contract: `count_ones()` is at most the bitmap width, `A::LEN`");
        // On an early return (`?`) or a panic in `f`, `builder` drops, which
        // drops the values pushed so far and frees the block.
        for index in bitmap.bits() {
            let value = f(index)?;
            builder.push(index, value).expect(
                "`Bitmap` contract: `bits()` yields at most `count_ones()` indices, strictly \
                 ascending",
            );
        }
        Ok(builder
            .finish()
            .expect("`Bitmap` contract: `bits()` yields exactly `count_ones()` indices"))
    }

    /// Returns the bitmap of present slots (`A::Bitmap::ZERO` when empty).
    ///
    /// `A::Bitmap` is the arity's backing integer; for
    /// [`Arity256`](crate::Arity256) it is `U256`, re-exported from `ethnum`
    /// and nameable as `<Arity256 as Arity>::Bitmap`.
    #[must_use]
    pub const fn bitmap(&self) -> A::Bitmap {
        match self.0 {
            None => A::Bitmap::ZERO,
            // SAFETY: `Some` ↔ a live allocation with an initialised bitmap.
            Some(p) => unsafe { p.as_ref().bitmap },
        }
    }

    /// Returns the number of present elements.
    #[must_use]
    pub fn count(&self) -> usize {
        self.bitmap().count_ones() as usize
    }

    /// Returns the number of heap bytes this array currently owns: `0` when
    /// empty, otherwise the exact size of the block holding the present
    /// elements (the `bitmap` header plus `count` elements, padded to
    /// alignment). Equals `bitmap + occupancy × size_of::<T>` plus header
    /// padding; the only allocation the type ever makes.
    #[must_use]
    pub fn allocated_size(&self) -> usize {
        self.0.map_or(0, |ptr| {
            // SAFETY: `Some` ↔ a live allocation with an initialised bitmap,
            // sized by `alloc_layout::<Inner<A, T>, T>(count)`.
            let count = unsafe { ptr.as_ref().bitmap }.count_ones() as usize;
            alloc_layout::<Inner<A, T>, T>(count).size()
        })
    }

    /// Returns `true` if there are no elements.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// Returns a reference to the element at `index`, or `None` if absent.
    ///
    /// Fallible, unlike the sibling
    /// [`FixedArray::get`](crate::FixedArray::get), which is total and returns
    /// `&T` because every slot of a `FixedArray<T, A>` holds a `T`. The sparse
    /// counterpart this type converts to and from is
    /// `FixedArray<Option<T>, A>`, whose `get` returns `&Option<T>` rather
    /// than the `Option<&T>` returned here; [`Option::as_ref`] bridges the
    /// two.
    #[must_use]
    pub fn get(&self, index: A::Index) -> Option<&T> {
        let ptr = self.0?;
        // SAFETY: `ptr` is valid per the invariant.
        let bm = unsafe { ptr.as_ref().bitmap };
        if !bm.test(index) {
            return None;
        }
        let rank = bm.rank(index) as usize;
        // SAFETY: `index` is present, so `rank < count`; `data_ptr` is valid
        // and `.add(rank)` is within the allocation, pointing at an
        // initialised `T`.
        Some(unsafe { &*data_ptr(ptr).add(rank) })
    }

    /// Returns the element at dense storage position `rank`, skipping the
    /// bitmap `test`/`rank` that [`get`](Self::get) performs. Lets
    /// [`Iter`] reuse a running rank counter instead of re-scanning
    /// the bitmap per slot.
    ///
    /// # Safety
    /// The array must be non-empty and `rank` must be `< self.count()`.
    unsafe fn elem_at_rank(&self, rank: usize) -> &T {
        // SAFETY: the array is non-empty per the precondition, so `self.0` is
        // `Some`; the pointer is valid per the type invariant.
        let ptr = unsafe { self.0.unwrap_unchecked() };
        // SAFETY: `rank < count` per the precondition;
        // `data_ptr(ptr).add(rank)` is an initialised element within
        // the allocation.
        unsafe { &*data_ptr(ptr).add(rank) }
    }

    /// Iterates over present elements as `(A::Index, &T)`, ascending.
    /// Double-ended.
    pub fn iter_present(&self) -> PresentIter<'_, T, A> {
        self.0.map_or_else(
            || PresentIter {
                bits: A::Bitmap::ZERO.bits(),
                data: core::ptr::null(),
                count: 0,
                front_rank: 0,
                back_consumed: 0,
                _marker: PhantomData,
            },
            // SAFETY: `Some` ↔ a valid allocation with initialised
            // bitmap/elements.
            |ptr| unsafe {
                let bitmap = ptr.as_ref().bitmap;
                PresentIter {
                    bits: bitmap.bits(),
                    data: data_ptr(ptr).cast_const(),
                    count: bitmap.count_ones() as usize,
                    front_rank: 0,
                    back_consumed: 0,
                    _marker: PhantomData,
                }
            },
        )
    }

    /// Iterates over all `A::LEN` slots as `(A::Index, Option<&T>)`, ascending.
    /// Double-ended.
    pub fn iter(&self) -> Iter<'_, T, A> {
        let bitmap = self.bitmap();
        Iter {
            array: self,
            bitmap,
            count: bitmap.count_ones() as usize,
            slots: A::Index::all(),
            front_rank: 0,
            back_consumed: 0,
        }
    }

    /// Iterates over present elements as `(A::Index, &mut T)`, ascending, for
    /// in-place mutation. Double-ended, exact-size, and fused.
    ///
    /// The mutable counterpart of [`iter_present`](Self::iter_present) and the
    /// bulk counterpart of the single-slot [`get_mut`](Self::get_mut): a whole
    /// present-set update (e.g. adding to every value) is one linear walk
    /// rather than a `get_mut` per index. Which slots are present is
    /// unchanged — the iterator hands out `&mut T` to the existing elements
    /// and never inserts or removes.
    pub fn iter_present_mut(&mut self) -> PresentIterMut<'_, T, A> {
        // Storage is a dense, contiguous run in ascending-rank order, so the
        // set-bit indices (which advance in that same order) zip one-to-one
        // with a plain slice `iter_mut` — each `&mut T` handed out
        // exactly once, with no unchecked per-element pointer
        // arithmetic.
        let (bitmap, elems) = self.present_slice_mut();
        PresentIterMut {
            inner: bitmap.bits().zip(elems.iter_mut()),
        }
    }

    /// Iterates over all `A::LEN` slots as `(A::Index, Option<&mut T>)`,
    /// ascending, for in-place mutation. Double-ended — the mutable analogue of
    /// [`iter`](Self::iter), and what `&mut array` iterates.
    pub fn iter_mut(&mut self) -> IterMut<'_, T, A> {
        let (bitmap, elems) = self.present_slice_mut();
        IterMut {
            slots: A::Index::all(),
            bitmap,
            elems: elems.iter_mut(),
        }
    }

    /// The membership bitmap paired with the dense element slice, shared by
    /// [`iter_present_mut`](Self::iter_present_mut) and
    /// [`iter_mut`](Self::iter_mut).
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "the &mut receiver is the exclusive borrow that lets callers hand out &mut T; no field is written, so clippy cannot see the borrow is load-bearing"
    )]
    fn present_slice_mut(&mut self) -> (A::Bitmap, &mut [T]) {
        self.0.map_or_else(
            || (A::Bitmap::ZERO, &mut [][..]),
            // SAFETY: `Some` ↔ a valid allocation with an initialised bitmap
            // and `count` initialised, contiguous elements, exclusively
            // borrowed through `&mut self`.
            |ptr| unsafe {
                let bitmap = ptr.as_ref().bitmap;
                let count = bitmap.count_ones() as usize;
                (
                    bitmap,
                    core::slice::from_raw_parts_mut(data_ptr(ptr), count),
                )
            },
        )
    }

    /// Returns a mutable reference to the element at `index`, or `None` if
    /// absent. Does not change which slots are present (no reallocation).
    ///
    /// Fallible, unlike the sibling
    /// [`FixedArray::get_mut`](crate::FixedArray::get_mut) — see
    /// [`get`](Self::get) for why the two differ.
    pub fn get_mut(&mut self, index: A::Index) -> Option<&mut T> {
        let ptr = self.0?;
        // SAFETY: `ptr` is valid per the type invariant.
        let bm = unsafe { ptr.as_ref().bitmap };
        if !bm.test(index) {
            return None;
        }
        let rank = bm.rank(index) as usize;
        // SAFETY: `index` is present, so `rank < count`;
        // `data_ptr(ptr).add(rank)` is an initialised element within
        // the allocation. The borrow is tied to `&mut self`, which
        // gives exclusive access for its lifetime.
        Some(unsafe { &mut *data_ptr(ptr).add(rank) })
    }

    /// Inserts `value` at `index`, returning the previous value if the slot was
    /// already present (otherwise `None`).
    ///
    /// On a new insertion the array reallocates to exactly hold one more
    /// element (`O(count)` move). Overwriting a present slot is in place.
    ///
    /// # Panics
    ///
    /// Panics on capacity overflow — see the type-level note
    /// (`size_of::<T>() * A::LEN <= isize::MAX`).
    pub fn insert(&mut self, index: A::Index, value: T) -> Option<T> {
        let Some(ptr) = self.0 else {
            // Empty → fresh single-element block.
            let bitmap = A::Bitmap::ZERO.with_bit(index);
            debug_assert_eq!(bitmap.count_ones(), 1);
            // SAFETY: `count == 1 == bitmap.count_ones() > 0`; the write below
            // initialises the sole element slot before any read.
            let inner = unsafe { alloc_block::<A, T>(bitmap, 1) };
            // SAFETY: `inner` is freshly allocated; `data_ptr(inner)` is its
            // first (uninitialised) element slot; `write`
            // initialises it.
            unsafe { data_ptr(inner).write(value) };
            self.0 = Some(inner);
            return None;
        };
        // SAFETY: `ptr` is valid per the type invariant.
        let bm = unsafe { ptr.as_ref().bitmap };
        let rank = bm.rank(index) as usize;
        if bm.test(index) {
            // Present → overwrite in place; return the old value.
            // SAFETY: `index` present ⇒ `rank < count`;
            // `data_ptr(ptr).add(rank)` is an initialised element;
            // `&mut self` gives exclusive access, so forming `&mut
            // *slot` and `mem::replace` (read old, write new) is
            // sound and drops nothing.
            Some(unsafe { core::mem::replace(&mut *data_ptr(ptr).add(rank), value) })
        } else {
            // Absent → grow by one: new block, copy the two segments around
            // `rank`.
            let old_count = bm.count_ones() as usize;
            let new_count = old_count + 1;
            let new_bm = bm.with_bit(index);
            debug_assert_eq!(new_bm.count_ones() as usize, new_count);
            // SAFETY: `new_count == new_bm.count_ones() > 0`; the copies +
            // write below initialise all `new_count` slots before
            // any read.
            let new_inner = unsafe { alloc_block::<A, T>(new_bm, new_count) };
            // SAFETY: `ptr` is valid per the type invariant; base of
            // `old_count` initialised elements.
            let src = unsafe { data_ptr(ptr) };
            // SAFETY: `new_inner` is freshly allocated; base of `new_count`
            // slots.
            let dst = unsafe { data_ptr(new_inner) };
            // SAFETY: `rank <= old_count`. Copy `[0, rank)` to `dst[0..]`,
            // write `value` at `dst[rank]`, copy the old `[rank,
            // old_count)` to `dst[rank+1..]`. `copy_nonoverlapping`
            // moves the elements bitwise (no drop, no user code);
            // the old block is freed without dropping.
            unsafe {
                core::ptr::copy_nonoverlapping(src, dst, rank);
                dst.add(rank).write(value);
                core::ptr::copy_nonoverlapping(src.add(rank), dst.add(rank + 1), old_count - rank);
            }
            // SAFETY: the old block came from `alloc_layout::<Inner<A, T>,
            // T>(old_count)`; its elements were moved out above, so
            // free it without dropping.
            unsafe {
                dealloc(
                    ptr.as_ptr().cast(),
                    alloc_layout::<Inner<A, T>, T>(old_count),
                );
            };
            self.0 = Some(new_inner);
            None
        }
    }

    /// If exactly one entry is present, removes and returns it with its index;
    /// otherwise returns `None` and leaves the array unchanged.
    ///
    /// This is the branch-collapse step of a trie: a node that has been reduced
    /// to a single child is replaced by that child. The occupancy test reads
    /// only the block's header bitmap, so the common "more than one child"
    /// case costs a popcount and never touches the element storage.
    ///
    /// Mirrors [`FixedArray::take_only_child`](crate::FixedArray::take_only_child).
    pub fn take_only_child(&mut self) -> Option<(A::Index, T)> {
        let bitmap = self.bitmap();
        if bitmap.count_ones() != 1 {
            return None;
        }
        let only = bitmap.bits().next()?;
        self.remove(only).map(|value| (only, value))
    }

    /// Removes and returns the element at `index`, or `None` if absent.
    ///
    /// Reallocates to exactly hold one fewer element (`O(count)` move);
    /// removing the last element deallocates and leaves the array empty.
    pub fn remove(&mut self, index: A::Index) -> Option<T> {
        let ptr = self.0?;
        // SAFETY: `ptr` is valid per the type invariant.
        let bm = unsafe { ptr.as_ref().bitmap };
        if !bm.test(index) {
            return None;
        }
        let rank = bm.rank(index) as usize;
        let old_count = bm.count_ones() as usize;
        let new_count = old_count - 1;
        if new_count == 0 {
            // Last element removed → deallocate, become empty (upholds
            // "allocated ⇒ bitmap != ZERO").
            // SAFETY: `index` present ⇒ `rank < old_count`; `read` moves the
            // sole element out (returned to the caller, not dropped
            // here).
            let removed = unsafe { data_ptr(ptr).add(rank).read() };
            // SAFETY: the sole element was moved out above; free the old block.
            unsafe {
                dealloc(
                    ptr.as_ptr().cast(),
                    alloc_layout::<Inner<A, T>, T>(old_count),
                );
            };
            self.0 = None;
            return Some(removed);
        }
        let new_bm = bm.without_bit(index);
        debug_assert_eq!(new_bm.count_ones() as usize, new_count);
        // Allocate the new block BEFORE moving any element out, so there is no
        // unwind window in which the moved-out slot could be double-dropped.
        // SAFETY: `new_count == new_bm.count_ones() > 0`; the read + two copies
        // below initialise all `new_count` slots before any read.
        let new_inner = unsafe { alloc_block::<A, T>(new_bm, new_count) };
        // SAFETY: `ptr` is valid per the type invariant; base of `old_count`
        // initialised elements.
        let src = unsafe { data_ptr(ptr) };
        // SAFETY: `new_inner` is freshly allocated; base of `new_count` slots.
        let dst = unsafe { data_ptr(new_inner) };
        // SAFETY: `index` present ⇒ `rank < old_count`; `read` moves the
        // removed element out (returned to the caller, not dropped
        // here).
        let removed = unsafe { src.add(rank).read() };
        // SAFETY: copy the survivors `[0, rank)` and `[rank+1, old_count)`
        // around the already-read-out slot `rank`. Bitwise move, no
        // drop.
        unsafe {
            core::ptr::copy_nonoverlapping(src, dst, rank);
            core::ptr::copy_nonoverlapping(src.add(rank + 1), dst.add(rank), old_count - rank - 1);
        }
        // SAFETY: survivors moved, removed element read out; free the old
        // block.
        unsafe {
            dealloc(
                ptr.as_ptr().cast(),
                alloc_layout::<Inner<A, T>, T>(old_count),
            );
        };
        self.0 = Some(new_inner);
        Some(removed)
    }
}

/// Builds a [`PackedArray`] of a count known up front, one element at a time
/// in strictly ascending index order. Created by [`PackedArray::builder`].
///
/// For a non-zero `count`, the builder allocates the exact-size block once,
/// when it is created, and [`push`](Self::push) writes each value into the
/// next slot of that block. [`finish`](Self::finish) then hands the block to
/// the array without copying or reallocating. A zero `count` allocates
/// nothing and finishes as an empty array. Neither step stages the elements in
/// a full-width `FixedArray<Option<T>, A>` temporary, as
/// [`collect`](PackedArray::from_iter) does.
///
/// # Ordering and errors
///
/// Every index must be strictly greater than the one pushed before it, and
/// exactly `count` values must be pushed before `finish` succeeds. The order is
/// strict, rather than sorting or last-write-wins, because `PackedArray`
/// stores its elements in ascending index order and the input this builder
/// serves (a decoder reading untrusted bytes, or a walk of another sorted
/// container) already arrives ascending. For untrusted input a descending or
/// repeated index, too many values, or too few is exactly the corruption a
/// decoder should report rather than silently repair, so each one is an
/// error: [`PushError`] (with a [`PushErrorKind`]) from `push`, or
/// [`FinishError`] from `finish`.
///
/// A failed `push` leaves the builder unchanged and hands the rejected value
/// back, so the caller may keep pushing. This cannot produce a half-valid
/// array, because `finish` still requires exactly `count` strictly ascending
/// pushes. A decoder that treats any error as corruption propagates it with
/// `?`, which drops the builder. Resuming serves a caller that merges a sorted
/// source containing duplicates first-wins: it discards the value an
/// [`OutOfOrder`](PushErrorKind::OutOfOrder) error hands back and continues.
///
/// Dropping the builder, or a `finish` that fails, drops every value pushed so
/// far and frees the block. If an element's destructor panics while those
/// values are being dropped, the panic propagates out of the drop (or out of
/// `finish`) after every remaining value has been dropped and the block freed.
#[must_use = "dropping a builder drops the pushed values; call `finish` to obtain the array"]
pub struct PackedBuilder<T, A: Arity> {
    /// The block under construction; `None` if and only if `count == 0`.
    ///
    /// Invariant: when `Some`, a live block from `alloc_uninit::<A, T>(count)`
    /// owned by this builder, whose slots `0..len` are initialised, whose
    /// remaining slots are uninitialised, and whose header `bitmap` is not yet
    /// written.
    inner: Option<NonNull<Inner<A, T>>>,
    /// Exactly the `len` indices pushed so far.
    bitmap: A::Bitmap,
    /// The most recently pushed index (the greatest so far), or `None` before
    /// the first push.
    last: Option<A::Index>,
    /// Number of values pushed; `len <= count`.
    len: usize,
    /// The element count the block was allocated for.
    count: usize,
    /// Marks ownership of the pushed `T`s for drop check and auto traits.
    _owns: PhantomData<alloc::boxed::Box<T>>,
}

impl<T, A: Arity> PackedBuilder<T, A> {
    /// Writes `value` into the next slot as the element at `index`.
    ///
    /// # Errors
    ///
    /// Hands `value` back in a [`PushError`] and leaves the builder unchanged
    /// if the builder already holds `count` values
    /// ([`Full`](PushErrorKind::Full)), or else if `index` is not strictly
    /// greater than every index pushed so far
    /// ([`OutOfOrder`](PushErrorKind::OutOfOrder); this covers a repeated
    /// index). `Full` is checked first: a full builder accepts no index at
    /// all, so reporting the ordering would point at the wrong defect.
    pub fn push(&mut self, index: A::Index, value: T) -> Result<(), PushError<T>> {
        // `inner` is `None` only when `count == 0`, where `len == count` holds,
        // so filtering on `len < count` makes the `Some` arm exactly the
        // "room remains" case.
        let Some(inner) = self.inner.filter(|_| self.len < self.count) else {
            return Err(PushError {
                kind: PushErrorKind::Full,
                value,
            });
        };
        if self.last >= Some(index) {
            return Err(PushError {
                kind: PushErrorKind::OutOfOrder,
                value,
            });
        }
        // SAFETY: `len < count`, so per the builder invariant `inner` is a
        // live block from `alloc_uninit::<A, T>(count)` and slot `len` is in
        // bounds and uninitialised. `write` runs no user code, so no partial
        // state is observable; the three updates below complete the step.
        unsafe { data_ptr(inner).add(self.len).write(value) };
        self.len += 1;
        self.bitmap = self.bitmap.with_bit(index);
        self.last = Some(index);
        Ok(())
    }

    /// Returns the number of values pushed so far.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if no value has been pushed yet.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the number of values still to push before
    /// [`finish`](Self::finish) succeeds (`count - len`).
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.count - self.len
    }

    /// Completes the build, returning an array of exactly `count` elements.
    ///
    /// # Errors
    ///
    /// Returns a [`FinishError`] if fewer than `count` values were pushed. The
    /// builder is consumed either way: on error the pushed values are dropped
    /// and the block is freed. If an element's destructor panics while those
    /// values are being dropped, the panic propagates out of `finish` after
    /// every remaining value has been dropped and the block freed.
    pub fn finish(self) -> Result<PackedArray<T, A>, FinishError> {
        if self.len < self.count {
            // `self` drops on return; `Drop` drops the pushed values and frees
            // the block.
            return Err(FinishError {
                expected: self.count,
                pushed: self.len,
            });
        }
        // The block now passes to the array, so the builder's `Drop` must not
        // run.
        let this = ManuallyDrop::new(self);
        let Some(inner) = this.inner else {
            return Ok(PackedArray::new());
        };
        debug_assert_eq!(this.bitmap.count_ones() as usize, this.count);
        // SAFETY: `inner` is a live block from `alloc_uninit::<A, T>(count)`
        // whose `count` slots are all initialised (`len == count`). Writing
        // the bitmap initialises the header, as `alloc_block` does. The
        // header then satisfies `PackedArray`'s invariant: `count > 0` (inner
        // is `Some`), and strictly ascending pushes set `count` distinct bits,
        // so `bitmap.count_ones() == count` and `bitmap != ZERO`.
        unsafe { (&raw mut (*inner.as_ptr()).bitmap).write(this.bitmap) };
        Ok(PackedArray(Some(inner), PhantomData))
    }
}

impl<T, A: Arity> Drop for PackedBuilder<T, A> {
    fn drop(&mut self) {
        let Some(inner) = self.inner else { return };
        // `inner` is a live `alloc_uninit::<A, T>(count)` block that this
        // builder exclusively owns, with `len` initialised leading slots, as
        // `FillGuard` requires. Its `Drop` drops those slots and frees the
        // block, freeing it even if an element destructor panics. It reads
        // no header, so the unwritten bitmap is never observed.
        drop(FillGuard {
            inner,
            initialized: self.len,
            capacity: self.count,
        });
    }
}

/// Reports the progress counts only; the pushed values are not shown, so no
/// `T: Debug` bound is needed.
impl<T, A: Arity> core::fmt::Debug for PackedBuilder<T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PackedBuilder")
            .field("len", &self.len)
            .field("remaining", &self.remaining())
            .finish_non_exhaustive()
    }
}

// SAFETY: the builder exclusively owns its block and the `T`s pushed into it,
// and stores an `A::Bitmap` and an `Option<A::Index>` by value. Sending it
// moves exactly those values to another thread, so it is sound when `T`,
// `A::Bitmap`, and `A::Index` are all `Send`, which the bounds require. The
// `A::Index` bound is spelled out rather than inferred from the index types
// `arity-index` provides today, so the compiler checks it.
unsafe impl<T: Send, A: Arity> Send for PackedBuilder<T, A>
where
    A::Bitmap: Send,
    A::Index: Send,
{
}
// SAFETY: a shared reference yields no `&T` (only the `len` and `remaining`
// counts) and the builder has no interior mutability, so sharing it shares
// only the stored `T`s, `A::Bitmap`, and `Option<A::Index>`. This is sound
// when `T`, `A::Bitmap`, and `A::Index` are all `Sync`, which the bounds
// require.
unsafe impl<T: Sync, A: Arity> Sync for PackedBuilder<T, A>
where
    A::Bitmap: Sync,
    A::Index: Sync,
{
}

// The builder holds `Option<NonNull<Inner<A, T>>>` plus a zero-sized
// `PhantomData<Box<T>>` marker, so the compiler's auto-derived
// `UnwindSafe`/`RefUnwindSafe` impls would require the heap-allocated
// `Inner<A, T>` to be `RefUnwindSafe`, i.e. both `T` and `A::Bitmap`. These
// hand-written impls bound only `T`, matching `PackedArray` and deliberately
// dropping the implicit `A::Bitmap: RefUnwindSafe` requirement (which `Arity`
// does not guarantee): the builder owns its pushed values with no shared or
// cyclic state, and a failed `push` changes nothing, so unwind-safety follows
// from `T` alone.
impl<T: core::panic::UnwindSafe, A: Arity> core::panic::UnwindSafe for PackedBuilder<T, A> {}
impl<T: core::panic::RefUnwindSafe, A: Arity> core::panic::RefUnwindSafe for PackedBuilder<T, A> {}

/// Why [`PackedBuilder::push`] rejected a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushErrorKind {
    /// The index was not strictly greater than every index already pushed.
    /// This includes repeating an index.
    OutOfOrder,
    /// The builder already holds the `count` values it was created for.
    Full,
}

impl core::fmt::Display for PushErrorKind {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::OutOfOrder => {
                "index out of order: not strictly greater than the previously pushed index"
            }
            Self::Full => "builder full: already holds the count of values it was created with",
        })
    }
}

impl core::error::Error for PushErrorKind {}

/// The error returned by [`PackedBuilder::push`]: the reason the value was
/// rejected, and the value itself, handed back.
///
/// `Debug` shows only the [`kind`](Self::kind), never the value, so this type
/// implements [`Error`](core::error::Error) without a `T: Debug` bound (as
/// `std::sync::mpsc::SendError` does).
pub struct PushError<T> {
    kind: PushErrorKind,
    value: T,
}

impl<T> PushError<T> {
    /// Returns why the value was rejected.
    #[must_use]
    pub const fn kind(&self) -> PushErrorKind {
        self.kind
    }

    /// Returns the rejected value.
    #[must_use]
    pub fn into_value(self) -> T {
        self.value
    }
}

impl<T> core::fmt::Debug for PushError<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PushError")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl<T> core::fmt::Display for PushError<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Display::fmt(&self.kind, f)
    }
}

impl<T> core::error::Error for PushError<T> {}

/// The error returned by [`PackedBuilder::finish`] when fewer values were
/// pushed than the builder was created for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinishError {
    expected: usize,
    pushed: usize,
}

impl FinishError {
    /// Returns the `count` the builder was created with.
    #[must_use]
    pub const fn expected(&self) -> usize {
        self.expected
    }

    /// Returns the number of values pushed before `finish`.
    #[must_use]
    pub const fn pushed(&self) -> usize {
        self.pushed
    }
}

impl core::fmt::Display for FinishError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "builder finished with too few values: expected {}, pushed {}",
            self.expected, self.pushed,
        )
    }
}

impl core::error::Error for FinishError {}

/// Indexes a present element, panicking if the slot is absent.
///
/// Mirrors [`BTreeMap`](alloc::collections::BTreeMap) and `std`'s `HashMap`,
/// which pair a panicking `Index` with a fallible `get`. Like them, this type
/// deliberately does **not** implement [`IndexMut`](core::ops::IndexMut):
/// `index_mut` receives no value to insert, so it could only panic on an
/// absent slot — which would make `array[i] = v` a runtime panic on the very
/// line that *inserts* on a `FixedArray<Option<T>, A>`. Use
/// [`get_mut`](PackedArray::get_mut) to mutate a present element, or
/// [`insert`](PackedArray::insert) to add one.
impl<T, A: Arity> Index<A::Index> for PackedArray<T, A> {
    type Output = T;

    /// Returns a reference to the element at `index`.
    ///
    /// # Panics
    ///
    /// Panics if no element is present at `index`. Use
    /// [`get`](PackedArray::get) when absence is expected.
    fn index(&self, index: A::Index) -> &T {
        self.get(index).expect("no entry found for index")
    }
}

impl<T, A: Arity> Default for PackedArray<T, A> {
    fn default() -> Self {
        Self::new()
    }
}

/// Collects `(index, value)` pairs into an exactly-sized packed block.
impl<T, A: Arity> FromIterator<(A::Index, T)> for PackedArray<T, A> {
    /// If the iterator yields the same index more than once, the last value
    /// wins and the earlier ones are dropped — as with
    /// [`BTreeMap`](alloc::collections::BTreeMap) and `std`'s `HashMap`.
    ///
    /// The pairs are staged in a `FixedArray<Option<T>, A>` and converted
    /// through [`From`], so this allocates **at most once** regardless of the
    /// pair count. Building the same array with repeated
    /// [`insert`](PackedArray::insert) would instead reallocate for every new
    /// element. The trade is a full-width `FixedArray<Option<T>, A>` temporary
    /// — the same one `From<GappedArray<T, A>>` already materializes.
    ///
    /// A caller that knows the element count up front and yields indices in
    /// strictly ascending order can use [`PackedArray::builder`] instead: it
    /// allocates the exact-size block once and writes each value straight
    /// into it, with no temporary, and it reports a repeated or out-of-order
    /// index as an error rather than keeping the last value.
    fn from_iter<I: IntoIterator<Item = (A::Index, T)>>(iter: I) -> Self {
        let mut staged = FixedArray::<Option<T>, A>::new();
        for (index, value) in iter {
            staged[index] = Some(value);
        }
        staged.into()
    }
}

/// Inserts each `(index, value)` pair into an existing array.
impl<T, A: Arity> Extend<(A::Index, T)> for PackedArray<T, A> {
    /// The last value wins for a repeated index, and any displaced value is
    /// dropped.
    ///
    /// Each *new* index reallocates (`O(count)` per insertion — see
    /// [`insert`](PackedArray::insert)). Unlike
    /// [`from_iter`](PackedArray::from_iter) this cannot stage through a
    /// `FixedArray<Option<T>, A>`, because staging would have to move the
    /// existing elements out first, and an iterator that panicked partway
    /// would take them down with it. Collect with
    /// [`FromIterator`](PackedArray::from_iter) when building from scratch.
    fn extend<I: IntoIterator<Item = (A::Index, T)>>(&mut self, iter: I) {
        for (index, value) in iter {
            self.insert(index, value);
        }
    }
}

/// Moves each `Some` element of a `FixedArray<Option<T>, A>` into a packed
/// block; `None` slots are dropped.
impl<T, A: Arity> From<FixedArray<Option<T>, A>> for PackedArray<T, A> {
    fn from(src: FixedArray<Option<T>, A>) -> Self {
        // Pass 1 (by ref): compute the bitmap.
        let mut bitmap = A::Bitmap::ZERO;
        for (i, slot) in &src {
            if slot.is_some() {
                bitmap = bitmap.with_bit(i);
            }
        }
        if bitmap.is_zero() {
            return Self::new();
        }
        let count = bitmap.count_ones() as usize;
        // SAFETY: `count == bitmap.count_ones() > 0`; the fill loop below
        // initialises all `count` slots before the value is observed.
        let inner = unsafe { alloc_block::<A, T>(bitmap, count) };
        // SAFETY: `inner` valid; `data_ptr` is the base of `count` element
        // slots.
        let dp = unsafe { data_ptr(inner) };
        // Pass 2 (by value): move each `Some` into the next dense slot. No
        // `FillGuard` is needed here: moving an owned value out of `Some`
        // cannot panic and dropping a `None` runs no user code, so
        // there is no partial-init window to clean up on unwind.
        let mut rank = 0usize;
        for (_i, slot) in src {
            if let Some(v) = slot {
                // SAFETY: `rank < count`; `dp.add(rank)` is an uninitialised
                // slot within the allocation; `write`
                // initialises it.
                unsafe { dp.add(rank).write(v) };
                rank += 1;
            }
        }
        Self(Some(inner), PhantomData)
    }
}

/// Clones each present element of a `&FixedArray<Option<T>, A>` into a packed
/// block.
impl<T: Clone, A: Arity> From<&FixedArray<Option<T>, A>> for PackedArray<T, A> {
    fn from(src: &FixedArray<Option<T>, A>) -> Self {
        let mut bitmap = A::Bitmap::ZERO;
        for (i, slot) in src {
            if slot.is_some() {
                bitmap = bitmap.with_bit(i);
            }
        }
        if bitmap.is_zero() {
            return Self::new();
        }
        let count = bitmap.count_ones() as usize;
        // SAFETY: `count == bitmap.count_ones() > 0`; the guarded fill loop
        // initialises all `count` slots (or the guard cleans up on unwind).
        let inner = unsafe { alloc_block::<A, T>(bitmap, count) };
        // SAFETY: `inner` valid; `data_ptr` is the base of `count` element
        // slots.
        let dp = unsafe { data_ptr(inner) };
        // `T::clone` may panic; the guard frees already-cloned elements + the
        // block on unwind.
        let mut guard = FillGuard {
            inner,
            initialized: 0,
            capacity: count,
        };
        for (_i, v) in src.iter_present() {
            // SAFETY: at most `count` present elements; `dp.add(initialized)`
            // is an uninitialised in-bounds slot; `write`
            // initialises it.
            unsafe { dp.add(guard.initialized).write(v.clone()) };
            guard.initialized += 1;
        }
        core::mem::forget(guard);
        Self(Some(inner), PhantomData)
    }
}

/// Moves each element of a `PackedArray` back into a `FixedArray<Option<T>, A>`
/// (no `T: Clone` bound).
impl<T, A: Arity> From<PackedArray<T, A>> for FixedArray<Option<T>, A> {
    fn from(src: PackedArray<T, A>) -> Self {
        let mut out = Self::new();
        // Prevent `PackedArray::drop` so we can move elements out, then free.
        let src = core::mem::ManuallyDrop::new(src);
        if let Some(ptr) = src.0 {
            // SAFETY: `ptr` valid per the invariant.
            let bitmap = unsafe { ptr.as_ref().bitmap };
            let count = bitmap.count_ones() as usize;
            // SAFETY: `ptr` valid; base of `count` initialised elements.
            let dp = unsafe { data_ptr(ptr) };
            for (rank, index) in bitmap.bits().enumerate() {
                // SAFETY: `rank < count`; `dp.add(rank)` is an initialised
                // element; `read` moves it out without
                // dropping. `ManuallyDrop` prevents a
                // double free; each element is read exactly once (bits() yields
                // each set index once, ascending == storage order).
                let v = unsafe { dp.add(rank).read() };
                out[index] = Some(v);
            }
            let layout = alloc_layout::<Inner<A, T>, T>(count);
            // SAFETY: elements moved out; sole deallocation of this block.
            unsafe { dealloc(ptr.as_ptr().cast(), layout) };
        }
        out
    }
}

/// Clones each present element of a `&PackedArray` into a
/// `FixedArray<Option<T>, A>`.
impl<T: Clone, A: Arity> From<&PackedArray<T, A>> for FixedArray<Option<T>, A> {
    fn from(src: &PackedArray<T, A>) -> Self {
        let mut out = Self::new();
        for (index, v) in src.iter_present() {
            out[index] = Some(v.clone());
        }
        out
    }
}

use arity_index::Niche;

/// Iterator over present elements of a [`PackedArray`]. See
/// [`PackedArray::iter_present`].
///
/// Drives off a `bits` cursor over the set bits plus two running rank counters
/// rather than recomputing `bitmap.rank(index)` per step, so each step is an
/// O(1) bit advance plus a counter bump — no repeated `rank` scan (mirroring
/// [`Iter`]). Because `bits` yields each set bit once — ascending from
/// the front, descending from the back — and packed elements are stored in
/// exactly that ascending-rank order, a bit yielded from the front has dense
/// rank `front_rank`, and one yielded from the back has dense rank
/// `count - 1 - back_consumed`.
///
/// # Safety
///
/// Invariant: `front_rank` counts the present elements yielded from the front
/// and `back_consumed` counts those yielded from the back, with
/// `front_rank + back_consumed <= count` at all times. Because `bits` yields
/// each set bit to exactly one end, no element is counted by both, so each
/// computed dense rank is `< count` — the bound the private `elem_at_rank`
/// helper requires.
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct PresentIter<'a, T, A: Arity> {
    bits: arity_bitmap::BitIter<A::Bitmap>,
    data: *const T,
    count: usize,
    front_rank: usize,
    back_consumed: usize,
    _marker: PhantomData<&'a T>,
}

impl<'a, T, A: Arity> PresentIter<'a, T, A> {
    /// Returns the element at dense storage position `rank`, paired with
    /// `index`. Skips the `bitmap.rank(index)` recompute by trusting the
    /// running counter the caller maintains.
    ///
    /// # Safety
    /// `data` must be non-null (the array non-empty) and `rank < count`.
    const unsafe fn elem_at_rank(&self, index: A::Index, rank: usize) -> (A::Index, &'a T) {
        // SAFETY: `rank < count` per the caller, so `data.add(rank)` is an
        // initialised element within the allocation; the reference is bounded
        // by `'a` via `PhantomData<&'a T>`.
        (index, unsafe { &*self.data.add(rank) })
    }
}

impl<T, A: Arity> Clone for PresentIter<'_, T, A> {
    fn clone(&self) -> Self {
        Self {
            bits: self.bits.clone(),
            data: self.data,
            count: self.count,
            front_rank: self.front_rank,
            back_consumed: self.back_consumed,
            _marker: PhantomData,
        }
    }
}

impl<T, A: Arity> core::fmt::Debug for PresentIter<'_, T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PresentIter")
            .field("remaining", &self.bits.len())
            .finish_non_exhaustive()
    }
}

impl<'a, T, A: Arity> Iterator for PresentIter<'a, T, A> {
    type Item = (A::Index, &'a T);
    fn next(&mut self) -> Option<Self::Item> {
        let index = self.bits.next()?;
        let rank = self.front_rank;
        self.front_rank += 1;
        // SAFETY: `index` is a set bit, so the array is non-empty (`data`
        // non-null) and `rank == rank(index) < count`.
        Some(unsafe { self.elem_at_rank(index, rank) })
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.bits.size_hint()
    }
    // No custom `fold`: with the dense contiguous storage, the compiler already
    // lowers the default `next()`-based fold to essentially the same code (a
    // measured A/B showed no gain beyond noise), unlike `GappedArray`'s
    // two-cursor iterator, which does benefit from delegating to
    // `BitIter::fold`.
}

impl<T, A: Arity> DoubleEndedIterator for PresentIter<'_, T, A> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let index = self.bits.next_back()?;
        let rank = self.count - 1 - self.back_consumed;
        self.back_consumed += 1;
        // SAFETY: `index` is a set bit, so the array is non-empty (`data`
        // non-null) and `rank == rank(index) < count`.
        Some(unsafe { self.elem_at_rank(index, rank) })
    }
}

impl<T, A: Arity> ExactSizeIterator for PresentIter<'_, T, A> {
    fn len(&self) -> usize {
        self.bits.len()
    }
}

impl<T, A: Arity> core::iter::FusedIterator for PresentIter<'_, T, A> {}

/// Iterator over all slots of a [`PackedArray`]. See [`PackedArray::iter`].
///
/// Drives off a `bitmap` snapshot and two running rank counters rather than
/// calling [`PackedArray::get`] per slot, so each step is an O(1) bit `test`
/// plus a counter bump — no repeated `rank` scan. `slots` (the index range)
/// owns termination and front/back crossing; because it partitions the indices
/// between the two ends, a present index yielded from the front has dense rank
/// `front_rank`, and one yielded from the back has dense rank
/// `count - 1 - back_consumed`.
///
/// # Safety
///
/// Invariant: `front_rank` counts the present slots yielded from the front and
/// `back_consumed` counts those yielded from the back, with
/// `front_rank + back_consumed <= count` at all times. Because `slots`
/// partitions the index domain between the two ends, no present slot is counted
/// by both, so each computed dense rank is `< count` — which the private
/// `elem_at_rank` helper requires.
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct Iter<'a, T, A: Arity> {
    array: &'a PackedArray<T, A>,
    bitmap: A::Bitmap,
    count: usize,
    slots: arity_index::NicheRangeInclusive<A::Index>,
    front_rank: usize,
    back_consumed: usize,
}

impl<T, A: Arity> Clone for Iter<'_, T, A> {
    fn clone(&self) -> Self {
        Self {
            array: self.array,
            bitmap: self.bitmap,
            count: self.count,
            slots: self.slots.clone(),
            front_rank: self.front_rank,
            back_consumed: self.back_consumed,
        }
    }
}

impl<T, A: Arity> core::fmt::Debug for Iter<'_, T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Iter")
            .field("remaining", &self.len())
            .finish_non_exhaustive()
    }
}

impl<'a, T, A: Arity> Iterator for Iter<'a, T, A> {
    type Item = (A::Index, Option<&'a T>);
    fn next(&mut self) -> Option<Self::Item> {
        let i = self.slots.next()?;
        if self.bitmap.test(i) {
            // SAFETY: `i` is set, so the array is non-empty and
            // `front_rank == rank(i) < count`.
            let v = unsafe { self.array.elem_at_rank(self.front_rank) };
            self.front_rank += 1;
            Some((i, Some(v)))
        } else {
            Some((i, None))
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.slots.size_hint()
    }
}

impl<T, A: Arity> DoubleEndedIterator for Iter<'_, T, A> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let i = self.slots.next_back()?;
        if self.bitmap.test(i) {
            let rank = self.count - 1 - self.back_consumed;
            // SAFETY: `i` is set, so the array is non-empty and
            // `rank == rank(i) < count`.
            let v = unsafe { self.array.elem_at_rank(rank) };
            self.back_consumed += 1;
            Some((i, Some(v)))
        } else {
            Some((i, None))
        }
    }
}

impl<T, A: Arity> ExactSizeIterator for Iter<'_, T, A> {
    fn len(&self) -> usize {
        self.slots.len()
    }
}

impl<T, A: Arity> core::iter::FusedIterator for Iter<'_, T, A> {}

impl<'a, T, A: Arity> IntoIterator for &'a PackedArray<T, A> {
    type Item = (A::Index, Option<&'a T>);
    type IntoIter = Iter<'a, T, A>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Iterator over present elements of a [`PackedArray`] as `(A::Index, &mut T)`,
/// ascending, for in-place mutation.
///
/// See [`PackedArray::iter_present_mut`]; the mutable analogue of
/// [`PresentIter`].
///
/// A thin newtype over the set-bit cursor zipped with a `slice::IterMut` across
/// the dense storage — the same order — so it forwards the double-ended,
/// exact-size, and fused behavior of both without unchecked pointer work.
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct PresentIterMut<'a, T, A: Arity> {
    inner: core::iter::Zip<arity_bitmap::BitIter<A::Bitmap>, core::slice::IterMut<'a, T>>,
}

impl<T, A: Arity> core::fmt::Debug for PresentIterMut<'_, T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PresentIterMut")
            .field("remaining", &self.len())
            .finish_non_exhaustive()
    }
}

impl<'a, T, A: Arity> Iterator for PresentIterMut<'a, T, A> {
    type Item = (A::Index, &'a mut T);
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
    fn fold<Acc, F>(self, init: Acc, f: F) -> Acc
    where
        F: FnMut(Acc, Self::Item) -> Acc,
    {
        // Forward to the inner `Zip`. This does not reach `BitIter::fold`:
        // `Zip::fold` only specialises on std-internal traits
        // (`TrustedRandomAccessNoCoerce`, `TrustedLen`) that `BitIter` cannot
        // implement, so it is a `while let Some(x) = next()` loop over both
        // sides — the same drive as the default `Iterator::fold`, which
        // `PresentIter` measured as adequate for dense contiguous storage.
        self.inner.fold(init, f)
    }
}

impl<T, A: Arity> DoubleEndedIterator for PresentIterMut<'_, T, A> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.inner.next_back()
    }
    fn rfold<Acc, F>(self, init: Acc, f: F) -> Acc
    where
        F: FnMut(Acc, Self::Item) -> Acc,
    {
        self.inner.rfold(init, f)
    }
}

impl<T, A: Arity> ExactSizeIterator for PresentIterMut<'_, T, A> {
    fn len(&self) -> usize {
        self.inner.len()
    }
}

impl<T, A: Arity> core::iter::FusedIterator for PresentIterMut<'_, T, A> {}

/// Iterator over all slots of a [`PackedArray`] as `(A::Index, Option<&mut
/// T>)`, ascending, for in-place mutation.
///
/// See [`PackedArray::iter_mut`]; this is what `&mut array` iterates, the
/// mutable analogue of [`Iter`].
///
/// The slot range (`slots`) owns termination and front/back crossing; the
/// contiguous dense `elems` cursor supplies the `&mut T` for each present slot.
/// Because storage is in ascending-rank order — the same order the range visits
/// set bits — a present slot drawn from the front takes the front of `elems`
/// and one drawn from the back takes the back, so every element is handed out
/// exactly once. Absent slots yield `None` without touching `elems`.
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct IterMut<'a, T, A: Arity> {
    slots: arity_index::NicheRangeInclusive<A::Index>,
    bitmap: A::Bitmap,
    elems: core::slice::IterMut<'a, T>,
}

impl<T, A: Arity> core::fmt::Debug for IterMut<'_, T, A> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("IterMut")
            .field("remaining", &self.len())
            .finish_non_exhaustive()
    }
}

impl<'a, T, A: Arity> Iterator for IterMut<'a, T, A> {
    type Item = (A::Index, Option<&'a mut T>);
    fn next(&mut self) -> Option<Self::Item> {
        let i = self.slots.next()?;
        if self.bitmap.test(i) {
            let v = self
                .elems
                .next()
                .expect("a set bit has a matching dense element");
            Some((i, Some(v)))
        } else {
            Some((i, None))
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.slots.size_hint()
    }
}

impl<T, A: Arity> DoubleEndedIterator for IterMut<'_, T, A> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let i = self.slots.next_back()?;
        if self.bitmap.test(i) {
            let v = self
                .elems
                .next_back()
                .expect("a set bit has a matching dense element");
            Some((i, Some(v)))
        } else {
            Some((i, None))
        }
    }
}

impl<T, A: Arity> ExactSizeIterator for IterMut<'_, T, A> {
    fn len(&self) -> usize {
        self.slots.len()
    }
}

impl<T, A: Arity> core::iter::FusedIterator for IterMut<'_, T, A> {}

impl<'a, T, A: Arity> IntoIterator for &'a mut PackedArray<T, A> {
    type Item = (A::Index, Option<&'a mut T>);
    type IntoIter = IterMut<'a, T, A>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

/// Owned, consuming iterator over the present `(index, value)` pairs of a
/// [`PackedArray`], ascending by index. Created by
/// `<PackedArray as IntoIterator>::into_iter`.
///
/// Yields owned `(A::Index, T)`, present slots only — the same shape as
/// [`iter_present`](PackedArray::iter_present) but by value, and the inverse of
/// the `FromIterator` impl. This is deliberately **not** the shape of
/// `for _ in &array`, which walks every slot as `(A::Index, Option<&T>)`;
/// consuming a sparse array drains its present pairs, the way
/// [`BTreeMap`](alloc::collections::BTreeMap) and `std`'s `HashMap` do.
///
/// Storage is dense (rank order), so the not-yet-yielded elements are always
/// the contiguous rank range `[front, back)`; `Drop` drops exactly that range
/// and frees the block.
#[must_use = "iterators are lazy and do nothing unless consumed"]
pub struct IntoIter<T, A: Arity> {
    /// `Some` while a block is owned; `None` only when the source `PackedArray`
    /// was already empty (no allocation) at construction. The
    /// block is freed by this iterator's `Drop`, never by `PackedArray::drop`
    /// (the source was consumed via `ManuallyDrop`).
    ptr: Option<NonNull<Inner<A, T>>>,
    /// Logical indices not yet yielded, ascending == storage order. Drives the
    /// index half of each item and stays in lockstep with `front`/`back`.
    bits: arity_bitmap::BitIter<A::Bitmap>,
    /// Dense rank of the next front element; also the count already taken from
    /// the front.
    front: usize,
    /// One past the dense rank of the next back element.
    back: usize,
    /// Original element count — the allocation size, needed so `Drop`
    /// deallocates (via [`FreeOnDrop`]) with the same layout
    /// `alloc_uninit`/`alloc_block` allocated it with.
    count: usize,
}

impl<T, A: Arity> Iterator for IntoIter<T, A> {
    type Item = (A::Index, T);

    fn next(&mut self) -> Option<Self::Item> {
        let i = self.bits.next()?;
        // The k-th smallest set bit is stored at dense rank k; `front` counts
        // how many fronts were taken, so it is exactly this element's rank.
        let rank = self.front;
        self.front += 1;
        let ptr = self.ptr.expect("a set bit implies an allocated block");
        // SAFETY: `rank < back <= count`; `data_ptr(ptr).add(rank)` is an
        // initialised element not yet moved out (front advances past it, so no
        // later `next`/`Drop` reads it again); `read` moves it without
        // dropping.
        let v = unsafe { data_ptr(ptr).add(rank).read() };
        Some((i, v))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.bits.size_hint()
    }
}

impl<T, A: Arity> DoubleEndedIterator for IntoIter<T, A> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let i = self.bits.next_back()?;
        // The largest remaining set bit is stored at dense rank `back - 1`.
        self.back -= 1;
        let rank = self.back;
        let ptr = self.ptr.expect("a set bit implies an allocated block");
        // SAFETY: `front <= rank < count`; `data_ptr(ptr).add(rank)` is an
        // initialised element not yet moved out (back retreats past it, so no
        // later `next_back`/`Drop` reads it again); `read` moves it without
        // dropping.
        let v = unsafe { data_ptr(ptr).add(rank).read() };
        Some((i, v))
    }
}

impl<T, A: Arity> ExactSizeIterator for IntoIter<T, A> {
    fn len(&self) -> usize {
        self.bits.len()
    }
}

impl<T, A: Arity> core::iter::FusedIterator for IntoIter<T, A> {}

impl<T, A: Arity> Drop for IntoIter<T, A> {
    fn drop(&mut self) {
        let Some(ptr) = self.ptr else { return };
        // SAFETY: `ptr` is a live block owned by this iterator.
        let dp = unsafe { data_ptr(ptr) };
        // Create the guard before `drop_in_place` so the block is freed even if
        // an element destructor unwinds through the slice drop glue. `count` is
        // the allocation size, not the remaining length.
        let _free = FreeOnDrop::<A, T> {
            ptr,
            count: self.count,
        };
        let remaining = self.back - self.front;
        // SAFETY: the not-yet-yielded elements are the contiguous dense range
        // `[front, back)`; each is initialised and unread; `drop_in_place` over
        // the slice drops each exactly once (and drops the rest if one panics).
        unsafe {
            core::ptr::drop_in_place(core::ptr::slice_from_raw_parts_mut(
                dp.add(self.front),
                remaining,
            ));
        };
    }
}

impl<T, A: Arity> IntoIterator for PackedArray<T, A> {
    type Item = (A::Index, T);
    type IntoIter = IntoIter<T, A>;

    fn into_iter(self) -> Self::IntoIter {
        // Suppress `PackedArray::drop`: the new iterator now owns the block and
        // frees it (after draining), exactly as `From<PackedArray>` does.
        // `map_or_else`, not `match` — clippy::option_if_let_else flags the
        // value-producing two-arm match.
        let this = ManuallyDrop::new(self);
        this.0.map_or_else(
            || IntoIter {
                ptr: None,
                bits: A::Bitmap::ZERO.bits(),
                front: 0,
                back: 0,
                count: 0,
            },
            |ptr| {
                // SAFETY: `ptr` valid per the type invariant.
                let bitmap = unsafe { ptr.as_ref().bitmap };
                let count = bitmap.count_ones() as usize;
                IntoIter {
                    ptr: Some(ptr),
                    bits: bitmap.bits(),
                    front: 0,
                    back: count,
                    count,
                }
            },
        )
    }
}

impl<T, A: Arity> Drop for PackedArray<T, A> {
    fn drop(&mut self) {
        let Some(ptr) = self.0 else { return };
        // SAFETY: `ptr` is valid per the invariant; the bitmap is initialised.
        let count = unsafe { ptr.as_ref().bitmap.count_ones() as usize };
        // SAFETY: `ptr` valid; `data_ptr` is the base of `count` initialised
        // `T`.
        let dp = unsafe { data_ptr(ptr) };
        // Create the guard before `drop_in_place` so the block is freed even if
        // an element destructor unwinds through the slice drop glue.
        let _free = FreeOnDrop::<A, T> { ptr, count };
        // SAFETY: `dp..dp+count` are initialised; `drop_in_place` over the
        // slice drops each exactly once, then `_free` deallocates as this
        // scope returns or unwinds.
        unsafe { core::ptr::drop_in_place(core::ptr::slice_from_raw_parts_mut(dp, count)) };
    }
}

impl<T: Clone, A: Arity> Clone for PackedArray<T, A> {
    fn clone(&self) -> Self {
        let Some(ptr) = self.0 else {
            return Self::new();
        };
        // SAFETY: `ptr` valid per the invariant.
        let bitmap = unsafe { ptr.as_ref().bitmap };
        let count = bitmap.count_ones() as usize;
        // SAFETY: `count == bitmap.count_ones() > 0` (the source is non-empty);
        // the guarded fill loop initialises all `count` slots.
        let new_inner = unsafe { alloc_block::<A, T>(bitmap, count) };
        // SAFETY: `ptr` is valid per the invariant; `data_ptr` gives the
        // element base.
        let src = unsafe { data_ptr(ptr).cast_const() };
        // SAFETY: `new_inner` was just allocated; `data_ptr` gives the element
        // base.
        let dst = unsafe { data_ptr(new_inner) };

        // `T::clone` may panic; the guard frees already-cloned elements + the
        // block on unwind.
        let mut guard = FillGuard {
            inner: new_inner,
            initialized: 0,
            capacity: count,
        };
        for i in 0..count {
            // SAFETY: `i < count`; `src.add(i)` is initialised; `dst.add(i)` is
            // an uninitialised slot; `write` initialises it.
            unsafe { dst.add(i).write((*src.add(i)).clone()) };
            guard.initialized = i + 1;
        }
        core::mem::forget(guard);
        Self(Some(new_inner), PhantomData)
    }
}

impl_dense_common!(PackedArray, PresentIter, IntoIter);

impl_logical_serde!(PackedArray, "PackedArray");

#[cfg(test)]
mod tests {
    extern crate std;

    use arity_index::U4;

    use super::*;
    use crate::Arity16;
    use crate::Arity256;
    use crate::FixedArray;

    #[test]
    fn pointer_sized_and_empty() {
        assert_eq!(
            core::mem::size_of::<PackedArray<[u8; 32], Arity16>>(),
            core::mem::size_of::<*const ()>()
        );
        let p = PackedArray::<u8, Arity16>::new();
        assert_eq!(p.count(), 0);
        assert!(p.is_empty());
        assert_eq!(p.get(U4::new_masked(0)), None);
    }

    #[test]
    fn from_fixed_and_get() {
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        src[U4::new_masked(0)] = Some(10);
        src[U4::new_masked(7)] = Some(70);
        src[U4::new_masked(15)] = Some(150);
        let p = PackedArray::from(src);
        assert_eq!(p.count(), 3);
        assert_eq!(p.get(U4::new_masked(0)), Some(&10));
        assert_eq!(p.get(U4::new_masked(7)), Some(&70));
        assert_eq!(p.get(U4::new_masked(15)), Some(&150));
        assert_eq!(p.get(U4::new_masked(1)), None);
        assert_eq!(p.get(U4::new_masked(8)), None);
    }

    #[test]
    fn single_child_rank_zero_every_slot() {
        // Exercises the rank-zero boundary at every slot of every arity edge.
        for slot in 0..16u8 {
            let mut src = FixedArray::<Option<u8>, Arity16>::new();
            src[U4::new_masked(slot)] = Some(slot);
            let p = PackedArray::from(src);
            assert_eq!(p.count(), 1, "slot {slot}");
            assert_eq!(p.get(U4::new_masked(slot)), Some(&slot), "slot {slot}");
        }
    }

    #[test]
    fn arity256_boundary() {
        let mut src = FixedArray::<Option<u16>, Arity256>::new();
        src[0] = Some(1);
        src[255] = Some(2);
        let p = PackedArray::from(src);
        assert_eq!(p.count(), 2);
        assert_eq!(p.get(0), Some(&1));
        assert_eq!(p.get(255), Some(&2));
        assert_eq!(p.get(128), None);
        assert_eq!(
            core::mem::size_of::<PackedArray<u16, Arity256>>(),
            core::mem::size_of::<*const ()>()
        );
    }

    #[test]
    fn iter_present_ascending_and_double_ended() {
        extern crate alloc;
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        src[U4::new_masked(1)] = Some(1);
        src[U4::new_masked(4)] = Some(4);
        src[U4::new_masked(14)] = Some(14);
        let p = PackedArray::from(src);

        let fwd: alloc::vec::Vec<(u8, u8)> =
            p.iter_present().map(|(i, &v)| (i.as_u8(), v)).collect();
        assert_eq!(fwd, alloc::vec![(1, 1), (4, 4), (14, 14)]);

        let mut it = p.iter_present();
        assert_eq!(it.len(), 3);
        assert_eq!(it.next().map(|(i, &v)| (i.as_u8(), v)), Some((1, 1)));
        assert_eq!(it.next_back().map(|(i, &v)| (i.as_u8(), v)), Some((14, 14)));
        assert_eq!(it.next().map(|(i, &v)| (i.as_u8(), v)), Some((4, 4)));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn iter_present_alternating_ends_reads_correct_ranks() {
        // Six present elements with values equal to their indices, walked by
        // alternating `next`/`next_back`. This drives the front and back dense-
        // rank counters through several increments each before they cross, so a
        // mixed-up counter surfaces as a wrong (index, value) pair.
        extern crate alloc;
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        for idx in [0u8, 3, 5, 8, 11, 15] {
            src[U4::new_masked(idx)] = Some(idx);
        }
        let p = PackedArray::from(src);

        let mut it = p.iter_present();
        let pair = |it: &mut PresentIter<'_, u8, Arity16>, f: bool| {
            let step = if f { it.next() } else { it.next_back() };
            step.map(|(i, &v)| (i.as_u8(), v))
        };
        assert_eq!(pair(&mut it, true), Some((0, 0)));
        assert_eq!(pair(&mut it, false), Some((15, 15)));
        assert_eq!(pair(&mut it, true), Some((3, 3)));
        assert_eq!(pair(&mut it, false), Some((11, 11)));
        assert_eq!(pair(&mut it, true), Some((5, 5)));
        assert_eq!(pair(&mut it, false), Some((8, 8)));
        assert_eq!(pair(&mut it, true), None);
        assert_eq!(pair(&mut it, false), None);
    }

    #[test]
    fn iter_present_mut_mutates_in_place() {
        extern crate alloc;
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        for idx in [1u8, 4, 14] {
            src[U4::new_masked(idx)] = Some(idx);
        }
        let mut p = PackedArray::from(src);

        for (i, v) in p.iter_present_mut() {
            *v = v.wrapping_add(i.as_u8());
        }

        let after: alloc::vec::Vec<(u8, u8)> =
            p.iter_present().map(|(i, &v)| (i.as_u8(), v)).collect();
        assert_eq!(after, alloc::vec![(1, 2), (4, 8), (14, 28)]);
    }

    #[test]
    fn iter_present_mut_double_ended() {
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        for idx in [1u8, 4, 14] {
            src[U4::new_masked(idx)] = Some(idx);
        }
        let mut p = PackedArray::from(src);

        {
            let mut it = p.iter_present_mut();
            // Front then back mutate the outer two; the counter crossing must
            // still land each &mut on its own dense element.
            *it.next().expect("first present").1 = 100;
            *it.next_back().expect("last present").1 = 200;
            assert_eq!(it.len(), 1);
            *it.next().expect("middle present").1 = 50;
            assert!(it.next().is_none());
        }
        assert_eq!(p.get(U4::new_masked(1)), Some(&100));
        assert_eq!(p.get(U4::new_masked(14)), Some(&200));
        assert_eq!(p.get(U4::new_masked(4)), Some(&50));
    }

    #[test]
    fn into_iter_mut_walks_all_slots() {
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        src[U4::new_masked(2)] = Some(2);
        src[U4::new_masked(9)] = Some(9);
        let mut p = PackedArray::from(src);

        let mut present = 0usize;
        let mut absent = 0usize;
        for (i, opt) in &mut p {
            match opt {
                Some(v) => {
                    *v += 1;
                    present += 1;
                    assert!(i.as_u8() == 2 || i.as_u8() == 9);
                }
                None => absent += 1,
            }
        }
        assert_eq!(present, 2);
        assert_eq!(absent, 14);
        assert_eq!(p.get(U4::new_masked(2)), Some(&3));
        assert_eq!(p.get(U4::new_masked(9)), Some(&10));
    }

    #[test]
    fn iter_present_mut_empty_is_empty() {
        let mut p = PackedArray::<u8, Arity16>::new();
        assert_eq!(p.iter_present_mut().count(), 0);
        assert_eq!((&mut p).into_iter().filter(|(_, o)| o.is_some()).count(), 0);
        // All-slots walk still visits every slot, all absent.
        assert_eq!((&mut p).into_iter().count(), 16);
    }

    #[test]
    fn iter_present_mut_fold_forwards_to_zip() {
        extern crate alloc;
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        for idx in [2u8, 7, 13] {
            src[U4::new_masked(idx)] = Some(idx);
        }
        let mut p = PackedArray::from(src);
        // fold can mutate through the &mut items and observe every present
        // slot.
        let seen = p
            .iter_present_mut()
            .fold(alloc::vec::Vec::new(), |mut v, (i, val)| {
                *val += 100;
                v.push((i.as_u8(), *val));
                v
            });
        assert_eq!(seen, alloc::vec![(2, 102), (7, 107), (13, 113)]);
        assert_eq!(p.get(U4::new_masked(7)), Some(&107));
    }

    #[test]
    fn iter_all_slots() {
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        src[U4::new_masked(5)] = Some(5);
        let p = PackedArray::from(src);
        let all: alloc::vec::Vec<(u8, Option<u8>)> =
            p.iter().map(|(i, opt)| (i.as_u8(), opt.copied())).collect();
        assert_eq!(all.len(), 16);
        assert_eq!(all[5], (5, Some(5)));
        assert_eq!(all[0], (0, None));
        assert_eq!(all[15], (15, None));
    }

    #[test]
    fn drop_runs_once_per_element() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        let counter = Arc::new(AtomicUsize::new(0));
        let mut src = FixedArray::<Option<Counted>, Arity16>::new();
        src[U4::new_masked(2)] = Some(Counted(counter.clone()));
        src[U4::new_masked(7)] = Some(Counted(counter.clone()));
        let p = PackedArray::from(src);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        drop(p);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    /// Counts its drops in a shared counter; clones share the counter.
    struct Counted(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl Clone for Counted {
        fn clone(&self) -> Self {
            Self(self.0.clone())
        }
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Counts its drops in a shared counter and panics when it is the
    /// `boom_at`-th (0-based) drop to run.
    struct Bomb {
        drops: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        boom_at: usize,
    }

    impl Drop for Bomb {
        fn drop(&mut self) {
            let n = self.drops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert!(n != self.boom_at, "boom");
        }
    }

    #[test]
    fn drop_panic_drops_rest_and_frees() {
        use std::panic;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        // The 2nd element to drop panics; all four must still be dropped and
        // the block freed (Miri's leak checker flags the block
        // otherwise).
        let drops = Arc::new(AtomicUsize::new(0));
        let mut src = FixedArray::<Option<Bomb>, Arity16>::new();
        for s in 0..4u8 {
            src[U4::new_masked(s)] = Some(Bomb {
                drops: drops.clone(),
                boom_at: 1,
            });
        }
        let p = PackedArray::from(src);
        let r = panic::catch_unwind(panic::AssertUnwindSafe(|| drop(p)));
        assert!(r.is_err());
        // All four destructors ran despite the panic on the second.
        assert_eq!(drops.load(Ordering::SeqCst), 4);
    }

    /// A `FillGuard` whose element `Drop` panics must still free the block.
    /// The drop count is checked natively, but the block leak itself is
    /// visible only to Miri's leak checker, which fails the test if the guard
    /// skips the deallocation.
    #[test]
    fn fill_guard_frees_block_when_element_drop_panics() {
        use std::panic;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        let drops = Arc::new(AtomicUsize::new(0));
        let bitmap = <Arity16 as Arity>::Bitmap::ZERO
            .with_bit(U4::new_masked(0))
            .with_bit(U4::new_masked(1))
            .with_bit(U4::new_masked(2));
        // SAFETY: `count == bitmap.count_ones() == 3 > 0`; all three slots are
        // initialised below before the guard reads them.
        let inner = unsafe { alloc_block::<Arity16, Bomb>(bitmap, 3) };
        // SAFETY: `inner` was just allocated by `alloc_block` with header set.
        let dp = unsafe { data_ptr(inner) };
        for i in 0..3 {
            // SAFETY: `i < 3`; slot `i` is an uninitialised slot of the block.
            unsafe {
                dp.add(i).write(Bomb {
                    drops: drops.clone(),
                    boom_at: 1,
                });
            };
        }
        let guard = FillGuard {
            inner,
            initialized: 3,
            capacity: 3,
        };
        let r = panic::catch_unwind(panic::AssertUnwindSafe(|| drop(guard)));
        assert!(r.is_err());
        // All three destructors ran despite the panic on the second.
        assert_eq!(drops.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn clone_is_independent() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        let counter = Arc::new(AtomicUsize::new(0));
        let mut src = FixedArray::<Option<Counted>, Arity16>::new();
        src[U4::new_masked(1)] = Some(Counted(counter.clone()));
        src[U4::new_masked(9)] = Some(Counted(counter.clone()));
        let original = PackedArray::from(src);
        let cloned = original.clone();
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        drop(original);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
        drop(cloned);
        assert_eq!(counter.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn clone_panic_frees_partial() {
        use std::panic;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        struct Panicky {
            drops: Arc<AtomicUsize>,
            clones: Arc<AtomicUsize>,
        }
        impl Clone for Panicky {
            fn clone(&self) -> Self {
                assert!(self.clones.fetch_add(1, Ordering::SeqCst) < 2, "boom");
                Self {
                    drops: self.drops.clone(),
                    clones: self.clones.clone(),
                }
            }
        }
        impl Drop for Panicky {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let clones = Arc::new(AtomicUsize::new(0));
        let mut src = FixedArray::<Option<Panicky>, Arity16>::new();
        for i in 0..4u8 {
            src[U4::new_masked(i)] = Some(Panicky {
                drops: drops.clone(),
                clones: clones.clone(),
            });
        }
        let p = PackedArray::from(src);
        let r = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            drop(p.clone());
        }));
        assert!(r.is_err());
        // The 2 successfully-cloned elements were freed by the guard on unwind.
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        drop(p);
        assert_eq!(drops.load(Ordering::SeqCst), 6);
    }

    #[test]
    fn owned_roundtrip_lossless() {
        extern crate alloc;
        use alloc::vec::Vec;
        for slots in [&[][..], &[0, 7, 15][..], &(0..16).collect::<Vec<u8>>()[..]] {
            let mut src = FixedArray::<Option<u8>, Arity16>::new();
            for &s in slots {
                src[U4::new_masked(s)] = Some(s);
            }
            let packed = PackedArray::from(src);
            let back: FixedArray<Option<u8>, Arity16> = packed.into();
            for s in 0..16u8 {
                let expected = slots.contains(&s).then_some(s);
                assert_eq!(*back.get(U4::new_masked(s)), expected, "slot {s}");
            }
        }
    }

    #[test]
    fn by_ref_roundtrip_lossless() {
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        src[U4::new_masked(4)] = Some(4);
        src[U4::new_masked(9)] = Some(9);
        let packed = PackedArray::<u8, Arity16>::from(&src);
        let back: FixedArray<Option<u8>, Arity16> = (&packed).into();
        for s in 0..16u8 {
            let expected = matches!(s, 4 | 9).then_some(s);
            assert_eq!(*back.get(U4::new_masked(s)), expected, "slot {s}");
        }
    }

    #[test]
    fn eq_and_debug() {
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        src[U4::new_masked(2)] = Some(2);
        let a = PackedArray::from(src);
        let b = a.clone();
        assert_eq!(a, b);
        let mut src2 = FixedArray::<Option<u8>, Arity16>::new();
        src2[U4::new_masked(3)] = Some(3);
        assert_ne!(a, PackedArray::from(src2));
        // Debug renders present slots.
        let s = std::format!("{a:?}");
        assert!(s.contains('2'));
    }

    #[test]
    fn iter_all_double_ended_interleaved() {
        // Alternating next()/next_back() must visit every slot exactly once and
        // map each present slot to its correct element via the running ranks.
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        for s in [1u8, 4, 9, 14] {
            src[U4::new_masked(s)] = Some(s * 10);
        }
        let p = PackedArray::from(src);

        let mut it = p.iter();
        let mut got: alloc::vec::Vec<(u8, Option<u8>)> = alloc::vec::Vec::new();
        let mut take_front = true;
        while let Some((i, opt)) = if take_front {
            it.next()
        } else {
            it.next_back()
        } {
            got.push((i.as_u8(), opt.copied()));
            take_front = !take_front;
        }

        assert_eq!(got.len(), 16);
        got.sort_by_key(|(i, _)| *i);
        for (i, opt) in got {
            let expected = matches!(i, 1 | 4 | 9 | 14).then_some(i * 10);
            assert_eq!(opt, expected, "slot {i}");
        }
    }

    #[test]
    fn zst_roundtrip() {
        // Zero-sized `T`: the block is sized to the bitmap alone and the
        // element writes/reads are no-ops, but rank-select and
        // roundtrip must still hold.
        let mut src = FixedArray::<Option<()>, Arity16>::new();
        for s in [0u8, 3, 15] {
            src[U4::new_masked(s)] = Some(());
        }
        let p = PackedArray::from(src);
        assert_eq!(p.count(), 3);
        assert_eq!(p.get(U4::new_masked(0)), Some(&()));
        assert_eq!(p.get(U4::new_masked(3)), Some(&()));
        assert_eq!(p.get(U4::new_masked(15)), Some(&()));
        assert_eq!(p.get(U4::new_masked(1)), None);

        let present: alloc::vec::Vec<u8> = p.iter_present().map(|(i, &())| i.as_u8()).collect();
        assert_eq!(present, alloc::vec![0, 3, 15]);

        let back: FixedArray<Option<()>, Arity16> = p.into();
        for s in 0..16u8 {
            let expected = matches!(s, 0 | 3 | 15).then_some(());
            assert_eq!(*back.get(U4::new_masked(s)), expected, "slot {s}");
        }
    }

    #[test]
    fn get_mut_mutates_present_only() {
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        src[U4::new_masked(2)] = Some(20);
        src[U4::new_masked(9)] = Some(90);
        let mut p = PackedArray::from(src);

        // Mutate a present slot through the &mut.
        if let Some(v) = p.get_mut(U4::new_masked(9)) {
            *v = 99;
        }
        assert_eq!(p.get(U4::new_masked(9)), Some(&99));
        assert_eq!(p.get(U4::new_masked(2)), Some(&20));

        // Absent slot yields None.
        assert!(p.get_mut(U4::new_masked(5)).is_none());
        // Empty array yields None.
        let mut empty = PackedArray::<u8, Arity16>::new();
        assert!(empty.get_mut(U4::new_masked(0)).is_none());
    }

    #[test]
    fn insert_into_empty_and_overwrite() {
        let mut p = PackedArray::<u8, Arity16>::new();
        assert_eq!(p.insert(U4::new_masked(7), 70), None); // into empty
        assert_eq!(p.count(), 1);
        assert_eq!(p.get(U4::new_masked(7)), Some(&70));
        // Overwrite returns the old value, no count change.
        assert_eq!(p.insert(U4::new_masked(7), 77), Some(70));
        assert_eq!(p.count(), 1);
        assert_eq!(p.get(U4::new_masked(7)), Some(&77));
    }

    #[test]
    fn insert_grows_and_preserves_order() {
        let mut p = PackedArray::<u8, Arity16>::new();
        // Insert out of order; storage stays ascending by slot.
        assert_eq!(p.insert(U4::new_masked(9), 90), None); // back
        assert_eq!(p.insert(U4::new_masked(1), 10), None); // front
        assert_eq!(p.insert(U4::new_masked(5), 50), None); // middle
        assert_eq!(p.count(), 3);
        let present: alloc::vec::Vec<(u8, u8)> =
            p.iter_present().map(|(i, &v)| (i.as_u8(), v)).collect();
        assert_eq!(present, alloc::vec![(1, 10), (5, 50), (9, 90)]);
    }

    #[test]
    fn take_only_child_takes_the_sole_entry() {
        let mut p = PackedArray::<u8, Arity16>::new();
        p.insert(U4::new_masked(7), 70);

        assert_eq!(p.take_only_child(), Some((U4::new_masked(7), 70)));
        assert!(p.is_empty());
        assert_eq!(p.count(), 0);
    }

    #[test]
    fn take_only_child_is_none_when_empty() {
        let mut p = PackedArray::<u8, Arity16>::new();
        assert_eq!(p.take_only_child(), None);
        assert!(p.is_empty());
    }

    #[test]
    fn take_only_child_leaves_multi_entry_array_unchanged() {
        let mut p = PackedArray::<u8, Arity16>::new();
        p.insert(U4::new_masked(1), 10);
        p.insert(U4::new_masked(9), 90);

        assert_eq!(p.take_only_child(), None);
        assert_eq!(p.count(), 2);
        assert_eq!(p.get(U4::new_masked(1)), Some(&10));
        assert_eq!(p.get(U4::new_masked(9)), Some(&90));
    }

    #[test]
    fn remove_present_absent_and_to_empty() {
        let mut src = FixedArray::<Option<u8>, Arity16>::new();
        src[U4::new_masked(1)] = Some(10);
        src[U4::new_masked(5)] = Some(50);
        src[U4::new_masked(9)] = Some(90);
        let mut p = PackedArray::from(src);

        assert_eq!(p.remove(U4::new_masked(5)), Some(50)); // middle
        assert_eq!(p.count(), 2);
        assert_eq!(p.get(U4::new_masked(5)), None);
        assert_eq!(p.get(U4::new_masked(1)), Some(&10));
        assert_eq!(p.get(U4::new_masked(9)), Some(&90));

        assert_eq!(p.remove(U4::new_masked(5)), None); // absent
        assert_eq!(p.remove(U4::new_masked(1)), Some(10));
        assert_eq!(p.remove(U4::new_masked(9)), Some(90)); // last → empty
        assert!(p.is_empty());
        assert_eq!(p.bitmap(), <u16 as Bitmap>::ZERO);
        assert_eq!(p.remove(U4::new_masked(0)), None); // remove from empty
    }

    #[test]
    fn insert_remove_arity256_and_zst() {
        // Arity-256 boundary slots.
        let mut p = PackedArray::<u16, Arity256>::new();
        assert_eq!(p.insert(0, 1), None);
        assert_eq!(p.insert(255, 2), None);
        assert_eq!(p.insert(128, 3), None);
        assert_eq!(p.count(), 3);
        assert_eq!(p.get(128), Some(&3));
        assert_eq!(p.remove(128), Some(3));
        assert_eq!(p.get(128), None);
        assert_eq!(p.count(), 2);

        // Zero-sized T: writes/reads are no-ops, but rank-select still holds.
        let mut z = PackedArray::<(), Arity16>::new();
        assert_eq!(z.insert(U4::new_masked(3), ()), None);
        assert_eq!(z.insert(U4::new_masked(0), ()), None);
        assert_eq!(z.count(), 2);
        assert_eq!(z.get(U4::new_masked(3)), Some(&()));
        assert_eq!(z.remove(U4::new_masked(0)), Some(()));
        assert_eq!(z.count(), 1);
        assert_eq!(z.get(U4::new_masked(3)), Some(&()));
    }

    #[test]
    fn allocated_size_empty_is_zero() {
        let p = PackedArray::<[u8; 32], Arity16>::new();
        assert_eq!(p.allocated_size(), 0);
    }

    #[test]
    fn allocated_size_matches_layout() {
        // Inner<Arity16, [u8; 32]> = u16 bitmap (2 bytes, align 2) followed by
        // the element array (align 1). For `count` elements the padded
        // block is `2 + 32 * count`, which stays a multiple of 2.
        let mut p = PackedArray::<[u8; 32], Arity16>::new();
        for i in 0..3u8 {
            p.insert(U4::new_masked(i), [i; 32]);
        }
        assert_eq!(p.allocated_size(), 2 + 32 * 3);
        // Cross-check against the private layout helper in this module.
        assert_eq!(
            p.allocated_size(),
            alloc_layout::<Inner<Arity16, [u8; 32]>, [u8; 32]>(3).size()
        );
    }

    #[test]
    fn allocated_size_zst_is_header_only() {
        // A zero-sized element contributes no element bytes; at any non-zero
        // occupancy the block is just the `Inner` header.
        let mut p = PackedArray::<(), Arity16>::new();
        p.insert(U4::new_masked(0), ());
        p.insert(U4::new_masked(5), ());
        assert_eq!(p.allocated_size(), core::mem::size_of::<u16>());
    }

    #[test]
    fn packed_iterators_are_clone_and_debug() {
        let mut p = PackedArray::<u32, Arity16>::new();
        p.insert(U4::new_masked(1), 10);
        p.insert(U4::new_masked(4), 40);

        let present = p.iter_present();
        let present_clone = present.clone();
        assert!(std::format!("{present:?}").contains("PresentIter"));
        assert_eq!(present.count(), present_clone.count());

        let all = p.iter();
        let all_clone = all.clone();
        assert!(std::format!("{all:?}").contains("Iter"));
        assert_eq!(all.count(), all_clone.count());
    }

    #[test]
    fn dense_types_are_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PackedArray<u16, Arity16>>();
        assert_send_sync::<PresentIter<'static, u16, Arity16>>();
        assert_send_sync::<Iter<'static, u16, Arity16>>();
        assert_send_sync::<IntoIter<u16, Arity16>>();

        // `Arity256`'s bitmap is `U256`, the only non-primitive backing; it
        // exercises the `A::Bitmap: Send + Sync` bound that primitive
        // backings satisfy trivially.
        #[cfg(feature = "256")]
        {
            assert_send_sync::<PackedArray<u16, Arity256>>();
            assert_send_sync::<PresentIter<'static, u16, Arity256>>();
            assert_send_sync::<Iter<'static, u16, Arity256>>();
            assert_send_sync::<IntoIter<u16, Arity256>>();
        }
    }

    #[test]
    fn index_returns_the_present_element() {
        let mut p = PackedArray::<u32, Arity16>::new();
        p.insert(U4::new_masked(3), 30);
        p.insert(U4::new_masked(9), 90);
        assert_eq!(p[U4::new_masked(3)], 30);
        assert_eq!(p[U4::new_masked(9)], 90);
    }

    #[test]
    #[should_panic(expected = "no entry found for index")]
    fn index_panics_on_an_absent_slot() {
        let mut p = PackedArray::<u32, Arity16>::new();
        p.insert(U4::new_masked(3), 30);
        let _ = p[U4::new_masked(4)];
    }

    #[test]
    #[should_panic(expected = "no entry found for index")]
    fn index_panics_on_an_empty_array() {
        let p = PackedArray::<u32, Arity16>::new();
        let _ = p[U4::new_masked(0)];
    }

    #[test]
    fn from_iter_collects_pairs() {
        let p: PackedArray<u32, Arity16> = [(U4::new_masked(3), 30), (U4::new_masked(9), 90)]
            .into_iter()
            .collect();
        assert_eq!(p.count(), 2);
        assert_eq!(p.get(U4::new_masked(3)), Some(&30));
        assert_eq!(p.get(U4::new_masked(9)), Some(&90));
        assert_eq!(p.get(U4::new_masked(4)), None);
    }

    #[test]
    fn from_iter_of_nothing_is_empty_and_unallocated() {
        let p: PackedArray<u32, Arity16> = core::iter::empty().collect();
        assert!(p.is_empty());
        assert_eq!(p.allocated_size(), 0);
    }

    #[test]
    fn from_iter_takes_the_last_value_for_a_duplicate_index() {
        let p: PackedArray<u32, Arity16> = [(U4::new_masked(3), 1), (U4::new_masked(3), 2)]
            .into_iter()
            .collect();
        assert_eq!(p.count(), 1);
        assert_eq!(p.get(U4::new_masked(3)), Some(&2));
    }

    #[test]
    fn extend_merges_into_existing_elements() {
        let mut p: PackedArray<u32, Arity16> = core::iter::once((U4::new_masked(3), 30)).collect();
        p.extend([(U4::new_masked(9), 90), (U4::new_masked(3), 31)]);
        assert_eq!(p.count(), 2);
        assert_eq!(p.get(U4::new_masked(3)), Some(&31));
        assert_eq!(p.get(U4::new_masked(9)), Some(&90));
    }

    #[test]
    fn into_iter_yields_present_pairs_ascending() {
        let mut p = PackedArray::<u32, Arity16>::new();
        p.insert(U4::new_masked(9), 90);
        p.insert(U4::new_masked(3), 30);
        p.insert(U4::new_masked(12), 120);
        let got: std::vec::Vec<(u8, u32)> = p.into_iter().map(|(i, v)| (i.as_u8(), v)).collect();
        assert_eq!(got, std::vec![(3, 30), (9, 90), (12, 120)]);
    }

    #[test]
    fn into_iter_round_trips_through_collect() {
        let mut p = PackedArray::<u32, Arity256>::new();
        for s in [0u8, 7, 200, 255] {
            p.insert(s, u32::from(s) * 3);
        }
        let clone = p.clone();
        let rebuilt: PackedArray<u32, Arity256> = p.into_iter().collect();
        assert_eq!(rebuilt, clone);
    }

    #[test]
    fn into_iter_is_double_ended() {
        let mut p = PackedArray::<u32, Arity16>::new();
        for s in [1u8, 4, 8, 15] {
            p.insert(U4::new_masked(s), u32::from(s));
        }
        let mut it = p.into_iter();
        assert_eq!(it.len(), 4);
        assert_eq!(it.next().map(|(i, v)| (i.as_u8(), v)), Some((1, 1)));
        assert_eq!(it.next_back().map(|(i, v)| (i.as_u8(), v)), Some((15, 15)));
        assert_eq!(it.len(), 2);
        assert_eq!(it.next_back().map(|(i, v)| (i.as_u8(), v)), Some((8, 8)));
        assert_eq!(it.next().map(|(i, v)| (i.as_u8(), v)), Some((4, 4)));
        assert_eq!(it.next(), None);
        assert_eq!(it.next_back(), None);
        assert_eq!(it.len(), 0);
    }

    #[test]
    fn into_iter_of_empty_is_empty() {
        let p = PackedArray::<u32, Arity16>::new();
        assert_eq!(p.into_iter().count(), 0);
    }

    #[test]
    fn into_iter_drops_each_element_exactly_once() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering::Relaxed;

        struct DropCount(Arc<AtomicUsize>);
        impl Drop for DropCount {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }

        // Fully consumed: the caller's yielded values account for every drop.
        let drops = Arc::new(AtomicUsize::new(0));
        let mut p = PackedArray::<DropCount, Arity16>::new();
        for s in [1u8, 4, 8, 15] {
            p.insert(U4::new_masked(s), DropCount(Arc::clone(&drops)));
        }
        let collected: std::vec::Vec<_> = p.into_iter().map(|(_, v)| v).collect();
        assert_eq!(
            drops.load(Relaxed),
            0,
            "nothing dropped while held by caller"
        );
        drop(collected);
        assert_eq!(drops.load(Relaxed), 4, "each element dropped once");

        // Abandoned partway: iterator's Drop must drop the untaken remainder,
        // and only that (the two taken values drop when `taken` drops).
        let drops = Arc::new(AtomicUsize::new(0));
        let mut p = PackedArray::<DropCount, Arity16>::new();
        for s in [1u8, 4, 8, 15] {
            p.insert(U4::new_masked(s), DropCount(Arc::clone(&drops)));
        }
        let mut it = p.into_iter();
        let taken = (it.next(), it.next_back()); // one from each end
        assert_eq!(drops.load(Relaxed), 0);
        drop(it); // drops the two untaken middle elements
        assert_eq!(
            drops.load(Relaxed),
            2,
            "untaken remainder dropped once each"
        );
        drop(taken); // drops the two the caller took
        assert_eq!(drops.load(Relaxed), 4, "no double drop, no leak");
    }

    /// Pushes `(index, value)` pairs into an `Arity16` builder, failing the
    /// test on the first rejected push.
    fn push_all<T>(
        builder: &mut PackedBuilder<T, Arity16>,
        pairs: impl IntoIterator<Item = (u8, T)>,
    ) {
        for (i, v) in pairs {
            builder
                .push(U4::new_masked(i), v)
                .expect("push within count, ascending");
        }
    }

    /// A builder of 4 holding three `Bomb`s whose second drop panics.
    fn bomb_builder(
        drops: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> PackedBuilder<Bomb, Arity16> {
        let mut b = PackedArray::<Bomb, Arity16>::builder(4).expect("4 <= 16");
        push_all(
            &mut b,
            (0..3u8).map(|i| {
                (i, Bomb {
                    drops: drops.clone(),
                    boom_at: 1,
                })
            }),
        );
        b
    }

    #[test]
    fn builder_builds_ascending() {
        let pairs = [(1u8, 10u32), (4, 40), (14, 140)];
        let mut b = PackedArray::<u32, Arity16>::builder(3).expect("3 <= 16");
        push_all(&mut b, pairs);
        let built = b.finish().expect("all three pushed");

        let collected: PackedArray<u32, Arity16> = pairs
            .into_iter()
            .map(|(i, v)| (U4::new_masked(i), v))
            .collect();
        assert_eq!(built, collected);
        let bits: alloc::vec::Vec<u8> = built.bitmap().bits().map(U4::as_u8).collect();
        assert_eq!(bits, alloc::vec![1, 4, 14]);
    }

    #[test]
    fn builder_len_and_remaining() {
        let mut b = PackedArray::<u32, Arity16>::builder(3).expect("3 <= 16");
        assert_eq!((b.len(), b.remaining(), b.is_empty()), (0, 3, true));
        for (step, i) in [2u8, 5, 11].into_iter().enumerate() {
            b.push(U4::new_masked(i), u32::from(i)).expect("ascending");
            assert_eq!(b.len(), step + 1);
            assert_eq!(b.remaining(), 2 - step);
            assert!(!b.is_empty());
        }
    }

    #[test]
    fn builder_rejects_count_over_len() {
        assert!(PackedArray::<u8, Arity16>::builder(17).is_none());
        assert!(PackedArray::<u8, Arity16>::builder(16).is_some());
        assert!(PackedArray::<u8, Arity256>::builder(257).is_none());
    }

    #[test]
    fn builder_zero_count() {
        let mut b = PackedArray::<u8, Arity16>::builder(0).expect("0 <= 16");
        let e = b
            .push(U4::new_masked(0), 7)
            .expect_err("zero-count builder is full");
        assert_eq!(e.kind(), PushErrorKind::Full);
        assert_eq!(e.into_value(), 7);
        let p = b
            .finish()
            .expect("a zero-count builder finishes with nothing pushed");
        assert_eq!(p, PackedArray::new());
        assert!(p.is_empty());
        assert_eq!(p.allocated_size(), 0);
    }

    #[test]
    fn builder_out_of_order_and_duplicate_are_recoverable() {
        let mut b = PackedArray::<u8, Arity16>::builder(2).expect("2 <= 16");
        b.push(U4::new_masked(5), 50).expect("first push");

        let e = b.push(U4::new_masked(3), 3).expect_err("descending");
        assert_eq!(e.kind(), PushErrorKind::OutOfOrder);
        assert_eq!(e.into_value(), 3);
        let e = b.push(U4::new_masked(5), 55).expect_err("duplicate");
        assert_eq!(e.kind(), PushErrorKind::OutOfOrder);
        assert_eq!(
            (b.len(), b.remaining()),
            (1, 1),
            "failed pushes change nothing"
        );

        b.push(U4::new_masked(6), 60)
            .expect("ascending after errors");
        let p = b.finish().expect("both pushed");
        let got: alloc::vec::Vec<(u8, u8)> =
            p.iter_present().map(|(i, &v)| (i.as_u8(), v)).collect();
        assert_eq!(got, alloc::vec![(5, 50), (6, 60)]);
    }

    #[test]
    fn builder_full_wins_over_out_of_order() {
        let mut b = PackedArray::<u8, Arity16>::builder(1).expect("1 <= 16");
        b.push(U4::new_masked(5), 5).expect("first push");
        let e = b.push(U4::new_masked(3), 3).expect_err("full");
        assert_eq!(e.kind(), PushErrorKind::Full);
    }

    #[test]
    fn builder_short_finish_reports_counts() {
        let mut b = PackedArray::<u8, Arity16>::builder(3).expect("3 <= 16");
        b.push(U4::new_masked(2), 2).expect("first push");
        let e = b.finish().expect_err("one of three pushed");
        assert_eq!(e.expected(), 3);
        assert_eq!(e.pushed(), 1);
    }

    #[test]
    fn builder_full_width_arity256() {
        let mut b = PackedArray::<u16, Arity256>::builder(256).expect("256 <= 256");
        for i in 0..=255u8 {
            b.push(i, u16::from(i)).expect("ascending, within count");
        }
        assert_eq!(b.remaining(), 0);
        let e = b.push(255, 0).expect_err("full");
        assert_eq!(e.kind(), PushErrorKind::Full);
        let p = b.finish().expect("all 256 pushed");
        assert_eq!(p.count(), 256);
        assert_eq!(p.get(0), Some(&0));
        assert_eq!(p.get(255), Some(&255));
    }

    #[test]
    fn builder_drop_drops_pushed() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        let counter = Arc::new(AtomicUsize::new(0));
        let mut b = PackedArray::<Counted, Arity16>::builder(3).expect("3 <= 16");
        push_all(&mut b, [
            (1, Counted(counter.clone())),
            (2, Counted(counter.clone())),
        ]);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        drop(b);
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn builder_short_finish_drops_pushed() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        let counter = Arc::new(AtomicUsize::new(0));
        let mut b = PackedArray::<Counted, Arity16>::builder(3).expect("3 <= 16");
        push_all(&mut b, [
            (1, Counted(counter.clone())),
            (2, Counted(counter.clone())),
        ]);
        let Err(e) = b.finish() else {
            panic!("two of three pushed must fail to finish");
        };
        assert_eq!((e.expected(), e.pushed()), (3, 2));
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    /// Dropping a partly filled builder whose element `Drop` panics must still
    /// drop every pushed element and free the block. The block leak is visible
    /// only to Miri's leak checker.
    #[test]
    fn builder_drop_panic_frees_block() {
        use std::panic;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        let drops = Arc::new(AtomicUsize::new(0));
        let b = bomb_builder(&drops);
        let r = panic::catch_unwind(panic::AssertUnwindSafe(|| drop(b)));
        assert!(r.is_err());
        assert_eq!(drops.load(Ordering::SeqCst), 3);
    }

    /// A short `finish` drops the builder; an element `Drop` that panics there
    /// must still drop every pushed element and free the block (Miri leak
    /// check).
    #[test]
    fn builder_short_finish_panic_frees_block() {
        use std::panic;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        let drops = Arc::new(AtomicUsize::new(0));
        let b = bomb_builder(&drops);
        let r = panic::catch_unwind(panic::AssertUnwindSafe(|| drop(b.finish())));
        assert!(r.is_err());
        assert_eq!(drops.load(Ordering::SeqCst), 3);
    }

    /// A builder dropped before any push still owns its allocated block and
    /// must free it (Miri leak check).
    #[test]
    fn builder_dropped_empty_frees_block() {
        let b = PackedArray::<u32, Arity16>::builder(4).expect("4 <= 16");
        assert!(b.is_empty());
        drop(b);
    }

    #[test]
    fn builder_zst_payload() {
        let mut b = PackedArray::<(), Arity16>::builder(3).expect("3 <= 16");
        push_all(&mut b, [(0, ()), (1, ()), (2, ())]);
        let p = b.finish().expect("all three pushed");
        assert_eq!(p.count(), 3);
        let collected: PackedArray<(), Arity16> =
            (0..3u8).map(|i| (U4::new_masked(i), ())).collect();
        assert_eq!(p.allocated_size(), collected.allocated_size());
    }

    #[test]
    fn builder_overaligned_payload() {
        #[repr(align(64))]
        struct Al(u8);

        let mut b = PackedArray::<Al, Arity16>::builder(3).expect("3 <= 16");
        push_all(&mut b, [(2, Al(20)), (7, Al(70)), (13, Al(130))]);
        let p = b.finish().expect("all three pushed");
        for (i, byte) in [(2u8, 20u8), (7, 70), (13, 130)] {
            let r = p.get(U4::new_masked(i)).expect("pushed index is present");
            assert_eq!(r.0, byte);
            assert!(core::ptr::from_ref(r).is_aligned());
        }
    }

    #[test]
    fn builder_is_send_sync() {
        const _: () = {
            const fn assert_send_sync<X: Send + Sync>() {}
            assert_send_sync::<PackedBuilder<u8, Arity16>>();
            // `U256` is the only non-primitive bitmap backing; see
            // `dense_types_are_send_sync`.
            #[cfg(feature = "256")]
            assert_send_sync::<PackedBuilder<u8, Arity256>>();
        };
    }

    #[test]
    fn builder_unwind_safety_matches_packed_array() {
        use core::cell::Cell;
        use core::panic::RefUnwindSafe;
        use core::panic::UnwindSafe;

        const _: () = {
            const fn assert_unwind_safe<X: UnwindSafe>() {}
            const fn assert_ref_unwind_safe<X: RefUnwindSafe>() {}
            // `Cell<u8>` is `UnwindSafe` but not `RefUnwindSafe`: the bounds
            // follow `T` alone, as `PackedArray`'s do, rather than the
            // auto-derived `T: RefUnwindSafe` that `NonNull<Inner<A, T>>`
            // would impose.
            assert_unwind_safe::<PackedArray<Cell<u8>, Arity16>>();
            assert_unwind_safe::<PackedBuilder<Cell<u8>, Arity16>>();
            assert_ref_unwind_safe::<PackedBuilder<u8, Arity16>>();
            #[cfg(feature = "256")]
            assert_unwind_safe::<PackedBuilder<Cell<u8>, Arity256>>();
        };
    }

    #[test]
    fn push_error_is_error_without_debug_payload() {
        struct NoDebug;

        let mut b = PackedArray::<NoDebug, Arity16>::builder(0).expect("0 <= 16");
        let e = b.push(U4::new_masked(0), NoDebug).expect_err("full");
        let as_error: &dyn core::error::Error = &e;
        assert!(std::format!("{as_error}").contains("full"), "{as_error}");
        let debug = std::format!("{e:?}");
        assert!(debug.contains("PushError"), "{debug}");
        assert!(debug.contains("Full"), "{debug}");
        assert!(!debug.contains("value"), "{debug}");

        let kind: &dyn core::error::Error = &PushErrorKind::Full;
        assert!(std::format!("{kind}").contains("full"), "{kind}");

        let short = PackedArray::<u8, Arity16>::builder(2)
            .expect("2 <= 16")
            .finish()
            .expect_err("none of two pushed");
        let short: &dyn core::error::Error = &short;
        assert!(
            std::format!("{short}").contains("expected 2, pushed 0"),
            "{short}"
        );
    }

    /// Builds an `Arity16` bitmap with exactly the bits in `set`.
    fn bitmap16(set: &[u8]) -> <Arity16 as Arity>::Bitmap {
        set.iter().fold(<Arity16 as Arity>::Bitmap::ZERO, |bm, &i| {
            bm.with_bit(U4::new_masked(i))
        })
    }

    #[test]
    fn from_bitmap_fn_calls_once_per_set_bit_ascending() {
        let mut seen = alloc::vec::Vec::new();
        let p = PackedArray::<u32, Arity16>::from_bitmap_fn(bitmap16(&[2, 7, 11]), |i| {
            seen.push(i.as_u8());
            u32::from(i.as_u8()) * 10
        });
        assert_eq!(seen, alloc::vec![2, 7, 11]);
        let got: alloc::vec::Vec<(u8, u32)> =
            p.iter_present().map(|(i, &v)| (i.as_u8(), v)).collect();
        assert_eq!(got, alloc::vec![(2, 20), (7, 70), (11, 110)]);
    }

    #[test]
    fn from_bitmap_fn_zero_bitmap() {
        let p = PackedArray::<u32, Arity16>::from_bitmap_fn(bitmap16(&[]), |_| {
            panic!("an empty bitmap must not call `f`")
        });
        assert!(p.is_empty());
        assert_eq!(p.allocated_size(), 0);
    }

    #[test]
    fn try_from_bitmap_fn_propagates_first_err() {
        let mut calls = 0usize;
        let r = PackedArray::<u32, Arity16>::try_from_bitmap_fn(bitmap16(&[1, 3, 5]), |i| {
            calls += 1;
            if calls == 2 {
                Err("x")
            } else {
                Ok(u32::from(i.as_u8()))
            }
        });
        assert_eq!(r, Err("x"));
        assert_eq!(calls, 2);
    }

    #[test]
    fn from_bitmap_fn_panic_drops_produced() {
        use std::panic;
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        let counter = Arc::new(AtomicUsize::new(0));
        let mut calls = 0usize;
        // By the third call, the first two calls have produced two values.
        let r = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            PackedArray::<Counted, Arity16>::from_bitmap_fn(bitmap16(&[0, 4, 8, 12]), |_| {
                calls += 1;
                assert!(calls != 3, "boom");
                Counted(counter.clone())
            })
        }));
        assert!(r.is_err());
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn try_from_bitmap_fn_err_drops_produced() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        let counter = Arc::new(AtomicUsize::new(0));
        let mut calls = 0usize;
        // By the third call, the first two calls have produced two values.
        let r =
            PackedArray::<Counted, Arity16>::try_from_bitmap_fn(bitmap16(&[0, 4, 8, 12]), |_| {
                calls += 1;
                if calls == 3 {
                    Err(())
                } else {
                    Ok(Counted(counter.clone()))
                }
            });
        assert!(r.is_err());
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    /// A panic before any value is produced leaves a builder that owns an
    /// allocated but empty block; unwinding must free it (Miri leak check).
    #[test]
    fn from_bitmap_fn_panics_on_first_call() {
        use std::panic;

        let r = panic::catch_unwind(|| {
            PackedArray::<u32, Arity16>::from_bitmap_fn(bitmap16(&[0, 1]), |_| -> u32 {
                panic!("boom")
            })
        });
        assert!(r.is_err());
    }
}
