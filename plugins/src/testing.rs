use std::net::IpAddr;
use std::task::Waker;
use std::time::Duration;

use linet_http::{App, Http1};
use linet_io::{ConnectionHandler, IoContext, Readiness};

/// What `app` answers to a request: the status, the head and the body. Its handlers must not wait.
pub fn send<S: 'static>(app: App<S>, request: &str) -> (u16, String, String) {
    let mut io = Io {
        input: request.into(),
        output: Vec::new(),
    };
    Http1::new(app.into_handler()).handler().on_data(&mut io);
    let output = String::from_utf8(io.output).unwrap();
    let (head, body) = output.split_once("\r\n\r\n").unwrap();
    let status = head[9..12].parse().unwrap();
    (status, head.to_owned(), body.to_owned())
}

/// A connection that takes everything.
struct Io {
    input: Vec<u8>,
    output: Vec<u8>,
}

impl IoContext for Io {
    fn read_buf(&self) -> &[u8] {
        &self.input
    }

    fn consume(&mut self, n: usize) {
        self.input.drain(..n);
    }

    fn write(&mut self, bytes: &[u8]) {
        self.output.extend_from_slice(bytes);
    }

    fn peer_ip(&self) -> IpAddr {
        [192, 0, 2, 1].into()
    }

    fn readiness(&self) -> Readiness {
        Readiness::WRITABLE
    }

    fn set_timeout(&mut self, _after: Duration) {}

    fn waker(&self) -> Waker {
        Waker::noop().clone()
    }

    fn upgrade(&mut self, _handler: Box<dyn ConnectionHandler>) {}

    fn shutdown(&mut self) {}

    fn stop(&mut self) {}
}
