//! Integration tests: a backend written outside the crate implements `IoContext`, and a
//! `ConnectionHandler` drives it through `dyn IoContext` only, the way `http` does.

use std::io;
use std::net::IpAddr;
use std::task::Waker;
use std::time::Duration;

use linet_io::{ConnectionHandler, IoContext, Readiness, Watermarks, WriteBuf};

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
            readiness: Readiness::READABLE | Readiness::WRITABLE,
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
        if self.out.is_empty() {
            self.readiness |= Readiness::WRITABLE;
        }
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
        if n < bytes.len() {
            self.readiness.remove(Readiness::WRITABLE);
        }
        self.out.push(&bytes[n..], self.wm);
    }

    fn peer_ip(&self) -> io::Result<IpAddr> {
        Ok([192, 0, 2, 1].into())
    }

    fn readiness(&self) -> Readiness {
        self.readiness
    }

    fn set_timeout(&mut self, _after: Duration) {}

    fn waker(&self) -> Waker {
        Waker::noop().clone()
    }

    fn upgrade(&mut self, _handler: Box<dyn ConnectionHandler>) {
        unreachable!("no handler here does that");
    }

    fn shutdown(&mut self) {
        self.closing = true;
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.out = WriteBuf::default();
    }
}

/// Smallest useful handler: sends back what it receives.
struct Echo;

impl ConnectionHandler for Echo {
    fn on_data(&mut self, io: &mut dyn IoContext) {
        // Copy first: `read_buf` borrows `io`, and `write` needs it mutably.
        let data = io.read_buf().to_vec();
        io.write(&data);
        io.consume(data.len());
        if io.readiness().contains(Readiness::READ_CLOSED) {
            io.shutdown();
        }
    }

    fn on_timeout(&mut self, io: &mut dyn IoContext) {
        io.stop();
    }
}

/// Waits for a full line, then replies in two pieces; the second waits until there is room.
#[derive(Default)]
struct TwoPart {
    second_due: bool,
}

impl ConnectionHandler for TwoPart {
    fn on_data(&mut self, io: &mut dyn IoContext) {
        let Some(end) = io.read_buf().iter().position(|&b| b == b'\n') else {
            return; // incomplete: leave the bytes for the next call
        };
        io.consume(end + 1);
        io.write(b"one ");
        if io.readiness().contains(Readiness::WRITABLE) {
            io.write(b"two"); // all sent: `on_writable` will not be called
        } else {
            self.second_due = true;
        }
    }

    fn on_writable(&mut self, io: &mut dyn IoContext) {
        if std::mem::take(&mut self.second_due) {
            io.write(b"two");
        }
    }

    fn on_timeout(&mut self, io: &mut dyn IoContext) {
        io.shutdown();
    }
}

fn echo(c: &mut FakeConn) {
    Echo.on_data(c);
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

#[test]
fn incomplete_input_is_offered_again_with_more() {
    let mut c = FakeConn::new(b"he", 100);
    let mut h = TwoPart::default();
    h.on_data(&mut c);
    assert_eq!(c.read_buf(), b"he");
    assert!(c.wire.is_empty());

    c.inbox.extend_from_slice(b"y\n");
    h.on_data(&mut c);
    assert!(c.read_buf().is_empty());
    assert_eq!(c.wire, b"one two");
}

#[test]
fn held_back_output_goes_out_on_writable() {
    let mut c = FakeConn::new(b"hey\n", 0);
    let mut h = TwoPart::default();
    h.on_data(&mut c);
    assert!(c.wire.is_empty());

    c.writable(100);
    h.on_writable(&mut c);
    assert_eq!(c.wire, b"one two");
}

#[test]
fn swapping_the_box_switches_protocol_on_a_live_connection() {
    let mut c = FakeConn::new(b"upgrade\nraw", 100);
    let mut h: Box<dyn ConnectionHandler> = Box::new(TwoPart::default());
    h.on_data(&mut c);

    // Bytes the old handler left unread belong to the new one.
    h = Box::new(Echo);
    h.on_data(&mut c);
    assert_eq!(c.wire, b"one tworaw");
}

#[test]
fn each_handler_decides_what_a_timeout_does() {
    let mut c = FakeConn::new(b"", 0);
    TwoPart::default().on_timeout(&mut c);
    assert!(c.closing && !c.stopped);
    Echo.on_timeout(&mut c);
    assert!(c.stopped);
}
