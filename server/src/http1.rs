use std::borrow::Cow;
use std::cell::Cell;
use std::io::Write;
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use httpdate::HttpDate;
use linet_h1::{
    Body, CONTINUE, Chunked, ChunkedError, EMPTY_HEADER, Error, Head, ResponseHead, parse_head,
};
use linet_http::StatusCode;
use linet_io::{ConnectionHandler, IoContext, MAX_INPUT, Readiness};

/// The highest `Config::max_headers`: room for this many is on the stack.
const MAX_HEADERS: usize = 128;
/// Answers to pipelined requests are sent together, once this many bytes are ready.
const BATCH: usize = 16 * 1024;
/// A buffer that grew beyond this is not kept for later.
const KEEP_CAPACITY: usize = 4 * BATCH;

/// The value of a `Date` header, e.g. `Sun, 06 Nov 1994 08:49:37 GMT`: always this long.
type DateText = [u8; 29];

/// What one connection may use.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// A request with a longer head is refused with 431. This covers the request line, all
    /// headers and the empty line after them. At most 64 KiB ([`MAX_INPUT`]).
    pub max_head: usize,
    /// A request with more headers is refused with 431. At most 128.
    pub max_headers: usize,
    /// A request with a longer body is refused with 413. Each connection can hold this much.
    pub max_body: usize,
    /// For the rest of a request head, from its first byte; for a new connection, also for the
    /// first byte. Then the answer is 408.
    pub head_timeout: Duration,
    /// For the whole body, from the end of the head. Then the answer is 408. Must be enough for
    /// `max_body` on the slowest connection that should work.
    pub body_timeout: Duration,
    /// How long a connection stays open without a request, or while the client takes nothing
    /// of an answer. While output is queued, only this one counts; the time for the rest of a
    /// head or body starts again after that.
    pub idle_timeout: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_head: 16 * 1024,
            max_headers: 32,
            max_body: 1024 * 1024,
            head_timeout: Duration::from_secs(10),
            body_timeout: Duration::from_secs(30),
            // Longer than the 60 s of common proxies: the side that sends must close first, or
            // it may send a request into a connection that is just being closed.
            idle_timeout: Duration::from_secs(75),
        }
    }
}

/// A complete request, borrowed from the connection's input.
pub struct Request<'a> {
    /// Case-sensitive, e.g. `GET`.
    pub method: &'a str,
    /// Path and query as sent, not percent-decoded. ASCII only.
    pub target: &'a str,
    /// Empty if the request has none.
    pub body: &'a [u8],
}

/// An answer whose body is in memory. `Date`, `Content-Length` and `Connection` are added
/// when it is sent.
pub struct Response {
    /// The body is left out for 204 and 304. 1xx is no answer and becomes 500.
    pub status: StatusCode,
    pub content_type: &'static str,
    pub body: Cow<'static, [u8]>,
}

impl Response {
    /// Status 200 with a plain text body.
    pub fn text(body: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status: StatusCode::OK,
            content_type: "text/plain; charset=utf-8",
            body: match body.into() {
                Cow::Borrowed(text) => text.as_bytes().into(),
                Cow::Owned(text) => text.into_bytes().into(),
            },
        }
    }

    /// An error with the text of its status as the body.
    fn error(status: StatusCode) -> Self {
        Self {
            status,
            ..Self::text(status.canonical_reason().unwrap_or_default())
        }
    }
}

/// HTTP/1.1 for all connections of one worker.
///
/// Create it on the worker's thread and call [`handler`](Self::handler) for each connection:
/// they share the function that answers, the current date and an output buffer.
///
/// `respond` is called once the whole body is there. `CONNECT` is refused with 501.
///
/// If `respond` panics, the client gets a 500 and its connection is closed; all others go on.
/// Not with `panic = "abort"` in the profile of the binary: then the process ends.
// ponytail: `respond` is synchronous and returns the whole body; the `Service` trait of
// milestone M3 replaces it.
pub struct Http1<F>(Rc<Shared<F>>);

struct Shared<F> {
    respond: F,
    config: Config,
    /// The second that `date` was formatted for, and the result.
    date: Cell<(u64, DateText)>,
    /// Empty between calls; kept for its capacity. Taken out while in use.
    out: Cell<Vec<u8>>,
}

impl<F: Fn(&Request) -> Response + 'static> Http1<F> {
    pub fn new(respond: F) -> Self {
        Self::with_config(Config::default(), respond)
    }

    /// # Panics
    /// If `max_head` is 0, or it or `max_headers` is higher than it can be.
    pub fn with_config(config: Config, respond: F) -> Self {
        assert!((1..=MAX_INPUT).contains(&config.max_head), "max_head");
        assert!(config.max_headers <= MAX_HEADERS, "max_headers");
        Self(Rc::new(Shared {
            respond,
            config,
            date: Cell::new((u64::MAX, [0; 29])), // no second yet
            out: Cell::default(),
        }))
    }

    /// The handler of one new connection.
    pub fn handler(&self) -> Box<dyn ConnectionHandler> {
        Box::new(Conn {
            shared: self.0.clone(),
            scanned: 0,
            waiting: Waiting::Request,
            partial: None,
        })
    }
}

impl<F> Shared<F> {
    /// The current date, formatted only when the second changed.
    fn date(&self) -> DateText {
        // A clock set before 1970 is not worth failing for.
        let now = SystemTime::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_secs());
        let (secs, mut date) = self.date.get();
        if secs == now {
            return date;
        }
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(now);
        write!(&mut date[..], "{}", HttpDate::from(time)).expect("always 29 bytes");
        self.date.set((now, date));
        date
    }
}

/// The state of one connection between calls. Idle connections hold nothing else.
struct Conn<F> {
    shared: Rc<Shared<F>>,
    /// Bytes at the start of the input known to hold no complete head.
    scanned: u32,
    /// What the current timeout is for.
    waiting: Waiting,
    /// The request whose body is arriving. The input starts inside that body.
    partial: Option<Box<Partial>>,
}

/// What a connection needs from the client to go on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Waiting {
    /// The first byte of a request.
    Request,
    /// The rest of a head.
    Head,
    /// The rest of a body.
    Body,
    /// To take the output that is queued.
    Reader,
}

/// A request without the end of its body. Taken out of the input, because a backend buffers
/// only a limited amount there.
struct Partial {
    /// The bytes of the head, which was valid. Parsed again when the body is complete.
    head: Vec<u8>,
    /// Grows with what arrives: the announced length may be a lie.
    body: Vec<u8>,
    rest: Rest,
}

/// How to find the end of a partial body.
enum Rest {
    /// This many bytes are missing.
    Length(usize),
    Chunked(Chunked),
}

impl Partial {
    /// Adds the start of `input` to the body. Returns how many bytes are done with, and
    /// whether the body is complete.
    fn fill(&mut self, input: &[u8], max_body: usize) -> Result<(usize, bool), StatusCode> {
        match &mut self.rest {
            Rest::Length(missing) => {
                let new = &input[..input.len().min(*missing)];
                self.body.extend_from_slice(new);
                *missing -= new.len();
                Ok((new.len(), *missing == 0))
            }
            Rest::Chunked(chunked) => {
                let result = chunked.decode(input, &mut self.body, max_body);
                result.map_err(|e| match e {
                    ChunkedError::Invalid => StatusCode::BAD_REQUEST,
                    ChunkedError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
                })
            }
        }
    }
}

/// Why [`Conn::answer`] stopped.
enum Stop {
    /// Enough output for one write; there may be more requests.
    BatchFull,
    /// The rest of the input is not a whole request yet.
    Incomplete,
    /// That was the last answer on this connection.
    Close,
}

impl<F: Fn(&Request) -> Response> Conn<F> {
    /// Answers the requests at the start of `input`, in order, into the empty `out`.
    /// Also returns how many bytes of input are done with.
    fn answer(&mut self, input: &[u8], out: &mut Vec<u8>) -> (usize, Stop) {
        let date = self.shared.date();
        let Config {
            max_head,
            max_headers,
            max_body,
            ..
        } = self.shared.config;
        let mut room = [EMPTY_HEADER; MAX_HEADERS];
        let mut pos = 0;
        while out.len() < BATCH {
            if let Some(mut partial) = self.partial.take() {
                let (used, complete) = match partial.fill(&input[pos..], max_body) {
                    Ok(progress) => progress,
                    Err(status) => {
                        refuse(out, status, &date, &partial.head);
                        return (input.len(), Stop::Close);
                    }
                };
                pos += used;
                if !complete {
                    self.partial = Some(partial);
                    return (pos, Stop::Incomplete);
                }
                let mut room = [EMPTY_HEADER; MAX_HEADERS];
                let head = parse_head(&partial.head, &mut room);
                let head = head.ok().flatten().expect("it was valid before");
                if !self.respond(&head, &partial.body, &date, out) {
                    return (input.len(), Stop::Close);
                }
                continue;
            }
            let rest = &input[pos..];
            // Never look past the limit: the outcome must not depend on how bytes arrive.
            let buf = &rest[..rest.len().min(max_head)];
            let scanned = mem::take(&mut self.scanned) as usize;
            // Some old clients send this after a body (RFC 9112 section 2.2). `httparse` skips it
            // too, but then many of them would be parsed again and again.
            if buf.starts_with(b"\r\n") {
                pos += 2;
                continue;
            }
            // A head is parsed from its start every time, so do it only when a line ended.
            // `max_headers` then limits how often a client that sends byte by byte costs that.
            let worth_parsing =
                scanned == 0 || buf.len() == max_head || buf[scanned..].contains(&b'\n');
            let parsed = if worth_parsing {
                parse_head(buf, &mut room[..max_headers])
            } else {
                Ok(None)
            };
            let accepted = match parsed {
                // A 2xx answer would open a tunnel (RFC 9110 section 9.3.6): a proxy in front
                // would then pass on requests it has not checked, and we would answer them.
                Ok(Some(head)) if head.method == "CONNECT" => Err(StatusCode::NOT_IMPLEMENTED),
                Ok(Some(head)) => match head.body {
                    Body::Chunked => Ok((head, Rest::Chunked(Chunked::default()))),
                    Body::Length(n) => match usize::try_from(n) {
                        Ok(length) if length <= max_body => Ok((head, Rest::Length(length))),
                        _ => Err(StatusCode::PAYLOAD_TOO_LARGE),
                    },
                },
                Ok(None) if buf.len() < max_head => {
                    self.scanned = buf.len() as u32;
                    return (pos, Stop::Incomplete);
                }
                Ok(None) | Err(Error::TooManyHeaders) => {
                    Err(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE)
                }
                Err(Error::Version) => Err(StatusCode::HTTP_VERSION_NOT_SUPPORTED),
                Err(_) => Err(StatusCode::BAD_REQUEST),
            };
            let (head, body) = match accepted {
                Ok(accepted) => accepted,
                Err(status) => {
                    refuse(out, status, &date, buf);
                    // Where the next request would start is unknown: drop everything.
                    return (input.len(), Stop::Close);
                }
            };

            pos += head.len;
            let (head_bytes, rest) = rest.split_at(head.len);
            // The usual case, without a copy: all of the body is here, or there is none.
            if let Rest::Length(length) = body
                && let Some(body) = rest.get(..length)
            {
                pos += length;
                if !self.respond(&head, body, &date, out) {
                    return (input.len(), Stop::Close);
                }
                continue;
            }
            // The head is accepted. If a part of the body is here, the client did not wait.
            if rest.is_empty() && head.expects_continue() {
                out.extend_from_slice(CONTINUE);
            }
            self.partial = Some(Box::new(Partial {
                head: head_bytes.to_vec(),
                body: Vec::new(),
                rest: body,
            }));
        }
        (pos, Stop::BatchFull)
    }

    /// Answers one request. False if the connection ends after it.
    fn respond(&self, head: &Head, body: &[u8], date: &DateText, out: &mut Vec<u8>) -> bool {
        let &Head { method, target, .. } = head;
        let request = Request {
            method,
            target,
            body,
        };
        // Nothing of ours is changed inside. What `respond` itself shares between requests may
        // be left half changed, as after a panic in a thread that others outlive.
        let result = catch_unwind(AssertUnwindSafe(|| (self.shared.respond)(&request)));
        // The panic hook has already reported it.
        let keep_alive = result.is_ok() && head.keep_alive();
        let response = match result {
            // 1xx is not an answer: the client would go on waiting for one.
            Ok(response) if !response.status.is_informational() => response,
            _ => Response::error(StatusCode::INTERNAL_SERVER_ERROR),
        };
        let connection = match head.http10 {
            _ if !keep_alive => Some("close"),
            true => Some("keep-alive"), // not its default, so say it
            false => None,
        };
        // A body in an answer to HEAD would be read as the start of the next answer.
        write_response(out, &response, date, connection, method != "HEAD");
        keep_alive
    }

    /// Answers what is in the read buffer for as long as the socket takes the output.
    fn run(&mut self, io: &mut dyn IoContext) {
        let mut out = self.shared.out.take();
        let (mut answered, mut closing) = (false, false);
        // Hold back while output is queued: a small request can ask for a large response, so
        // a client that does not read could otherwise fill the memory. `on_writable` goes on.
        while io.readiness().contains(Readiness::WRITABLE) {
            if io.readiness().contains(Readiness::READ_CLOSED) {
                self.scanned = 0; // no line will end any more: parse what is left as it is
            }
            let (used, stop) = self.answer(io.read_buf(), &mut out);
            io.consume(used);
            answered |= !out.is_empty();
            io.write(&out);
            out.clear();
            match stop {
                Stop::BatchFull => continue,
                // The peer sends nothing more: the rest never becomes a request.
                Stop::Incomplete if !io.readiness().contains(Readiness::READ_CLOSED) => {}
                Stop::Incomplete | Stop::Close => {
                    io.shutdown();
                    closing = true;
                }
            }
            break;
        }
        let waiting = if closing || !io.readiness().contains(Readiness::WRITABLE) {
            Waiting::Reader
        } else if self.partial.is_some() {
            Waiting::Body
        } else if !matches!(io.read_buf(), b"" | b"\r") {
            // Not for a lone CR: it may belong to an empty line, which is ignored.
            Waiting::Head
        } else {
            Waiting::Request
        };
        // Bytes alone change nothing: a client that sends one now and then gets no extra time.
        if answered || waiting != self.waiting {
            self.wait_for(waiting, io);
        }
        if out.capacity() <= KEEP_CAPACITY {
            self.shared.out.set(out);
        }
    }

    /// Starts the time that the client has for `waiting`.
    fn wait_for(&mut self, waiting: Waiting, io: &mut dyn IoContext) {
        let config = &self.shared.config;
        self.waiting = waiting;
        io.set_timeout(match waiting {
            Waiting::Head => config.head_timeout,
            Waiting::Body => config.body_timeout,
            Waiting::Request | Waiting::Reader => config.idle_timeout,
        });
    }
}

/// Answers a request that cannot be served, as the last answer on its connection. `head` is
/// how it starts: looks at the bytes, because a head that was refused has no method.
fn refuse(out: &mut Vec<u8>, status: StatusCode, date: &DateText, head: &[u8]) {
    write_response(
        out,
        &Response::error(status),
        date,
        Some("close"),
        !head.starts_with(b"HEAD "),
    );
}

fn write_response(
    out: &mut Vec<u8>,
    response: &Response,
    date: &DateText,
    connection: Option<&str>,
    with_body: bool,
) {
    // The client does not expect a body after these, and would read it as the next answer.
    let bodyless = [StatusCode::NO_CONTENT, StatusCode::NOT_MODIFIED].contains(&response.status);
    let head = ResponseHead {
        status: response.status,
        date,
        content_type: response.content_type,
        content_length: (!bodyless).then_some(response.body.len()),
        connection,
    };
    head.write_to(out);
    if with_body && !bodyless {
        out.extend_from_slice(&response.body);
    }
}

impl<F: Fn(&Request) -> Response> ConnectionHandler for Conn<F> {
    fn on_open(&mut self, io: &mut dyn IoContext) {
        // Not the idle timeout: this client has not sent a single request yet.
        io.set_timeout(self.shared.config.head_timeout);
    }

    fn on_data(&mut self, io: &mut dyn IoContext) {
        self.run(io);
    }

    fn on_writable(&mut self, io: &mut dyn IoContext) {
        self.run(io);
    }

    fn on_timeout(&mut self, io: &mut dyn IoContext) {
        let head = match (self.waiting, &self.partial) {
            (Waiting::Head, _) => io.read_buf(),
            (Waiting::Body, Some(partial)) => &partial.head,
            // There is no request to answer, or no way to send an answer.
            _ => return io.stop(),
        };
        let mut out = Vec::new();
        refuse(
            &mut out,
            StatusCode::REQUEST_TIMEOUT,
            &self.shared.date(),
            head,
        );
        io.write(&out);
        io.shutdown();
        self.wait_for(Waiting::Reader, io);
    }
}

/// Unit tests: a fake connection, so that every split and every full socket can be played.
#[cfg(test)]
mod tests {
    use super::*;

    const WRITABLE: Readiness = Readiness::WRITABLE;

    /// Takes `room` bytes of output, then reports that the socket is full.
    struct FakeIo {
        input: Vec<u8>,
        output: Vec<u8>,
        room: usize,
        readiness: Readiness,
        closing: bool,
        stopped: bool,
        /// What was given to `set_timeout` since a test last took it.
        timeout: Option<Duration>,
    }

    impl IoContext for FakeIo {
        fn read_buf(&self) -> &[u8] {
            &self.input
        }

        fn consume(&mut self, n: usize) {
            self.input.drain(..n);
        }

        fn write(&mut self, bytes: &[u8]) {
            self.output.extend_from_slice(bytes);
            if self.output.len() > self.room {
                self.readiness.remove(WRITABLE);
            }
        }

        fn readiness(&self) -> Readiness {
            self.readiness
        }

        fn set_timeout(&mut self, after: Duration) {
            self.timeout = Some(after);
        }

        fn shutdown(&mut self) {
            self.closing = true;
        }

        fn stop(&mut self) {
            self.stopped = true;
        }
    }

    fn fake_io(room: usize) -> FakeIo {
        FakeIo {
            input: Vec::new(),
            output: Vec::new(),
            room,
            readiness: WRITABLE,
            closing: false,
            stopped: false,
            timeout: None,
        }
    }

    const HEAD_SIZE: usize = 1000;
    const HEADERS: usize = 10;
    const MAX_BODY: usize = 100;
    const HEAD: Duration = Duration::from_secs(1);
    const BODY: Duration = Duration::from_secs(2);
    const IDLE: Duration = Duration::from_secs(3);

    /// Answers with the method, target and body of the request.
    fn echo_target() -> Box<dyn ConnectionHandler> {
        let config = Config {
            max_head: HEAD_SIZE,
            max_headers: HEADERS,
            max_body: MAX_BODY,
            head_timeout: HEAD,
            body_timeout: BODY,
            idle_timeout: IDLE,
        };
        let http = Http1::with_config(config, |req| {
            let body = str::from_utf8(req.body).unwrap();
            Response::text(format!("{} {}{body}", req.method, req.target))
        });
        http.handler()
    }

    /// Feeds `pieces` one by one. Returns the output without dates, and whether it closed.
    fn serve_pieces<'a>(pieces: impl IntoIterator<Item = &'a [u8]>) -> (String, bool) {
        let mut io = fake_io(usize::MAX);
        let mut handler = echo_target();
        for piece in pieces {
            if io.closing {
                break; // a backend does not call `on_data` any more
            }
            io.input.extend_from_slice(piece);
            handler.on_data(&mut io);
        }
        let output = String::from_utf8(io.output).unwrap();
        let lines = output.split_inclusive("\r\n");
        let output = lines.filter(|l| !l.starts_with("Date: ")).collect();
        (output, io.closing)
    }

    fn serve(input: &[u8]) -> (String, bool) {
        serve_pieces([input])
    }

    fn status(input: &[u8]) -> (u16, bool) {
        let (output, closed) = serve(input);
        (output[9..12].parse().unwrap(), closed)
    }

    #[test]
    fn answers_with_a_complete_response() {
        let (output, closed) = serve(b"GET /a HTTP/1.1\r\nHost: a\r\n\r\n");
        let expected = "HTTP/1.1 200 OK\r\n\
            Content-Type: text/plain; charset=utf-8\r\n\
            Content-Length: 6\r\n\r\n\
            GET /a";
        assert_eq!((output.as_str(), closed), (expected, false));
    }

    #[test]
    fn the_date_is_the_current_one() {
        let mut io = fake_io(usize::MAX);
        let before = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let mut handler = echo_target();
        io.input = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n".repeat(2);
        handler.on_data(&mut io);
        let after = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let output = String::from_utf8(io.output).unwrap();
        let dates: Vec<_> = output
            .lines()
            .filter_map(|l| l.strip_prefix("Date: "))
            .collect();
        assert_eq!(dates.len(), 2);
        let possible = |date: &str| {
            let time = httpdate::parse_http_date(date).unwrap();
            let secs = time
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            (before..=after).contains(&secs)
        };
        assert!(dates.iter().all(|d| possible(d)), "{dates:?}");
    }

    #[test]
    fn every_split_gives_the_same_answers() {
        for input in [
            &b"GET /1 HTTP/1.1\r\nHost: a\r\nA: b\r\n\r\n\r\nHEAD /2 HTTP/1.1\r\nHost: a\r\n\r\nGET /3 HTTP/1.0\r\n\r\n"[..],
            b"GET /1 HTTP/1.1\r\nHost: a\r\n\r\nGET /2 HTTP/1.1\r\nHost: a\r\nBad header\r\n\r\n",
            // The body looks like a request, and must not be answered as one.
            b"POST /1 HTTP/1.1\r\nHost: a\r\nContent-Length: 18\r\n\r\nGET /2 HTTP/1.0\r\n\r\nGET /3 HTTP/1.0\r\n\r\n",
            b"POST /1 HTTP/1.0\r\nContent-Length: 3\r\n\r\nabcGET /2 HTTP/1.0\r\n\r\n",
            b"POST /1 HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n3;x\r\nabc\r\n1\r\nd\r\n0\r\nA: b\r\n\r\nGET /2 HTTP/1.0\r\n\r\n",
            b"POST /1 HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcd\r\n0\r\n\r\nGET /2 HTTP/1.0\r\n\r\n",
            b"POST /1 HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n62\r\nGET /2 HTTP/1.0\r\n\r\n",
            b"POST /1 HTTP/1.1\r\nHost: a\r\nContent-Length: 101\r\n\r\nGET /2 HTTP/1.0\r\n\r\n",
        ] {
            let whole = serve(input);
            assert!(whole.1, "each of these ends the connection");
            for i in 0..input.len() {
                for j in i..input.len() {
                    let pieces = [&input[..i], &input[i..j], &input[j..]];
                    assert_eq!(serve_pieces(pieces), whole, "split at {i} and {j}");
                }
            }
            assert_eq!(serve_pieces(input.chunks(1)), whole, "byte by byte");
        }
    }

    #[test]
    fn pipelined_requests_are_answered_in_order() {
        let input: String = (0..2000)
            .map(|i| format!("GET /{i} HTTP/1.1\r\nHost: a\r\n\r\n"))
            .collect();
        let (output, closed) = serve(input.as_bytes());
        assert!(!closed);
        let bodies: Vec<_> = output.split("\r\n\r\n").skip(1).collect();
        assert_eq!(bodies.len(), 2000);
        for (i, body) in bodies.iter().enumerate() {
            assert!(body.starts_with(&format!("GET /{i}")), "{i}: {body}");
        }
    }

    #[test]
    fn keep_alive_and_close() {
        for (request, header, closes) in [
            ("GET / HTTP/1.1\r\nHost: a\r\n\r\n", None, false),
            (
                "GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n",
                Some("close"),
                true,
            ),
            ("GET / HTTP/1.0\r\n\r\n", Some("close"), true),
            (
                "GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n",
                Some("keep-alive"),
                false,
            ),
        ] {
            let (output, closed) = serve(request.as_bytes());
            let got = output.lines().find_map(|l| l.strip_prefix("Connection: "));
            assert_eq!((got, closed), (header, closes), "{request:?}");
        }
        // Nothing after the last request is answered.
        let (output, _) = serve(b"GET /1 HTTP/1.0\r\n\r\nGET /2 HTTP/1.0\r\n\r\n");
        assert!(output.ends_with("GET /1"), "{output}");
    }

    #[test]
    fn a_chunked_body_is_decoded() {
        let (output, closed) = serve(
            b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n\
              3\r\nabc\r\n1\r\nd\r\n0\r\n\r\nGET /2 HTTP/1.1\r\nHost: a\r\n\r\n",
        );
        assert!(
            output.contains("\r\n\r\nPOST /abcdHTTP/1.1 200"),
            "{output}"
        );
        assert!(output.ends_with("GET /2") && !closed, "{output}");
    }

    #[test]
    fn a_client_that_waits_for_100_is_told_to_continue() {
        let head =
            |body| format!("POST /1 HTTP/1.1\r\nHost: a\r\nExpect: 100-continue\r\n{body}\r\n\r\n");
        for (body_header, body) in [
            ("Content-Length: 1", "x"),
            ("Transfer-Encoding: chunked", "1\r\nx\r\n0\r\n\r\n"),
        ] {
            let head = head(body_header);
            // Behind the answer to an earlier request, and only once.
            let first = format!("GET /0 HTTP/1.1\r\nHost: a\r\n\r\n{head}");
            let (output, _) = serve(first.as_bytes());
            assert!(
                output.ends_with("GET /0HTTP/1.1 100 Continue\r\n\r\n"),
                "{output}"
            );
            let (output, closed) =
                serve_pieces(first.as_bytes().chunks(1).chain([body.as_bytes()]));
            assert_eq!(
                output
                    .matches("100 Continue\r\n\r\nHTTP/1.1 200 OK")
                    .count(),
                1
            );
            assert!(output.ends_with("POST /1x") && !closed, "{output}");
            // It did not wait.
            let (output, _) = serve((head + body).as_bytes());
            assert!(output.starts_with("HTTP/1.1 200 OK"), "{output}");
        }
        // Nothing to wait for, or a body that is not wanted.
        assert_eq!(status(head("Content-Length: 0").as_bytes()), (200, false));
        assert_eq!(status(head("Content-Length: 101").as_bytes()), (413, true));
    }

    #[test]
    fn answers_that_cannot_have_a_body_have_none() {
        for (status, line, length) in [
            (StatusCode::NO_CONTENT, "204 No Content", None),
            (StatusCode::NOT_MODIFIED, "304 Not Modified", None),
            // Not an answer: the client would wait for another one.
            (
                StatusCode::CONTINUE,
                "500 Internal Server Error",
                Some("21"),
            ),
        ] {
            let mut io = fake_io(usize::MAX);
            io.input = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n".to_vec();
            let respond = move |_: &Request| Response {
                status,
                ..Response::text("x")
            };
            Http1::new(respond).handler().on_data(&mut io);
            let output = String::from_utf8(io.output).unwrap();
            let (head, body) = output.split_once("\r\n\r\n").unwrap();
            assert!(
                head.starts_with(&format!("HTTP/1.1 {line}\r\n")),
                "{output}"
            );
            let got = head
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length: "));
            assert_eq!(got, length, "{output}");
            assert_eq!(body.len().to_string(), length.unwrap_or("0"), "{output}");
        }
    }

    #[test]
    fn head_gets_the_length_but_no_body() {
        let (output, _) = serve(b"HEAD /a HTTP/1.1\r\nHost: a\r\n\r\n");
        assert!(output.ends_with("Content-Length: 7\r\n\r\n"), "{output}");
        // Also when the request is refused, whether or not its head could be parsed.
        for request in [
            &b"HEAD / HTTP/1.1\r\nHost: a\r\nContent-Length: 101\r\n\r\n"[..],
            b"HEAD / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\nx",
            b"HEAD / HTTP/1.1\r\nHost: a\r\nA : b\r\n\r\n",
            b"HEAD / HTTP/2.0\r\n\r\n",
        ] {
            let (output, closed) = serve(request);
            assert!(closed && output.ends_with("\r\n\r\n"), "{output}");
            assert!(!output.contains("Content-Length: 0"), "{output}");
        }
        let (output, _) = serve(b"GET / HTTP/2.0\r\n\r\n");
        assert!(output.ends_with("HTTP Version Not Supported"), "{output}");
    }

    #[test]
    fn refused_requests_close_the_connection() {
        for (request, expected) in [
            (&b"GET /\r\n\r\n"[..], 400),
            (b"GET / HTTP/1.1\r\nHost: a\r\nA : b\r\n\r\n", 400),
            // No `Host`, or two ways to find the end of the body: 400 comes before 501.
            (b"GET / HTTP/1.1\r\n\r\n", 400),
            (b"POST / HTTP/1.1\r\nContent-Length: 1\r\n\r\nx", 400),
            (
                b"POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n",
                400,
            ),
            (b"\x16\x03\x01", 400), // TLS: refused without waiting for a whole head
            (b"PRI * HTTP/2.0\r\n\r\n", 505),
            (
                b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\nx",
                400,
            ),
            (
                b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n65\r\n",
                413,
            ),
            (b"CONNECT a:443 HTTP/1.1\r\nHost: a\r\n\r\n", 501),
        ] {
            assert_eq!(status(request), (expected, true), "{request:?}");
        }
    }

    #[test]
    fn bodies_up_to_the_limit() {
        let post = |announced: u64, sent| {
            let body = "x".repeat(sent);
            format!("POST / HTTP/1.1\r\nHost: a\r\nContent-Length: {announced}\r\n\r\n{body}")
        };
        for n in [0, 1, MAX_BODY] {
            let (output, closed) = serve(post(n as u64, n).as_bytes());
            let body = output.split_once("\r\n\r\n").unwrap().1;
            assert_eq!(body, format!("POST /{}", "x".repeat(n)));
            assert!(!closed);
        }
        // Refused at once, without waiting for the body.
        for n in [MAX_BODY as u64 + 1, u64::MAX] {
            assert_eq!(status(post(n, 0).as_bytes()), (413, true));
        }
    }

    #[test]
    fn limits_do_not_depend_on_how_bytes_arrive() {
        let with_padding = |n| format!("GET / HTTP/1.1\r\nHost: a\r\nA: {}\r\n\r\n", "x".repeat(n));
        let overhead = with_padding(0).len();
        // One more than `n`, with `Host`.
        let headers = |n| format!("GET / HTTP/1.1\r\nHost: a\r\n{}\r\n", "A: b\r\n".repeat(n));
        for (request, expected) in [
            (with_padding(HEAD_SIZE - overhead), (200, false)),
            (with_padding(HEAD_SIZE - overhead + 1), (431, true)),
            ("x".repeat(HEAD_SIZE), (431, true)),
            (headers(HEADERS - 1), (200, false)),
            (headers(HEADERS), (431, true)),
        ] {
            let request = request.as_bytes();
            assert_eq!(status(request), expected);
            let pieces = serve_pieces(request.chunks(1));
            assert_eq!(pieces, serve(request));
        }
    }

    #[test]
    fn the_highest_limits_work() {
        let config = Config {
            max_head: MAX_INPUT,
            max_headers: MAX_HEADERS,
            ..Config::default()
        };
        let start = "GET / HTTP/1.0\r\n".to_owned() + &"A: b\r\n".repeat(MAX_HEADERS - 1) + "A: ";
        for (length, status) in [(MAX_INPUT, "200"), (MAX_INPUT + 1, "431")] {
            let mut io = fake_io(usize::MAX);
            let padding = "x".repeat(length - start.len() - 4);
            io.input = format!("{start}{padding}\r\n\r\n").into();
            Http1::with_config(config, |_| Response::text(""))
                .handler()
                .on_data(&mut io);
            assert_eq!(&io.output[9..12], status.as_bytes());
        }
        for bad in [
            Config {
                max_head: MAX_INPUT + 1,
                ..config
            },
            Config {
                max_head: 0,
                ..config
            },
            Config {
                max_headers: MAX_HEADERS + 1,
                ..config
            },
        ] {
            let result =
                std::panic::catch_unwind(|| drop(Http1::with_config(bad, |_| Response::text(""))));
            assert!(result.is_err(), "{bad:?}");
        }
    }

    #[test]
    fn end_of_stream_closes_after_the_last_answer() {
        for (input, answers) in [
            (&b""[..], 0),
            (b"GET / HTTP/1.1\r\nHost: a\r\n\r\n", 1),
            (b"GET / HTTP/1.1\r\nHost: a\r\n\r\nGET / HT", 1),
            (b"POST / HTTP/1.0\r\nContent-Length: 2\r\n\r\nx", 0),
        ] {
            let mut io = fake_io(usize::MAX);
            io.input = input.to_vec();
            io.readiness |= Readiness::READ_CLOSED;
            echo_target().on_data(&mut io);
            let output = String::from_utf8(io.output).unwrap();
            assert_eq!(output.matches("200 OK").count(), answers);
            assert!(io.closing);
        }
    }

    #[test]
    fn a_bad_byte_in_an_unfinished_line_is_refused_at_the_end_of_stream() {
        for (second, answer) in [(&b"\0"[..], "HTTP/1.1 400 "), (b"E", "")] {
            let mut io = fake_io(usize::MAX);
            let mut handler = echo_target();
            io.input = b"G".to_vec();
            handler.on_data(&mut io);
            io.input.extend_from_slice(second); // no line ended, so not parsed again yet
            handler.on_data(&mut io);
            assert!(io.output.is_empty() && !io.closing);
            io.readiness |= Readiness::READ_CLOSED;
            handler.on_data(&mut io);
            let output = String::from_utf8(io.output).unwrap();
            assert!(output.starts_with(answer), "{output}");
            assert_eq!(output.is_empty(), answer.is_empty());
            assert!(io.closing);
        }
    }

    #[test]
    fn a_full_socket_holds_back_the_remaining_requests() {
        let mut io = fake_io(0); // full after every write
        let http = Http1::new(|_| Response::text("z".repeat(100_000)));
        let mut handler = http.handler();
        io.input = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n".repeat(3);
        io.readiness |= Readiness::READ_CLOSED;
        handler.on_data(&mut io);
        for answered in 1..=3 {
            let got = io.output.iter().filter(|&&b| b == b'z').count();
            assert_eq!(got, answered * 100_000);
            assert!(!io.closing, "answers are missing or not sent yet");
            handler.on_data(&mut io); // still full: nothing may happen
            assert_eq!(io.output.iter().filter(|&&b| b == b'z').count(), got);
            io.readiness |= WRITABLE;
            handler.on_writable(&mut io);
        }
        assert!(io.closing && io.input.is_empty());
        assert_eq!(
            http.0.out.take().capacity(),
            0,
            "a large buffer is not kept"
        );
    }

    #[test]
    fn each_part_of_a_request_has_its_time() {
        let mut io = fake_io(usize::MAX);
        let mut handler = echo_target();
        handler.on_open(&mut io);
        assert_eq!(io.timeout.take(), Some(HEAD));
        // The timeout that each piece starts, if any.
        for (piece, timeout) in [
            ("\r\n", None), // no request yet
            ("\r", None),
            ("\n", None),
            ("GET", Some(HEAD)),
            (" / HTTP/1.1\r\n", None),
            ("Host: a\r\n\r\n", Some(IDLE)),
            ("\r\n", None),
            ("GET / HTTP/1.1\r\nHost: a\r\n\r\n", Some(IDLE)),
            ("GET / HTTP/1.1\r\nHost: a\r\n\r\nPO", Some(HEAD)),
            (
                "ST / HTTP/1.1\r\nHost: a\r\nContent-Length: 2\r\n\r\n",
                Some(BODY),
            ),
            ("x", None),
            (
                "xPOST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n",
                Some(BODY),
            ),
            ("1\r", None),
            ("\nx\r\n0\r\n\r\nG", Some(HEAD)),
            ("ET / HTTP/1.0\r\n\r\n", Some(IDLE)),
        ] {
            io.input.extend_from_slice(piece.as_bytes());
            handler.on_data(&mut io);
            assert_eq!(io.timeout.take(), timeout, "{piece:?}");
        }
        assert!(io.closing);
    }

    #[test]
    fn a_timeout_is_answered_only_within_a_request() {
        for (input, room, answer) in [
            ("", usize::MAX, None),
            ("GET / HTTP/1.1\r\nHost: a\r\n\r\n", usize::MAX, None),
            ("GET / HTTP/1.1\r\nHost: a\r\n\r\nGET /", 0, None), // the socket is full
            ("GET / HTTP/1.1\r\n", usize::MAX, Some("Request Timeout")),
            (
                "HEAD / HTTP/1.1\r\n",
                usize::MAX,
                Some("Connection: close\r\n\r\n"),
            ),
            (
                "POST / HTTP/1.0\r\nContent-Length: 2\r\n\r\nx",
                usize::MAX,
                Some("Request Timeout"),
            ),
        ] {
            let mut io = fake_io(room);
            let mut handler = echo_target();
            handler.on_open(&mut io);
            io.input = input.into();
            handler.on_data(&mut io);
            io.output.clear();
            handler.on_timeout(&mut io);
            let output = String::from_utf8(io.output.clone()).unwrap();
            assert_eq!(
                (io.closing, io.stopped),
                (answer.is_some(), answer.is_none())
            );
            if let Some(end) = answer {
                assert!(
                    output.starts_with("HTTP/1.1 408 ") && output.ends_with(end),
                    "{output}"
                );
                // The client may still not take the answer.
                assert_eq!(io.timeout, Some(IDLE));
                handler.on_timeout(&mut io);
                assert!(io.stopped);
            } else {
                assert!(output.is_empty(), "{output}");
            }
        }
    }

    #[test]
    fn an_idle_connection_stays_small() {
        assert!(size_of::<Conn<fn(&Request) -> Response>>() <= 24);
    }
}
