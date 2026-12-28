/// Backpressure thresholds for queued output, shared by every connection of a worker.
///
/// Reading pauses once more than `high` bytes are queued and resumes once at most `low`
/// remain. The gap between them stops the state from flapping around one line. A `low`
/// above `high` acts as `low == high`, so an inverted config cannot resume reading early.
/// Kept outside `WriteBuf` so each connection does not pay for its own copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Watermarks {
    pub high: usize,
    pub low: usize,
}

impl Default for Watermarks {
    fn default() -> Self {
        Self {
            high: 64 * 1024,
            low: 16 * 1024,
        }
    }
}

/// Bytes the socket did not accept yet.
///
/// The backend writes to the socket directly and queues here only the tail the kernel
/// refused with `WouldBlock`. A new or fully flushed buffer holds no heap memory.
#[derive(Debug, Default)]
pub struct WriteBuf {
    buf: Vec<u8>,
    /// Bytes at the start of `buf` that the socket already took. A `u32` costs no space here.
    sent: u32,
    paused: bool,
}

impl WriteBuf {
    /// Queues bytes after the ones already waiting; pauses reading above `wm.high`.
    pub fn push(&mut self, bytes: &[u8], wm: Watermarks) {
        self.buf.extend_from_slice(bytes);
        if self.pending().len() > wm.high {
            self.paused = true;
        }
    }

    /// The bytes still waiting to be written, oldest first.
    pub fn pending(&self) -> &[u8] {
        &self.buf[self.sent as usize..]
    }

    /// True if nothing is waiting.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// True while the connection must not read: too much output is queued.
    ///
    /// When this turns false, read at once: edge-triggered mode will not report
    /// bytes that arrived while reading was paused.
    pub fn read_paused(&self) -> bool {
        self.paused
    }

    /// Drops the first `n` bytes after the socket accepted them; resumes reading at or
    /// below `wm.low`.
    ///
    /// `n` larger than what is queued empties the buffer instead of panicking.
    pub fn consume(&mut self, n: usize, wm: Watermarks) {
        let sent = self.sent as usize + n.min(self.pending().len());
        // One answer can be many MiB, so do not move the rest after every write. Once half is
        // sent, the rest is not longer than that: in total, no more is moved than is sent.
        self.sent = match u32::try_from(sent) {
            Ok(sent_u32) if sent < self.buf.len() / 2 => sent_u32,
            _ => {
                self.buf.drain(..sent);
                0
            }
        };
        if self.pending().len() <= wm.low.min(wm.high) {
            self.paused = false;
        }
        if self.buf.is_empty() {
            self.buf = Vec::new(); // give the allocation back: idle connections hold nothing
        }
    }
}

/// Unit tests: memory and backpressure state (needs the private fields).
#[cfg(test)]
mod tests {
    use super::{Watermarks, WriteBuf};

    const WM: Watermarks = Watermarks { high: 64, low: 16 };

    #[test]
    fn new_buffer_does_not_allocate() {
        let w = WriteBuf::default();
        assert!(w.is_empty());
        assert!(!w.read_paused());
        assert_eq!(w.buf.capacity(), 0);
    }

    #[test]
    fn stays_small_per_connection() {
        assert!(size_of::<WriteBuf>() <= 32);
    }

    #[test]
    fn default_watermarks_match_the_plan() {
        let wm = Watermarks::default();
        assert_eq!((wm.high, wm.low), (64 * 1024, 16 * 1024));
    }

    #[test]
    fn push_keeps_order() {
        let mut w = WriteBuf::default();
        w.push(b"hello ", WM);
        w.push(b"world", WM);
        assert_eq!(w.pending(), b"hello world");
    }

    #[test]
    fn partial_consume_keeps_the_tail() {
        let mut w = WriteBuf::default();
        w.push(b"hello world", WM);
        w.consume(6, WM); // the socket took "hello "
        assert_eq!(w.pending(), b"world");
    }

    #[test]
    fn full_consume_frees_memory() {
        let mut w = WriteBuf::default();
        w.push(&[0; 1000], WM);
        w.consume(1000, WM);
        assert!(w.is_empty());
        assert_eq!(w.buf.capacity(), 0);
    }

    #[test]
    fn consume_more_than_queued_does_not_panic() {
        let mut w = WriteBuf::default();
        w.push(b"abcdef", WM);
        w.consume(1, WM);
        w.consume(usize::MAX, WM);
        assert!(w.is_empty());
        assert_eq!(w.buf.capacity(), 0);
    }

    #[test]
    fn the_rest_moves_only_once_half_is_sent() {
        let mut w = WriteBuf::default();
        w.push(b"0123456789", WM);
        w.consume(4, WM);
        assert_eq!(
            (w.pending(), w.buf.len()),
            (&b"456789"[..], 10),
            "not moved"
        );
        w.push(b"ab", WM); // goes behind the rest
        assert_eq!(w.pending(), b"456789ab");
        w.consume(2, WM); // 6 of 12
        assert_eq!((w.pending(), w.buf.len()), (&b"6789ab"[..], 6), "moved");
    }

    #[test]
    fn sent_bytes_do_not_count_as_queued() {
        let mut w = WriteBuf::default();
        w.push(&[0; 60], WM);
        w.consume(20, WM);
        w.push(&[0; 24], WM); // 64 left, 84 in the buffer
        assert!(!w.read_paused());
        w.push(&[0; 1], WM);
        assert!(w.read_paused());
    }

    #[test]
    fn at_high_still_reads_above_high_pauses() {
        let mut w = WriteBuf::default();
        w.push(&[0; 64], WM);
        assert!(!w.read_paused());
        w.push(&[0; 1], WM);
        assert!(w.read_paused());
    }

    #[test]
    fn stays_paused_between_low_and_high() {
        let mut w = WriteBuf::default();
        w.push(&[0; 100], WM);
        w.consume(60, WM); // 40 left: below high, above low
        assert!(w.read_paused());
    }

    #[test]
    fn resumes_at_low() {
        let mut w = WriteBuf::default();
        w.push(&[0; 100], WM);
        w.consume(84, WM); // 16 left
        assert!(!w.read_paused());
    }

    #[test]
    fn resumes_when_fully_flushed_in_one_go() {
        let mut w = WriteBuf::default();
        w.push(&[0; 100], WM);
        w.consume(100, WM);
        assert!(!w.read_paused());
        assert!(w.is_empty());
    }

    #[test]
    fn inverted_watermarks_do_not_resume_above_high() {
        let wm = Watermarks { high: 64, low: 128 };
        let mut w = WriteBuf::default();
        w.push(&[0; 100], wm);
        w.consume(1, wm); // 99 left: still above high
        assert!(w.read_paused());
        w.consume(35, wm); // 64 left: at high, acts as low
        assert!(!w.read_paused());
    }

    #[test]
    fn keeps_reading_between_low_and_high_if_never_paused() {
        let mut w = WriteBuf::default();
        w.push(&[0; 40], WM);
        assert!(!w.read_paused());
    }
}
