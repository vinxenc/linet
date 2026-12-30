use std::cell::Cell;
use std::io::Write;
use std::mem::{self, MaybeUninit};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, SystemTime};

use httpdate::HttpDate;
use linet_core::StatusCode;
use linet_core::header::CONTENT_TYPE;
use linet_h1::{
    self as h1, CONTINUE, Chunked, ChunkedError, Error, Framing, LAST_CHUNK, ResponseHead,
    parse_head, write_chunk,
};
use linet_io::{ConnectionHandler, IoContext, MAX_INPUT, Readiness};

use crate::body::Parts;
use crate::{Body, BodyStream, Request, Response};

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
    /// of an answer, or a streamed body writes nothing. While output is queued, only this one
    /// counts; the time for the rest of a head or body, or for the handler, starts again after
    /// that.
    pub idle_timeout: Duration,
    /// For the handler, from the end of the request, but not for a body that it streams. Then it
    /// is dropped, wherever it waits, and the answer is 503. Cannot stop a handler that never
    /// waits. Does not count while earlier answers are queued, when a 503 could not be sent
    /// either: see `idle_timeout`.
    pub handler_timeout: Duration,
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
            // The same common proxies have given up by then.
            handler_timeout: Duration::from_secs(60),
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
/// Its future runs on the worker's thread, inside the event loop: it need not be `Send`, and
/// while it does not wait, no other connection of the worker goes on. A connection has one at a
/// time, so pipelined requests are answered in order. If the connection breaks, the future is
/// dropped where it waits. Not if the client only finished sending: it may still want the answer.
///
/// If `respond` or its future panics, the client gets a 500 and its connection is closed; all
/// others go on. Not with `panic = "abort"` in the profile of the binary: then the process ends.
///
/// When the server stops, a connection without a request is shut down at once. Else that happens
/// after the answer to the request that has begun, which says so with `Connection: close`;
/// requests behind that one, or still on the way, are not answered.
pub struct Http1<F, Fut>(Rc<Shared<F, Fut>>);

struct Shared<F, Fut> {
    respond: F,
    config: Config,
    /// The second that `date` was formatted for, and the result.
    date: Cell<(u64, DateText)>,
    /// Empty between calls; kept for its capacity. Taken out while in use.
    out: Cell<Vec<u8>>,
    /// Empty, for the next request, so that most need no allocation of their own. Taken out
    /// while in use: a handler that waits keeps it.
    slot: Cell<Option<Slot<Fut>>>,
}

/// A place for the future of one request.
type Slot<Fut> = Pin<Box<Option<Fut>>>;

impl<F, Fut> Http1<F, Fut>
where
    F: Fn(Request) -> Fut + 'static,
    Fut: Future<Output = Response> + 'static,
{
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
            slot: Cell::default(),
        }))
    }

    /// The handler of one new connection.
    pub fn handler(&self) -> Box<dyn ConnectionHandler> {
        Box::new(Conn {
            shared: self.0.clone(),
            scanned: 0,
            waiting: Waiting::Request,
            draining: false,
            current: None,
        })
    }
}

impl<F, Fut> Shared<F, Fut> {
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

    /// Polls the future in `slot` once, and drops it if it is done. Gives the slot back if not.
    fn poll(&self, mut slot: Slot<Fut>, waker: &Waker) -> Result<Fut::Output, Slot<Fut>>
    where
        Fut: Future,
    {
        let future = slot.as_mut().as_pin_mut().expect("the slot is in use");
        match future.poll(&mut Context::from_waker(waker)) {
            Poll::Ready(output) => {
                slot.set(None);
                self.slot.set(Some(slot));
                Ok(output)
            }
            Poll::Pending => Err(slot),
        }
    }
}

/// The state of one connection between calls. Idle connections hold nothing else.
struct Conn<F, Fut> {
    shared: Rc<Shared<F, Fut>>,
    /// Bytes at the start of the input known to hold no complete head.
    scanned: u32,
    /// What the current timeout is for.
    waiting: Waiting,
    /// The server is stopping: the next answer is the last one.
    draining: bool,
    /// The request that comes before the rest of the input.
    current: Option<Box<Current<Fut>>>,
}

/// A request that has no answer yet.
enum Current<Fut> {
    /// Its body is arriving. The input starts inside that body.
    Partial(Partial),
    Running(Running<Fut>),
    /// It has an answer, but the body of that is still being written.
    Streaming(Streaming),
}

/// A request whose handler waits for something.
struct Running<Fut> {
    future: Slot<Fut>,
    /// The one that `future` was polled with last.
    waker: Waker,
    after: After,
}

/// An answer whose head is sent, or at least queued.
struct Streaming {
    body: Parts,
    waker: Waker,
    /// Else the body ends with the connection.
    chunked: bool,
    keep_alive: bool,
}

/// What a connection needs to go on: something from the client, or from the application.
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
    /// The answer of the handler.
    Handler,
    /// The next part of a streamed body.
    Stream,
}

/// A request without the end of its body. Taken out of the input, because a backend buffers
/// only a limited amount there.
struct Partial {
    /// Its body grows with what arrives: the announced length may be a lie.
    request: Request,
    after: After,
    rest: Rest,
}

/// What the head of a request says about its answer and the connection after that.
#[derive(Clone, Copy)]
struct After {
    is_head: bool,
    http10: bool,
    keep_alive: bool,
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
                self.request.body.extend_from_slice(new);
                *missing -= new.len();
                Ok((new.len(), *missing == 0))
            }
            Rest::Chunked(chunked) => {
                let result = chunked.decode(input, &mut self.request.body, max_body);
                result.map_err(|e| match e {
                    ChunkedError::Invalid => StatusCode::BAD_REQUEST,
                    ChunkedError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
                })
            }
        }
    }
}

impl<F, Fut> Conn<F, Fut> {
    /// Drops the current request. If its handler is waiting, that ends it, which may panic too.
    fn cancel(&mut self) {
        let current = self.current.take();
        caught(|| drop(current));
    }
}

/// Not in `on_close`: that is not called if the whole event loop is dropped.
impl<F, Fut> Drop for Conn<F, Fut> {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Why [`Conn::answer`] stopped.
enum Stop {
    /// Enough output for one write; there may be more requests.
    BatchFull,
    /// The rest of the input is not a whole request yet.
    Incomplete,
    /// The handler, or the body it streams, is not done. It has a waker.
    Running,
    /// That was the last answer on this connection.
    Close,
    /// That too, but this handler goes on with the connection, and with the rest of the input.
    Upgrade(Box<dyn ConnectionHandler>),
}

/// Polls a future of the application once. Gives it back if it is not done, and else drops it.
fn poll<Fut: Future + ?Sized>(
    mut future: Pin<Box<Fut>>,
    waker: &Waker,
) -> Result<Fut::Output, Pin<Box<Fut>>> {
    match future.as_mut().poll(&mut Context::from_waker(waker)) {
        Poll::Ready(output) => Ok(output),
        Poll::Pending => Err(future),
    }
}

/// Runs code of the application. `None` if it panicked, which the panic hook has reported.
fn caught<T>(run: impl FnOnce() -> T) -> Option<T> {
    // Nothing of ours is changed inside. What handlers share between requests may be left half
    // changed, as after a panic in a thread that others outlive.
    catch_unwind(AssertUnwindSafe(run)).ok()
}

impl<F: Fn(Request) -> Fut, Fut: Future<Output = Response>> Conn<F, Fut> {
    /// Answers the requests at the start of the input, in order, into the empty `out`.
    /// Also returns how many bytes of input are done with.
    fn answer(&mut self, io: &dyn IoContext, out: &mut Vec<u8>) -> (usize, Stop) {
        let input = io.read_buf();
        let date = self.shared.date();
        let Config {
            max_head,
            max_headers,
            max_body,
            ..
        } = self.shared.config;
        let mut room = [const { MaybeUninit::uninit() }; MAX_HEADERS];
        let mut pos = 0;
        while out.len() < BATCH {
            if let Some(mut current) = self.current.take() {
                if let Current::Partial(partial) = &mut *current {
                    match partial.fill(&input[pos..], max_body) {
                        Ok((used, true)) => pos += used,
                        Ok((used, false)) => {
                            self.current = Some(current);
                            return (pos + used, Stop::Incomplete);
                        }
                        Err(status) => {
                            refuse(out, status, &date, partial.after.is_head);
                            return (pos, Stop::Close);
                        }
                    }
                }
                let stop = match *current {
                    Current::Partial(p) => self.start(p.request, p.after, io, &date, out),
                    Current::Running(running) => self.resume(running, io, &date, out),
                    Current::Streaming(streaming) => self.stream(streaming, out),
                };
                if let Some(stop) = stop {
                    return (pos, stop);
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
                    h1::Body::Chunked => Ok((head, Rest::Chunked(Chunked::default()))),
                    h1::Body::Length(n) => match usize::try_from(n) {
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
                    refuse(out, status, &date, is_head(buf));
                    return (pos, Stop::Close);
                }
            };

            pos += head.len;
            let (head_bytes, rest) = rest.split_at(head.len);
            let after = After {
                is_head: head.method == "HEAD",
                http10: head.http10,
                keep_alive: head.keep_alive(),
            };
            // The usual case: all of the body is here, or there is none.
            if let Rest::Length(length) = body
                && let Some(body) = rest.get(..length)
            {
                pos += length;
                let request = Request::new(&head, head_bytes, body);
                if let Some(stop) = self.start(request, after, io, &date, out) {
                    return (pos, stop);
                }
                continue;
            }
            // The head is accepted. If a part of the body is here, the client did not wait.
            if rest.is_empty() && head.expects_continue() {
                out.extend_from_slice(CONTINUE);
            }
            self.current = Some(Box::new(Current::Partial(Partial {
                request: Request::new(&head, head_bytes, &[]),
                after,
                rest: body,
            })));
        }
        (pos, Stop::BatchFull)
    }

    /// Calls the handler for a request. `None` if that is answered and the next one can follow.
    fn start(
        &mut self,
        request: Request,
        after: After,
        io: &dyn IoContext,
        date: &DateText,
        out: &mut Vec<u8>,
    ) -> Option<Stop> {
        // Most handlers never wait, so this saves them the waker.
        let first = caught(|| {
            let mut slot = self.shared.slot.take().unwrap_or_else(|| Box::pin(None));
            slot.set(Some((self.shared.respond)(request)));
            self.shared.poll(slot, Waker::noop())
        });
        match first {
            // Only the waker of the last poll counts: poll again with one that works.
            Some(Err(future)) => {
                let waker = io.waker();
                let running = Running {
                    future,
                    waker,
                    after,
                };
                self.resume(running, io, date, out)
            }
            done => self.finish(done.and_then(Result::ok), after, io, date, out),
        }
    }

    /// Goes on with a handler that had to wait. Returns the same as `start`.
    fn resume(
        &mut self,
        running: Running<Fut>,
        io: &dyn IoContext,
        date: &DateText,
        out: &mut Vec<u8>,
    ) -> Option<Stop> {
        let Running {
            future,
            waker,
            after,
        } = running;
        match caught(|| self.shared.poll(future, &waker)) {
            Some(Err(future)) => {
                self.current = Some(Box::new(Current::Running(Running {
                    future,
                    waker,
                    after,
                })));
                Some(Stop::Running)
            }
            done => self.finish(done.and_then(Result::ok), after, io, date, out),
        }
    }

    /// Writes the answer of a handler, or a 500 if it panicked. Then the connection ends, as it
    /// does if the client wants that or the server is stopping.
    fn finish(
        &mut self,
        response: Option<Response>,
        after: After,
        io: &dyn IoContext,
        date: &DateText,
        out: &mut Vec<u8>,
    ) -> Option<Stop> {
        let keep_alive = response.is_some() && after.keep_alive && !self.draining;
        let response = match response {
            Some(response) if matches!(response.body, Body::Upgrade(_)) => {
                return Some(switch_protocols(response, after, date, out));
            }
            Some(response) if !response.status.is_informational() => response,
            // 1xx is not an answer: the client would go on waiting for one.
            other => {
                caught(|| drop(other)); // a stream holds values of the application
                Response::error(StatusCode::INTERNAL_SERVER_ERROR)
            }
        };
        // Chunks came with HTTP/1.1. Before, only the end of the connection can end a stream.
        let chunked = !after.http10;
        let keep_alive = keep_alive && (chunked || matches!(response.body, Body::Full(_)));
        let after = After {
            keep_alive,
            ..after
        };
        match write_response(out, response, date, after) {
            Some(body) => {
                let streaming = Streaming {
                    body: body.into_parts(),
                    waker: io.waker(),
                    chunked,
                    keep_alive,
                };
                self.stream(streaming, out)
            }
            None => (!keep_alive).then_some(Stop::Close),
        }
    }

    /// Goes on with the body of an answer. Returns the same as `start`.
    fn stream(&mut self, streaming: Streaming, out: &mut Vec<u8>) -> Option<Stop> {
        let Streaming {
            body: Parts { future, written },
            waker,
            chunked,
            keep_alive,
        } = streaming;
        let polled = caught(|| poll(future, &waker));
        let data = written.take();
        if chunked {
            write_chunk(&data, out);
        } else {
            out.extend_from_slice(&data);
        }
        match polled {
            Some(Err(future)) => {
                self.current = Some(Box::new(Current::Streaming(Streaming {
                    body: Parts { future, written },
                    waker,
                    chunked,
                    keep_alive,
                })));
                Some(Stop::Running)
            }
            Some(Ok(Ok(()))) => {
                if chunked {
                    out.extend_from_slice(LAST_CHUNK);
                }
                (!keep_alive || self.draining).then_some(Stop::Close)
            }
            // Without the last chunk, so that the client does not take this for the whole body.
            Some(Ok(Err(error))) => {
                // The error is of the application too. Dropped on its own: a panic during another
                // one would end the process.
                caught(|| eprintln!("a streamed body is incomplete: {:?}", error.source()));
                caught(|| drop(error));
                Some(Stop::Close)
            }
            None => Some(Stop::Close),
        }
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
            let (used, stop) = self.answer(io, &mut out);
            io.consume(used);
            answered |= !out.is_empty();
            io.write(&out);
            out.clear();
            match stop {
                Stop::BatchFull => continue,
                // No timeout: that is up to the new handler now.
                Stop::Upgrade(handler) => return io.upgrade(handler),
                // Also if the peer has finished sending: it may still read.
                Stop::Running => {}
                // Unless the peer sends nothing more, so that the rest never becomes a request,
                // or the server is stopping and no request has begun.
                Stop::Incomplete
                    if !io.readiness().contains(Readiness::READ_CLOSED)
                        && !(self.draining && self.is_idle(io)) => {}
                Stop::Incomplete | Stop::Close => {
                    io.shutdown();
                    closing = true;
                }
            }
            break;
        }
        let waiting = match self.current.as_deref() {
            _ if closing || !io.readiness().contains(Readiness::WRITABLE) => Waiting::Reader,
            Some(Current::Running(_)) => Waiting::Handler,
            Some(Current::Streaming(_)) => Waiting::Stream,
            Some(Current::Partial(_)) => Waiting::Body,
            None if self.is_idle(io) => Waiting::Request,
            None => Waiting::Head,
        };
        // Bytes alone change nothing: a client that sends one now and then gets no extra time.
        if answered || waiting != self.waiting {
            self.wait_for(waiting, io);
        }
        if out.capacity() <= KEEP_CAPACITY {
            self.shared.out.set(out);
        }
    }

    /// True if no request has begun.
    fn is_idle(&self, io: &dyn IoContext) -> bool {
        // A lone CR may belong to an empty line, which is ignored.
        self.current.is_none() && matches!(io.read_buf(), b"" | b"\r")
    }

    /// Starts the time that the client has for `waiting`.
    fn wait_for(&mut self, waiting: Waiting, io: &mut dyn IoContext) {
        let config = &self.shared.config;
        self.waiting = waiting;
        io.set_timeout(match waiting {
            Waiting::Head => config.head_timeout,
            Waiting::Body => config.body_timeout,
            Waiting::Request | Waiting::Reader | Waiting::Stream => config.idle_timeout,
            Waiting::Handler => config.handler_timeout,
        });
    }
}

/// Writes the answer of [`Response::upgrade`].
#[cold]
fn switch_protocols(response: Response, after: After, date: &DateText, out: &mut Vec<u8>) -> Stop {
    match response.body {
        Body::Upgrade(handler) if response.status == StatusCode::SWITCHING_PROTOCOLS => {
            let head = ResponseHead {
                status: response.status,
                date,
                content_type: None,
                framing: Framing::None,
                connection: Some("Upgrade"),
                headers: response.headers.as_slice(),
            };
            head.write_to(out);
            Stop::Upgrade(handler)
        }
        body => {
            caught(|| drop(body)); // of the application, like a stream
            let status = StatusCode::INTERNAL_SERVER_ERROR;
            refuse(out, status, date, after.is_head);
            Stop::Close
        }
    }
}

/// Answers a request that cannot be served, as the last answer on its connection.
fn refuse(out: &mut Vec<u8>, status: StatusCode, date: &DateText, is_head: bool) {
    let after = After {
        is_head,
        http10: false,
        keep_alive: false,
    };
    write_response(out, Response::error(status), date, after);
}

/// For a request whose head may be incomplete or not valid.
fn is_head(input: &[u8]) -> bool {
    input.starts_with(b"HEAD ")
}

/// Writes the head, and the body if that is in memory. Gives back a body to be streamed.
fn write_response(
    out: &mut Vec<u8>,
    response: Response,
    date: &DateText,
    after: After,
) -> Option<BodyStream> {
    // The client does not expect a body after these, and would read it as the next answer.
    let bodyless = [StatusCode::NO_CONTENT, StatusCode::NOT_MODIFIED].contains(&response.status);
    let headers = response.headers.as_slice();
    let has_type = headers.iter().any(|(name, _)| name == CONTENT_TYPE);
    let head = ResponseHead {
        status: response.status,
        date,
        content_type: (!has_type).then_some(response.content_type),
        framing: match &response.body {
            _ if bodyless => Framing::None,
            Body::Full(body) => Framing::Length(body.len()),
            Body::Stream(_) if after.http10 => Framing::None,
            Body::Upgrade(_) => Framing::None, // not here: see `switch_protocols`
            Body::Stream(_) => Framing::Chunked,
        },
        connection: match after.http10 {
            _ if !after.keep_alive => Some("close"),
            true => Some("keep-alive"), // not its default, so say it
            false => None,
        },
        headers,
    };
    head.write_to(out);
    // Nor after an answer to HEAD.
    let bodyless = bodyless || after.is_head;
    match response.body {
        Body::Full(body) if !bodyless => out.extend_from_slice(&body),
        Body::Stream(body) if !bodyless => return Some(body),
        // What a stream holds is of the application, and may panic when it is dropped.
        body => drop(caught(|| drop(body))),
    }
    None
}

impl<F: Fn(Request) -> Fut, Fut: Future<Output = Response>> ConnectionHandler for Conn<F, Fut> {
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

    fn on_wake(&mut self, io: &mut dyn IoContext) {
        self.run(io);
    }

    fn on_drain(&mut self, io: &mut dyn IoContext) {
        self.draining = true;
        self.run(io);
    }

    fn on_timeout(&mut self, io: &mut dyn IoContext) {
        let (status, is_head) = match (self.waiting, self.current.as_deref()) {
            (Waiting::Head, _) => (StatusCode::REQUEST_TIMEOUT, is_head(io.read_buf())),
            (Waiting::Body, Some(Current::Partial(partial))) => {
                (StatusCode::REQUEST_TIMEOUT, partial.after.is_head)
            }
            (Waiting::Handler, Some(Current::Running(running))) => {
                (StatusCode::SERVICE_UNAVAILABLE, running.after.is_head)
            }
            // There is no request to answer, or no way to send an answer.
            _ => return io.stop(),
        };
        self.cancel();
        let mut out = Vec::new();
        refuse(&mut out, status, &self.shared.date(), is_head);
        io.write(&out);
        io.shutdown();
        self.wait_for(Waiting::Reader, io);
    }
}

/// Unit tests: a fake connection, so that every split and every full socket can be played.
#[cfg(test)]
mod tests {
    use std::future::{Ready, pending, poll_fn, ready};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use crate::HttpError;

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
        wakes: Arc<Wakes>,
        next: Option<Box<dyn ConnectionHandler>>,
    }

    /// Counts how often a waker was woken.
    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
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

        fn waker(&self) -> Waker {
            self.wakes.clone().into()
        }

        fn upgrade(&mut self, handler: Box<dyn ConnectionHandler>) {
            self.next = Some(handler);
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
            wakes: Arc::default(),
            next: None,
        }
    }

    const HEAD_SIZE: usize = 1000;
    const HEADERS: usize = 10;
    const MAX_BODY: usize = 100;
    const HEAD: Duration = Duration::from_secs(1);
    const BODY: Duration = Duration::from_secs(2);
    const IDLE: Duration = Duration::from_secs(3);
    const HANDLER: Duration = Duration::from_secs(4);

    fn echo_target() -> Box<dyn ConnectionHandler> {
        echo_target_after(0)
    }

    /// Answers with the method, target and body of the request, after `polls` polls that wake it
    /// again at once.
    fn echo_target_after(polls: usize) -> Box<dyn ConnectionHandler> {
        let config = Config {
            max_head: HEAD_SIZE,
            max_headers: HEADERS,
            max_body: MAX_BODY,
            head_timeout: HEAD,
            body_timeout: BODY,
            idle_timeout: IDLE,
            handler_timeout: HANDLER,
        };
        let http = Http1::with_config(config, move |req: Request| async move {
            for _ in 0..polls {
                tokio::task::yield_now().await;
            }
            let body = str::from_utf8(req.body()).unwrap();
            Response::text(format!("{} {}{body}", req.method(), req.target()))
        });
        http.handler()
    }

    /// Feeds `pieces` one by one. Returns the output without dates, and whether it closed.
    fn serve_pieces<'a>(pieces: impl IntoIterator<Item = &'a [u8]>) -> (String, bool) {
        serve_with(echo_target(), pieces)
    }

    fn serve_with<'a>(
        mut handler: Box<dyn ConnectionHandler>,
        pieces: impl IntoIterator<Item = &'a [u8]>,
    ) -> (String, bool) {
        let mut io = fake_io(usize::MAX);
        for piece in pieces {
            if io.closing {
                break; // a backend does not call `on_data` any more
            }
            io.input.extend_from_slice(piece);
            handler.on_data(&mut io);
        }
        while !io.closing && io.wakes.0.swap(0, Ordering::Relaxed) > 0 {
            handler.on_wake(&mut io);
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
    fn a_handler_can_keep_the_request() {
        let whole = &b"POST /1 HTTP/1.1\r\nHost: a\r\nA: b\r\nContent-Length: 4\r\n\r\nbody"[..];
        let (start, end) = whole.split_at(whole.len() - 2);
        for pieces in [&[whole][..], &[start, end]] {
            let kept = Rc::new(Cell::new(None));
            let keep = kept.clone();
            let http = Http1::new(move |request| {
                keep.set(Some(request));
                ready(Response::text(""))
            });
            let mut handler = http.handler();
            let mut io = fake_io(usize::MAX);
            for piece in pieces {
                io.input.extend_from_slice(piece);
                handler.on_data(&mut io);
            }
            // The connection goes on and ends, and the request is still there.
            io.input = b"GET /2 HTTP/9".to_vec();
            drop((handler, http, io));
            let request = kept.take().unwrap();
            assert_eq!((request.method(), request.target()), ("POST", "/1"));
            assert_eq!(request.header("a"), Some("b"));
            assert_eq!(request.body(), b"body");
        }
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
                    let waits = serve_with(echo_target_after(4), pieces);
                    assert_eq!(waits, whole, "split at {i} and {j}, handlers that wait");
                }
            }
            assert_eq!(serve_pieces(input.chunks(1)), whole, "byte by byte");
        }
    }

    /// Takes over a connection; what it does is up to the backend.
    struct Next;

    impl ConnectionHandler for Next {
        fn on_data(&mut self, _io: &mut dyn IoContext) {}
        fn on_timeout(&mut self, _io: &mut dyn IoContext) {}
    }

    #[test]
    fn an_upgrade_leaves_the_rest_of_the_input_to_the_new_handler() {
        for waits in [false, true] {
            let http = Http1::new(move |req: Request| async move {
                if waits {
                    tokio::task::yield_now().await;
                }
                match req.target() {
                    "/up" => {
                        let mut response = Response::upgrade("echo", Box::new(Next));
                        response.header("X-A", "b");
                        response
                    }
                    target => Response::text(target.to_owned()),
                }
            });
            let mut handler = http.handler();
            let mut io = fake_io(usize::MAX);
            // Not a request of ours, although it looks like one.
            let rest = b"GET /2 HTTP/1.1\r\nHost: a\r\n\r\n";
            io.input =
                b"GET /1 HTTP/1.1\r\nHost: a\r\n\r\nGET /up HTTP/1.1\r\nHost: a\r\n\r\n".to_vec();
            io.input.extend_from_slice(rest);
            handler.on_data(&mut io);
            while io.wakes.0.swap(0, Ordering::Relaxed) > 0 {
                handler.on_wake(&mut io);
            }
            assert!(io.next.is_some() && !io.closing);
            assert_eq!(io.input, rest);
            let output = String::from_utf8(io.output).unwrap();
            let (_, upgrade) = output.split_once("\r\n\r\n/1").unwrap();
            let lines = upgrade.split("\r\n").filter(|l| !l.starts_with("Date: "));
            let expected = [
                "HTTP/1.1 101 Switching Protocols",
                "Connection: Upgrade",
                "upgrade: echo",
                "x-a: b",
                "",
                "",
            ];
            assert_eq!(lines.collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn a_wrong_status_does_not_upgrade() {
        for status in [StatusCode::OK, StatusCode::CONTINUE] {
            let http = Http1::new(move |_| {
                let mut response = Response::upgrade("echo", Box::new(Next));
                response.status = status;
                ready(response)
            });
            let mut io = fake_io(usize::MAX);
            io.input = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n".to_vec();
            http.handler().on_data(&mut io);
            assert!(io.output.starts_with(b"HTTP/1.1 500 "));
            assert!(io.next.is_none());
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
            let respond = move |_: Request| {
                ready(Response {
                    status,
                    ..Response::text("x")
                })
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
    fn headers_of_a_handler() {
        let mut app = crate::App::new();
        app.get("/", async |_, res| {
            let res = res.header("Content-Type", "text/html");
            res.header("X-A", "1").header("X-A", "2").send("<p>")
        });
        app.get("/empty", async |_, res| {
            res.status(204).header("X-A", "3").end()
        });
        app.get("/bad", async |_, res| {
            res.header("X-A", "4\r\nX-B: 5").send("not sent")
        });
        let http = Http1::new(app.into_handler());
        let get = |method, path| {
            let mut io = fake_io(usize::MAX);
            io.input = format!("{method} {path} HTTP/1.1\r\nHost: a\r\n\r\n").into_bytes();
            http.handler().on_data(&mut io);
            let output = String::from_utf8(io.output).unwrap();
            // The time is the only part that changes.
            let lines = output.split("\r\n").filter(|l| !l.starts_with("Date: "));
            lines.collect::<Vec<_>>().join("|")
        };
        let head = "HTTP/1.1 200 OK|Content-Length: 3|content-type: text/html|x-a: 1|x-a: 2||";
        assert_eq!(get("GET", "/"), format!("{head}<p>"));
        assert_eq!(get("HEAD", "/"), head);
        let empty = get("GET", "/empty");
        assert!(empty.starts_with("HTTP/1.1 204 No Content|"), "{empty}");
        assert!(empty.ends_with("|x-a: 3||"), "{empty}");
        // The panic becomes a 500 that has nothing of the bad header.
        let bad = get("GET", "/bad");
        assert!(bad.starts_with("HTTP/1.1 500 "), "{bad}");
        assert!(!bad.to_lowercase().contains("x-"), "{bad}");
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
            Http1::with_config(config, |_| ready(Response::text("")))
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
            let result = std::panic::catch_unwind(|| {
                drop(Http1::with_config(bad, |_| ready(Response::text(""))))
            });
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
        let http = Http1::new(|_| ready(Response::text("z".repeat(100_000))));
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
        assert!(io.closing);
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

    /// The first `/wait` waits for the sender, and panics if that is dropped; other targets are
    /// the answer, at once.
    fn gated() -> (oneshot::Sender<Response>, Box<dyn ConnectionHandler>) {
        let (gate, waits) = oneshot::channel();
        let waits = Cell::new(Some(waits));
        let config = Config {
            idle_timeout: IDLE,
            handler_timeout: HANDLER,
            ..Config::default()
        };
        let http = Http1::with_config(config, move |req: Request| {
            let waits = (req.target() == "/wait").then(|| waits.take().unwrap());
            async move {
                match waits {
                    Some(answer) => answer.await.expect("a panic for the test"),
                    None => Response::text(req.target().to_owned()),
                }
            }
        });
        (gate, http.handler())
    }

    fn get(target: &str) -> String {
        format!("GET {target} HTTP/1.1\r\nHost: a\r\n\r\n")
    }

    /// The bodies of the answers so far, which must all be 200.
    fn bodies(io: &FakeIo) -> Vec<&str> {
        let output = str::from_utf8(&io.output).unwrap();
        let answers = output.split("HTTP/1.1 200 OK\r\n").skip(1);
        answers
            .map(|a| a.split_once("\r\n\r\n").unwrap().1)
            .collect()
    }

    #[test]
    fn requests_behind_a_waiting_handler_are_answered_after_it() {
        let (gate, mut handler) = gated();
        let mut io = fake_io(usize::MAX);
        io.input = [get("/1"), get("/wait"), get("/2")].concat().into();
        handler.on_data(&mut io);
        assert_eq!(bodies(&io), ["/1"], "sent without waiting for the next one");
        assert_eq!(io.timeout.take(), Some(HANDLER));
        // The end of stream changes nothing: the client may still read.
        io.input.extend_from_slice(get("/3").as_bytes());
        io.readiness |= Readiness::READ_CLOSED;
        handler.on_data(&mut io);
        // Nor does a waker from before.
        handler.on_wake(&mut io);
        assert_eq!((bodies(&io).len(), io.closing), (1, false));
        assert_eq!(
            io.timeout, None,
            "the time of the handler does not start again"
        );

        assert_eq!(io.wakes.0.load(Ordering::Relaxed), 0);
        assert!(gate.send(Response::text("waited")).is_ok());
        assert_eq!(io.wakes.0.load(Ordering::Relaxed), 1);
        handler.on_wake(&mut io);
        assert_eq!(bodies(&io), ["/1", "waited", "/2", "/3"]);
        assert!(io.closing);
    }

    #[test]
    fn the_place_of_a_future_is_used_again() {
        // `on_data` polls twice, the second time with a waker that works.
        let http = Http1::new(|_| {
            let mut polls = 0;
            poll_fn(move |_| {
                polls += 1;
                if polls < 3 {
                    return Poll::Pending;
                }
                Poll::Ready(Response::text("done"))
            })
        });
        let place = || {
            let slot = http.0.slot.take()?;
            assert!(slot.is_none(), "the future is dropped");
            let address = &raw const *slot;
            http.0.slot.set(Some(slot));
            Some(address)
        };
        let mut handler = http.handler();
        let mut io = fake_io(usize::MAX);
        let mut used = Vec::new();
        for _ in 0..2 {
            io.input = get("/").into();
            handler.on_data(&mut io);
            assert_eq!(place(), None, "a handler that waits keeps it");
            handler.on_wake(&mut io);
            used.push(place().expect("it is free again"));
        }
        assert_eq!(bodies(&io), ["done"; 2]);
        assert_eq!(used[0], used[1]);
    }

    #[test]
    fn a_waiting_handler_goes_on_when_the_socket_has_room() {
        let (gate, mut handler) = gated();
        let mut io = fake_io(0); // full after every write
        io.input = [get("/1"), get("/wait")].concat().into();
        handler.on_data(&mut io);
        assert_eq!(io.timeout.take(), Some(IDLE), "it is the client's turn");
        assert!(gate.send(Response::text("waited")).is_ok());
        handler.on_wake(&mut io);
        assert_eq!(bodies(&io), ["/1"]);
        io.readiness |= WRITABLE;
        handler.on_writable(&mut io);
        assert_eq!(bodies(&io), ["/1", "waited"]);
    }

    #[test]
    fn a_stopping_server_closes_connections_without_a_request() {
        for input in ["", "\r", &get("/1"), &get("/1").repeat(2)] {
            let mut io = fake_io(usize::MAX);
            let mut handler = echo_target();
            handler.on_open(&mut io);
            io.input = input.into();
            handler.on_data(&mut io);
            let sent = io.output.len();
            assert!(!io.closing);
            handler.on_drain(&mut io);
            assert_eq!((io.closing, io.output.len()), (true, sent), "{input:?}");
        }
    }

    #[test]
    fn a_stopping_server_answers_the_request_that_has_begun() {
        let post = "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 2\r\n\r\nxy";
        let http10 = "GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n";
        for (request, begun) in [(post, 1), (post, 30), (post, post.len() - 1), (http10, 5)] {
            let mut io = fake_io(usize::MAX);
            let mut handler = echo_target();
            let (start, rest) = request.split_at(begun);
            io.input = start.into();
            handler.on_data(&mut io);
            handler.on_drain(&mut io);
            assert!(!io.closing && io.output.is_empty(), "{start:?}");
            io.input
                .extend_from_slice((rest.to_owned() + &get("/2")).as_bytes());
            handler.on_data(&mut io);
            let output = str::from_utf8(&io.output).unwrap();
            assert!(output.contains("\r\nConnection: close\r\n"), "{output}");
            assert_eq!((bodies(&io).len(), io.closing), (1, true), "{output}");
        }
    }

    #[test]
    fn a_stopping_server_closes_once_the_socket_has_room() {
        // Behind an answer that is not sent yet, there is nothing or one more request.
        for (behind, answers) in [(String::new(), 1), (get("/2"), 2)] {
            let mut io = fake_io(0); // full after every write
            let mut handler = echo_target();
            io.input = get("/1").into();
            handler.on_data(&mut io);
            io.input = behind.into();
            handler.on_drain(&mut io);
            assert_eq!((bodies(&io).len(), io.closing), (1, false));
            io.readiness |= WRITABLE;
            handler.on_writable(&mut io);
            assert_eq!((bodies(&io).len(), io.closing), (answers, true));
        }
    }

    #[test]
    fn a_handler_that_takes_too_long_gets_503() {
        for (method, end) in [("GET", "Service Unavailable"), ("HEAD", "\r\n\r\n")] {
            let (gate, mut handler) = gated();
            let mut io = fake_io(usize::MAX);
            io.input = get("/wait").replace("GET", method).into();
            handler.on_data(&mut io);
            assert!(!gate.is_closed());
            handler.on_timeout(&mut io);
            let output = str::from_utf8(&io.output).unwrap();
            assert!(output.starts_with("HTTP/1.1 503 "), "{output}");
            assert!(output.ends_with(end), "{output}");
            assert!(output.contains("\r\nConnection: close\r\n"), "{output}");
            assert!(io.closing && gate.is_closed());
        }
    }

    #[test]
    fn a_handler_is_dropped_with_its_connection() {
        let (gate, mut handler) = gated();
        let mut io = fake_io(usize::MAX);
        io.input = get("/wait").into();
        handler.on_data(&mut io);
        assert!(!gate.is_closed());
        drop(handler);
        assert!(gate.is_closed() && io.output.is_empty());
    }

    #[test]
    fn a_panic_after_waiting_is_a_500_and_the_last_answer() {
        let (gate, mut handler) = gated();
        let mut io = fake_io(usize::MAX);
        io.input = [get("/wait"), get("/2")].concat().into();
        handler.on_data(&mut io);
        drop(gate);
        handler.on_wake(&mut io);
        let output = str::from_utf8(&io.output).unwrap();
        assert!(output.starts_with("HTTP/1.1 500 "), "{output}");
        assert!(output.ends_with("Internal Server Error"), "{output}");
        assert!(io.closing);
    }

    struct Bomb;

    impl Drop for Bomb {
        fn drop(&mut self) {
            panic!("a panic for the test");
        }
    }

    #[test]
    fn a_panic_while_a_handler_is_dropped_goes_no_further() {
        let http = Http1::new(|_| async {
            let _bomb = Bomb;
            pending().await
        });
        let mut handler = http.handler();
        let mut io = fake_io(usize::MAX);
        io.input = get("/").into();
        handler.on_data(&mut io);
        drop(handler);
    }

    #[test]
    fn a_panic_while_an_unused_stream_is_dropped_goes_no_further() {
        for (status, line) in [
            (StatusCode::CONTINUE, "500 "),
            (StatusCode::NO_CONTENT, "204 "),
        ] {
            let http = Http1::new(move |_| {
                let bomb = Bomb;
                let response = Response::stream(async move |_| {
                    let _bomb = bomb;
                    Ok(())
                });
                ready(Response { status, ..response })
            });
            let mut io = fake_io(usize::MAX);
            io.input = get("/").into();
            http.handler().on_data(&mut io);
            assert!(sent(&mut io).starts_with(&format!("HTTP/1.1 {line}")));
        }
    }

    #[test]
    fn a_panic_of_the_error_of_a_stream_goes_no_further() {
        struct Bad(Bomb);

        impl std::fmt::Debug for Bad {
            fn fmt(&self, _: &mut std::fmt::Formatter) -> std::fmt::Result {
                panic!("a panic for the test");
            }
        }

        impl std::fmt::Display for Bad {
            fn fmt(&self, _: &mut std::fmt::Formatter) -> std::fmt::Result {
                Ok(())
            }
        }

        impl std::error::Error for Bad {}

        let http = Http1::new(|_| ready(Response::stream(async |_| Err(Bad(Bomb).into()))));
        let mut io = fake_io(usize::MAX);
        io.input = get("/").into();
        http.handler().on_data(&mut io);
        assert_eq!((sent(&mut io).as_str(), io.closing), (STREAM_HEAD, true));
    }

    /// Answers `/stream` with a body that sends what comes through the gate, each part twice, until
    /// the gate closes. Fails if a part is empty. Answers others with their target.
    fn streams() -> (
        mpsc::UnboundedSender<&'static str>,
        Box<dyn ConnectionHandler>,
    ) {
        let (gate, parts) = mpsc::unbounded_channel::<&str>();
        let parts = Cell::new(Some(parts));
        let config = Config {
            idle_timeout: IDLE,
            handler_timeout: HANDLER,
            ..Config::default()
        };
        let http = Http1::with_config(config, move |req: Request| {
            ready(match req.target() {
                "/stream" => {
                    let mut parts = parts.take().unwrap();
                    Response::stream(async move |body| {
                        while let Some(part) = parts.recv().await {
                            if part.is_empty() {
                                return Err(HttpError::new(500, "an error for the test"));
                            }
                            body.write(part).await;
                            body.write(part).await;
                        }
                        Ok(())
                    })
                }
                target => Response::text(target.to_owned()),
            })
        });
        (gate, http.handler())
    }

    /// What was sent since the last call, without dates.
    fn sent(io: &mut FakeIo) -> String {
        let output = String::from_utf8(mem::take(&mut io.output)).unwrap();
        let lines = output.split_inclusive("\r\n");
        lines.filter(|l| !l.starts_with("Date: ")).collect()
    }

    const STREAM_HEAD: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
        Transfer-Encoding: chunked\r\n\r\n";

    #[test]
    fn a_stream_is_sent_in_chunks_and_the_next_request_follows() {
        let (gate, mut handler) = streams();
        let mut io = fake_io(usize::MAX);
        io.input = [get("/stream"), get("/2")].concat().into();
        gate.send("first").unwrap();
        handler.on_data(&mut io);
        // The head does not wait, and writes in a row make one chunk.
        let expected = format!("{STREAM_HEAD}a\r\nfirstfirst\r\n");
        assert_eq!(sent(&mut io), expected);
        assert_eq!(io.timeout.take(), Some(IDLE), "not that of the handler");
        handler.on_wake(&mut io); // for nothing
        assert_eq!((sent(&mut io).as_str(), io.timeout), ("", None));

        gate.send("b").unwrap();
        assert_eq!(io.wakes.0.load(Ordering::Relaxed), 1);
        handler.on_wake(&mut io);
        assert_eq!(sent(&mut io), "2\r\nbb\r\n");
        assert_eq!(io.timeout.take(), Some(IDLE));

        gate.send("c").unwrap();
        drop(gate);
        handler.on_wake(&mut io);
        let output = sent(&mut io);
        let next = output.strip_prefix("2\r\ncc\r\n0\r\n\r\nHTTP/1.1 200 OK\r\n");
        assert!(next.is_some_and(|n| n.ends_with("/2")), "{output}");
        assert!(!io.closing);
    }

    #[test]
    fn a_stream_for_http10_ends_with_the_connection() {
        let (gate, mut handler) = streams();
        let mut io = fake_io(usize::MAX);
        io.input = b"GET /stream HTTP/1.0\r\nConnection: keep-alive\r\n\r\n".to_vec();
        gate.send("a").unwrap();
        drop(gate);
        handler.on_data(&mut io);
        let expected = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
            Connection: close\r\n\r\naa";
        assert_eq!((sent(&mut io).as_str(), io.closing), (expected, true));
    }

    #[test]
    fn a_stream_does_not_run_if_the_answer_has_no_body() {
        for (method, status, framing) in [
            ("HEAD", StatusCode::OK, "Transfer-Encoding: chunked\r\n"),
            ("GET", StatusCode::NO_CONTENT, ""),
            ("GET", StatusCode::NOT_MODIFIED, ""),
        ] {
            let http = Http1::new(move |_| {
                let response = Response::stream(async |_| panic!("it runs"));
                ready(Response { status, ..response })
            });
            let mut io = fake_io(usize::MAX);
            io.input = get("/").replace("GET", method).into();
            http.handler().on_data(&mut io);
            let expected = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\n{framing}\r\n"
            );
            assert_eq!((sent(&mut io), io.closing), (expected, false));
        }
    }

    #[test]
    fn a_stream_waits_for_a_slow_client() {
        const PART: usize = 1000;
        const PARTS: usize = 100;
        let written = Rc::new(Cell::new(0));
        let count = written.clone();
        let http = Http1::new(move |_| {
            let count = count.clone();
            ready(Response::stream(async move |body| {
                for _ in 0..PARTS {
                    body.write([b'x'; PART]).await;
                    count.set(count.get() + 1);
                }
                Ok(())
            }))
        });
        let mut handler = http.handler();
        let mut io = fake_io(0); // full after every write
        io.input = get("/").into();
        handler.on_data(&mut io);
        let (mut turns, mut body) = (0, 0);
        while written.get() < PARTS {
            turns += 1;
            let before = written.get();
            assert!(io.output.len() < 2 * BATCH, "{}", io.output.len());
            assert_eq!(io.wakes.0.swap(0, Ordering::Relaxed), 1);
            handler.on_wake(&mut io);
            assert_eq!(written.get(), before, "the socket is still full");
            body += io.output.iter().filter(|&&b| b == b'x').count();
            io.output.clear();
            io.readiness |= WRITABLE;
            handler.on_writable(&mut io);
        }
        assert!(turns >= PARTS * PART / (2 * BATCH), "{turns}");
        assert!(io.output.ends_with(b"\r\n0\r\n\r\n"));
        body += io.output.iter().filter(|&&b| b == b'x').count();
        assert_eq!(body, PARTS * PART);
    }

    #[test]
    fn a_stream_that_fails_has_no_end() {
        let (gate, mut handler) = streams();
        let mut io = fake_io(usize::MAX);
        io.input = [get("/stream"), get("/2")].concat().into();
        gate.send("a").unwrap();
        gate.send("").unwrap();
        handler.on_data(&mut io);
        let expected = format!("{STREAM_HEAD}2\r\naa\r\n");
        assert_eq!((sent(&mut io), io.closing), (expected, true));

        let panics = Http1::new(|_| {
            ready(Response::stream(async |body| {
                body.write("a").await;
                panic!("a panic for the test")
            }))
        });
        let mut io = fake_io(usize::MAX);
        io.input = get("/").into();
        panics.handler().on_data(&mut io);
        let expected = format!("{STREAM_HEAD}1\r\na\r\n");
        assert_eq!((sent(&mut io), io.closing), (expected, true));
    }

    #[test]
    fn a_silent_stream_ends_the_connection() {
        let (gate, mut handler) = streams();
        let mut io = fake_io(usize::MAX);
        io.input = get("/stream").into();
        handler.on_data(&mut io);
        assert_eq!(sent(&mut io), STREAM_HEAD);
        handler.on_timeout(&mut io);
        assert_eq!((sent(&mut io).as_str(), io.stopped), ("", true));
        assert!(!gate.is_closed());
        drop(handler);
        assert!(gate.is_closed(), "dropped with the connection");
    }

    #[test]
    fn a_stopping_server_finishes_a_stream() {
        let (gate, mut handler) = streams();
        let mut io = fake_io(usize::MAX);
        io.input = [get("/stream"), get("/2")].concat().into();
        handler.on_data(&mut io);
        handler.on_drain(&mut io);
        assert_eq!(sent(&mut io), STREAM_HEAD);
        gate.send("a").unwrap();
        drop(gate);
        assert!(!io.closing);
        handler.on_wake(&mut io);
        let expected = "2\r\naa\r\n0\r\n\r\n";
        assert_eq!((sent(&mut io).as_str(), io.closing), (expected, true));
    }

    #[test]
    fn an_idle_connection_stays_small() {
        assert!(size_of::<Conn<fn(Request) -> Ready<Response>, Ready<Response>>>() <= 24);
    }
}
