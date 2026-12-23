//! Echo server. Run it, then talk to it from another terminal:
//!
//! ```sh
//! cargo run --release -p linet-rt-tokio --example echo
//! nc 127.0.0.1 8080
//! ```

use std::io;
use std::net::TcpListener;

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

fn main() -> io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:8080")?;
    println!("echo listening on {}", listener.local_addr()?);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(serve(listener, Watermarks::default(), || Box::new(Echo)))
}
