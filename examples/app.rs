//! Routes, parameters, state, errors, middleware and a graceful stop, with one worker per core:
//!
//! ```sh
//! cargo run --release -p linet --example app
//! curl -i 'http://127.0.0.1:8080/hello/Ann?greeting=Good+morning'
//! curl -i -X DELETE http://127.0.0.1:8080/count -H 'Authorization: Bearer secret'
//! curl -N http://127.0.0.1:8080/stream
//! curl -i http://127.0.0.1:8080/slow # and meanwhile press Ctrl-C in the server: it still answers
//! ```

use std::cell::Cell;
use std::time::Duration;

use linet::{App, Flow, HttpError};
use serde_json::json;

fn main() -> std::io::Result<()> {
    println!("listening on port 8080");
    linet::listen(8080, async || {
        // Runs once per worker, so the state needs no lock. Each worker counts on its own.
        let mut app = App::with_state(Cell::new(0));
        app.on_error(|error, res| {
            if error.status() >= 500 {
                eprintln!("{error:?}"); // may tell too much, so not for the client
            }
            res.status(error.status())
                .json(&json!({ "error": error.public_text() }))
        });
        app.use_(async |req, res, next| {
            let line = format!("{} {}", req.method(), req.path());
            let result = next.run(req, res).await;
            let status = result.as_ref().map_or_else(|e| e.status(), |s| s.status());
            println!("{line}: {status}");
            result
        });
        app.get("/", async |_, res| res.send("Hello, World!"));
        app.get("/hello/:name", async |req, res| {
            let name: String = req.param_as("name")?;
            let greeting = req.query("greeting").unwrap_or("Hello".into());
            let count = req.state().get() + 1;
            req.state().set(count);
            let message = format!("{greeting}, {name}!");
            Ok(res.json(&json!({ "message": message, "count": count })))
        });
        app.get("/slow", async |_, res| {
            tokio::time::sleep(Duration::from_secs(3)).await;
            res.send("done")
        });
        app.get("/stream", async |_, res| {
            res.stream(async |body| {
                for n in 1..=5 {
                    body.write(format!("{n}\n")).await;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Ok(())
            })
        });
        // `auth.rs` has a `Router` in a function of its own.
        app.group("/count", |count| {
            count.get("/", async |req, res| {
                res.json(&json!({ "count": req.state().get() }))
            });
            // Only for the routes of this group that come after it.
            count.use_sync(|req, res| match req.header("authorization") {
                Some("Bearer secret") => Ok(Flow::Continue(res)),
                _ => Err(HttpError::new(401, "a token is needed")),
            });
            count.delete("/", async |req, res| {
                req.state().set(0);
                res.status(204).end()
            });
        });
        app
    })
}
