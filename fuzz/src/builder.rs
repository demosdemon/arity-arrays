//! Shared harness for the `builder_*` fuzz targets: drive
//! `PackedArray::builder` / `PackedBuilder` against a model of its accept
//! rule, generic over arity.
//!
//! The builder is a safety boundary for decoders of untrusted input: it writes
//! into an uninitialised block and must never accept a push that would break
//! `PackedArray`'s invariant, nor leak or double-drop what was pushed when a
//! build is abandoned. `Vec<u8>` payloads let ASAN/LSan catch those drop bugs.
//!
//! `#[path]`-included by each `fuzz_targets/builder_*.rs`; the fuzz crate has
//! no `[lib]`, so this is a per-binary module include.

use arbitrary::Arbitrary;
use arity_arrays::Arity;
use arity_arrays::PackedArray;
use arity_arrays::index::Niche;
use arity_arrays::packed::PushErrorKind;

/// One build: the raw `count`, the `(index, value)` pushes to replay, and
/// whether to `finish` the builder (`true`) or drop it (`false`) at the end.
///
/// The builder is asked for `count % (A::LEN + 2)` values, so in-range counts
/// (`0..=A::LEN`) dominate while the over-limit count `A::LEN + 1` stays
/// reachable to exercise the `None` return. Each raw index byte is masked into
/// `0..A::LEN` by [`idx`].
#[derive(Arbitrary, Debug)]
pub struct Script {
    pub count: u16,
    pub pushes: Vec<(u8, Vec<u8>)>,
    pub finish: bool,
}

/// Map an arbitrary byte to a valid index for arity `A`. Every arity width
/// `A::LEN` is a power of two, so masking with `A::LEN - 1` always lands in
/// `0..A::LEN`, `try_from_usize` always returns `Some`, and the `unwrap`
/// cannot fire.
fn idx<A: Arity>(index: u8) -> A::Index {
    <A::Index as Niche>::try_from_usize((index as usize) & (A::LEN - 1)).unwrap()
}

/// Replay `script` against a `PackedBuilder<Vec<u8>, A>` and the accept model:
/// a push is accepted if and only if fewer than `count` values are held and
/// its index is strictly greater than the last accepted one.
pub fn builder_run<A: Arity>(script: Script) {
    let count = usize::from(script.count) % (A::LEN + 2);
    let Some(mut builder) = PackedArray::<Vec<u8>, A>::builder(count) else {
        assert!(
            count > A::LEN,
            "builder({count}) is None for a count <= LEN"
        );
        return;
    };
    assert!(
        count <= A::LEN,
        "builder({count}) is Some for a count > LEN"
    );

    // The accepted `(index, value)` pairs, in push order.
    let mut accepted: Vec<(usize, Vec<u8>)> = Vec::new();
    for (raw, value) in script.pushes {
        let i = idx::<A>(raw);
        let full = accepted.len() == count;
        let ascending = accepted.last().is_none_or(|(last, _)| i.as_usize() > *last);
        match builder.push(i, value.clone()) {
            Ok(()) => {
                assert!(
                    !full && ascending,
                    "builder accepted push of index {}, model rejects (full={full}, \
                     ascending={ascending})",
                    i.as_usize(),
                );
                accepted.push((i.as_usize(), value));
            }
            Err(e) => {
                let expected = if full {
                    PushErrorKind::Full
                } else {
                    assert!(
                        !ascending,
                        "builder rejected push of index {}, model accepts",
                        i.as_usize(),
                    );
                    PushErrorKind::OutOfOrder
                };
                assert_eq!(e.kind(), expected);
                assert_eq!(e.into_value(), value);
            }
        }
        assert_eq!(builder.len(), accepted.len());
        assert_eq!(builder.remaining(), count - accepted.len());
    }

    if !script.finish {
        // Dropping drops every pushed value and frees the block; ASAN/LSan
        // flag a leak or double free.
        drop(builder);
        return;
    }
    match builder.finish() {
        Ok(array) => {
            assert_eq!(
                accepted.len(),
                count,
                "finish succeeded with fewer than `count` values pushed"
            );
            assert_eq!(array.count(), count);
            let got: Vec<(usize, &Vec<u8>)> = array
                .iter_present()
                .map(|(i, v)| (i.as_usize(), v))
                .collect();
            let want: Vec<(usize, &Vec<u8>)> = accepted.iter().map(|(i, v)| (*i, v)).collect();
            assert_eq!(got, want);
        }
        Err(e) => {
            assert!(
                accepted.len() < count,
                "finish failed with all `count` values pushed"
            );
            assert_eq!(e.expected(), count);
            assert_eq!(e.pushed(), accepted.len());
        }
    }
}
