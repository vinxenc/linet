//! Integration test: running out of file descriptors must not stop the server for good.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use linet_io::{ConnectionHandler, IoContext, Watermarks};
use linet_rt_tokio::serve;

struct Echo;

impl ConnectionHandler for Echo {
    fn on_data(&mut self, io: &mut dyn IoContext) {
        let data = io.read_buf().to_vec();
        io.write(&data);
        io.consume(data.len());
    }

    fn on_timeout(&mut self, _io: &mut dyn IoContext) {}
}

/// The child process: a server with no descriptor left, until a line arrives on stdin.
fn starved_server() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(serve(listener, Watermarks::default(), || Box::new(Echo)))
    });
    // An answer proves that the server is up and has opened all it needs. The probe stays
    // connected, so that no descriptor is freed later.
    let mut probe = TcpStream::connect(addr).unwrap();
    probe
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    probe.write_all(b"x").unwrap();
    probe.read_exact(&mut [0]).unwrap();

    let mut files = Vec::new();
    while let Ok(file) = File::open("/dev/null") {
        files.push(file);
    }
    println!("\naddr={addr}");

    let mut stdin = io::stdin().lines();
    stdin.next();
    drop(files);
    stdin.next(); // the parent is done, or gone
}

#[test]
fn waiting_clients_are_accepted_once_descriptors_are_free() {
    if std::env::var_os("STARVED_SERVER").is_some() {
        return starved_server();
    }

    // Run this same test in a child process that may open only a few files.
    let mut server = Command::new("sh")
        .args(["-c", "ulimit -n 64 && exec \"$0\" --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("STARVED_SERVER", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    // Kept open until the end: the child still prints its test result.
    let mut stdout = BufReader::new(server.stdout.take().unwrap()).lines();
    let addr = stdout
        .find_map(|line| Some(line.unwrap().strip_prefix("addr=")?.to_owned()))
        .unwrap();

    // Several clients, because macOS drops the one at the front of the queue each time
    // `accept` fails. Linux keeps them all.
    let mut clients: Vec<_> = (0..8).map(|_| TcpStream::connect(&addr).unwrap()).collect();
    let last = clients.last_mut().unwrap();
    last.write_all(b"hello").unwrap();
    last.set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    let mut got = [0; 5];
    assert!(last.read_exact(&mut got).is_err(), "accept did not fail");

    // No client connects from here on, so the listener gets no new event.
    stdin.write_all(b"free\n").unwrap();
    last.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    last.read_exact(&mut got).unwrap();
    assert_eq!(&got, b"hello");

    drop(stdin);
    assert!(server.wait().unwrap().success());
}
