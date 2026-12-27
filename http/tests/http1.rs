//! Integration test: HTTP/1.1 over TCP, on the tokio backend.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::num::NonZeroUsize;
use std::thread;
use std::time::Duration;

use linet_http::{Config, Http1, Response};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};

/// A server whose answer is the target and body of the request, or 1 MB for `/large`.
/// `/panic` panics.
fn start() -> SocketAddr {
    start_with(Config::default())
}

fn start_with(config: Config) -> SocketAddr {
    let listeners = bind(([127, 0, 0, 1], 0).into(), NonZeroUsize::MIN).unwrap();
    let addr = listeners[0].local_addr().unwrap();
    thread::spawn(move || {
        run(listeners, move |listener| async move {
            let http = Http1::with_config(config, |req| match req.target() {
                "/large" => Response::text("x".repeat(1_000_000)),
                "/panic" => panic!("asked for by the test"),
                target => {
                    Response::text(format!("{target}{}", str::from_utf8(req.body()).unwrap()))
                }
            });
            serve(listener, Watermarks::default(), || http.handler()).await
        })
    });
    addr
}

fn connect(addr: SocketAddr) -> TcpStream {
    let client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap(); // a stuck server fails the test instead of hanging it
    client
}

/// Reads one response: its head and its body.
fn read_response(client: &mut TcpStream) -> (String, String) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        client.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .unwrap();
    let mut body = vec![0; length.parse().unwrap()];
    client.read_exact(&mut body).unwrap();
    (head, String::from_utf8(body).unwrap())
}

#[test]
fn a_connection_is_reused_until_the_client_asks_to_close() {
    let mut client = connect(start());
    for target in ["/1", "/2"] {
        write!(client, "GET {target} HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
        let (head, body) = read_response(&mut client);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert_eq!(body, target);
    }
    write!(
        client,
        "GET /3 HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut rest = String::new();
    client.read_to_string(&mut rest).unwrap(); // ends only when the server closes
    assert!(rest.ends_with("/3"), "{rest}");
}

#[test]
fn a_refused_request_gets_its_answer_before_the_close() {
    let mut client = connect(start());
    write!(client, "GET / HTTP/1.1\r\nHost: a\r\nBad header\r\n\r\n").unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
}

/// Both clients are on the same worker.
#[test]
fn a_panic_ends_only_its_own_connection() {
    let addr = start();
    let mut other = connect(addr);
    write!(other, "GET /1 HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    assert_eq!(read_response(&mut other).1, "/1");

    let mut client = connect(addr);
    let requests = ["/panic", "/never"].map(|t| format!("GET {t} HTTP/1.1\r\nHost: a\r\n\r\n"));
    client.write_all(requests.concat().as_bytes()).unwrap();
    let (head, body) = read_response(&mut client);
    assert!(head.starts_with("HTTP/1.1 500 "), "{head}");
    assert!(head.contains("\r\nConnection: close\r\n"), "{head}");
    assert_eq!(body, "Internal Server Error");
    assert_eq!(client.read(&mut [0]).unwrap(), 0);

    write!(other, "GET /2 HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    assert_eq!(read_response(&mut other).1, "/2");
    let mut new = connect(addr);
    write!(new, "GET /3 HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    assert_eq!(read_response(&mut new).1, "/3");
}

/// Slowloris: bytes keep coming, but the head never ends.
#[test]
fn a_head_that_never_ends_gets_408() {
    let mut client = connect(start_with(Config {
        head_timeout: Duration::from_millis(300),
        ..Config::default()
    }));
    let mut sender = client.try_clone().unwrap();
    write!(sender, "GET / HTTP/1.1\r\nA: ").unwrap();
    // Paced by the answer: each read waits a little for it.
    client
        .set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let mut answer = Vec::new();
    let mut buf = [0; 1024];
    for i in 0.. {
        assert!(i < 500, "still open");
        match client.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                answer.extend_from_slice(&buf[..n]);
                let _ = client.shutdown(Shutdown::Write);
            }
            Err(_) => drop(sender.write_all(b"x")),
        }
    }
    assert!(
        answer.starts_with(b"HTTP/1.1 408 "),
        "{}",
        answer.escape_ascii()
    );
}

/// Far more than the backend buffers for one connection, and then a request right behind it.
#[test]
fn a_large_body_arrives_whole() {
    let mut client = connect(start());
    let body: String = ('a'..='z').cycle().take(1024 * 1024).collect();
    let request = format!(
        "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: {}\r\n\r\n{body}\
         GET /next HTTP/1.1\r\nHost: a\r\n\r\n",
        body.len()
    );
    client.write_all(request.as_bytes()).unwrap();
    let got = read_response(&mut client).1;
    assert!(got[1..] == body, "got {} bytes", got.len());
    assert_eq!(read_response(&mut client).1, "/next");
}

/// 50 MB of answers to a client that sent all requests and its end of stream first: covers
/// holding back requests while the socket is full, and going on when it has room.
#[test]
fn large_pipelined_answers_all_arrive() {
    let mut client = connect(start());
    let requests = "GET /large HTTP/1.1\r\nHost: a\r\n\r\n".repeat(49)
        + "GET /last HTTP/1.1\r\nHost: a\r\n\r\n";
    client.write_all(requests.as_bytes()).unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    for _ in 0..49 {
        assert_eq!(read_response(&mut client).1.len(), 1_000_000);
    }
    assert_eq!(read_response(&mut client).1, "/last");
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
}
