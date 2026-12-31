//! Property test of the whole connection loop: requests, broken ones and what looks like one, in any
//! order.

mod common;

use proptest::collection::vec;
use proptest::prelude::*;

const PIECES: &[&str] = &[
    "GET /a HTTP/1.1\r\nHost: a\r\n\r\n",
    "GET /b HTTP/1.0\r\nConnection: keep-alive\r\n\r\n",
    "HEAD /c HTTP/1.1\r\nHost: a\r\n\r\n",
    "GET /d HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n",
    "POST /e HTTP/1.1\r\nHost: a\r\nContent-Length: 3\r\n\r\n",
    "POST /f HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n",
    "POST /g HTTP/1.1\r\nHost: a\r\nExpect: 100-continue\r\nContent-Length: 3\r\n\r\n",
    "POST /h HTTP/1.1\r\nHost: a\r\nContent-Length: 17\r\n\r\n",
    "POST /i HTTP/1.1\r\nHost: a\r\n",
    "Content-Length: 3\r\n",
    "Transfer-Encoding: chunked\r\n",
    "abc",
    "3\r\nabc\r\n",
    "f;a=b\r\n0123456789abcde\r\n",
    "0\r\n\r\n",
    "0\r\nA: b\r\n\r\n",
    "\r\n",
    "\r",
    "\n",
    " ",
    "\0",
    "\u{111}",
];

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::with_cases(1024) })]

    #[test]
    fn answers_do_not_depend_on_how_requests_arrive(parts in vec(prop::sample::select(PIECES), 0..8)) {
        common::check_connection(parts.concat().as_bytes());
    }
}
