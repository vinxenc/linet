//! Routes, parameters and state, with one worker per core:
//!
//! ```sh
//! cargo run --release -p linet-http --example app
//! curl -i 'http://127.0.0.1:8080/hello/Ann?greeting=Good+morning'
//! ```

use std::cell::Cell;
use std::{io, thread};

use linet_http::{App, Http1};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};
use serde_json::json;

fn main() -> io::Result<()> {
    let workers = thread::available_parallelism()?;
    let listeners = bind(([127, 0, 0, 1], 8080).into(), workers)?;
    println!("listening on http://127.0.0.1:8080 with {workers} workers");
    run(listeners, |listener| async move {
        // Runs once per worker, so the state needs no lock. Each worker counts on its own.
        let mut app = App::with_state(Cell::new(0));
        app.get("/", async |_, res| res.send("Hello, World!"));
        app.get("/hello/:name", async |req, res| {
            let Some(name) = req.param("name") else {
                return res.status(400).json(&json!({ "error": "invalid name" }));
            };
            let greeting = req.query("greeting").unwrap_or("Hello".into());
            let count = req.state().get() + 1;
            req.state().set(count);
            res.json(&json!({ "message": format!("{greeting}, {name}!"), "count": count }))
        });
        let http = Http1::new(app.into_handler());
        serve(listener, Watermarks::default(), || http.handler()).await
    })
}
