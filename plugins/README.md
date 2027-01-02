# linet-plugins

Optional parts for [linet](../README.md), all added with `app.use_plugin(..)`. What you do not add costs nothing.
They are for the whole app: for a group of routes or one handler, use a
[middleware](../README.md#plugin-or-middleware).

| | |
| --- | --- |
| `Cors { .. }` | Lets pages of other sites use the server, and answers preflight requests |
| `Logger::new(\|entry\| ...)` | Method, path, status and time of each request |
| `SlowPolls::new(limit, \|slow\| ...)` | Finds handlers that hold up the event loop: they compute for long, or block |
| `AcceptLimits::new(open, per_second)` | How many clients a worker has, and takes per second |
| `ClientIp` | `req.ip()`: the address of the client |

`valid(value)` is no plugin, but a function for handlers. It checks the rules of `#[derive(Validate)]` from
[validator](https://docs.rs/validator), and fails with 400 if one is broken. Add
`validator = { version = "0.21", features = ["derive"] }` to your own dependencies for that.

```rust
use linet::App;
use linet_plugins::{AcceptLimits, ClientIp, Cors, Logger, Origins, valid};
use serde::Deserialize;
use validator::Validate;

#[derive(Deserialize, Validate)]
struct NewPost {
    #[validate(length(min = 1, max = 100, message = "must have 1 to 100 characters"))]
    title: String,
}

fn app() -> App {
    let mut app = App::new();
    app.use_plugin(Logger::new(|entry| println!("{entry}"))) // GET /posts 200 0.123ms
        .use_plugin(Cors {
            origins: Origins::List(vec!["https://example.com".to_owned()]),
            ..Cors::default()
        })
        .use_plugin(ClientIp)
        .use_plugin(AcceptLimits::new(10_000, 500));
    app.post("/posts", async |req, res| {
        let post: NewPost = valid(req.json()?)?;
        Ok(res.status(201).send(post.title))
    });
    app
}
```

[`examples/auth.rs`](../examples/auth.rs) adds a guard that checks a JWT:

```sh
cargo run --release -p linet-plugins --example auth
```

## Metrics and tracing

[`examples/metrics.rs`](../examples/metrics.rs) has numbers for Prometheus, as a plugin of its own: it uses
`Logger` to count the requests, and an `AcceptPolicy` for the connections. A span of [tracing](https://docs.rs/tracing) for each request needs no plugin:

```rust
use linet::App;
use tracing::Instrument;

let mut app: App = App::new();
app.use_(async |req, res, next| {
    let span = tracing::info_span!("request", method = req.method(), path = req.path());
    next.run(req, res).instrument(span).await
});
```
