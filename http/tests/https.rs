//! Integration test: HTTPS over TCP, on the tokio backend.
#![cfg(feature = "tls")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use linet_http::rustls::crypto::aws_lc_rs::default_provider;
use linet_http::rustls::pki_types::PrivateKeyDer;
use linet_http::rustls::{
    ClientConfig, ClientConnection, RootCertStore, ServerConfig, StreamOwned,
};
use linet_http::{App, Config, Tls};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};

type Client = StreamOwned<ClientConnection, TcpStream>;

/// A server that answers with the body of the request, or with 20 MB for `/large` and the address of
/// the client for `/ip`, and what a client needs to trust it.
fn start() -> (SocketAddr, Arc<ClientConfig>) {
    let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let cert = made.cert.der().clone();
    let key = PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap();
    let config = ServerConfig::builder_with_provider(default_provider().into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .unwrap();
    let tls = Tls::new(config).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert).unwrap();
    let config = ClientConfig::builder_with_provider(default_provider().into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();

    let listeners = bind(([127, 0, 0, 1], 0).into(), NonZeroUsize::MIN).unwrap();
    let addr = listeners[0].local_addr().unwrap();
    thread::spawn(move || {
        run(listeners, move |listener| async move {
            let config = Config {
                max_body: 10_000_000,
                ..Config::default()
            };
            let mut app = App::new();
            app.client_ip();
            app.get("/large", async |_, res| res.send("x".repeat(20_000_000)));
            app.get("/ip", async |req, res| res.send(req.ip().to_string()));
            app.all("/", async |req, res| {
                res.send(str::from_utf8(req.body()).unwrap().to_owned())
            });
            let http = app.into_http1(config);
            let wm = Watermarks::default();
            serve(listener, wm, || tls.handler(http.handler())).await
        })
    });
    (addr, config.into())
}

fn connect(addr: SocketAddr, config: Arc<ClientConfig>) -> Client {
    let sock = TcpStream::connect(addr).unwrap();
    // A stuck server fails the test instead of hanging it.
    let limit = Some(Duration::from_secs(10));
    sock.set_read_timeout(limit).unwrap();
    sock.set_write_timeout(limit).unwrap();
    let conn = ClientConnection::new(config, "localhost".try_into().unwrap()).unwrap();
    StreamOwned::new(conn, sock)
}

/// Reads one answer with a `Content-Length` and returns its body.
fn body(client: &mut Client) -> Vec<u8> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        client.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200"), "{head}");
    let length = head.split("content-length: ").nth(1).unwrap();
    let mut body = vec![0; length.lines().next().unwrap().parse().unwrap()];
    client.read_exact(&mut body).unwrap();
    body
}

#[test]
fn large_bodies_and_pipelined_requests_on_one_connection() {
    let (addr, config) = start();
    let mut client = connect(addr, config);
    let sent = "0123456789".repeat(500_000);
    let head = format!(
        "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: {}\r\n\r\n",
        sent.len()
    );
    client.write_all(head.as_bytes()).unwrap();
    client.write_all(sent.as_bytes()).unwrap();
    assert!(body(&mut client) == sent.as_bytes(), "echoed bytes differ");

    // Far more than fits into the socket, so the server has to wait and go on.
    let both = "GET /large HTTP/1.1\r\nHost: a\r\n\r\n".repeat(2);
    client.write_all(both.as_bytes()).unwrap();
    for _ in 0..2 {
        assert_eq!(body(&mut client).len(), 20_000_000);
    }
}

#[test]
fn the_address_of_the_client_goes_through() {
    let (addr, config) = start();
    let mut client = connect(addr, config);
    client
        .write_all(b"GET /ip HTTP/1.1\r\nHost: a\r\n\r\n")
        .unwrap();
    assert_eq!(body(&mut client), b"127.0.0.1");
}

#[test]
fn a_close_is_announced_by_close_notify() {
    let (addr, config) = start();
    for _ in 0..2 {
        let mut client = connect(addr, config.clone()); // the second one resumes the session
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).unwrap(); // an error without `close_notify`
        assert!(answer.starts_with(b"HTTP/1.1 200"));
    }
}
