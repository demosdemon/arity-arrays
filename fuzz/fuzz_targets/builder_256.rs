#![no_main]

use arity_arrays::Arity256;
use libfuzzer_sys::fuzz_target;

#[path = "../src/builder.rs"]
mod builder;

fuzz_target!(|script: builder::Script| builder::builder_run::<Arity256>(script));
