use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;

use linet_io::{IoContext, Readiness, Watermarks, WriteBuf};

/// Stop reading while this many bytes wait for the handler to consume them.
///
/// A handler that needs more than this to make progress is not called again, so its own
/// limits (request head size, for example) must be lower.
// ponytail: fixed; move it next to `Watermarks` when a protocol needs another value.
const MAX_INPUT: usize = 64 * 1024;

/// What `Conn` needs from a socket.
pub trait Socket: Read + Write {
    /// Tells the peer that no more bytes will come, after those already written.
    fn finish(&mut self) -> io::Result<()>;
}

impl Socket for mio::net::TcpStream {
    fn finish(&mut self) -> io::Result<()> {
        self.shutdown(Shutdown::Write)
    }
}

/// One client connection: a non-blocking socket and the bytes in transit.
///
/// The event loop reports events with `set_ready`, then runs:
///
/// ```text
/// if conn.flush(wm)         { handler.on_writable(&mut conn.io(wm)) }
/// while conn.read(&mut rbuf) { handler.on_data(&mut conn.io(wm)) }
/// while conn.discard(&mut rbuf) {}
/// ```
///
/// Edge-triggered events arrive once, so `Conn` remembers them: a readiness flag is cleared
/// only when the socket answers `WouldBlock`. If reading stops early (backpressure), the
/// flag stays set and the next `read` continues without needing a new event.
pub struct Conn<S> {
    sock: S,
    /// Bytes received and not consumed by the handler yet.
    // ponytail: every read is copied here from the worker's buffer; let handlers read that
    // buffer directly and keep only leftovers here (README, M0 "Reads").
    input: Vec<u8>,
    out: WriteBuf,
    readiness: Readiness,
    /// Graceful close requested: send `out`, then `finish`, then wait for the peer's end.
    closing: bool,
    /// `finish` was called on the socket.
    end_sent: bool,
    /// Aborted by the handler, or the socket failed: finished now.
    stopped: bool,
}

impl<S: Socket> Conn<S> {
    /// Wraps a connected socket, which must already be non-blocking.
    pub fn new(sock: S) -> Self {
        Self {
            sock,
            input: Vec::new(),
            out: WriteBuf::default(),
            // A new socket has room to write; it is readable once an event says so.
            readiness: Readiness::WRITABLE,
            closing: false,
            end_sent: false,
            stopped: false,
        }
    }

    /// The socket, to register it with the event loop.
    pub fn socket_mut(&mut self) -> &mut S {
        &mut self.sock
    }

    /// Records what an event reported, as `READABLE` and `WRITABLE` only.
    ///
    /// Report a hang-up or an error as `READABLE`: the next `read` finds the end of stream
    /// or the error after the bytes that came before it.
    pub fn set_ready(&mut self, ready: Readiness) {
        debug_assert!(
            !ready.contains(Readiness::READ_CLOSED),
            "only `read` sets it"
        );
        self.readiness |= ready;
    }

    /// Reads once, using `buf` (shared by the whole worker, not empty) as scratch space.
    ///
    /// True if the handler has something new to see: bytes, or the peer's end of stream.
    /// False if there is nothing to read now, or reading is not allowed.
    pub fn read(&mut self, buf: &mut [u8]) -> bool {
        if self.closing || self.out.read_paused() || self.input.len() >= MAX_INPUT {
            return false;
        }
        let Some(n) = self.receive(buf) else {
            return false;
        };
        self.input.extend_from_slice(&buf[..n]);
        true
    }

    /// Once a graceful close has sent everything: tells the peer, then reads once and throws
    /// the bytes away. True if there may be more to throw away now.
    ///
    /// Closing a socket that has unread input makes the kernel send a reset, and the peer
    /// can then lose output it has not read yet. So wait for the peer to finish first.
    pub fn discard(&mut self, buf: &mut [u8]) -> bool {
        if !self.closing || !self.out.is_empty() {
            return false;
        }
        if !self.end_sent && !self.readiness.contains(Readiness::READ_CLOSED) {
            self.end_sent = true;
            self.input = Vec::new();
            if self.sock.finish().is_err() {
                self.abort();
            }
        }
        self.receive(buf).is_some_and(|n| n > 0)
    }

    /// Reads once if an event allows it. `Some(0)` is the end of stream, `None` nothing now.
    fn receive(&mut self, buf: &mut [u8]) -> Option<usize> {
        debug_assert!(
            !buf.is_empty(),
            "an empty buffer would look like end of stream"
        );
        while !self.stopped
            && self.readiness.contains(Readiness::READABLE)
            && !self.readiness.contains(Readiness::READ_CLOSED)
        {
            match self.sock.read(buf) {
                Ok(0) => {
                    self.readiness.remove(Readiness::READABLE);
                    self.readiness |= Readiness::READ_CLOSED;
                    return Some(0);
                }
                Ok(n) => return Some(n),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    self.readiness.remove(Readiness::READABLE);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => self.abort(),
            }
        }
        None
    }

    /// Sends queued output if the socket is writable.
    ///
    /// True if that made room and the handler may write more.
    pub fn flush(&mut self, wm: Watermarks) -> bool {
        if self.out.is_empty() || !self.readiness.contains(Readiness::WRITABLE) {
            return false;
        }
        let Some(sent) = send(&mut self.sock, &mut self.readiness, self.out.pending()) else {
            self.abort();
            return false;
        };
        self.out.consume(sent, wm);
        sent > 0 && !self.closing && !self.out.read_paused()
    }

    /// The view of this connection to lend to a handler for one call.
    pub fn io(&mut self, wm: Watermarks) -> ConnIo<'_, S> {
        ConnIo { conn: self, wm }
    }

    /// True while output is queued: only then should the socket be watched for `WRITABLE`.
    pub fn wants_write(&self) -> bool {
        !self.out.is_empty()
    }

    /// True once the connection is over and can be dropped, which closes the socket.
    pub fn is_finished(&self) -> bool {
        let peer_done = self.readiness.contains(Readiness::READ_CLOSED);
        self.stopped || (self.closing && self.out.is_empty() && peer_done)
    }

    /// True while only the peer's end of stream is missing. The peer may never send it, so
    /// the event loop must limit this time.
    pub fn is_lingering(&self) -> bool {
        self.end_sent && !self.is_finished()
    }

    fn abort(&mut self) {
        self.stopped = true;
        self.out = WriteBuf::default();
    }
}

/// What a handler sees of a `Conn` during one call.
///
/// Separate from `Conn` because it also carries the worker's `Watermarks`, which are not
/// stored in every connection.
pub struct ConnIo<'a, S> {
    conn: &'a mut Conn<S>,
    wm: Watermarks,
}

impl<S: Socket> IoContext for ConnIo<'_, S> {
    fn read_buf(&self) -> &[u8] {
        &self.conn.input
    }

    fn consume(&mut self, n: usize) {
        let input = &mut self.conn.input;
        input.drain(..n.min(input.len()));
        if input.is_empty() {
            *input = Vec::new(); // idle connections hold nothing
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        let c = &mut *self.conn;
        if c.stopped {
            return;
        }
        // Queued bytes go first, so write directly only when nothing is waiting.
        let sent = if c.out.is_empty() && c.readiness.contains(Readiness::WRITABLE) {
            send(&mut c.sock, &mut c.readiness, bytes)
        } else {
            Some(0)
        };
        match sent {
            Some(n) => c.out.push(&bytes[n..], self.wm),
            None => c.abort(),
        }
    }

    fn readiness(&self) -> Readiness {
        self.conn.readiness
    }

    fn shutdown(&mut self) {
        self.conn.closing = true;
    }

    fn stop(&mut self) {
        self.conn.abort();
    }
}

/// Writes until done or `WouldBlock`, which clears `WRITABLE`. Returns how many bytes the
/// socket took, or `None` if it is broken.
fn send(sock: &mut impl Write, readiness: &mut Readiness, bytes: &[u8]) -> Option<usize> {
    let mut sent = 0;
    while sent < bytes.len() {
        match sock.write(&bytes[sent..]) {
            Ok(0) => return None,
            Ok(n) => sent += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                readiness.remove(Readiness::WRITABLE);
                break;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(sent)
}

/// Unit tests: a scripted socket makes partial writes and errors happen on demand.
#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;

    use super::*;

    const WM: Watermarks = Watermarks { high: 8, low: 2 };

    /// `reads` are the results of the next reads, then `WouldBlock`. Writes fail with
    /// `write_error` once, then take at most `room` bytes in total.
    #[derive(Default)]
    struct FakeSock {
        reads: VecDeque<io::Result<&'static [u8]>>,
        write_error: Option<ErrorKind>,
        room: usize,
        wire: Vec<u8>,
        /// How often `finish` was called, and whether it fails.
        finished: usize,
        finish_fails: bool,
    }

    impl Socket for FakeSock {
        fn finish(&mut self) -> io::Result<()> {
            self.finished += 1;
            if self.finish_fails {
                return Err(ErrorKind::NotConnected.into());
            }
            Ok(())
        }
    }

    impl Read for FakeSock {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let data = self
                .reads
                .pop_front()
                .unwrap_or(Err(ErrorKind::WouldBlock.into()))?;
            buf[..data.len()].copy_from_slice(data);
            Ok(data.len())
        }
    }

    impl Write for FakeSock {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Some(kind) = self.write_error.take() {
                return Err(kind.into());
            }
            if self.room == 0 {
                return Err(ErrorKind::WouldBlock.into());
            }
            let n = bytes.len().min(self.room);
            self.room -= n;
            self.wire.extend_from_slice(&bytes[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            unreachable!("Conn never calls Write::flush")
        }
    }

    /// A readable connection with scripted reads and `room` bytes of socket buffer.
    fn conn<const N: usize>(reads: [io::Result<&'static [u8]>; N], room: usize) -> Conn<FakeSock> {
        let mut c = Conn::new(FakeSock {
            reads: reads.into(),
            room,
            ..FakeSock::default()
        });
        c.set_ready(Readiness::READABLE);
        c
    }

    #[test]
    fn does_not_read_before_an_event() {
        let mut c = Conn::new(FakeSock {
            reads: [Ok(&b"hi"[..])].into(),
            ..FakeSock::default()
        });
        assert!(!c.read(&mut [0; 16]));
        assert_eq!(c.sock.reads.len(), 1);
    }

    #[test]
    fn reads_append_until_would_block() {
        let interrupted = Err(ErrorKind::Interrupted.into());
        let mut c = conn([Ok(b"he"), interrupted, Ok(b"llo")], 0);
        let mut buf = [0; 16];
        assert!(c.read(&mut buf));
        assert!(c.read(&mut buf));
        assert!(!c.read(&mut buf));
        assert_eq!(c.io(WM).read_buf(), b"hello");
        assert!(!c.io(WM).readiness().contains(Readiness::READABLE));
    }

    #[test]
    fn end_of_stream_is_reported_once() {
        let mut c = conn([Ok(b"")], 0);
        assert!(c.read(&mut [0; 16]));
        assert!(c.io(WM).readiness().contains(Readiness::READ_CLOSED));
        c.set_ready(Readiness::READABLE); // e.g. a later hang-up event
        assert!(!c.read(&mut [0; 16]));
        assert!(!c.is_finished()); // the handler decides when to close
    }

    #[test]
    fn stops_reading_when_the_handler_leaves_too_much_input() {
        static CHUNK: [u8; MAX_INPUT] = [0; MAX_INPUT];
        let mut c = conn([Ok(&CHUNK), Ok(b"more")], 0);
        let mut buf = vec![0; MAX_INPUT];
        assert!(c.read(&mut buf));
        assert!(!c.read(&mut buf));
        c.io(WM).consume(1);
        assert!(c.read(&mut buf)); // room again, no new event needed
    }

    #[test]
    fn consume_keeps_the_rest_and_frees_an_empty_buffer() {
        let mut c = conn([Ok(b"hello")], 0);
        c.read(&mut [0; 16]);
        c.io(WM).consume(2);
        assert_eq!(c.io(WM).read_buf(), b"llo");
        c.io(WM).consume(100);
        assert_eq!(c.input.capacity(), 0);
    }

    #[test]
    fn write_goes_out_directly_when_there_is_room() {
        let mut c = conn([], 100);
        c.io(WM).write(b"hello");
        assert_eq!(c.sock.wire, b"hello");
        assert!(!c.wants_write());
    }

    #[test]
    fn refused_bytes_are_queued_in_order_and_flushed_on_writable() {
        let mut c = conn([], 2);
        c.io(WM).write(b"abc"); // "c" is queued
        c.sock.room = 100;
        c.io(WM).write(b"de"); // must wait behind "c"
        assert_eq!(c.sock.wire, b"ab");
        assert!(c.wants_write());

        assert!(!c.flush(WM)); // no WRITABLE event yet
        c.set_ready(Readiness::WRITABLE);
        assert!(c.flush(WM));
        assert_eq!(c.sock.wire, b"abcde");
        assert!(!c.wants_write());
        assert!(!c.flush(WM)); // nothing left
    }

    #[test]
    fn backpressure_pauses_reading_and_resumes_without_a_new_read_event() {
        let mut c = conn([Ok(b"first"), Ok(b"second")], 0);
        let mut buf = [0; 16];
        assert!(c.read(&mut buf));
        c.io(WM).write(&[7; 10]); // above high
        assert!(!c.read(&mut buf));

        c.sock.room = 4; // 6 left: still above low
        c.set_ready(Readiness::WRITABLE);
        assert!(!c.flush(WM));
        assert!(!c.read(&mut buf));

        c.sock.room = 100;
        c.set_ready(Readiness::WRITABLE);
        assert!(c.flush(WM));
        assert!(c.read(&mut buf)); // the edge-triggered trap: only WRITABLE was reported
        assert_eq!(c.io(WM).read_buf(), b"firstsecond");
    }

    #[test]
    fn shutdown_sends_queued_output_then_waits_for_the_peer() {
        let mut c = conn([Ok(b"ignored"), Ok(b"")], 0);
        let mut buf = [0; 16];
        c.io(WM).write(b"bye");
        c.io(WM).shutdown();
        assert!(!c.read(&mut buf)); // the handler sees no more input
        assert!(!c.discard(&mut buf)); // output first
        assert_eq!(c.sock.finished, 0);

        c.sock.room = 100;
        c.set_ready(Readiness::WRITABLE);
        assert!(!c.flush(WM)); // closing: the handler is not asked for more
        assert_eq!(c.sock.wire, b"bye");

        assert!(c.discard(&mut buf)); // "ignored" is thrown away
        assert!(c.is_lingering() && !c.is_finished());
        assert!(c.io(WM).read_buf().is_empty());
        assert!(!c.discard(&mut buf)); // the peer is done
        assert!(c.is_finished() && !c.is_lingering());
        assert_eq!(c.sock.finished, 1);
    }

    #[test]
    fn shutdown_after_the_peer_is_done_finishes_at_once() {
        let mut c = conn([Ok(b"")], 0);
        assert!(c.read(&mut [0; 16]));
        c.io(WM).shutdown();
        assert!(c.is_finished());
        assert!(!c.discard(&mut [0; 16]));
        assert_eq!(c.sock.finished, 0); // closing the socket says the same
    }

    #[test]
    fn shutdown_on_a_dead_socket_does_not_linger() {
        let mut c = conn([], 0);
        c.sock.finish_fails = true;
        c.io(WM).shutdown();
        assert!(!c.discard(&mut [0; 16]));
        assert!(c.is_finished());
    }

    #[test]
    fn stop_drops_queued_output_and_ignores_later_writes() {
        let mut c = conn([], 0);
        c.io(WM).write(b"lost");
        c.io(WM).stop();
        assert!(c.is_finished());
        c.sock.room = 100;
        c.io(WM).write(b"late");
        assert!(!c.wants_write());
        assert!(c.sock.wire.is_empty());
    }

    #[test]
    fn interrupted_write_is_retried() {
        let mut c = conn([], 100);
        c.sock.write_error = Some(ErrorKind::Interrupted);
        c.io(WM).write(b"hello");
        assert_eq!(c.sock.wire, b"hello");
    }

    #[test]
    fn socket_errors_finish_the_connection() {
        let mut c = conn([Err(ErrorKind::ConnectionReset.into())], 0);
        assert!(!c.read(&mut [0; 16]));
        assert!(c.is_finished());

        let mut c = conn([], 100);
        c.sock.write_error = Some(ErrorKind::BrokenPipe);
        c.io(WM).write(b"x");
        assert!(c.is_finished());

        let mut c = conn([], 0);
        c.io(WM).write(b"queued");
        c.sock.write_error = Some(ErrorKind::BrokenPipe);
        c.set_ready(Readiness::WRITABLE);
        assert!(!c.flush(WM));
        assert!(c.is_finished());
    }
}
