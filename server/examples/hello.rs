//! Plaintext server with one worker per core, or as many as the first argument says:
//!
//! ```sh
//! cargo run --release -p linet-server --example hello
//! curl -i http://127.0.0.1:8080/
//! ```

use std::num::NonZeroUsize;
use std::{env, io, thread};

use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};
use linet_server::{Http1, Response};

fn main() -> io::Result<()> {
    let workers = match env::args().nth(1) {
        Some(n) => n.parse::<NonZeroUsize>().map_err(io::Error::other)?,
        None => thread::available_parallelism()?,
    };
    let listeners = bind(([127, 0, 0, 1], 8080).into(), workers)?;
    println!("listening on http://127.0.0.1:8080 with {workers} workers");
    run(listeners, |listener| async {
        let http = Http1::new(|_| Response::text("Hello, World!"));
        serve(listener, Watermarks::default(), || http.handler()).await
    })
}
