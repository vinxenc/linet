//! Routes, parameters, state, errors, middleware and a graceful stop, with one worker per core:
//!
//! ```sh
//! cargo run --release -p linet-http --example app
//! curl -i 'http://127.0.0.1:8080/hello/Ann?greeting=Good+morning'
//! curl -i -X DELETE http://127.0.0.1:8080/count -H 'Authorization: Bearer secret'
//! curl -N http://127.0.0.1:8080/stream
//! curl -i http://127.0.0.1:8080/slow # and meanwhile press Ctrl-C in the server: it still answers
//! ```

use std::cell::Cell;
use std::time::Duration;
use std::{io, thread};

use linet_http::{App, Flow, Http1, HttpError, Router};
use linet_io::Watermarks;
use linet_rt_tokio::{bind, run, serve_until};
use serde_json::json;
use tokio::runtime;
use tokio::signal::ctrl_c;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

/// For open requests after a signal. Less than the 10 s after which `docker stop` kills.
const GRACE: Duration = Duration::from_secs(8);

fn main() -> io::Result<()> {
    let workers = thread::available_parallelism()?;
    let listeners = bind(([127, 0, 0, 1], 8080).into(), workers)?;
    println!("listening on http://127.0.0.1:8080 with {workers} workers");
    // One place waits for the signal, and the channel keeps it for workers that start later.
    let (stop, mut stopping) = watch::channel(false);
    let rt = runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    thread::spawn(move || {
        rt.block_on(shutdown_signal());
        stop.send_replace(true);
    });
    run(listeners, move |listener| async move {
        // Runs once per worker, so the state needs no lock. Each worker counts on its own.
        let mut app = App::with_state(Cell::new(0));
        app.on_error(|error, res| {
            let text = if error.status() < 500 {
                error.to_string()
            } else {
                eprintln!("{error:?}"); // may tell too much, so not for the client
                "internal error".to_owned()
            };
            res.status(error.status()).json(&json!({ "error": text }))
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
            let name = req.param("name");
            let name = name.ok_or(HttpError::new(400, "invalid name"))?;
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
        app.use_path("/count", count());
        let http = Http1::new(app.into_handler());
        // An error means that the thread above panicked: then stop too.
        let stop = async { drop(stopping.wait_for(|&stop| stop).await) };
        let wm = Watermarks::default();
        serve_until(listener, wm, || http.handler(), stop, GRACE).await
    })
}

/// Ctrl-C, or SIGTERM as from `kill` and `docker stop`.
async fn shutdown_signal() {
    let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM can be handled");
    tokio::select! {
        _ = terminate.recv() => {}
        result = ctrl_c() => result.expect("Ctrl-C can be handled"),
    }
}

/// Routes for `/count`, as they could be in a module of their own.
fn count() -> Router<Cell<i32>> {
    let mut count = Router::<Cell<i32>>::new();
    count.get("/", async |req, res| {
        res.json(&json!({ "count": req.state().get() }))
    });
    // Only for the routes of this router that come after it.
    count.use_sync(|req, res| match req.header("authorization") {
        Some("Bearer secret") => Ok(Flow::Continue(res)),
        _ => Err(HttpError::new(401, "a token is needed")),
    });
    count.delete("/", async |req, res| {
        req.state().set(0);
        res.status(204).end()
    });
    count
}
