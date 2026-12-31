//! The server of `instructions.py`: one worker, and a route for each layer. It logs nothing.

use std::io;
use std::num::NonZeroUsize;

use linet_http::{App, Http1};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve};
use serde_json::json;

fn main() -> io::Result<()> {
    let listeners = bind(([127, 0, 0, 1], 8080).into(), NonZeroUsize::MIN)?;
    run(listeners, |listener| async move {
        let mut app = App::new();
        app.get("/", async |_, res| res.send("Hello, World!"));
        // Not done at the first poll: so this measures the way of a waker back to the connection.
        app.get("/wait", async |_, res| {
            tokio::task::yield_now().await;
            res.send("Hello, World!")
        });
        app.get("/param/:id", async |req, res| {
            res.send(req.param("id").unwrap_or_default().into_owned())
        });
        app.post("/json", async |req, res| {
            let value: serde_json::Value = req.json()?;
            Ok(res.json(&json!({ "got": value })))
        });
        app.get("/stream", async |_, res| {
            res.stream(async |body| {
                body.write("Hello, World!").await;
                Ok(())
            })
        });
        let http = Http1::new(app.into_handler());
        serve(listener, Watermarks::default(), || http.handler()).await
    })
}
