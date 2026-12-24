//! Integration test: a client on its own threads talks to `serve` over TCP.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use linet_io::{ConnectionHandler, IoContext, Readiness, Watermarks};
use linet_rt_tokio::serve;

struct Echo;

impl ConnectionHandler for Echo {
    fn on_data(&mut self, io: &mut dyn IoContext) {
        let data = io.read_buf().to_vec();
        io.write(&data);
        io.consume(data.len());
        if io.readiness().contains(Readiness::READ_CLOSED) {
            io.shutdown();
        }
    }

    fn on_timeout(&mut self, io: &mut dyn IoContext) {
        io.stop();
    }
}

fn start() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(serve(listener, Watermarks::default(), || Box::new(Echo)))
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

/// The last bytes and the end of stream often share one event, which is not repeated: the
/// server must not stop reading after the bytes.
#[test]
fn notices_an_end_of_stream_that_comes_with_the_last_bytes() {
    let addr = start();
    for _ in 0..500 {
        let mut client = connect(addr);
        client.write_all(b"bye").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        client.read_to_end(&mut got).unwrap(); // ends only when the server closes
        assert_eq!(got, b"bye");
    }
}

#[test]
#[expect(clippy::disallowed_methods, reason = "plays a slow reader")]
fn echoes_20_mb_to_a_slow_reader() {
    let mut client = connect(start());

    let sent: Vec<u8> = (0..20_000_000u32).map(|i| (i % 251) as u8).collect();
    let mut writer = client.try_clone().unwrap();
    let data = sent.clone();
    let write = thread::spawn(move || {
        writer.write_all(&data).unwrap();
        writer.shutdown(Shutdown::Write).unwrap();
    });
    thread::sleep(Duration::from_millis(300)); // let the server's output pile up
    let mut got = Vec::new();
    client.read_to_end(&mut got).unwrap();

    write.join().unwrap();
    assert!(got == sent, "echoed bytes differ");
}
