//! Integration tests: the request line parser through the public API only.

use linet_h1::parse_request_line;

#[test]
fn bytes_after_the_line_are_left_for_the_next_step() {
    let buf = b"POST /echo HTTP/1.1\r\nHost: a\r\n\r\n";
    let line = parse_request_line(buf).unwrap().unwrap();
    assert_eq!(&buf[line.method], b"POST");
    assert_eq!(&buf[line.target], b"/echo");
    assert_eq!(&buf[line.len..], b"Host: a\r\n\r\n");
}
