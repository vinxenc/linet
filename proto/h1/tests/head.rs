//! Property test of the head parser, on pieces that matter to the grammar, in any order.

mod common;

use proptest::collection::vec;
use proptest::prelude::*;

const PIECES: &[&str] = &[
    "GET",
    " ",
    "/",
    "HTTP/1.1",
    "HTTP/1.0",
    "HTTP/2.0",
    "\r\n",
    "\r",
    "\n",
    ":",
    "\t",
    "A",
    "Host: a\r\n",
    "Content-Length: 1\r\n",
    "Transfer-Encoding: chunked\r\n",
    "\0",
    "\u{7f}",
    "\u{111}",
    "GET / HTTP/1.1\r\n",
    "\r\n\r\n",
];

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::with_cases(4096) })]

    #[test]
    fn grammar_soup(parts in vec(prop::sample::select(PIECES), 0..12)) {
        let data = parts.concat();
        common::check_head(data.as_bytes());
        common::check_head(format!("GET / HTTP/1.1\r\n{data}").as_bytes());
        common::check_head(format!("GET / HTTP/1.1\r\nHost: a\r\n{data}\r\n").as_bytes());
    }
}
