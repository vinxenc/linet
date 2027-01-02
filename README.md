# linet

A fast HTTP/1.1 server framework for Rust on tokio, with an API in the style of Express. Each core
runs one worker, and one task per worker handles all of its connections, so an idle connection
costs about 210 bytes (3.9 KB with TLS) instead of a task. [benchmark/README.md](benchmark/README.md) compares it with
hyper, actix-web, ntex and uWebSockets.

**Status:** in development, not on crates.io, and the API may still change. See the
[roadmap](#roadmap). It runs on Linux and macOS.

## Getting started

```toml
[dependencies]
linet = { git = "https://github.com/vinxenc/linet" }
serde = { version = "1", features = ["derive"] } # for JSON
serde_json = "1"
tokio = { version = "1", features = ["time"] } # for timers
```

```rust,no_run
use linet::App;

fn main() -> std::io::Result<()> {
    linet::listen(8080, async || {
        let mut app = App::new();
        app.get("/", async |_, res| res.send("Hello, World!"));
        app.get("/hello/:name", async |req, res| match req.param("name") {
            Some(name) => res.send(format!("Hello, {name}!")),
            None => res.status(400).send("the name is not UTF-8"),
        });
        app
    })
}
```

`listen` starts one worker per core and serves clients from everywhere (IPv4 and IPv6), as in Express. Ctrl-C and
SIGTERM stop it once the open requests are answered. [Starting and stopping](#starting-and-stopping) has the settings.

[`examples/app.rs`](examples/app.rs) is a larger one, with state, errors, middleware and a
graceful stop:

```sh
cargo run --release -p linet --example app
```

More of them: [`hello`](examples/hello.rs), [`upload`](examples/upload.rs) (files), [`notes`](examples/notes/src/main.rs) (JSON and
a database with sqlx), [`https`](examples/https.rs), [`auth`](examples/auth.rs) (CORS, validation, JWT) and
[`metrics`](examples/metrics.rs) (Prometheus, limits for connections).

## Routes

`get`, `post`, `put`, `patch`, `delete`, `all`, and `on(method, path, handler)` for other methods.
In a path, `:name` stands for one segment, and `*name` at the end for all that is left.

```rust
use linet::App;

fn routes(app: &mut App) {
    app.get("/posts/:id", async |req, res| {
        let id: u64 = req.param_as("id")?; // or 400
        Ok(res.send(format!("post {id}")))
    });
    app.get("/files/*path", async |req, res| {
        res.send(format!("file {:?}", req.param("path")))
    });
    // Without this, the answer is "Not Found".
    app.not_found(async |_, res| res.status(404).send("nothing here"));
}
```

- The order of the routes does not matter: fixed text wins over `:name`, and that over `*name`.
- Upper and lower case are different. A `/` at the end makes no difference.
- `HEAD` is answered by the route for `GET`.
- A decoded parameter may contain `/` and `..`: check it before using it in a file path.

## Reading the request

| | |
| --- | --- |
| `req.method()`, `req.path()` | As they were sent |
| `req.param("id")`, `req.query("page")`, `req.form("title")` | One value, decoded |
| `req.param_as::<T>("id")` | One value from the path, as a number or whatever else can be parsed |
| `req.header("accept")`, `req.header_all("cookie")` | Names in any case |
| `req.body()` | The bytes |
| `req.ip()` | The address of the client. Behind a proxy, the one of the proxy. Needs the [plugin](#plugins) `ClientIp` |
| `req.json::<T>()`, `req.query_as::<T>()`, `req.params_as::<T>()`, `req.form_as::<T>()` | All values, as a type of yours |
| `req.state()`, `req.locals` | See [State](#state) and [Middleware](#middleware) |

The typed ones need no middleware. They fail with 400 if a value does not fit; `json` and `form_as`
with 415 if the `Content-Type` is another one.

```rust
use linet::App;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
struct NewPost {
    title: String,
}

#[derive(Deserialize)]
struct Page {
    limit: Option<u32>,
}

fn routes(app: &mut App) {
    app.post("/posts", async |req, res| {
        let post: NewPost = req.json()?;
        Ok(res.status(201).json(&json!({ "title": post.title })))
    });
    app.get("/posts", async |req, res| {
        let page: Page = req.query_as()?;
        Ok(res.send(format!("{} posts", page.limit.unwrap_or(20))))
    });
}
```

### Large bodies

A body is in memory before the handler starts, up to `max_body`. For a larger one, `on_upload` starts the handler
with the head of the request, and it reads the body while that arrives:

```rust
use linet::App;

let mut app = App::new();
app.on_upload("PUT", "/files/:name", async |mut req, res| {
    let mut size = 0;
    while let Some(part) = req.read_body().await? {
        size += part.len(); // or write it to a file: meanwhile, the client waits
    }
    Ok(res.status(201).send(format!("{size} bytes")))
});
```

- `max_body` does not count: limit the size in the handler. `body_timeout` is for each part, and there is no limit for
  the whole body: put a `tokio::time::timeout` around the loop, as the example below does.
- `req.body()`, `req.json()` and `req.form_as()` panic there if there is a body, also in middleware.
- A client that sends `Expect: 100-continue`, as curl does for large files, is told to go on when the handler reads the
  body. So a handler or a middleware that refuses the request saves both sides the transfer.
- An answer before the end of the body closes the connection.

[`examples/upload.rs`](examples/upload.rs) stores files this way.

## Answering

`res.status(code)` and `res.header(name, value)` prepare the answer; `res.send(text)`,
`res.json(&value)`, `res.stream(...)`, `res.stream_sized(...)`, `res.end()` and [`res.upgrade(...)`](#another-protocol) send it. These use up `res` and return a `Sent`,
which the handler must return: one that sends nothing, or twice, does not compile.

- `send` is plain text, not HTML. For HTML, set the `Content-Type` with `header`.
- A second header with the same name does not replace the first, except for `Content-Type`.
- A value with other characters than visible ASCII, spaces and tabs is an error: a 500, which goes to `on_error`.
  So encode what comes from a client, e.g. for a `Location`.
- `Content-Length`, `Transfer-Encoding`, `Connection` and `Date` are set by the server only. Setting one,
  or a name that is not valid, panics.

### Streaming

`res.stream` sends a body that is large, or not known yet, while it is written:

```rust
use std::time::Duration;

use linet::App;

fn routes(app: &mut App) {
    app.get("/count/:to", async |req, res| {
        let to: u32 = req.param_as("to")?;
        let res = res.header("Content-Type", "text/plain");
        Ok(res.stream(async move |body| {
            for n in 1..=to {
                body.write(format!("{n}\n")).await; // waits while the client is slow
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(())
        }))
    });
}
```

- The handler and the middleware are done before the body is written. An error in the body comes too
  late for `on_error`: it goes to stderr, and the connection is closed without the end of the body, so
  the client sees that something is missing (except over HTTP/1.0, which has no way to tell).
- `handler_timeout` does not count for the body. But the connection is closed if nothing is written
  for `idle_timeout` (75 s), so send something now and then, as for server-sent events.
- Writes in a row go out together. For `HEAD`, 204 and 304 the body does not run.
- If you know the length, `res.stream_sized(length, ...)` tells the client, e.g. for a file.

## Errors

A handler returns `Sent` or `linet::Result`, which is short for `Result<Sent, HttpError>`. `?` turns any error
into a 500, and `HttpError::new(status, source)` makes another status.

```rust
use linet::{App, HttpError, Req, Res};
use serde_json::json;

async fn motd(_: Req, res: Res) -> linet::Result {
    // Needs the feature `fs` of tokio. If it fails, the answer is a 500.
    let text = tokio::fs::read_to_string("motd.txt").await?;
    if text.is_empty() {
        return Err(HttpError::new(404, "no message today"));
    }
    Ok(res.send(text))
}

fn routes(app: &mut App) {
    app.get("/motd", motd);
    // Optional: makes the answer to every error.
    app.on_error(|error, res| {
        if error.status() >= 500 {
            eprintln!("{error:?}");
        }
        res.status(error.status()).json(&json!({ "error": error.public_text() }))
    });
}
```

Without `on_error`, the client sees the text of an error below 500. For all others it gets only the
name of the status, and the error goes to stderr. `error.public_text()` is the same text for an `on_error` of your
own. A handler that panics is a 500 like any other: it goes to `on_error` too, and the server goes on.

## State

The function given to `listen` runs once per worker. So each worker has an `App` and a state of its own, and the state
needs no lock: `Cell`, `RefCell` and `Rc` are fine. But a counter or a list in it is not the same for all clients.

```rust
use std::cell::Cell;

use linet::App;

fn app() -> App<Cell<u64>> {
    let mut app = App::with_state(Cell::new(0));
    app.get("/count", async |req, res| {
        let count = req.state().get() + 1;
        req.state().set(count);
        res.send(count.to_string())
    });
    app
}
```

What all workers must share needs an `Arc` from outside, a database or the like. The function can await and fail, for
example to connect to a database, and a handler can also use a variable directly, with `move`:

```rust,no_run
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use linet::App;

fn main() -> std::io::Result<()> {
    let visitors = Arc::new(AtomicU64::new(0));
    linet::listen(8080, async move || {
        let motd = std::fs::read_to_string("motd.txt")?;
        let mut app = App::with_state(visitors);
        app.get("/", async move |req, res| {
            let visitor = req.state().fetch_add(1, Relaxed) + 1;
            res.send(format!("{motd}, visitor {visitor}"))
        });
        Ok(app) // or just `app`, if nothing can fail
    })
}
```

Handlers run on the thread of the event loop. They can await anything from tokio, but code that
blocks or computes for long stops every connection of its worker: use `tokio::task::spawn_blocking`.

## Middleware

`app.use_` adds one for every request, `app.use_sync` one that neither waits nor looks at the answer,
which is faster. A `Router` groups routes, and its middleware is only for the routes added after it.

```rust
use linet::{App, Flow, HttpError, Next, Req, Res, Router};

struct User(String);

async fn auth(mut req: Req, res: Res, next: Next) -> linet::Result {
    let name = req.header("x-user").ok_or(HttpError::new(401, "who are you?"))?;
    let user = User(name.to_owned());
    req.locals.insert(user); // for the handler
    next.run(req, res).await
}

fn posts() -> Router {
    let mut posts = Router::new();
    posts.get("/", async |_, res| res.send("all posts"));
    posts.use_(auth); // only for the routes below
    posts.post("/", async |req, res| {
        let User(name) = req.locals.get().expect("auth has set it");
        res.status(201).send(format!("a post by {name}"))
    });
    posts
}

fn routes(app: &mut App) {
    app.use_sync(|_, res| Ok(Flow::Continue(res.header("X-Frame-Options", "DENY"))));
    app.use_path("/posts", posts());
}
```

`app.group` makes the router in place. It knows the state of the app, where a `Router` in a function of its own has to
name it, e.g. `Router::<Cell<u64>>::new()`:

```rust
use std::cell::Cell;

use linet::App;

fn routes(app: &mut App<Cell<u64>>) {
    app.group("/count", |count| {
        count.get("/", async |req, res| res.send(req.state().get().to_string()));
    });
}
```

A middleware with settings is a function that returns one. With `S` it fits every app, whatever its state is:

```rust
use linet::{App, Next, Req, Res};

fn tag<S: 'static>(name: String) -> impl AsyncFn(Req<S>, Res, Next<S>) -> linet::Result {
    async move |req, res, next: Next<S>| next.run(req, res.header("X-Tag", &name)).await
}

fn routes(app: &mut App) {
    app.use_(tag("blue".to_owned()));
}
```

## Plugins

All plugins are added in the same way. Those of [`linet-plugins`](plugins/README.md), a crate of its own, cost nothing
unless you add them:

```rust,ignore
app.use_plugin(Logger::new(|entry| println!("{entry}")))
    .use_plugin(Cors::default())
    .use_plugin(ClientIp) // for `req.ip()`
    .use_plugin(AcceptLimits::new(10_000, 500));
```

One of your own has a single method, and can do there whatever an app can: add middleware and routes, limit the clients,
or use other plugins.

```rust
use linet::{App, Plugin};

struct Health;

impl<S: 'static> Plugin<S> for Health {
    fn install(self, app: &mut App<S>) {
        app.get("/health", async |_, res| res.send("ok"));
    }
}

let mut app = App::new();
app.use_plugin(Health);
```

The crate also has `valid(req.json()?)?` for the rules of `#[derive(Validate)]`.
[`examples/auth.rs`](examples/auth.rs) has a guard that checks a JWT.

### Plugin or middleware?

| For | Use |
| --- | --- |
| The whole app | A plugin: `app.use_plugin(..)` |
| A group of routes | A [middleware](#middleware), at the start of the group: `group.use_(..)` or `group.use_sync(..)` |
| One handler | The same, in a group with only that route |

```rust
use linet::{App, Flow, Req, Res};

/// Lets browsers keep the answer.
fn cache<S>(seconds: u32) -> impl Fn(&mut Req<S>, Res) -> linet::Result<Flow> {
    let value = format!("max-age={seconds}");
    move |_, res| Ok(Flow::Continue(res.header("Cache-Control", &value)))
}

fn routes(app: &mut App) {
    app.group("/docs", |docs| {
        docs.use_sync(cache(3600)); // for all routes of the group
        docs.get("/", async |_, res| res.send("all pages"));
        docs.get("/:page", async |req, res| res.send(format!("{:?}", req.param("page"))));
    });
    app.group("/news", |news| {
        news.use_sync(cache(60)); // for this handler only
        news.get("/", async |_, res| res.send("news"));
    });
    app.get("/time", async |_, res| res.send("without a cache"));
}
```

The path `/` in a group is that of the group itself. In a group inside another one, the middleware of the outer one
runs first. `AcceptLimits` and `ClientIp` are about connections, which know nothing of routes yet: so they are only for
the whole app. `Cors` is too, because browsers ask with `OPTIONS`, for which a group has no route.

## Testing

`TestClient` sends requests to an app without a port, like `supertest` for Express:

```rust
use linet::{App, TestClient};
use serde_json::{Value, json};

fn app() -> App {
    let mut app = App::new();
    app.post("/posts", async |req, res| {
        let post: Value = req.json()?;
        Ok(res.status(201).json(&post["title"]))
    });
    app
}

#[tokio::test] // needs the feature `macros` of tokio
async fn makes_a_post() {
    let client = TestClient::new(app());
    let answer = client.post("/posts").json(&json!({ "title": "a" })).await;
    assert_eq!(answer.status(), 201);
    assert_eq!(answer.json::<String>(), "a");
}
```

## Another protocol

`res.upgrade` answers with 101 and gives the connection to a `ConnectionHandler` of yours, which reads and
writes bytes. WebSocket will be built on it.

```rust
use linet::App;
use linet::{ConnectionHandler, IoContext, Readiness};

/// Sends everything back.
struct Echo;

impl ConnectionHandler for Echo {
    fn on_data(&mut self, io: &mut dyn IoContext) {
        let bytes = io.read_buf().to_vec();
        io.write(&bytes);
        io.consume(bytes.len());
        if io.readiness().contains(Readiness::READ_CLOSED) {
            io.shutdown(); // the client is done
        }
    }

    fn on_timeout(&mut self, io: &mut dyn IoContext) {
        io.stop();
    }

    fn on_drain(&mut self, io: &mut dyn IoContext) {
        io.shutdown(); // the server stops
    }
}

fn routes(app: &mut App) {
    app.get("/echo", async |req, res| {
        if !req.wants_upgrade("echo") {
            return res.status(426).header("Upgrade", "echo").end();
        }
        res.upgrade("echo", Box::new(Echo))
    });
}
```

The timeouts of HTTP end there: set one with `io.set_timeout`, or a silent client stays forever.

## Starting and stopping

`linet::listen(port, app)` is `Server::new().listen(("::", port), app)`. A `Server` has these settings:

| | Default |
| --- | --- |
| `workers(n)` | One per core |
| `config(Config { .. })` | See [Limits and timeouts](#limits-and-timeouts) |
| `grace(time)` | 8 s: how long open requests may still take after a signal to stop |
| `tls(tls)` | HTTP. See [HTTPS](#https) |

```rust,no_run
use linet::{App, Config, Server};

fn main() -> std::io::Result<()> {
    let config = Config {
        max_body: 10 * 1024 * 1024,
        ..Config::default()
    };
    Server::new()
        .workers(2)
        .config(config)
        .listen("127.0.0.1:8080", async || App::new()) // only for clients on this machine
}
```

`[::]:8080` is for clients from everywhere, and `0.0.0.0:8080` for those with IPv4. Of a name with several addresses,
one is used, if possible for IPv4: so `localhost:8080` is `127.0.0.1:8080`.

After Ctrl-C or SIGTERM it stops accepting, answers the requests that have begun, and `listen` returns. A second
signal ends the process at once.

### By hand

`listen` is made of parts that you can also put together yourself, for another way to stop or two ports:

```rust,no_run
use std::{io, thread};

use linet::{App, Config, Watermarks, bind, run, serve};

fn main() -> io::Result<()> {
    let workers = thread::available_parallelism()?;
    let listeners = bind(([127, 0, 0, 1], 8080).into(), workers)?;
    run(listeners, |listener| async move {
        let http = App::new().into_http1(Config::default());
        serve(listener, Watermarks::default(), || http.handler()).await
    })
}
```

`serve_until` is `serve` with an end, and `bind_with` is `bind` with a backlog: how many clients the kernel keeps
waiting for each worker (4096, unless the system allows less).

## Limits and timeouts

The fields of `Config`:

| Field | Default | Answer when exceeded |
| --- | --- | --- |
| `max_head` | 16 KiB | 431 |
| `max_headers` | 100 | 431 |
| `max_body` | 1 MiB | 413 |
| `head_timeout` | 10 s | 408 |
| `body_timeout` | 30 s | 408. For an [upload](#large-bodies), for each part |
| `handler_timeout` | 60 s | 503, and the handler is dropped where it waits |
| `idle_timeout` | 75 s | The connection is closed, also in the middle of a stream |

The number of connections has no limit of its own, and each can hold a body of `max_body`. It is read before the
middleware runs, so a check there, e.g. of a token, does not keep it out of the memory, except for an
[upload](#large-bodies). So [limit the connections](#metrics-and-limits-for-connections) too.

## Metrics and limits for connections

An `AcceptPolicy` decides about each new client of a worker, and gets the number of connections (`WorkerStats`) when one
starts or ends. The [plugin](#plugins) `AcceptLimits::new(10_000, 500)` is a ready one: for each worker at most 10,000
connections, and 500 new ones per second. A plugin of your own calls `app.accept_policy(..)` in `install`:

```rust
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};

use linet::{AcceptPolicy, Admit, App, Plugin, WorkerStats};

/// Lets some addresses not connect.
struct Blocker {
    blocked: HashSet<IpAddr>,
}

impl AcceptPolicy for Blocker {
    fn on_accept(&mut self, peer: SocketAddr, _stats: &WorkerStats) -> Admit {
        if self.blocked.contains(&peer.ip()) {
            Admit::Close
        } else {
            Admit::Accept
        }
    }
}

impl<S: 'static> Plugin<S> for Blocker {
    fn install(self, app: &mut App<S>) {
        app.accept_policy(self);
    }
}

let blocked = HashSet::from([[192, 0, 2, 1].into()]);
let mut app = App::new();
app.use_plugin(Blocker { blocked });
```

A policy can also answer with `Admit::Respond`, e.g. with a whole 503, or let the next clients wait in the kernel with
`Admit::Pause`. Its `on_close` is called when a connection ends, but not for `Admit::Close`, nor for those still open
when the server stops.

Of several policies, the first that refuses a client decides. By hand, `serve_with` is `serve_until` with a policy, e.g.
with those of `app.take_accept_policies()`. Two other plugins look at requests: `Logger` gives you the status and the
time of each one, and `SlowPolls` tells which handlers hold up the event loop.
[`examples/metrics.rs`](examples/metrics.rs) makes numbers for Prometheus of them. For spans of `tracing`, see the
[README of the plugins](plugins/README.md#metrics-and-tracing).

## HTTPS

Turn on the feature `tls` of `linet`, which needs a C compiler:

```rust,ignore
let tls = Tls::from_pem_files("cert.pem", "key.pem")?;
Server::new().tls(tls).listen("[::]:443", async || app())
```

It speaks TLS 1.2 and 1.3, and clients resume their sessions with tickets. `Tls::new` takes a `ServerConfig` of
[rustls](https://docs.rs/rustls/0.23) for other settings, e.g. certificates for clients.
[`examples/https.rs`](examples/https.rs) is a complete server, with the command that makes a certificate for tests.

## Different from Express

- `use` is a keyword in Rust, so it is `app.use_(middleware)`, and `app.use_path(prefix, router)`.
- Middleware of the app also runs for routes that were added before it.
- Middleware of a router does not run for a path without a route.
- There is no `app.get(path, auth, handler)`: put the route on a `Router` with that middleware.
- `on_error` gets no request.
- There is no `res.write()`: a body in parts is written inside `res.stream(...)`.

## Roadmap

- [x] **M0** Event loop, workers, backpressure
- [x] **M1** HTTP/1.1 parser, keep-alive, pipelining
- [x] **M2** Request bodies, limits, timeouts
- [x] **M3** Framework API
  - [x] Routes, `Router`, typed requests, errors, middleware, graceful stop
  - [x] Streaming response bodies
  - [x] `Upgrade` hook, for WebSocket later
  - [x] Plugins in a crate of their own: CORS and logger
  - [x] Validation, and an example with JWT
  - [x] Acceptance: [the Feed API](examples/feed-api) on this API
- [x] **M4** TLS and operations
  - [x] HTTPS with one certificate, session tickets
  - [x] Benchmark with and without TLS
  - [x] Hooks for metrics and tracing, limits for connections
  - [x] Examples: files, a database with sqlx, metrics
- [ ] **M5** Hardening and release 0.1
- [ ] **M6** Optional io_uring backend on Linux
- [ ] After 0.1: WebSocket, SSE, HTTP/2, gRPC

M0 to M4 still have a few open items. They, the design and the reasons are in
[ROADMAP.md](ROADMAP.md).
