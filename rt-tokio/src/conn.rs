use std::io::{self, ErrorKind, IoSlice, Read, Write};
use std::mem;
use std::net::{IpAddr, Shutdown};
use std::task::Waker;
use std::time::Duration;

use linet_io::{ConnectionHandler, IoContext, MAX_INPUT, Readiness, Watermarks, WriteBuf};

/// The longest timeout, in ms: 24 days. The event loop compares times in 32 bits that start at 0
/// again, so one half of them has to be the past.
pub(crate) const MAX_TIMEOUT: u32 = i32::MAX as u32;

/// What `Conn` needs from a socket.
pub trait Socket: Read + Write {
    /// Tells the peer that no more bytes will come, after those already written.
    fn finish(&mut self) -> io::Result<()>;

    /// The address of the peer. One of IPv4 is written as such, also if the socket is for IPv6.
    fn peer_ip(&self) -> io::Result<IpAddr>;
}

impl Socket for mio::net::TcpStream {
    fn finish(&mut self) -> io::Result<()> {
        self.shutdown(Shutdown::Write)
    }

    fn peer_ip(&self) -> io::Result<IpAddr> {
        Ok(self.peer_addr()?.ip().to_canonical())
    }
}

/// One client connection: a non-blocking socket and the bytes in transit.
///
/// The event loop reports events with `set_ready`, then runs:
///
/// ```text
/// if conn.flush(wm) { handler.on_writable(&mut conn.io(wm, &[], &waker, &mut next)) }
/// while let Some(new) = conn.read(&mut rbuf) {
///     handler.on_data(&mut conn.io(wm, new, &waker, &mut next))
/// }
/// while conn.discard(&mut rbuf) {}
/// ```
///
/// Edge-triggered events arrive once, so `Conn` remembers them: a readiness flag is cleared
/// only when the socket has shown that it is drained or full. If reading stops early (backpressure), the
/// flag stays set and the next `read` continues without needing a new event.
pub struct Conn<S> {
    sock: S,
    /// Bytes that the handler left for later: usually an incomplete request, or nothing.
    input: Vec<u8>,
    out: WriteBuf,
    readiness: Readiness,
    /// An event said that the peer is done or the socket failed: read until that shows.
    hung_up: bool,
    /// What the handler gave to `set_timeout`, in ms; 0 for nothing yet. A `Duration` would
    /// take four times the space in every connection.
    timeout: u32,
    /// The time of `timeout` starts now: it was set, or the peer took some output.
    restart_timeout: bool,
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
            hung_up: false,
            timeout: 0,
            restart_timeout: false,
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
    /// For a hang-up or an error, also call `set_hung_up`.
    pub fn set_ready(&mut self, ready: Readiness) {
        debug_assert!(
            !ready.contains(Readiness::READ_CLOSED),
            "only `read` sets it"
        );
        self.readiness |= ready;
    }

    /// Records that the peer closed its side or the socket failed. The next reads find the
    /// end of stream or the error, after the bytes that came before it.
    pub fn set_hung_up(&mut self) {
        self.hung_up = true;
        self.readiness |= Readiness::READABLE;
    }

    /// Reads once into `buf` (shared by the whole worker, not empty).
    ///
    /// `Some` if the handler has something new to see: bytes, or the peer's end of stream.
    /// Pass the slice on to `io`. It is empty if the bytes were added to those kept from
    /// before. `None` if there is nothing to read now, or reading is not allowed.
    pub fn read<'b>(&mut self, buf: &'b mut [u8]) -> Option<&'b [u8]> {
        if self.closing || self.out.read_paused() || self.input.len() >= MAX_INPUT {
            return None;
        }
        let n = self.receive(buf)?;
        if self.input.is_empty() {
            return Some(&buf[..n]);
        }
        self.input.extend_from_slice(&buf[..n]);
        Some(&[])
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
                Ok(n) => {
                    // Fewer bytes than asked for: the socket is drained, and new bytes will
                    // cause a new event. Asking again would cost a system call per request.
                    // But a hang-up is reported only once, maybe together with these bytes.
                    if n < buf.len() && !self.hung_up {
                        self.readiness.remove(Readiness::READABLE);
                    }
                    return Some(n);
                }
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
        let Some(sent) = send(&mut self.sock, &mut self.readiness, self.out.pending(), &[]) else {
            self.abort();
            return false;
        };
        self.out.consume(sent, wm);
        self.restart_timeout |= sent > 0;
        sent > 0 && !self.closing && !self.out.read_paused()
    }

    /// The handler's timeout, if it starts now.
    pub fn restarted_timeout(&mut self) -> Option<Duration> {
        let restart = mem::take(&mut self.restart_timeout) && self.timeout > 0;
        restart.then(|| Duration::from_millis(self.timeout.into()))
    }

    /// Forgets the timeout of a handler that has passed the connection on.
    pub fn clear_timeout(&mut self) {
        self.timeout = 0;
        self.restart_timeout = false;
    }

    /// True if a handler that takes over the connection has something to see: bytes that the old
    /// one left, or the end of the input, which `read` reports only once.
    pub fn has_input(&self) -> bool {
        !self.input.is_empty() || self.readiness.contains(Readiness::READ_CLOSED)
    }

    /// The view of this connection to lend to a handler for one call. `new` is what `read`
    /// returned just before, or empty. `waker` makes a waker for this connection. `next` gets the
    /// handler that the connection is passed on to.
    pub fn io<'a>(
        &'a mut self,
        wm: Watermarks,
        new: &'a [u8],
        waker: &'a dyn Fn() -> Waker,
        next: &'a mut Option<Box<dyn ConnectionHandler>>,
    ) -> ConnIo<'a, S> {
        debug_assert!(new.is_empty() || self.input.is_empty());
        ConnIo {
            conn: self,
            wm,
            new,
            waker,
            next,
        }
    }

    /// True if a read may find something: no event will come for that.
    pub fn is_readable(&self) -> bool {
        self.readiness.contains(Readiness::READABLE)
    }

    /// True while output is queued: only then should the socket be watched for `WRITABLE`.
    pub fn wants_write(&self) -> bool {
        !self.out.is_empty()
    }

    /// True until the handler ends the connection or the socket fails.
    pub fn is_open(&self) -> bool {
        !self.closing && !self.stopped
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
        // A handler with more to send sees this and stops producing it.
        self.readiness.remove(Readiness::WRITABLE);
    }
}

/// What a handler sees of a `Conn` during one call.
///
/// Separate from `Conn` because it also carries the worker's `Watermarks`, which are not
/// stored in every connection.
pub struct ConnIo<'a, S> {
    conn: &'a mut Conn<S>,
    wm: Watermarks,
    /// Unconsumed input still in the worker's buffer. Not empty only if `conn.input` is
    /// empty. What is left at the end moves there.
    new: &'a [u8],
    waker: &'a dyn Fn() -> Waker,
    next: &'a mut Option<Box<dyn ConnectionHandler>>,
}

impl<S> Drop for ConnIo<'_, S> {
    fn drop(&mut self) {
        if !self.new.is_empty() && !self.conn.closing && !self.conn.stopped {
            self.conn.input.extend_from_slice(self.new);
        }
    }
}

impl<S: Socket> IoContext for ConnIo<'_, S> {
    fn read_buf(&self) -> &[u8] {
        if self.new.is_empty() {
            &self.conn.input
        } else {
            self.new
        }
    }

    fn consume(&mut self, n: usize) {
        if !self.new.is_empty() {
            self.new = &self.new[n.min(self.new.len())..];
            return;
        }
        let input = &mut self.conn.input;
        input.drain(..n.min(input.len()));
        if input.is_empty() {
            *input = Vec::new(); // idle connections hold nothing
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        self.write_both(bytes, &[]);
    }

    fn write_both(&mut self, head: &[u8], body: &[u8]) {
        let c = &mut *self.conn;
        if c.stopped {
            return;
        }
        // Queued bytes go first, so write directly only when nothing is waiting.
        let sent = if c.out.is_empty() && c.readiness.contains(Readiness::WRITABLE) {
            send(&mut c.sock, &mut c.readiness, head, body)
        } else {
            Some(0)
        };
        match sent {
            Some(n) => {
                c.out.push(&head[n.min(head.len())..], self.wm);
                c.out.push(&body[n.saturating_sub(head.len())..], self.wm);
            }
            None => c.abort(),
        }
    }

    fn peer_ip(&self) -> io::Result<IpAddr> {
        self.conn.sock.peer_ip()
    }

    fn readiness(&self) -> Readiness {
        self.conn.readiness
    }

    fn set_timeout(&mut self, after: Duration) {
        self.conn.timeout = after.as_millis().clamp(1, MAX_TIMEOUT.into()) as u32;
        self.conn.restart_timeout = true;
    }

    fn waker(&self) -> Waker {
        (self.waker)()
    }

    fn upgrade(&mut self, handler: Box<dyn ConnectionHandler>) {
        *self.next = Some(handler);
    }

    fn shutdown(&mut self) {
        self.conn.closing = true;
    }

    fn stop(&mut self) {
        self.conn.abort();
    }
}

/// Writes `head` and then `body`, until done or `WouldBlock`, which clears `WRITABLE`. Returns how many
/// bytes the socket took, or `None` if it is broken.
fn send(
    sock: &mut impl Write,
    readiness: &mut Readiness,
    head: &[u8],
    body: &[u8],
) -> Option<usize> {
    let mut sent = 0;
    while sent < head.len() + body.len() {
        let written = if sent >= head.len() {
            sock.write(&body[sent - head.len()..])
        } else if body.is_empty() {
            sock.write(&head[sent..])
        } else {
            sock.write_vectored(&[IoSlice::new(&head[sent..]), IoSlice::new(body)])
        };
        match written {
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

    fn noop() -> Waker {
        Waker::noop().clone()
    }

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

        fn peer_ip(&self) -> io::Result<IpAddr> {
            unreachable!("Conn never asks by itself")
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

        fn write_vectored(&mut self, parts: &[IoSlice]) -> io::Result<usize> {
            let all: Vec<u8> = parts.iter().flat_map(|part| part.to_vec()).collect();
            self.write(&all)
        }

        fn flush(&mut self) -> io::Result<()> {
            unreachable!("Conn never calls Write::flush")
        }
    }

    /// A readable connection with scripted reads and `room` bytes of socket buffer.
    fn conn<const N: usize>(reads: [io::Result<&'static [u8]>; N], room: usize) -> Conn<FakeSock> {
        let sock = FakeSock {
            reads: reads.into(),
            room,
            ..FakeSock::default()
        };
        let mut c = Conn::new(sock);
        c.set_ready(Readiness::READABLE);
        c
    }

    #[test]
    fn does_not_read_before_an_event() {
        let sock = FakeSock {
            reads: [Ok(&b"hi"[..])].into(),
            ..FakeSock::default()
        };
        let mut c = Conn::new(sock);
        assert!(!read(&mut c, &mut [0; 16]));
        assert_eq!(c.sock.reads.len(), 1);
    }

    /// Reads once, with a handler that leaves everything for later. True if it was called.
    fn read(c: &mut Conn<FakeSock>, buf: &mut [u8]) -> bool {
        let new = c.read(buf);
        new.is_some_and(|new| {
            drop(c.io(WM, new, &noop, &mut None));
            true
        })
    }

    #[test]
    fn reads_append_until_would_block() {
        let interrupted = Err(ErrorKind::Interrupted.into());
        let mut c = conn([Ok(b"hell"), interrupted, Ok(b"o wo")], 0);
        let mut buf = [0; 4];
        assert!(read(&mut c, &mut buf));
        assert!(read(&mut c, &mut buf));
        assert!(!read(&mut c, &mut buf));
        assert_eq!(c.io(WM, &[], &noop, &mut None).read_buf(), b"hello wo");
        assert!(
            !c.io(WM, &[], &noop, &mut None)
                .readiness()
                .contains(Readiness::READABLE)
        );
    }

    #[test]
    fn a_short_read_ends_reading_until_the_next_event() {
        let mut c = conn([Ok(b"one"), Ok(b"two")], 0);
        let mut buf = [0; 16];
        assert!(read(&mut c, &mut buf));
        assert!(!read(&mut c, &mut buf));
        assert_eq!(c.sock.reads.len(), 1, "no system call without an event");
        c.set_ready(Readiness::READABLE);
        assert!(read(&mut c, &mut buf));
        assert_eq!(c.io(WM, &[], &noop, &mut None).read_buf(), b"onetwo");
    }

    #[test]
    fn a_hang_up_is_found_after_short_reads() {
        let mut c = conn([Ok(b"last"), Ok(b"words"), Ok(b"")], 0);
        c.set_hung_up(); // reported once, together with the bytes before it
        let mut buf = [0; 16];
        for _ in 0..3 {
            assert!(read(&mut c, &mut buf));
        }
        assert!(
            c.io(WM, &[], &noop, &mut None)
                .readiness()
                .contains(Readiness::READ_CLOSED)
        );
        assert_eq!(c.io(WM, &[], &noop, &mut None).read_buf(), b"lastwords");
    }

    #[test]
    fn new_bytes_are_kept_only_if_the_handler_leaves_them() {
        let mut c = conn([Ok(b"hello")], 0);
        let mut buf = [0; 16];
        let new = c.read(&mut buf).unwrap();
        let mut next = None;
        let mut io = c.io(WM, new, &noop, &mut next);
        assert_eq!(io.read_buf(), b"hello");
        io.consume(2);
        assert_eq!(io.read_buf(), b"llo");
        drop(io);
        assert_eq!(c.input, b"llo");

        let mut c = conn([Ok(b"hello")], 0);
        let new = c.read(&mut buf).unwrap();
        c.io(WM, new, &noop, &mut None).consume(100);
        assert_eq!(c.input.capacity(), 0, "never copied");

        let mut c = conn([Ok(b"hello")], 0);
        let new = c.read(&mut buf).unwrap();
        c.io(WM, new, &noop, &mut None).shutdown();
        assert_eq!(c.input.capacity(), 0, "nobody will read it");
    }

    #[test]
    fn end_of_stream_is_reported_once() {
        let mut c = conn([Ok(b"")], 0);
        assert!(read(&mut c, &mut [0; 16]));
        assert!(
            c.io(WM, &[], &noop, &mut None)
                .readiness()
                .contains(Readiness::READ_CLOSED)
        );
        c.set_ready(Readiness::READABLE); // e.g. a later hang-up event
        assert!(!read(&mut c, &mut [0; 16]));
        assert!(!c.is_finished()); // the handler decides when to close
    }

    #[test]
    fn stops_reading_when_the_handler_leaves_too_much_input() {
        static CHUNK: [u8; MAX_INPUT] = [0; MAX_INPUT];
        let mut c = conn([Ok(&CHUNK), Ok(b"more")], 0);
        let mut buf = vec![0; MAX_INPUT];
        assert!(read(&mut c, &mut buf));
        assert!(!read(&mut c, &mut buf));
        c.io(WM, &[], &noop, &mut None).consume(1);
        assert!(read(&mut c, &mut buf)); // room again, no new event needed
    }

    #[test]
    fn consume_keeps_the_rest_and_frees_an_empty_buffer() {
        let mut c = conn([Ok(b"hello")], 0);
        read(&mut c, &mut [0; 16]);
        c.io(WM, &[], &noop, &mut None).consume(2);
        assert_eq!(c.io(WM, &[], &noop, &mut None).read_buf(), b"llo");
        c.io(WM, &[], &noop, &mut None).consume(100);
        assert_eq!(c.input.capacity(), 0);
    }

    #[test]
    fn write_goes_out_directly_when_there_is_room() {
        let mut c = conn([], 100);
        c.io(WM, &[], &noop, &mut None).write(b"hello");
        assert_eq!(c.sock.wire, b"hello");
        assert!(!c.wants_write());
    }

    #[test]
    fn refused_bytes_are_queued_in_order_and_flushed_on_writable() {
        let mut c = conn([], 2);
        c.io(WM, &[], &noop, &mut None).write(b"abc"); // "c" is queued
        c.sock.room = 100;
        c.io(WM, &[], &noop, &mut None).write(b"de"); // must wait behind "c"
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
    fn a_body_follows_its_head_wherever_the_socket_stops() {
        for room in 0..=7 {
            let mut c = conn([], room);
            c.sock.write_error = Some(ErrorKind::Interrupted);
            let all = b"abcdefg";
            c.io(WM, &[], &noop, &mut None).write_both(b"abc", b"defg");
            assert_eq!(c.sock.wire, all[..room]);
            assert_eq!(c.wants_write(), room < 7);
            c.sock.room = 100;
            c.io(WM, &[], &noop, &mut None).write_both(b"h", b"i"); // queued if something is
            c.set_ready(Readiness::WRITABLE);
            c.flush(WM);
            assert_eq!(c.sock.wire, b"abcdefghi");
        }
    }

    #[test]
    fn backpressure_pauses_reading_and_resumes_without_a_new_read_event() {
        let mut c = conn([Ok(b"first"), Ok(b"secon")], 0);
        let mut buf = [0; 5]; // filled: there may be more
        assert!(read(&mut c, &mut buf));
        c.io(WM, &[], &noop, &mut None).write(&[7; 10]); // above high
        assert!(!read(&mut c, &mut buf));

        c.sock.room = 4; // 6 left: still above low
        c.set_ready(Readiness::WRITABLE);
        assert!(!c.flush(WM));
        assert!(!read(&mut c, &mut buf));

        c.sock.room = 100;
        c.set_ready(Readiness::WRITABLE);
        assert!(c.flush(WM));
        assert!(read(&mut c, &mut buf)); // the edge-triggered trap: only WRITABLE was reported
        assert_eq!(c.io(WM, &[], &noop, &mut None).read_buf(), b"firstsecon");
    }

    #[test]
    fn shutdown_sends_queued_output_then_waits_for_the_peer() {
        let mut c = conn([Ok(b"ignored"), Ok(b"")], 0);
        let mut buf = [0; 16];
        c.io(WM, &[], &noop, &mut None).write(b"bye");
        c.io(WM, &[], &noop, &mut None).shutdown();
        assert!(!read(&mut c, &mut buf)); // the handler sees no more input
        assert!(!c.discard(&mut buf)); // output first
        assert_eq!(c.sock.finished, 0);

        c.sock.room = 100;
        c.set_ready(Readiness::WRITABLE);
        assert!(!c.flush(WM)); // closing: the handler is not asked for more
        assert_eq!(c.sock.wire, b"bye");

        assert!(c.discard(&mut buf)); // "ignored" is thrown away
        assert!(c.is_lingering() && !c.is_finished());
        assert!(c.io(WM, &[], &noop, &mut None).read_buf().is_empty());
        c.set_hung_up();
        assert!(!c.discard(&mut buf)); // the peer is done
        assert!(c.is_finished() && !c.is_lingering());
        assert_eq!(c.sock.finished, 1);
    }

    #[test]
    fn shutdown_after_the_peer_is_done_finishes_at_once() {
        let mut c = conn([Ok(b"")], 0);
        assert!(read(&mut c, &mut [0; 16]));
        c.io(WM, &[], &noop, &mut None).shutdown();
        assert!(c.is_finished());
        assert!(!c.discard(&mut [0; 16]));
        assert_eq!(c.sock.finished, 0); // closing the socket says the same
    }

    #[test]
    fn shutdown_on_a_dead_socket_does_not_linger() {
        let mut c = conn([], 0);
        c.sock.finish_fails = true;
        c.io(WM, &[], &noop, &mut None).shutdown();
        assert!(!c.discard(&mut [0; 16]));
        assert!(c.is_finished());
    }

    #[test]
    fn stop_drops_queued_output_and_ignores_later_writes() {
        let mut c = conn([], 0);
        c.io(WM, &[], &noop, &mut None).write(b"lost");
        c.io(WM, &[], &noop, &mut None).stop();
        assert!(c.is_finished());
        assert!(
            !c.io(WM, &[], &noop, &mut None)
                .readiness()
                .contains(Readiness::WRITABLE)
        ); // nor asks for more
        c.sock.room = 100;
        c.set_ready(Readiness::WRITABLE);
        c.io(WM, &[], &noop, &mut None).write(b"late");
        assert!(!c.wants_write());
        assert!(c.sock.wire.is_empty());
    }

    #[test]
    fn interrupted_write_is_retried() {
        let mut c = conn([], 100);
        c.sock.write_error = Some(ErrorKind::Interrupted);
        c.io(WM, &[], &noop, &mut None).write(b"hello");
        assert_eq!(c.sock.wire, b"hello");
    }

    #[test]
    fn socket_errors_finish_the_connection() {
        let mut c = conn([Err(ErrorKind::ConnectionReset.into())], 0);
        assert!(!read(&mut c, &mut [0; 16]));
        assert!(c.is_finished());

        let mut c = conn([], 100);
        c.sock.write_error = Some(ErrorKind::BrokenPipe);
        c.io(WM, &[], &noop, &mut None).write(b"x");
        assert!(c.is_finished());

        let mut c = conn([], 0);
        c.io(WM, &[], &noop, &mut None).write(b"queued");
        c.sock.write_error = Some(ErrorKind::BrokenPipe);
        c.set_ready(Readiness::WRITABLE);
        assert!(!c.flush(WM));
        assert!(c.is_finished());
    }

    #[test]
    fn the_timeout_starts_again_when_the_peer_takes_output() {
        let mut c = conn([], 2);
        assert_eq!(c.restarted_timeout(), None);
        let second = Duration::from_secs(1);
        let mut next = None;
        let mut io = c.io(WM, &[], &noop, &mut next);
        io.set_timeout(second);
        io.write(b"hello");
        drop(io);
        assert_eq!(c.restarted_timeout(), Some(second));
        c.set_ready(Readiness::WRITABLE);
        c.flush(WM);
        assert_eq!(c.restarted_timeout(), None, "the socket is still full");
        c.sock.room = 1;
        c.set_ready(Readiness::WRITABLE);
        c.flush(WM);
        assert_eq!(c.restarted_timeout(), Some(second));
    }
}
