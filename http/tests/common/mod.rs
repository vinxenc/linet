//! What must be true for all bytes that a client can send. Shared by the proptest and the fuzz target.

use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Wake, Waker};
use std::time::Duration;

use linet_http::{Config, Http1, Request, Response, StatusCode};
use linet_io::{ConnectionHandler, IoContext, Readiness};

const MAX_BODY: usize = 16;

/// A client that reads everything at once.
struct Io {
    input: Vec<u8>,
    output: Vec<u8>,
    readiness: Readiness,
    closing: bool,
    woken: Arc<Woken>,
}

#[derive(Default)]
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl IoContext for Io {
    fn read_buf(&self) -> &[u8] {
        &self.input
    }

    fn consume(&mut self, n: usize) {
        self.input.drain(..n);
    }

    fn write(&mut self, bytes: &[u8]) {
        assert!(!self.closing, "output after the end");
        self.output.extend_from_slice(bytes);
    }

    fn peer_ip(&self) -> io::Result<IpAddr> {
        Ok([192, 0, 2, 1].into())
    }

    fn readiness(&self) -> Readiness {
        self.readiness
    }

    fn set_timeout(&mut self, _after: Duration) {}

    fn waker(&self) -> Waker {
        self.woken.clone().into()
    }

    fn upgrade(&mut self, _handler: Box<dyn ConnectionHandler>) {
        unreachable!("no handler asks for it");
    }

    fn shutdown(&mut self) {
        self.closing = true;
    }

    fn stop(&mut self) {
        self.closing = true;
    }
}

/// Sends `pieces`, then the end of the input. Returns the output without what depends on the time.
/// With `uploads`, the handler reads each body while it arrives.
fn serve(pieces: &[&[u8]], waits: bool, uploads: bool) -> String {
    let config = Config {
        max_head: 256,
        max_headers: 8,
        max_body: MAX_BODY,
        ..Config::default()
    };
    let respond = move |mut req: Request| async move {
        let mut body = Vec::new();
        loop {
            match req.read_body().await {
                Ok(Some(part)) => body.extend(part),
                Ok(None) => break,
                Err(error) => {
                    let mut response = Response::text("broken");
                    response.status = StatusCode::from_u16(error.status()).unwrap();
                    return response;
                }
            }
        }
        assert!(body.len() <= MAX_BODY || uploads);
        if waits {
            tokio::task::yield_now().await;
        }
        // Escaped, so that nothing in it looks like the head of an answer.
        let body = body.escape_ascii();
        Response::text(format!("{} {} {body}", req.method(), req.target()))
    };
    let http = match uploads {
        true => Http1::with_uploads(config, |_| true, respond),
        false => Http1::with_config(config, respond),
    };
    let mut handler = http.handler();
    let mut io = Io {
        input: Vec::new(),
        output: Vec::new(),
        readiness: Readiness::WRITABLE,
        closing: false,
        woken: Arc::default(),
    };
    handler.on_open(&mut io);
    for piece in pieces.iter().map(Some).chain([None]) {
        if io.closing {
            break;
        }
        match piece {
            Some(piece) => io.input.extend_from_slice(piece),
            None => io.readiness |= Readiness::READ_CLOSED,
        }
        handler.on_data(&mut io);
        while !io.closing && io.woken.0.swap(false, Ordering::Relaxed) {
            handler.on_wake(&mut io);
        }
    }
    assert!(io.closing, "the client is done, but not the connection");
    handler.on_close();
    let output = String::from_utf8(io.output).expect("answers are text");
    // Only a client that waits for the body is told to go on.
    let output = output.replace("HTTP/1.1 100 Continue\r\n\r\n", "");
    let lines = output.split_inclusive("\r\n");
    lines.filter(|line| !line.starts_with("Date: ")).collect()
}

/// Panics if the answers to `data` depend on how it arrives, or on whether the handler waits.
pub fn check_connection(data: &[u8]) {
    for uploads in [false, true] {
        let whole = serve(&[data], false, uploads);
        assert_eq!(
            serve(&[data], true, uploads),
            whole,
            "with a handler that waits"
        );
        for n in 1..data.len() {
            let (start, end) = data.split_at(n);
            let split = serve(&[start, end], n % 2 == 0, uploads);
            assert_eq!(split, whole, "split at {n}, uploads: {uploads}");
        }
        let bytes: Vec<_> = data.chunks(1).collect();
        let split = serve(&bytes, false, uploads);
        assert_eq!(split, whole, "byte by byte, uploads: {uploads}");
    }
}
