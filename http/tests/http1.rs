//! Integration test: HTTP/1.1 over TCP, on the tokio backend.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use linet_h1::Chunked;
use linet_http::{App, Config, Http1, Request, Response};
use linet_io::{ConnectionHandler, IoContext, Readiness, Watermarks};
use linet_rt_tokio::{bind, run, serve, serve_until};
use tokio::sync::Notify;

/// A server whose answer is the target and body of the request, or 1 MB for `/large`.
/// `/panic` panics, `/wait` waits until `/go` is asked for, `/sleep` and `/blocking` use tokio.
fn start() -> SocketAddr {
    start_with(Config::default())
}

fn start_with(config: Config) -> SocketAddr {
    let listeners = bind(([127, 0, 0, 1], 0).into(), NonZeroUsize::MIN).unwrap();
    let addr = listeners[0].local_addr().unwrap();
    thread::spawn(move || {
        run(listeners, move |listener| async move {
            let go = Rc::new(Notify::new());
            let http = Http1::with_config(config, move |req: Request| {
                let go = go.clone();
                async move {
                    match req.target() {
                        "/large" => return Response::text("x".repeat(1_000_000)),
                        "/panic" => panic!("asked for by the test"),
                        "/wait" => go.notified().await,
                        "/go" => go.notify_one(),
                        "/sleep" => tokio::time::sleep(Duration::from_millis(20)).await,
                        "/blocking" => {
                            // Wakes the connection from another thread.
                            let result = tokio::task::spawn_blocking(|| "blocked");
                            return Response::text(result.await.unwrap());
                        }
                        _ => {}
                    }
                    let body = str::from_utf8(req.body()).unwrap();
                    Response::text(format!("{}{body}", req.target()))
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

#[test]
fn handlers_can_use_tokio() {
    let mut client = connect(start());
    for (target, body) in [("/sleep", "/sleep"), ("/blocking", "blocked")] {
        write!(client, "GET {target} HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
        assert_eq!(read_response(&mut client).1, body);
    }
}

/// Both clients are on the same worker. The first one sends far more behind its request than the
/// backend buffers for one connection, so reading has to stop and go on.
#[test]
fn a_waiting_handler_holds_up_only_its_own_connection() {
    let addr = start();
    let mut waiting = connect(addr);
    let requests: String = (0..5000)
        .map(|i| format!("GET /{i} HTTP/1.1\r\nHost: a\r\n\r\n"))
        .collect();
    let mut sender = waiting.try_clone().unwrap();
    let sender = thread::spawn(move || {
        write!(sender, "GET /wait HTTP/1.1\r\nHost: a\r\n\r\n{requests}").unwrap();
    });
    let mut other = connect(addr);
    for target in ["/1", "/2", "/go"] {
        write!(other, "GET {target} HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
        assert_eq!(read_response(&mut other).1, target);
    }
    assert_eq!(read_response(&mut waiting).1, "/wait");
    for i in 0..5000 {
        assert_eq!(read_response(&mut waiting).1, format!("/{i}"));
    }
    sender.join().unwrap();
}

#[test]
fn a_client_that_finished_sending_still_gets_the_answer() {
    let mut client = connect(start());
    write!(client, "GET /sleep HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    assert_eq!(read_response(&mut client).1, "/sleep");
    assert_eq!(client.read(&mut [0]).unwrap(), 0);
}

#[test]
fn a_handler_that_never_ends_gets_503() {
    let mut client = connect(start_with(Config {
        handler_timeout: Duration::from_millis(50),
        ..Config::default()
    }));
    write!(client, "GET /wait HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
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

/// Tells when it is dropped.
struct Guard(mpsc::Sender<()>);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// A stream is not written faster than the client reads it, and ends with the connection.
#[test]
fn a_stream_follows_its_client() {
    const PART: usize = 10_000;
    const PARTS: usize = 5_000;
    let listeners = bind(([127, 0, 0, 1], 0).into(), NonZeroUsize::MIN).unwrap();
    let addr = listeners[0].local_addr().unwrap();
    let written = Arc::new(AtomicUsize::new(0));
    let count = written.clone();
    let (ended, end) = mpsc::channel();
    thread::spawn(move || {
        run(listeners, |listener| async move {
            let mut app = App::with_state((count, ended));
            app.get("/", async |req, res| {
                let (count, ended) = req.state().clone();
                let guard = Guard(ended);
                res.stream(async move |body| {
                    let _guard = guard;
                    for n in 0..PARTS {
                        body.write([n as u8; PART]).await;
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(())
                })
            });
            app.get("/next", async |_, res| res.send("next"));
            let http = Http1::new(app.into_handler());
            serve(listener, Watermarks::default(), || http.handler()).await
        })
    });
    let mut client = connect(addr);
    write!(client, "GET / HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        client.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    // The worker has a turn for the stream between these answers. So once the number stays the
    // same, the stream waits or is done.
    let mut other = connect(addr);
    let (mut early, mut same) = (0, 0);
    while same < 100 {
        write!(other, "GET /next HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
        assert_eq!(read_response(&mut other).1, "next");
        let now = written.load(Ordering::Relaxed);
        same = if now == early { same + 1 } else { 0 };
        early = now;
    }
    assert!(
        early < PARTS / 2,
        "{early} parts for a client that reads none"
    );

    let (mut chunked, mut body) = (Chunked::default(), Vec::new());
    let (mut buf, mut input) = (vec![0; 100_000], Vec::new());
    loop {
        let n = client.read(&mut buf).unwrap();
        assert_ne!(n, 0, "the stream has no end");
        input.extend_from_slice(&buf[..n]);
        let (used, done) = chunked.decode(&input, &mut body, usize::MAX).unwrap();
        input.drain(..used);
        if done {
            break;
        }
    }
    assert!(input.is_empty() && body.len() == PARTS * PART);
    let mut parts = body.chunks(PART).enumerate();
    assert!(parts.all(|(n, part)| part == [n as u8; PART]));
    write!(client, "GET /next HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    assert_eq!(read_response(&mut client).1, "next");

    let limit = Duration::from_secs(10);
    end.recv_timeout(limit).unwrap();

    // The client goes away in the middle, while the body waits: that drops the body.
    write!(client, "GET / HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    client.read_exact(&mut buf).unwrap();
    assert!(end.try_recv().is_err());
    drop(client);
    end.recv_timeout(limit).unwrap();
}

/// Nor does a panic. Both the middleware and the handler wait on the way.
#[test]
fn an_error_of_an_app_does_not_end_the_connection() {
    let listeners = bind(([127, 0, 0, 1], 0).into(), NonZeroUsize::MIN).unwrap();
    let addr = listeners[0].local_addr().unwrap();
    thread::spawn(move || {
        run(listeners, |listener| async move {
            let mut app = App::new();
            app.use_(async |req, res, next| {
                tokio::time::sleep(Duration::from_millis(1)).await;
                next.run(req, res.header("X-Middleware", "yes")).await
            });
            app.get("/:n", async |req, res| {
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert_ne!(req.path(), "/panic", "asked for by the test");
                let n: u32 = req.param_as("n")?;
                Ok(res.send((n + 1).to_string()))
            });
            let http = Http1::new(app.into_handler());
            serve(listener, Watermarks::default(), || http.handler()).await
        })
    });
    let mut client = connect(addr);
    for (target, status, expected) in [
        (
            "/x",
            "400",
            "invalid param n: invalid digit found in string",
        ),
        ("/panic", "500", "Internal Server Error"),
        ("/1", "200", "2"),
    ] {
        write!(client, "GET {target} HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
        let (head, body) = read_response(&mut client);
        assert!(head.starts_with(&format!("HTTP/1.1 {status} ")), "{head}");
        assert!(head.contains("\r\nx-middleware: yes\r\n"), "{head}");
        assert!(!head.contains("Connection: close"), "{head}");
        assert_eq!(body, expected);
    }
}

#[test]
fn a_stopping_server_finishes_its_requests_and_closes_the_rest() {
    let listeners = bind(([127, 0, 0, 1], 0).into(), NonZeroUsize::MIN).unwrap();
    let addr = listeners[0].local_addr().unwrap();
    let (stop, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (started, waits) = mpsc::channel();
    let (ended, end) = mpsc::channel();
    let (stopped, gone) = (stop.clone(), go.clone());
    thread::spawn(move || {
        let result = run(listeners, move |listener| async move {
            let http = Http1::new(move |req: Request| {
                let (go, started) = (gone.clone(), started.clone());
                async move {
                    if req.target() == "/wait" {
                        started.send(()).unwrap();
                        go.notified().await;
                    }
                    Response::text(req.target().to_owned())
                }
            });
            let (stop, grace) = (stopped.notified(), Duration::from_secs(60));
            let new_handler = || http.handler();
            serve_until(listener, Watermarks::default(), new_handler, stop, grace).await
        });
        ended.send(result).unwrap();
    });

    let (mut idle, mut waiting) = (connect(addr), connect(addr));
    write!(idle, "GET /1 HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    assert_eq!(read_response(&mut idle).1, "/1");
    write!(waiting, "GET /wait HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    let limit = Duration::from_secs(10);
    waits.recv_timeout(limit).unwrap();

    stop.notify_one();
    assert_eq!(idle.read(&mut [0]).unwrap(), 0);
    assert!(TcpStream::connect(addr).is_err());
    assert!(end.try_recv().is_err(), "a request is not answered yet");
    go.notify_one();
    let (head, body) = read_response(&mut waiting);
    assert!(head.contains("\r\nConnection: close\r\n"), "{head}");
    assert_eq!(body, "/wait");
    assert_eq!(waiting.read(&mut [0]).unwrap(), 0);
    drop((idle, waiting));
    end.recv_timeout(limit).unwrap().unwrap();
}

/// Sends back what it gets, in upper case, until the client is done.
struct Shout;

impl ConnectionHandler for Shout {
    fn on_data(&mut self, io: &mut dyn IoContext) {
        let bytes = io.read_buf().to_ascii_uppercase();
        io.write(&bytes);
        io.consume(bytes.len());
        if io.readiness().contains(Readiness::READ_CLOSED) {
            io.shutdown();
        }
    }

    fn on_timeout(&mut self, _io: &mut dyn IoContext) {
        panic!("nobody has set a timeout");
    }
}

#[test]
fn an_upgraded_connection_speaks_another_protocol() {
    let listeners = bind(([127, 0, 0, 1], 0).into(), NonZeroUsize::MIN).unwrap();
    let addr = listeners[0].local_addr().unwrap();
    thread::spawn(move || {
        run(listeners, |listener| async move {
            let mut app = App::new();
            app.get("/shout", async |req, res| {
                // So that the end of the input can come first.
                tokio::time::sleep(Duration::from_millis(50)).await;
                if !req.wants_upgrade("shout") {
                    return res.status(426).header("Upgrade", "shout").end();
                }
                res.upgrade("shout", Box::new(Shout))
            });
            let config = Config {
                idle_timeout: Duration::from_millis(200),
                ..Config::default()
            };
            let http = Http1::with_config(config, app.into_handler());
            serve(listener, Watermarks::default(), || http.handler()).await
        })
    });
    let upgrade = "GET /shout HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\nUpgrade: shout\r\n\r\n";

    let mut client = connect(addr);
    write!(client, "GET /shout HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    assert!(read_response(&mut client).0.starts_with("HTTP/1.1 426 "));
    write!(client, "{upgrade}early ").unwrap();
    let mut answer = Vec::new();
    while !answer.ends_with(b"EARLY ") {
        let mut byte = [0];
        client.read_exact(&mut byte).unwrap();
        answer.push(byte[0]);
    }
    assert!(answer.starts_with(b"HTTP/1.1 101 Switching Protocols\r\n"));
    // Longer than the timeout of HTTP: a read that has to wait fails in time.
    client
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    assert!(client.read(&mut [0]).is_err(), "closed too early");
    client.write_all(b"late").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut rest = String::new();
    client.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "LATE");

    // The end of the input comes before the new handler does.
    let mut client = connect(addr);
    write!(client, "{upgrade}all").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).unwrap();
    assert!(answer.ends_with("\r\n\r\nALL"), "{answer}");
}

#[test]
fn uploads_larger_than_any_limit_arrive_whole() {
    const PART: usize = 1_000_000;
    let listeners = bind(([127, 0, 0, 1], 0).into(), NonZeroUsize::MIN).unwrap();
    let addr = listeners[0].local_addr().unwrap();
    thread::spawn(move || {
        run(listeners, |listener| async move {
            let mut app = App::new();
            app.on_upload("PUT", "/sum", async |mut req, res| {
                let (mut size, mut sum, mut largest) = (0, 0, 0);
                while let Some(part) = req.read_body().await? {
                    size += part.len();
                    sum += part.iter().map(|&b| u64::from(b)).sum::<u64>();
                    largest = part.len().max(largest);
                    // Slower than the client, and not in the way of the event loop.
                    tokio::task::spawn_blocking(|| ()).await?;
                }
                assert!(largest <= 32 * 1024);
                Ok(res.send(format!("{size} {sum}")))
            });
            app.post("/", async |req, res| res.send(req.body().len().to_string()));
            let http = app.into_http1(Config::default());
            serve(listener, Watermarks::default(), || http.handler()).await
        })
    });
    let part: Vec<u8> = (0..PART).map(|i| (i % 251) as u8).collect();
    let sum: u64 = 20 * part.iter().map(|&b| u64::from(b)).sum::<u64>();
    let mut client = connect(addr);
    let head = "PUT /sum HTTP/1.1\r\nHost: a\r\n";
    for chunked in [false, true] {
        let framing = match chunked {
            true => "Transfer-Encoding: chunked".to_owned(),
            false => format!("Content-Length: {}", 20 * PART),
        };
        write!(client, "{head}{framing}\r\n\r\n").unwrap();
        for _ in 0..20 {
            if chunked {
                write!(client, "{PART:x}\r\n").unwrap();
            }
            client.write_all(&part).unwrap();
            if chunked {
                client.write_all(b"\r\n").unwrap();
            }
        }
        if chunked {
            client.write_all(b"0\r\n\r\n").unwrap();
        }
        let (_, body) = read_response(&mut client); // on the same connection
        assert_eq!(body, format!("{} {sum}", 20 * PART));
    }
    // The other routes are as before.
    write!(
        client,
        "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 3\r\n\r\nabc"
    )
    .unwrap();
    assert_eq!(read_response(&mut client).1, "3");
    write!(
        client,
        "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1048577\r\n\r\n"
    )
    .unwrap();
    assert!(read_response(&mut client).0.starts_with("HTTP/1.1 413 "));
}
