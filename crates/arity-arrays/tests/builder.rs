//! Model-based property tests for `PackedBuilder` and
//! `PackedArray::from_bitmap_fn`.
//!
//! The builder is checked against a model of its accept rule: a push is
//! accepted if and only if fewer than `count` values are held and its index is
//! strictly greater than the last accepted index. Every rejection must report
//! the right `PushErrorKind` and hand the value back, and `finish` must
//! succeed exactly when `count` values were accepted, yielding the same array
//! as collecting the accepted pairs.
//!
//! Two push strategies drive the model. Uniformly random indices cover every
//! rejection path but rarely accept more than a few pushes in a row. The
//! mostly-ascending strategy replays a sorted set of distinct indices with a
//! few duplicated entries spliced in, against a `count` drawn near the set
//! size, so long successful builds, `Full` after a long run, and short
//! finishes with many values pushed all occur.
//!
//! `from_bitmap_fn` is checked against collecting the same `(index, payload)`
//! pairs for a random bitmap.

use std::collections::BTreeSet;

use arity_arrays::Arity;
use arity_arrays::Arity16;
use arity_arrays::Arity256;
use arity_arrays::PackedArray;
use arity_arrays::bitmap::Bitmap;
use arity_arrays::index::Niche;
use arity_arrays::packed::PushErrorKind;
use proptest::collection::btree_set;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::TestCaseError;

/// Converts a generated index, always drawn from `0..A::LEN`, to `A::Index`.
fn idx<A: Arity>(i: usize) -> A::Index {
    <A::Index as Niche>::try_from_usize(i).expect("i < LEN")
}

/// The test payload stored at index `i`: the index itself.
fn payload(i: usize) -> u16 {
    u16::try_from(i).expect("an index is below 256")
}

/// Replays `pushes` against a builder of `count` and against the accept
/// model, checking every push result and the final `finish`.
fn check_builder_against_model<A: Arity>(
    count: usize,
    pushes: Vec<(usize, u16)>,
) -> Result<(), TestCaseError> {
    let mut builder = PackedArray::<u16, A>::builder(count).expect("count <= LEN");
    let mut accepted: Vec<(usize, u16)> = Vec::new();

    for (i, value) in pushes {
        let full = accepted.len() == count;
        let ascending = accepted.last().is_none_or(|&(last, _)| i > last);
        let accept = !full && ascending;

        match builder.push(idx::<A>(i), value) {
            Ok(()) => {
                prop_assert!(accept, "push of index {} accepted, model rejects", i);
                accepted.push((i, value));
            }
            Err(e) => {
                prop_assert!(!accept, "push of index {} rejected, model accepts", i);
                let expected = if full {
                    PushErrorKind::Full
                } else {
                    PushErrorKind::OutOfOrder
                };
                prop_assert_eq!(e.kind(), expected);
                prop_assert_eq!(e.into_value(), value);
            }
        }
        prop_assert_eq!(builder.len(), accepted.len());
        prop_assert_eq!(builder.remaining(), count - accepted.len());
    }

    let finished = builder.finish();
    prop_assert_eq!(finished.is_ok(), accepted.len() == count);
    match finished {
        Ok(array) => {
            let expected: PackedArray<u16, A> = accepted
                .iter()
                .map(|&(i, value)| (idx::<A>(i), value))
                .collect();
            prop_assert_eq!(array, expected);
        }
        Err(e) => {
            prop_assert_eq!(e.expected(), count);
            prop_assert_eq!(e.pushed(), accepted.len());
        }
    }
    Ok(())
}

/// A `(count, pushes)` script for an arity of `len` slots: a sorted set of
/// distinct indices with up to three copies of its own entries spliced in at
/// random positions (each copy is a duplicate or an out-of-order index where it
/// lands, and a copy placed before its original makes the original the
/// duplicate), and a `count` within two of the set size, clamped to
/// `0..=len`.
fn ascending_script(len: usize) -> impl Strategy<Value = (usize, Vec<(usize, u16)>)> {
    btree_set(0..len, 0..=len).prop_flat_map(move |set| {
        let sorted: Vec<usize> = set.into_iter().collect();
        let n = sorted.len();
        let count = n.saturating_sub(2)..=(n + 2).min(len);
        let splices = vec((any::<Index>(), any::<Index>()), 0..4);
        // At most three splices, so `n + 3` values cover every push.
        let values = vec(any::<u16>(), n + 3);
        (Just(sorted), count, splices, values).prop_map(|(sorted, count, splices, values)| {
            let mut indices = sorted.clone();
            if !sorted.is_empty() {
                for (at, which) in splices {
                    let copy = sorted[which.index(sorted.len())];
                    indices.insert(at.index(indices.len() + 1), copy);
                }
            }
            (count, indices.into_iter().zip(values).collect())
        })
    })
}

/// Builds the bitmap of `set` and checks `from_bitmap_fn` against collecting
/// the same `(index, payload)` pairs.
fn check_from_bitmap_fn_against_collect<A: Arity>(
    set: &BTreeSet<usize>,
) -> Result<(), TestCaseError> {
    let bitmap = set
        .iter()
        .fold(A::Bitmap::ZERO, |bm, &i| bm.with_bit(idx::<A>(i)));
    let built = PackedArray::<u16, A>::from_bitmap_fn(bitmap, |i| payload(i.as_usize()));
    let expected: PackedArray<u16, A> = set.iter().map(|&i| (idx::<A>(i), payload(i))).collect();
    prop_assert_eq!(built, expected);
    Ok(())
}

proptest! {
    #[test]
    fn builder_matches_model_arity16(
        count in 0..=Arity16::LEN,
        pushes in vec((0..Arity16::LEN, any::<u16>()), 0..Arity16::LEN + 4),
    ) {
        check_builder_against_model::<Arity16>(count, pushes)?;
    }

    #[test]
    fn builder_matches_model_arity256(
        count in 0..=Arity256::LEN,
        pushes in vec((0..Arity256::LEN, any::<u16>()), 0..Arity256::LEN + 4),
    ) {
        check_builder_against_model::<Arity256>(count, pushes)?;
    }

    #[test]
    fn builder_ascending_matches_model_arity16(
        (count, pushes) in ascending_script(Arity16::LEN),
    ) {
        check_builder_against_model::<Arity16>(count, pushes)?;
    }

    #[test]
    fn builder_ascending_matches_model_arity256(
        (count, pushes) in ascending_script(Arity256::LEN),
    ) {
        check_builder_against_model::<Arity256>(count, pushes)?;
    }

    #[test]
    fn from_bitmap_fn_matches_collect_arity16(
        set in btree_set(0..Arity16::LEN, 0..=Arity16::LEN),
    ) {
        check_from_bitmap_fn_against_collect::<Arity16>(&set)?;
    }

    #[test]
    fn from_bitmap_fn_matches_collect_arity256(
        set in btree_set(0..Arity256::LEN, 0..=Arity256::LEN),
    ) {
        check_from_bitmap_fn_against_collect::<Arity256>(&set)?;
    }
}

#[test]
fn builder_over_len_is_none() {
    for extra in 1..64 {
        assert!(PackedArray::<u16, Arity16>::builder(Arity16::LEN + extra).is_none());
        assert!(PackedArray::<u16, Arity256>::builder(Arity256::LEN + extra).is_none());
    }
}
