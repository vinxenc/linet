//! Feeds arbitrary bytes to the head parser and checks the same properties as its proptests.
//!
//! ```sh
//! cargo install cargo-fuzz
//! cargo +nightly fuzz run h1_head -- -max_len=512 -max_total_time=60 -dict=fuzz/h1.dict
//! ```
#![no_main]

#[path = "../../proto/h1/tests/common/mod.rs"]
mod common;

libfuzzer_sys::fuzz_target!(|data: &[u8]| common::check_head(data));
