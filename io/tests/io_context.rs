//! Integration tests: a backend written outside the crate implements `IoContext`, and a
//! handler drives it through `dyn IoContext` only, the way `server` will.

use linet_io::{IoContext, Readiness, Watermarks, WriteBuf};

/// In-memory backend: `inbox` plays the bytes read from the socket, `wire` the bytes
/// the socket accepted, and `room` how many more bytes the kernel takes right now.
#[derive(Default)]
struct FakeConn {
    inbox: Vec<u8>,
    wire: Vec<u8>,
    room: usize,
    out: WriteBuf,
    wm: Watermarks,
    readiness: Readiness,
    closing: bool,
    stopped: bool,
}

impl FakeConn {
    fn new(input: &[u8], room: usize) -> Self {
        Self {
            inbox: input.to_vec(),
            room,
            readiness: Readiness::READABLE,
            ..Self::default()
        }
    }

    /// The socket became writable with `room` free bytes: flush the queue.
    fn writable(&mut self, room: usize) {
        self.room = room;
        let n = self.out.pending().len().min(self.room);
        self.wire.extend_from_slice(&self.out.pending()[..n]);
        self.room -= n;
        self.out.consume(n, self.wm);
    }
}

impl IoContext for FakeConn {
    fn read_buf(&self) -> &[u8] {
        &self.inbox
    }

    fn consume(&mut self, n: usize) {
        let n = n.min(self.inbox.len());
        self.inbox.drain(..n);
    }

    fn write(&mut self, bytes: &[u8]) {
        // Like the real backend: write directly, queue only what the socket refused.
        // Bytes already queued go first, so new bytes queue behind them.
        let n = if self.out.is_empty() {
            bytes.len().min(self.room)
        } else {
            0
        };
        self.wire.extend_from_slice(&bytes[..n]);
        self.room -= n;
        self.out.push(&bytes[n..], self.wm);
    }

    fn readiness(&self) -> Readiness {
        self.readiness
    }

    fn shutdown(&mut self) {
        self.closing = true;
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.out = WriteBuf::default();
    }
}

/// A handler as `server` will call it: it only sees `dyn IoContext`.
fn echo(io: &mut dyn IoContext) {
    // Copy first: `read_buf` borrows `io`, and `write` needs it mutably.
    let data = io.read_buf().to_vec();
    io.write(&data);
    io.consume(data.len());
    if io.readiness().contains(Readiness::READ_CLOSED) {
        io.shutdown();
    }
}

#[test]
fn echo_with_room_writes_directly() {
    let mut c = FakeConn::new(b"hello", 100);
    echo(&mut c);
    assert_eq!(c.wire, b"hello");
    assert!(c.out.is_empty());
    assert!(c.read_buf().is_empty());
}

#[test]
fn partial_write_queues_the_tail_then_flushes() {
    let mut c = FakeConn::new(b"hello world", 4);
    echo(&mut c);
    assert_eq!(c.wire, b"hell");
    assert_eq!(c.out.pending(), b"o world");

    c.writable(100);
    assert_eq!(c.wire, b"hello world");
    assert!(c.out.is_empty());
}

#[test]
fn new_bytes_wait_behind_queued_ones() {
    let mut c = FakeConn::new(b"", 1);
    c.write(b"ab"); // "a" sent, "b" queued
    c.room = 100; // room appears, but "b" must still go first
    c.write(b"cd");
    c.writable(100);
    assert_eq!(c.wire, b"abcd");
}

#[test]
fn pauses_above_high_and_resumes_after_flush() {
    let mut c = FakeConn::new(&[7; 10], 0);
    c.wm = Watermarks { high: 8, low: 2 };
    echo(&mut c);
    assert!(c.out.read_paused());

    c.writable(100);
    assert!(!c.out.read_paused());
    assert_eq!(c.wire, [7; 10]);
}

#[test]
fn consume_keeps_an_incomplete_request() {
    let mut c = FakeConn::new(b"GET / HT", 100);
    c.consume(4);
    assert_eq!(c.read_buf(), b"/ HT");
}

#[test]
fn peer_done_means_graceful_shutdown() {
    let mut c = FakeConn::new(b"bye", 100);
    c.readiness |= Readiness::READ_CLOSED;
    echo(&mut c);
    assert!(c.closing);
    assert_eq!(c.wire, b"bye");
}

#[test]
fn stop_drops_queued_output() {
    let mut c = FakeConn::new(b"hello", 0);
    echo(&mut c);
    c.stop();
    assert!(c.stopped);
    assert!(c.out.is_empty());
}
