//! Integration test: a client on its own threads talks to `serve` over TCP.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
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

#[test]
#[expect(clippy::disallowed_methods, reason = "plays a slow reader")]
fn echoes_20_mb_to_a_slow_reader() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap(); // a stuck server fails the test instead of hanging it
    thread::spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(serve(listener, Watermarks::default(), || Box::new(Echo)))
    });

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
