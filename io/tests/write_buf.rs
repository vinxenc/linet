//! Integration tests: WriteBuf used through the public API only, the way a backend
//! flushes to a slow client.

use linet_io::{Watermarks, WriteBuf};

#[test]
fn slow_client_pauses_reading_until_it_catches_up() {
    let wm = Watermarks::default(); // 64 KiB / 16 KiB
    let mut w = WriteBuf::default();
    let response = vec![b'x'; 10 * 1024];

    // The client reads nothing: responses pile up until reading pauses.
    let mut queued = 0;
    while !w.read_paused() {
        w.push(&response, wm);
        queued += response.len();
    }
    assert!(queued > wm.high);

    // The client reads a little: still above low, reading stays paused.
    w.consume(queued - 32 * 1024, wm);
    assert!(w.read_paused());

    // The client catches up: reading resumes and the buffer gives its memory back.
    w.consume(usize::MAX, wm);
    assert!(!w.read_paused());
    assert!(w.is_empty());
}

#[test]
fn bytes_come_out_in_the_order_they_went_in() {
    let wm = Watermarks::default();
    let mut w = WriteBuf::default();
    w.push(b"HTTP/1.1 200 OK\r\n", wm);
    w.push(b"\r\n", wm);
    w.consume(9, wm); // the socket took "HTTP/1.1 "
    assert_eq!(w.pending(), b"200 OK\r\n\r\n");
}
