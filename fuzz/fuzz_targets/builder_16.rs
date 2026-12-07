#![no_main]

use arity_arrays::Arity16;
use libfuzzer_sys::fuzz_target;

#[path = "../src/builder.rs"]
mod builder;

fuzz_target!(|script: builder::Script| builder::builder_run::<Arity16>(script));
