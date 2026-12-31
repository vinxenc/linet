//! Feeds arbitrary bytes to a whole connection (read, parse, answer) and checks the same properties as
//! its proptest.
//!
//! ```sh
//! cargo +nightly fuzz run h1_connection -- -max_len=512 -max_total_time=60 -dict=fuzz/h1.dict
//! ```
#![no_main]

#[path = "../../http/tests/common/mod.rs"]
mod common;

libfuzzer_sys::fuzz_target!(|data: &[u8]| common::check_connection(data));
