//! Only the HTTP layer, without `App` and `linet::listen`: what the benchmarks measure. See `hello.rs`
//! for how to write an application.
//!
//! ```sh
//! cargo run --release -p linet-http --example http1
//! curl -i http://127.0.0.1:8080/
//! ```
//!
//! `IDLE_TIMEOUT` in the environment changes how many seconds a connection may be idle.

use std::time::Duration;
use std::{env, io, thread};

use linet_http::{Config, Http1, Response};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};

fn main() -> io::Result<()> {
    let workers = thread::available_parallelism()?;
    let mut config = Config::default();
    if let Ok(secs) = env::var("IDLE_TIMEOUT") {
        config.idle_timeout = Duration::from_secs(secs.parse().map_err(io::Error::other)?);
    }
    let listeners = bind(([127, 0, 0, 1], 8080).into(), workers)?;
    println!("listening on http://127.0.0.1:8080 with {workers} workers");
    run(listeners, move |listener| async move {
        let http = Http1::with_config(config, async |_| Response::text("Hello, World!"));
        serve(listener, Watermarks::default(), || http.handler()).await
    })
}
