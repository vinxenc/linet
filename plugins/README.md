# linet-plugins

Optional middleware and connection limits for [linet](../README.md). An application that does not depend on this crate
pays nothing for it.

| | |
| --- | --- |
| `cors(Cors { .. })` | Lets pages of other sites use the server, and answers preflight requests |
| `logger(\|entry\| ...)` | Method, path, status and time of each request |
| `slow_polls(limit, \|slow\| ...)` | Finds handlers that hold up the event loop: they compute for long, or block |
| `AcceptLimits::new(open, per_second)` | How many clients a worker has, and takes per second. For `Server::accept_policy` or `serve_with` |
| `valid(value)` | Checks the rules of `#[derive(Validate)]` from [validator](https://docs.rs/validator): 400 if one is broken |

For `#[derive(Validate)]`, add `validator = { version = "0.21", features = ["derive"] }` to your own dependencies.

```rust
use linet::App;
use linet_plugins::{Cors, Origins, cors, logger, valid};
use serde::Deserialize;
use validator::Validate;

#[derive(Deserialize, Validate)]
struct NewPost {
    #[validate(length(min = 1, max = 100, message = "must have 1 to 100 characters"))]
    title: String,
}

fn app() -> App {
    let mut app = App::new();
    app.use_(logger(|entry| println!("{entry}"))); // GET /posts 200 0.123ms
    app.use_sync(cors(Cors {
        origins: Origins::List(vec!["https://example.com".to_owned()]),
        ..Cors::default()
    }));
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

[`examples/metrics.rs`](../examples/metrics.rs) has numbers for Prometheus: `logger` counts the requests, and an
`AcceptPolicy` the connections. A span of [tracing](https://docs.rs/tracing) for each request needs no plugin:

```rust
use linet::App;
use tracing::Instrument;

let mut app: App = App::new();
app.use_(async |req, res, next| {
    let span = tracing::info_span!("request", method = req.method(), path = req.path());
    next.run(req, res).instrument(span).await
});
```
