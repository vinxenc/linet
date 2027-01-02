# Roadmap — the detailed plan

How linet is built and what comes next: where to resume, the architecture, the milestones with every
open item, the Feed API task, and a tested minimal server in 7 steps with its full source. How to
*use* linet is in the [README](README.md), which also has the short version of the checklist.

Status: 2026-12-31. The plan was exported from the Claude Doc
"Plan: HTTP/1.1 Rust framework on tokio" (https://claude.ai/artifact/1e4n7ck1SSkR77vdi4YCyX); this file is the copy to keep.

**Contents**

1. Where to resume
2. At a glance
3. Plan (architecture, design principle, prototypes, milestones M0–M6, testing, risks, references)
4. Minimal server in 7 steps
- Appendix A. Feed API task
- Appendix B. Source of the steps

---

## 1. Where to resume

**M3 is done** (framework API, Express style), **and so is M4**, except for what waits for a need (several certificates) or
for HTTP/2 (ALPN `h2`): HTTPS, hooks for metrics and connection limits, and examples. TLS costs 17 to 29% of the
requests per second, and 3.7 KB per idle connection. **Next:** M5, hardening. The long p99 of the Feed API when Postgres is at its limit depends on how many connections share its CPUs, so `db.rs` stays as it is: see `benchmark/README.md`.

1. ~~Streaming response bodies~~: `res.stream(...)` with backpressure.
2. ~~`Upgrade` hook~~: `res.upgrade(protocol, handler)` hands the connection to another `ConnectionHandler`.
3. ~~The `plugins` crate~~: `cors`, `logger` and `valid`, and a JWT guard as an example.
4. ~~Acceptance~~: the Feed API on this API (`examples/feed-api`). It passes the tests of the challenge, and a route with the
   database costs 3% more than written by hand. `benchmark/feed_api.sh` compares it with axum, Gin, Fastify and others.

M0 to M4 are done, except for the open items in their checklists. Try it: `cargo run --release -p linet --example app`.

**Core mechanisms still missing** (from the express-opt review)

- [x] `catch_unwind` around the synchronous handler: 500, then close; the other connections go on. With an `App`, this connection goes on too (see M3).
- [x] The same around every poll of an async handler, and around dropping one.
- [x] Handler timeout: the handler is dropped and the answer is 503 (`Config::handler_timeout`).
- [x] Keep-alive timeout, header read timeout from the first byte, and body read timeout from the end of the head (slowloris).
- [x] EMFILE/ENFILE on `accept`: retry from a timer (edge-triggered listener may not signal again).
- [x] Graceful shutdown: `serve_until` stops accepting, drains with a deadline and closes idle connections. The application says when, e.g. on SIGTERM as `linet::listen` does.
- [x] `AcceptPolicy` hook and `WorkerStats` (`serve_with`, 2026-12-31). Unused, they cost nothing: `hello` has 56,325 instructions per request before and 56,218 after, and 130,423 and 130,208 per new connection (`benchmark/instructions.py` on an M2, median of 5, ± 150).
- [x] ~~A hook around each poll of a handler~~: not in the core. A middleware can already time each poll of what comes after it (`slow_polls` in `plugins`), and who does not add it pays nothing. It does not see the body of a stream.
- [x] The edge-triggered trap of step 3 (read paused at `WRITE_HIGH`, then fully flushed): `Conn` remembers that the socket is readable, and `drive` flushes before it reads. Test: `backpressure_pauses_reading_and_resumes_without_a_new_read_event`.

**Toward the framework**

- [x] Async handlers: `Http1` takes any `Fn(Request) -> impl Future<Output = Response>`. The closure given to `run` is the per-worker factory. No `Service` trait: nothing needs one yet.
- [x] Owned `Request`: one copy of the request bytes, and the places of the method, target and headers in it.
- [x] `req.param/query` read lazily from the `Request`. `param` searches the route again, so a request that does not ask for it pays nothing.
- [x] `App`, `Req` and `Res` in `linet-http`, not in a crate of their own. `App::into_handler` gives `Http1` its function.
- [x] Middleware, with an inline fast path (`app.use_sync`): no async mutex / spawn / yield in the API layer.
- [x] Later core mechanisms Express will need: streaming response bodies (`res.stream`), configurable body limit and header count (`Config`).
- [x] Request bodies that are read while they arrive (2026-12-31): `app.on_upload(method, path, handler)` and `req.read_body()`; `Http1::with_uploads` without an `App`.
  - The route decides, before the body is there. All others work as before, and take no more instructions than before: 5,464 → 5,458 for `/` with callgrind, and the rest of `benchmark/instructions.py` alike.
  - At most 32 KiB of a body are in memory. Then the input stays with the backend, and the client has to wait.
  - 100 is sent when the handler asks for the body, not before, and not if a part of the body is already there. An answer before the end of the body closes the connection.
  - A client that stops sending is an error of `read_body` (408 or 400), so that the handler can clean up. If the connection is gone, the handler is dropped as always.
  - `body_timeout` is for each part. A limit for the whole body is up to the handler, as in `examples/upload.rs`: else a client that sends a byte now and then stays forever.
- [x] Measure every layer with callgrind instruction counts (time-based CPU is noisy on shared VMs): `benchmark/instructions.py`, results in `benchmark/README.md`. A CI job compares each pull request with its base.

**Optimizations to consider** (review of 2026-12-28; microbenchmarks on an Apple M2 without sockets, where one request takes about 170 ns). None is worth its code yet: measure with a real load first.

- [x] Benchmark a handler that waits: `/wait` in `benchmark/instructions.py` (2026-12-31). To wait once costs 826 instructions (5,464 → 6,290 with callgrind, without the kernel). The next two could save only a part of that.
- [x] ~~One waker per connection instead of one per request that waits~~ (`Http1::start`): would save up to 22 ns, but it needs 16 bytes in the state of every connection (now 24), also of the idle ones, and little memory for those matters more here.
- [x] Keep the box of a handler that is still waiting, instead of a new one after every poll (2026-12-31, with the uploads, which poll a handler many times). For one that waits once: 6,290 → 6,217 instructions.
- [x] Move a timer only when it fires too early, not at every request (`Timer` in the worker): saved 94 ns without pipelining. The deadline fits into the entry of the timer, so a connection needs no more space.
- [x] One box per request with an `App` instead of two, and none for a plain function (2026-12-29): the worker keeps the place of a future that is done for the next request (`Shared::slot` in `Http1`). About 200 instructions less for each small request, and about 600 for the Feed API by hand, probably because its futures are larger.
- [x] The future around each handler by hand instead of an `async` block (`Attempt`, `docs/adr/0010-pin-project-lite.md`, 2026-12-29): the block copied the request twice. 312 instructions less, a tenth of a small request.
- [ ] Errors and middleware made each request to an `App` about 18 ns (9%) slower, also if it uses neither (209 → 227 ns). The cause is not found: leaving out `locals`, the kept headers and the `Rc` for `on_error` did not bring it back. Used, a sync middleware adds about 4 ns, one that sets a header about 130 ns (about 70 of them for the header itself), and an async one about 43 ns.
- [ ] Streaming bodies (2026-12-29) cost a request that does not stream about 60 instructions (1.6–2.6%; `/usr/bin/time -l` on macOS counts them), the same for `Http1` alone and an `App`, with and without pipelining. In time: 0–3 ns, but about 10 ns (5%) for an `App` without pipelining. As the instructions are the same there, the rest is probably the layout of the code. The size of `Response` is the same. Not the cause: inlining of the code for streams, or `catch_unwind` around the drop of a body.
- [ ] `Upgrade` (2026-12-29) cost a request that does not use it about 90 instructions (1.6%) with pipelining, and nothing measurable without (`hello`, measured as above). Not the cause: writing the 101 in a function of its own, or a smaller `Stop` (20 of the 90).
- [x] An `HttpError` without a box, and without a copy of a fixed text (2026-12-29): 660 to 820 instructions less for each error of the Feed API (404: 10,371 → 9,688), and nothing more for a request that succeeds. Leaving out the box is 170 to 320 of them. `on_error` still makes a `String` and JSON of it.
- [ ] The rest of what an `App` costs more than a `match`. Counted in one process without sockets (2026-12-29):
  - Every request: about 900. The search of the route takes 320, the box of the handler about 300 (its type is only known to the route), and the rest is probably calls through pointers and moving `Req`.
  - `req.param`: 800, because it searches the route a second time (420) and decodes the value. To keep the places of the values would save most of that, for about 40 lines and a larger `Req` in every request.
  - An error that goes to `on_error` instead of an answer of the handler: 540, probably most of it the `String` that the application makes of it.
  - Tried and left out: the head checked as UTF-8 once instead of each time a part is read (up to 200 less with only `Host`, but 230 more with the headers of a browser); no search in empty route trees (70 less, only for unknown paths); no decoding of a parameter without `%` (57 less); `RouteTable::find` inlined (slower).
- [x] `Content-Length` without `write!` (`ResponseHead::write_to`): `format_into` of `std` saves 20 ns. In some builds `write!` took 37 ns more, spent on a single load in `default_write_fmt`, and any change of the code around it could switch that on or off. That made `Res::header` look slow, which had added only 12 instructions per request. So avoid `write!` for every request.
- [x] `&` instead of `&&` in the search for a bare LF (`has_bare_lf`), so that the compiler can vectorize it: a request with the 13 headers of a browser takes 24% less CPU time. The benchmark did not show the problem, because it sent only `Host`; now it has such a load too.
- [x] What no benchmark had sent before: large bodies, uploads, long streams, and headers together with middleware (2027-01-01). Numbers in `benchmark/README.md`.
  - The headers of an answer are shared (`Rc`) and not copied for every step of the middleware. So `Res` is not `Send` any more.
  - A body of 32 KiB or more goes out with `writev` (`IoContext::write_both`), not copied behind its head.
  - Up to 4 parts of a stream per turn. Each is written before the next one is made, so a slow client still has one part at most in memory. Next to three streams without a pause, another client waits 0.14 ms instead of 0.05, and 0.26 with 8 parts.
  - One read of 32 KiB per turn instead of two of 16. Two of 32 save twice as much for an upload, but then a client that pipelines without end makes the others wait 4.6 ms instead of 2.3.
  - Tried and left out: no `poll` in a turn without an event (nothing on Linux), and two parts of a stream in one write (16 KiB more in memory for a slow client).

---

## 2. At a glance

| Area | Decision | Why |
| --- | --- | --- |
| Runtime | One tokio `current_thread` runtime + `LocalSet` per core | Keeps the tokio ecosystem; state uses `Rc`, no `Arc`/`Mutex` |
| Readiness backend | **mio** (epoll on Linux, kqueue on macOS). No hand-written `epoll_*` | Already in the tree through tokio, thin, portable. Raw syscalls only with a measurement + ADR |
| Event loop | Each worker owns a mio `Poll`; only its fd goes to tokio via `AsyncFd`; one task drains events | No task or future per connection |
| Connection distribution | `SO_REUSEPORT`, one listener per worker (socket2) | No accept thread, workers share nothing |
| Connection state | `Slab` + `generation` | O(1) lookup; generation rejects late answers for a reused slot |
| Handlers | Poll the handler future inline. If it is `Pending`, the connection keeps it and the worker polls it again when its waker is woken | No task per request; a connection that closes drops its handler |
| Backpressure | Stop reading above 64 KiB queued output; `WRITABLE` only while output is queued | Keeping `EPOLLOUT` on cost 5–12% in M0 |
| API style | Express-style (`app.get(path, handler)`, `(req, res, next)` middleware) on top of `Http1`, which takes any function from `Request` to `Response` | Clear for Node developers; core stays API-agnostic |
| DI (NestJS / NestRS-style) | Out of scope: existing projects already cover it | Keeps the project focused on the core and the Express API |
| io_uring | Optional backend later (as in ntex), off by default | Security / seccomp risk |

The design principle (mechanism in core, policy in plugins) and its rules are in section 3.

### What mio does for us

| mio | Purpose |
| --- | --- |
| `Poll::new()`, `poll.registry()` | Create the watcher (one per worker); the registry registers sockets |
| `Token(n)`, `Interest::READABLE / WRITABLE` | Number attached to a socket (our slab key); what to be told about |
| `register` / `reregister` / `deregister` | Start / change / stop watching a socket (always edge-triggered) |
| `Events::with_capacity`, `poll.poll(&mut events, timeout)` | Fetch ready sockets; we pass `Duration::ZERO` because tokio does the waiting |
| `event.token()`, `is_readable/is_writable/is_read_closed/is_error` | Which socket, what happened |
| `TcpListener::accept`, `TcpStream` read/write | Non-blocking sockets; `WouldBlock` instead of blocking |

Rule: after an event, read/write until `WouldBlock`, or no new event comes (edge-triggered).

### Measured so far (2-core VM)

- Idle memory per connection: task-per-connection 953 B, one-task-per-worker 65 B, hyper 10.8 KB.
- Feed API prototype (Postgres): idle 82 B/conn vs axum 14.7 KB; CPU per request 15–25 µs vs axum 20–42 µs.
- Instructions per DB-free request (callgrind): hand-written 4,147; Express layer 4,314 (+4%).
- Step 3 below: 20 MB echoed to a slow reader with server RSS ~2.2 MB; 1000 idle connections ~2.2 MB RSS.
- M1 against hyper, actix, ntex and uWS, speed (helloworld) and memory (idle-connections, 135 B each): see `benchmark/README.md`.

---

## 3. Plan

### Goals and scope

The first release is a pure-Rust HTTP/1.1 server framework on tokio, with its own parser and uWS-style connection management: one loop per core, a shared read buffer, and write buffers allocated only when needed. io\_uring sits behind an I/O abstraction so it can be added later, following the approach ntex takes.

**In scope**

- HTTP/1.1 (and HTTP/1.0 keep-alive): parser, serializer, keep-alive, pipelining, Content-Length and chunked bodies.
- Router, synchronous handlers (the fast path) and async handlers that can call tokio-ecosystem libraries.
- Streaming responses with backpressure, corking, timeouts, graceful shutdown, and TLS via rustls.
- A swappable I/O layer: tokio (default) and io\_uring (optional, Linux only).

**Out of scope for the first release**

- HTTP/2, HTTP/3, WebSocket, SSE and gRPC (only the `Upgrade` hook and the repository layout are prepared), response compression, complex middleware, and NestJS/NestRS-style dependency injection (dropped: existing projects already cover it).

**Success criteria (proposed targets, confirmed after measuring M0)**

- Userland memory per idle keep-alive connection (no TLS) under 1 KB, measured at 100k and 1M connections (M0 prototype: 65 B at 18k connections).
- Plaintext and pipelined throughput at or above hyper and actix on the same machine; the gap to uWS C++ is measured and recorded.
- 24 hours of parser fuzzing without a crash; the full request-smuggling test suite passes.
- The same binary runs in containers with the default seccomp profile, falling back to epoll when io\_uring is blocked.

### Architecture and key decisions

Protocol code is separated from I/O by an intermediate layer modelled on ntex's `IoContext`. tokio (epoll/kqueue) is the default backend. io\_uring is a second backend, plugged in later without touching protocol code.

| Area | Choice | Why |
| --- | --- | --- |
| Runtime | One tokio `current_thread` runtime + `LocalSet` per core | Keeps the tokio ecosystem usable; state uses `Rc`, no `Arc`/`Mutex` |
| Event loop | Linux/macOS: one mio Poll per worker (epoll/kqueue inside mio, no hand-written syscalls), its fd registered with tokio via AsyncFd, one task per worker. Windows: one task per connection | M0 prototype: 65 B vs 953 B per idle connection, same throughput |
| API style | Express-style: app.get(path, handler), (req, res, next) middleware, res consumed into a Sent token | Clear and familiar to Node developers, easy porting; typed helpers sit on top |
| Connection distribution | SO\_REUSEPORT, one listener per worker (socket2) | No central accept thread |
| Connection state | Slab + generation; one entry of at most 120 bytes, checked at compile time, is the only per-connection state besides the handler itself | No per-connection Future or task; the generation rejects stale events and closed sockets |
| Read buffer | One shared buffer per worker; only an incomplete request is kept per connection | The biggest memory saving for idle connections |
| Write buffer | Allocated lazily on `WouldBlock`, flushed with vectored writes; reading pauses above 64 KiB queued | Connections without backpressure hold nothing |
| Parser | `httparse` plus stricter checks, sans-IO, zero-copy | Widely used and fuzzed; see `docs/adr/0001-httparse.md` |
| I/O layer | `IoContext`-style trait: lend/return buffers, readiness, lifecycle | io\_uring (or another backend) can be added later |
| Timers | Coarse timer wheel per worker | No per-connection `Sleep` |
| TLS | rustls, unbuffered API, as a handler around the one of HTTP | We own the buffers, so an idle connection keeps none; the backend needs no TLS code. See `docs/adr/0011-rustls.md` |
| io\_uring | Optional backend, off by default, falls back to epoll | Security risk and seccomp blocking |

```text
App (Express-style API: App, Req, Res, middleware)
  └─ Protocols (h1 parser/serializer, router; later ws, sse, h2)
       └─ I/O layer (IoContext-style trait: buffers, readiness, lifecycle)
            ├─ rt-tokio: tokio + mio (epoll / kqueue)        <- now
            └─ rt-uring: io_uring, Linux only, optional      <- M6
```

The app and the parsers talk only to the I/O layer, so switching from tokio to io\_uring changes nothing above it.

#### Lessons from ntex

- **Protocol separated from runtime.** ntex protocol code works only through `IoContext`: lend and return read/write buffers, wait for readiness, stop or shut down. Each runtime only implements `IoStream::start` ([tokio io\_impl.rs](https://docs.rs/crate/ntex-net/3.10.0/source/src/tokio/io_impl.rs)). We follow the same idea.
- **Backend chosen by feature flag.** ntex offers `tokio`, `compio`, `neon-polling` and `neon-uring`. With none selected, its own runtime tries io\_uring on Linux and falls back to polling ([ntex 4.7.0](https://docs.rs/crate/ntex/4.7.0)). Note: io\_uring exists only in ntex's own `neon` runtime; with `tokio` selected, ntex uses tokio's epoll. To get io\_uring while staying on tokio, the io\_uring driver must be embedded into tokio, as [tokio-uring](https://github.com/tokio-rs/tokio-uring) does.
- **ntex's tokio backend** runs 2 local tasks per connection (one read, one write). The stream lives in `Rc<Cell<Option<T>>>` and is taken out and put back so it is never borrowed across `.await`. Each write gathers at most 16 slices or 64 KiB. Reads use `poll_read` into a per-connection buffer. We use 1 task and a shared read buffer to cut memory.
- **ntex's io\_uring backend** ([stream.rs](https://docs.rs/crate/ntex-net/3.10.0/source/src/uring/stream.rs)):
  - Connections and in-flight operations live in two slabs; `user_data` is the index into the operation slab.
  - Each connection has at most 1 recv and 1 send in flight.
  - Recv uses the connection's own buffer, not a provided buffer ring, so an idle connection still holds a buffer while waiting.
  - Send submits one page at a time and uses `SendZc` for pages larger than 1536 bytes.
  - A `POLLRDHUP` operation detects a half-closed peer.
  - Recv is cancelled with `AsyncCancel` plus `RD_CANCELING`/`RD_REISSUE` flags to avoid racing the kernel.
  - Re-entrant operations are deferred until `tick()`.
- **io\_uring driver** ([iour.rs](https://docs.rs/crate/ntex-neon/0.2.2/source/src/driver/iour.rs)): tries `COOP_TASKRUN` + `SINGLE_ISSUER` + `DEFER_TASKRUN`, then `SINGLE_ISSUER` alone, then a plain ring. It probes opcodes and wakes the loop from other threads with an eventfd and a multishot `PollAdd`.
- **What we keep:** the operation slab, the ring-setup fallback chain, the cancel/reissue mechanism, and the two-sided drop logic.
- **Where we differ from ntex:** provided buffer ring plus multishot recv (or poll, then read into the shared buffer), vectored sends, and a driver embedded in tokio.

#### Readiness backend: mio, and what it does for us

Decision: the epoll/kqueue backend is mio (1.x). The core does not call `epoll_*` or `kevent` by hand. mio is already in the dependency tree through tokio, its layer is thin, and it keeps the core building on macOS for development. Hand-written syscalls in its place need a measurement showing mio is the bottleneck and an ADR. The raw-libc versions (`m0_notask.rs`, express-opt) stay as learning material, not as core code.

mio does very little, and on Linux each call maps to one syscall (read from mio 1.2 source, `src/sys/unix/selector/epoll.rs`, `sys/unix/tcp.rs`, `io_source.rs`):

| mio API | Linux syscall | Details that matter to us |
| --- | --- | --- |
| `Poll::new()` | `epoll_create1(EPOLL_CLOEXEC)` | One epoll instance; its fd is what we register with tokio through `AsyncFd`. |
| `Registry::register` / `reregister` / `deregister` | `epoll_ctl` ADD / MOD / DEL | Always `EPOLLET`. `READABLE` adds `EPOLLIN \| EPOLLRDHUP`, `WRITABLE` adds `EPOLLOUT`. The `Token` is stored as-is in `epoll_event.u64`. No level-triggered, oneshot or exclusive mode. |
| `Poll::poll(&mut events, timeout)` | `epoll_wait` | `Events` is a `Vec<epoll_event>` filled in place, no allocation per call. Timeout rounds up to whole ms; `Duration::ZERO` is 0 (never blocks), `None` is -1. |
| `Event::is_readable` / `is_writable` / `is_error` / `is_read_closed` | none (bit tests) | readable = `EPOLLIN` or `EPOLLPRI`; read\_closed = `EPOLLHUP`, or `EPOLLIN` with `EPOLLRDHUP`; error = `EPOLLERR`. |
| `TcpListener::accept` | `accept4(SOCK_NONBLOCK \| SOCK_CLOEXEC)` | The new socket is non-blocking with no extra `fcntl`. |
| `TcpStream` read / write / `write_vectored` | `read` / `write` / `writev` | On Linux `do_io` is stateless: a plain syscall with no bookkeeping. |
| `unix::SourceFd` | `epoll_ctl` | Registers any fd (eventfd, signalfd, timerfd) if the core ever needs one. |
| `Waker` | `eventfd` | Not used: tokio wakes the worker task. |

**What mio leaves to us** (this is the real work in the core): reading and writing until `WouldBlock`, which edge-triggered mode requires; tokens, slab and generation so stale events are dropped; switching `WRITABLE` on and off for backpressure; the event batch size and `yield_now` for fairness; timers; buffers; retrying `accept` after EMFILE, since an edge-triggered listener may not signal again.

**Notes from reading the source**

- Closing an fd removes it from epoll by itself (as long as it was never `dup`-ed), so our `deregister` before drop is an extra `epoll_ctl(DEL)` per closed connection. Candidate to remove, measured with `benchmark/instructions.py`.
- Switching `WRITABLE` costs one `epoll_ctl(MOD)` per change. Keeping `EPOLLOUT` registered all the time cost 5–12% in M0, so keep switching it.
- The listen backlog is set by us through socket2 (4096), not by mio’s default.

A minimal server built on this backend, split into 7 tested steps: see section 4.

### Design principle: mechanism in core, policy in plugins

The core provides mechanisms and hooks; every policy lives in plugins, middleware or the application. A feature that is not used costs nothing. Read this section before adding anything to the core crates (`proto`, `io`, `rt-*`, `http`, `express`).

**Belongs in the core**

- Correct HTTP/1.1 handling and the connection lifecycle.
- Resource limits that protect the process itself: header size, body size, pipelined-input cap, write backpressure, file-descriptor exhaustion (EMFILE/ENFILE). The values are configurable; the limits cannot be switched off.
- Failure containment: `catch_unwind` around every poll of a handler (answer 500); a handler timeout that drops the handler, so that there is no late response; a header and body read timeout (slowloris); graceful shutdown on SIGTERM.
- Hooks for plugins: `App::use_plugin`, `AcceptPolicy`, `WorkerStats`, and the middleware chain.
- The per-worker state factory, and documented semantics for cancellation (a timed-out handler future is dropped) and shutdown order (drain requests, then drop worker state).
- Running on tokio: handlers can use any tokio library and `tokio::task::spawn_blocking` as is.

**Belongs in plugins, middleware or the application**

| Concern | Where it lives | What the core provides |
| --- | --- | --- |
| Connection limits, accept rate | `AcceptLimits` in `plugins` | The hook, listener pause and resume, `WorkerStats` |
| CORS, access log | The `plugins` crate | The middleware chain with its synchronous fast path |
| Request rate limiting, gzip, auth | Middleware of the application, or later a plugin | The same |
| Metrics, slow-handler warnings | `Logger` and `SlowPolls` in `plugins`, `examples/metrics.rs` | The middleware chain, `WorkerStats` |
| Database pools, pipelining, transactions, reconnect, ORM | Application or a database crate | The per-worker factory, cancellation and shutdown semantics |
| Whether to move CPU-heavy work off the worker thread | Application | Nothing extra: `tokio::task::spawn_blocking` works directly |
| Validation | Middleware (`express::validate*`) | Typed `Req` helpers |

**The hook for connections** (in `io`, so that every backend can have it and plugins do not depend on one)

```rust
pub trait AcceptPolicy {
    fn on_accept(&mut self, peer: SocketAddr, stats: &WorkerStats) -> Admit { Admit::Accept }
    fn on_close(&mut self, stats: &WorkerStats) {}
}

pub enum Admit {
    Accept,
    Close,                  // at once
    Respond(&'static [u8]), // e.g. a whole 503, then close. Bytes: a backend knows nothing of HTTP
    Pause(Duration),        // accept this one, then nobody for this long
}

serve_with(listener, wm, AcceptLimits::new(50_000, 2_000), || http.handler(), stop, grace).await
```

`serve` and `serve_until` use `()`, which accepts everyone and compiles to nothing. An `App` has a
`Vec` of them: the first that refuses a client decides.

**Rules against over-engineering** (for contributors and AI agents)

- Do not add a policy to the core because one benchmark or one application needs it. Write it as a plugin or middleware first.
- A new core feature must be a mechanism that policies can build on, must cost nothing when unused (check with `benchmark/instructions.py`), and must not pull a database, compression, metrics or validation crate into the core.
- No new dependency in a core crate without a written reason in `docs/adr/`.
- Do not wrap tokio APIs that already work (`spawn_blocking`, timers, channels).
- Prefer a hook plus an example over a built-in feature with many options.
- When unsure, keep it out of the core and record it as an open question in this document.
- Use mio for readiness. Do not write epoll or kqueue calls by hand; an exception needs a measurement and an ADR. A special fd goes through `mio::unix::SourceFd`.

What is still missing of these mechanisms is listed in section 1.

### Repository layout

One Cargo workspace, one crate per concern. Protocol crates are sans-IO and never depend on a runtime, so WebSocket, SSE and gRPC arrive as new crates beside HTTP/1.1 instead of changes inside it. `<name>` stands for the project name; items marked `[later]` are empty or absent until their milestone.

```text
<name>/
├── Cargo.toml            # <name>, and the workspace: members, shared deps, lints, release profile
├── src/                  # <name>: `listen` and `Server`, re-exports, feature flags; App is in http
├── crates/
│   ├── core/             # <name>-core: shared basics: slab + generation handles, StatusCode
│   ├── io/               # <name>-io: IoContext and ConnectionHandler traits, read/write buffers, readiness
│   ├── rt-tokio/         # <name>-rt-tokio: tokio backend, workers, SO_REUSEPORT listeners
│   ├── rt-uring/         # <name>-rt-uring: io_uring backend, Linux only        [M6]
│   ├── http/             # <name>-http: connection loop, protocol dispatch, timeouts, shutdown; Request, Response, router, App; TLS (feature `tls`)
│   ├── proto/
│   │   ├── h1/           # <name>-h1: sans-IO HTTP/1.1 parser, serializer, chunked codec
│   │   ├── ws/           # <name>-ws: frame codec, handshake, permessage-deflate  [later]
│   │   ├── sse/          # <name>-sse: text/event-stream encoder               [later]
│   │   └── h2/           # <name>-h2: frames, HPACK, flow control              [later]
│   ├── plugins/          # <name>-plugins: optional middleware, a module each: cors, logger   [M3]
│   ├── pubsub/           # <name>-pubsub: topics, per-worker registry, cross-worker fan-out [later]
│   └── grpc/             # <name>-grpc: gRPC over h2, prost codegen             [later]
├── examples/             # hello, app, upload, notes (sqlx), metrics and more; later ws-chat, sse-feed, grpc-greeter
├── tests/                # integration tests, smuggling suite; later Autobahn, h2spec
├── fuzz/                 # cargo-fuzz targets, one set per protocol crate
├── benches/              # criterion micro-benchmarks (parser, serializer)
├── benchmark/            # wrk scripts, comparison servers, all results in its README.md
└── docs/adr/             # architecture decision records
```

**Rules that keep it scalable**

- **Dependencies point one way.** `<name>` → `http`; `plugins` → `http`, never the other way round; `http` → `proto/*` → `core`, and `http` → `io`; separately `rt-*` → `io`, `core`. Protocol crates never import tokio or a backend; backends never import protocol crates. Enforce it in CI (for example with `cargo deny` bans or a dependency-graph check).
- **One protocol interface.** `http` implements the `ConnectionHandler` trait (`on_open`, `on_data`, `on_writable`, `on_wake`, `on_timeout`, `on_drain`, `on_close`) for each protocol. The trait is defined in `io`, next to `IoContext`, so `rt-*` can call a handler without depending on `http`. The connection's slab entry holds the active handler, so switching protocol on a live connection means swapping the handler.
- **Shared HTTP types.** `http` holds the request and response types used for both h1 and h2, so one router and one handler signature serve HTTP/1.1, HTTP/2 and gRPC.
- **Opt-in feature flags** on the `<name>` crate: `tls` (now on `http`), `uring`, `ws`, `sse`, `http2`, `grpc`. The default is HTTP/1.1 on tokio, so users only compile what they enable.
- **Each protocol owns its tests:** a fuzz target and a conformance suite per crate (byte-split tests for h1, Autobahn for ws, h2spec for h2).

**How each future protocol plugs in**

| Protocol | Entry point on a connection | New crates | Reuses |
| --- | --- | --- | --- |
| WebSocket | HTTP/1.1 `Upgrade: websocket`; `http` swaps the h1 handler for the ws handler on the same connection | `proto/ws`, `pubsub` | router, io, tls, timers, backpressure |
| SSE | A normal HTTP response with `content-type: text/event-stream`, streamed | `proto/sse` (encoder only) | h1 streaming response, backpressure, `pubsub` |
| HTTP/2 | ALPN `h2` on TLS, or the prior-knowledge preface on cleartext | `proto/h2` | `http` types and dispatch, router |
| gRPC | HTTP/2 requests with `content-type: application/grpc` | `grpc` | `proto/h2`, `http` types, router |

### M0 prototype results

Without a per-connection task, an idle keep-alive connection costs 65 B of userland memory instead of 953 B, at the same throughput, so this becomes the main design on Linux. Measured on 2026-12-16 with a throwaway prototype on a 2-core VM (8 GB RAM, Linux 6.18); the file-descriptor limit of 20k capped the largest run at 18k connections.

#### Memory per idle keep-alive connection (userland RSS growth ÷ connections)

| Variant | 5k connections | 18k connections |
| --- | --- | --- |
| hyper 1.x, tokio multi-thread, one task per connection | 10.8 KB | 10.8 KB |
| m0: one task per connection, shared read buffer | 969 B | 953 B |
| m0-notask: worker-owned epoll, one task per worker | 68 B | 65 B |

- m0-notask keeps only a 64-byte slab entry per connection: no Future, no task header, no tokio `ScheduledIo`.
- Kernel memory is about 3.8–4.5 KB per socket (slab growth in `TCP`, `sock_inode_cache`, `dentry`, `filp`, `eventpoll_epi`). At 1M connections that is about 4 GB in the kernel against about 65 MB in userland.
- mimalloc grew RSS in coarse steps (2.1 KB per connection at 5k, 1.2 KB at 18k); the numbers above use glibc malloc.

#### Throughput (server pinned to 1 core, 64 connections, mean of 3 interleaved runs)

| Variant | No pipelining | Pipelining 16 |
| --- | --- | --- |
| m0 | 341k req/s | 2.60M req/s |
| m0-notask | 339k req/s | 2.75M req/s |

The prototype only frames requests on `\r\n\r\n`: no header validation, no `Date` header, no bodies. An earlier single run against hyper (179k and 767k req/s) is not a fair comparison; that waits for the M1 parser.

#### Decisions

- **Linux:** each worker owns an epoll instance. Client sockets are registered there (edge-triggered); only the epoll fd is registered with tokio via `AsyncFd`. One task per worker drains events, and tokio libraries still run on the same thread.
- **macOS:** the same design with kqueue. **Windows:** no `AsyncFd`, so it falls back to one task per connection.
- **Timers** stay on the worker's timer wheel, since there is no per-connection task to hold a `Sleep`.

#### Bugs found and fixed in the prototype

- **Missing read-side backpressure.** With a slow reader the server kept reading and queuing responses (RSS 30 MB). Fix: stop reading above 64 KiB of queued output and resume below 16 KiB. After the fix: 200,000 of 200,000 responses delivered, RSS 2.8 MB.
- **Permanent `EPOLLOUT` registration** added an event per write and cost 5–12% throughput. Fix: register `EPOLLOUT` only while output is queued.
- Both lessons apply to the io\_uring backend in M6.

Prototype code shared in the chat: `m0.rs`, `m0_notask.rs`, `hyper_baseline.rs`, `loadgen.rs`, `measure.sh`.

Next step: turn `m0-notask` into the full Feed API server, keeping the zero-tasks-per-connection design. Requirements: Appendix A.

### Express layer prototype

The Express-style API adds about 4% more instructions per request than hand-written routing and no measurable cost on database routes; the Feed API written with it passes the same 56 functional tests. Built and measured on 2026-12-17 on the same 2-core VM as M0, with Postgres 16 on the same machine.

**What was built** (all in the prototype repository, `feed-prototype.zip` in the chat)

- A shared core library: `server` (connection core with a `Service` trait and a per-worker async factory), `http`, `db`, and `compat` (Node/Express behaviour: JS `Number()`, `express.json()`, Node JWT defaults).
- `express`: `App<S>`, `Req<S>`, `Res`/`Sent`, synchronous and async middleware, `on_error`, `:param` and `*wildcard` paths, non-strict trailing slash, `use_path` mounting.
- The Feed API twice on the same core: `feed` (hand-written `match`) and `feed-express`, plus an axum + deadpool baseline.

**Results**

| Measure | Hand-written (`feed`) | Express (`feed-express`) |
| --- | --- | --- |
| Functional tests | 56/56 | 56/56 |
| Instructions per request, DB-free routes (callgrind) | 4,147 | 4,333 (+4.5%) |
| Server CPU per request, mean over DB routes | 18.77 µs | 18.87 µs |
| Idle memory per connection (18k connections) | 82 B | 82 B |
| Throughput, DB routes | Postgres-bound; differences within ±3–5% run-to-run noise | same |

- Splitting the core into a library added about 300 instructions per request (3,851 before the split, +7.7%); the cause is not yet located.
- Moving the same per-request work into the Express layer costs about 170–190 instructions, a few tens of nanoseconds against 16–25 µs of CPU for a database request.

#### Reading request data

The core parses each request once and stores only offsets into one copied buffer; `Req` decodes a part only when the handler asks for it.

- **Core (`http::parse`):** httparse on the shared read buffer (32 headers, 16 KiB head), digits-only and consistent `Content-Length`, `Transfer-Encoding` → 411, body ≤ 1 MiB, keep-alive and `Expect: 100-continue`. The request is copied once into a `Box<[u8]>`; path, query, headers and body are spans into it.
- **Params:** matching records each parameter’s span in a fixed array of 8; `req.param(name)` percent-decodes on demand and borrows when there is no `%`.
- **Query:** `req.query(name)` scans the raw query string and decodes key and value (`+` is a space); no map is built.
- **Headers:** `req.header(name)` is a case-insensitive scan returning the first value; `req.header_all(name)` returns every value.
- **Body:** `req.body()` is the raw bytes. `json()` middleware behaves like `express.json()` (content type, empty body, `{`/`[` first, 415 for non-UTF-8 charsets) and stores the value for `req.body_json()`. `req.json::<T>()` reuses that value, so the body is parsed once. `urlencoded()` adds `req.form(name)` and `req.form_as::<T>()`.

```rust
let mut app = App::new(state);
app.use_(express::json(1 << 20));          // like express.json(), 413 above 1 MiB
app.use_(express::urlencoded(100 * 1024));  // like express.urlencoded()

#[derive(Deserialize)]
struct Ids { org: String, id: i64 }
#[derive(Deserialize)]
struct FeedQuery { limit: Option<i64> }
#[derive(Deserialize)]
struct NewPost { body: String }

async fn handler(req: Req<AppState>, res: Res) -> Result {
    let id = req.param("id");                                // Option<Cow<str>>, percent-decoded
    let ids: Ids = req.params_as()?;                          // typed; 400 "invalid params"
    let limit = req.query("limit");                          // Option<Cow<str>>
    let q: FeedQuery = req.query_as()?;                       // typed; unknown keys ignored; 400 "invalid query"
    let auth = req.header("authorization");                  // first value
    let accepts: Vec<&str> = req.header_all("accept").collect();
    let raw: &[u8] = req.body();                              // raw bytes
    let dynamic = req.body_json();                            // Option<&Value>, like Express req.body
    let post: NewPost = req.json()?;                          // typed, reuses json()'s value
    let name = req.form("name");                             // form field (urlencoded())
    res.json(&serde_json::json!({ "ok": true }))
}
```

Cost of the typed helpers, measured with callgrind as instructions per request including parse, routing, handler and response:

| Comparison | Manual | Helper | Difference |
| --- | --- | --- | --- |
| Typed JSON body | 11,713 (parsed twice) | 10,022 (`req.json()` reuses the value) | −14% |
| Route parameter | 3,329 (`param()` + `parse`) | 4,291 (`params_as`) | +29% |
| Query string | 3,113 (`query()` + `parse`) | 3,585 (`query_as`) | +15% |

#### Validation middleware

Validation lives next to the type and runs as synchronous middleware before the handler; the handler only reads the checked value with `req.valid::<T>()`. A failed check answers 400 on the fast path, without a task.

- `express::validate::<T>()` (JSON body), `validate_query::<T>()`, `validate_params::<T>()`: deserialize into `T`, run `T::validate`, store the result in `req.locals`.
- Two kinds of error: input that does not fit the type gives 400 `malformed JSON body` / `invalid query` / `invalid params`, replaceable with `.on_invalid(status, message)`; a failed rule gives that rule’s `message`.
- Checks run in tuple order: `(auth, validate_params::<P>(), handler)` checks the token before the id.
- With the `validator` feature, any `#[derive(validator::Validate)]` type works directly. Without it, implement `express::Validate` by hand (same usage).
- Helpers: `express::de::trim` trims strings while deserializing; `express::de::js_id` parses ids by JavaScript `Number()` rules (“1.0”, “0x10” valid; “abc”, “0”, “1.5” not).
- `req.valid::<T>()` looks values up by type, so use one type per source on a route. If the middleware is missing it answers 500 with a clear message instead of panicking.

**Body**

```rust
#[derive(Deserialize, validator::Validate)]
struct CreatePost {
    #[serde(deserialize_with = "express::de::trim")]
    #[validate(length(min = 1, message = "body is required"), custom(function = "max_500_utf16"))]
    body: String,
    #[serde(default)]
    #[validate(length(max = 5, message = "at most 5 tags"))]
    tags: Vec<String>,
}

// JavaScript `.length` counts UTF-16 code units; validator's `length` counts chars
fn max_500_utf16(s: &str) -> Result<(), validator::ValidationError> {
    if s.encode_utf16().count() > 500 {
        return Err(validator::ValidationError::new("too_long")
            .with_message("body must be at most 500 characters".into()));
    }
    Ok(())
}

app.use_(express::json(1 << 20));
app.post("/posts", (auth, express::validate::<CreatePost>(), create_post));

async fn create_post(req: Req<AppState>, res: Res) -> Result {
    let input = req.valid::<CreatePost>()?;                  // parsed, trimmed, checked
    let user = req.locals.get::<AuthUser>().unwrap();        // set by the auth middleware
    let (id, created_at) = req.state().db.insert_post(user.id, &input.body).await?;
    res.status(201).json(&serde_json::json!({ "id": id, "created_at": created_at, "tags": input.tags }))
}
```

**Query**

```rust
#[derive(Deserialize, Default, Serialize)]
#[serde(rename_all = "lowercase")]
enum Sort { #[default] New, Top }

fn default_limit() -> u32 { 20 }

#[derive(Deserialize, validator::Validate)]
struct ListQuery {
    #[serde(default = "default_limit")]
    #[validate(range(min = 1, max = 100, message = "limit must be between 1 and 100"))]
    limit: u32,
    #[validate(length(min = 1, max = 30, message = "tag must be 1-30 characters"))]
    tag: Option<String>,
    #[serde(default)]
    sort: Sort,                                              // ?sort=new|top, others -> 400 "invalid query"
}

app.get("/posts", (express::validate_query::<ListQuery>(), list_posts));

async fn list_posts(req: Req<AppState>, res: Res) -> Result {
    let q = req.valid::<ListQuery>()?;
    let rows = req.state().db.feed(q.limit as i64).await?;
    res.json(&rows_to_json(&rows, &q.sort))
}
```

**Route parameters**

```rust
#[derive(Deserialize, validator::Validate)]
struct PostParams {
    #[serde(deserialize_with = "express::de::js_id")]      // JS Number() rules, as in the Node reference
    id: i64,
}

app.get("/posts/:id", (express::validate_params::<PostParams>().on_invalid(400, "invalid post id"), get_post));

#[derive(Deserialize, validator::Validate)]
struct OrgPostParams {
    #[validate(length(min = 2, max = 20, message = "invalid org"))]
    org: String,
    #[validate(range(min = 1, message = "invalid post id"))]
    id: i64,
}

// params and query validated on the same route
app.get("/orgs/:org/posts/:id", (
    express::validate_params::<OrgPostParams>(),
    express::validate_query::<ListQuery>(),
    org_post,
));

async fn org_post(req: Req<AppState>, res: Res) -> Result {
    let p = req.valid::<OrgPostParams>()?;
    let q = req.valid::<ListQuery>()?;
    res.json(&serde_json::json!({ "org": p.org, "id": p.id, "limit": q.limit }))
}
```

| Request | Response |
| --- | --- |
| `GET /posts?limit=500` | 400 `limit must be between 1 and 100` |
| `GET /posts?sort=random` | 400 `invalid query` |
| `GET /posts/1.0`, `/posts/0x10` | 200, id 1 and 16 |
| `GET /posts/abc`, `/posts/0` | 400 `invalid post id` (from `on_invalid`) |
| `GET /orgs/a/posts/7` | 400 `invalid org` |
| `GET /orgs/acme/posts/x` | 400 `invalid params` |
| `POST /posts` with `{"body":"   "}` | 400 `body is required` |

[garde](https://docs.rs/garde) is the alternative to validator: its `length` rule has a `utf16` mode, so the 500-unit limit needs no custom function. A bridge like the validator one can be added if preferred.

#### Measurement method, open differences and next steps

On a shared VM, small differences measured by time are noise; instruction counts are the reliable signal. In time-based runs, CPU per request differed by 30–50% between builds and fell into two clusters across runs, while instruction counts differed by only 8–12%.

- Database routes are Postgres-bound on this machine, so req/s differences of ±3–5% between the API styles flip sign between rounds. The Express build looking faster in some rows was noise.
- Instruction counts come from `bench/instructions.sh` (callgrind, 30,000 DB-free requests: 400, 404, 401) and from `examples/express_micro.rs` for individual helpers.
- Background processes in this workspace (including Postgres) are stopped between chat turns; restart Postgres before each benchmark session.

**Open differences**

- With `json()` registered globally, a malformed body with a missing token answers 400 in the Express build and 401 in the hand-written one. Check where the Node reference registers `express.json()`.
- The 415 charset check exists only in the Express build.
- The Feed spec answers `{"body":5}` with “body is required”; a typed `body: String` answers “malformed JSON body”. Use `Option<serde_json::Value>` plus a custom check where that matters, so `feed-express` keeps `body_json()` for now.
- Global middleware does not run for unmatched paths (Express runs it).
- Query arrays and nested objects (`a[]=1`, `a[b]=1`) are not supported; `serde_urlencoded` is flat (`serde_qs` would add them).

**Next steps**

- [ ] Find the \~300 extra instructions per request from the core split (`callgrind_annotate`).
- [ ] A dedicated deserializer for `params_as` that reads the parameter spans directly, instead of building a form string.
- [x] `Res` headers and streaming.
- [x] ~~Decide the order of `json()` and auth~~: there is no `json()` middleware any more. A handler calls `req.json()`, so auth as a middleware always comes first.

### Milestone checklist

Milestones run in order from M0 to M6. io\_uring comes last and is only switched on once it clearly beats epoll in benchmarks.

#### M0. Foundations and the I/O layer

- [x] Create the Cargo workspace with `core` and `http` (shared lints, release profile).
- [x] CI on Linux for every crate: fmt, clippy, unit tests with coverage ≥ 95%, integration tests.
- [x] Add the `io` crate.
- [x] Add the `rt-tokio` crate: `Conn` (one socket and its buffers), `serve` and `serve_until` (the event loop of one worker), `bind` and `run` (several workers).
- [x] Add `Http1` to the `http` crate: the HTTP/1.1 connection loop on top of `IoContext`.
- [x] Add the route table to the `http` crate.
- [x] Add the `linet` crate (2026-12-31; in the root of the repository since 2027-01-01): the only one an application needs. `linet::listen(port, app)` and `Server` start the workers, stop on SIGINT and SIGTERM, and take TLS; the rest is re-exported. `App` stays in `http`.
- [x] CI on macOS, and Miri for `proto/h1` and `core` (2026-12-31).
- [ ] CI on Windows, once the event loop has a fallback for it.
- [x] Define the `IoContext`-style I/O trait: lend and return the read buffer, take and update the write buffer, readiness, stop/shutdown. Protocol code must not know which backend is underneath.
- [x] Define the `ConnectionHandler` trait in `io` now, even with only h1 behind it, so later protocols plug in without reworking the connection loop.
- [x] Workers: N threads, each with a tokio `current_thread` runtime + `LocalSet`, one SO\_REUSEPORT listener per worker. The first worker to fail ends `run`, which does not stop the others.
- [x] Event loop (Linux): move the feed prototype’s `server.rs` into `rt-tokio`. The worker owns a mio `Poll`, client sockets are registered through mio’s `Registry` (always edge-triggered), and only the poll fd goes to tokio via `AsyncFd`. One task per worker drains events.
- [x] Event loop (macOS): the same code, mio uses kqueue. The tests pass there.
- [ ] Event loop (Windows): fallback of one task per connection, as in `m0.rs`. Until then, linet needs Linux or macOS.
- [x] Fairness: cap the events handled per wake-up and `yield_now` so async handlers and tokio libraries on the same thread are not starved. Also only one read per connection and turn, so one client that never pauses cannot hold the thread.
- [x] Connection slab with generations (`GenSlab` + `Handle` in `core`).
- [x] The epoll token carries key + generation to reject stale events.
- [x] ~~Re-entrancy handled the ntex way~~: not needed. A handler gets `&mut dyn IoContext` for one call, so it cannot call into the loop again. What it asks for (another handler, a wake) is kept, and done after the call or in the next turn.
- [x] Reads: one shared read buffer per worker, drained until a short read or `WouldBlock` (edge-triggered; after a hang-up, until the end of stream). Only unparsed leftovers are copied into a small per-connection buffer.
- [x] Writes: write directly; allocate a buffer only after `WouldBlock`. Register `EPOLLOUT` only while output is queued.
- [x] Read-side backpressure: stop reading above 64 KiB of queued output, resume below 16 KiB (thresholds configurable).
- [ ] Rerun the memory test at 100k and 1M idle connections on a host with a higher file-descriptor limit, and add ntex (`tokio` and `neon-uring`) and uWS to the comparison.

#### M1. HTTP/1.1 parser and a fixed response

- [x] Sans-IO parser (`parse_head`): `httparse` with the header array on the stack. It starts over on more input, but the connection loop calls it again only when a line has ended, and the 32-header limit bounds how often.
- [x] Request line (`proto/h1`): token method, ASCII target, HTTP/1.0 and 1.1; one space between parts, no bare LF.
- [x] Header validation: token characters, no whitespace before `:`, reject obs-fold and control characters.
- [x] Response serializer, `Date` header cached per second, `Content-Length`.
- [x] Keep-alive, HTTP/1.0, `Connection: close`; pipelined requests answered in order, held back while the socket is full. A request with a body is refused (501, then close) until M2, so that its body is never read as the next request.
- [x] Byte-split tests at every position, first `cargo-fuzz` target (`fuzz/`; the same properties run as proptests in CI).
- [x] Plaintext benchmark (with and without pipelining) against hyper, actix, ntex (tokio backend) and uWS: `benchmark/helloworld.sh`, results in `benchmark/README.md`. On a laptop; repeat on dedicated hardware before quoting it.

#### M2. Bodies, limits and security

- [x] `Content-Length` bodies and a chunked decoder (`Chunked` in `proto/h1`: `httparse` reads the sizes and trailers, our checks are stricter). Extensions and trailers are checked, limited and dropped. A body is collected in memory, up to `Config::max_body`.
- [x] Request smuggling defences (`parse_head`): both CL and TE, more than one CL, or any TE other than exactly `chunked` all return 400. A missing `Host` in HTTP/1.1, a repeated one or an invalid one also returns 400.
- [x] Limits on head size, header count and body size, all in `Config`: 16 KiB, 100 headers (32 until 2027-01-01) and 1 MiB by default. The request line has no limit of its own: it counts towards the head, so a long one gets 431 and not 414.
- [x] `Expect: 100-continue`: answered once the head is accepted, unless a part of the body is already there. A body that is too long gets 413 instead.
- [x] Header-read timeout (slowloris), idle keep-alive timeout and body-read timeout, all on the worker's timer wheel (`DelayQueue` of `tokio-util`, one entry per connection). A handler asks with `IoContext::set_timeout`. A client that takes nothing of its answer for the idle timeout is cut off too.
- [x] Error responses 400, 408, 413 and 431, followed by a clean close.

#### M3. Framework API (Express style)

The primary API is Express-style: `app.get(path, handler)` and `(req, res, next)` middleware, chosen because it is clear, clean and makes porting from Node close to one-to-one. Typed helpers live on `Req`.

```rust
let server = express(|w: &mut WorkerCtx| async move {      // runs once per worker
    let mut app = App::with_state(Db::connect(&url, w.db_conns()).await?);
    app.use_(json(1 << 20));                                  // like express.json()

    app.get("/posts/:id", async |req, res| {
        let id = parse_id(req.param("id"))?;                   // percent-decoded
        Ok(match req.state().post(id).await? {
            Some(p) => res.json(&json!({ "post": p })),
            None => res.status(404).json(&json!({ "error": "post not found" })),
        })
    });
    app.use_path("/admin", admin());                          // like app.use("/admin", router)
    Ok(app)
});
server.workers(n).listen(3000);                           // built as `Server::new().workers(n).listen(addr, async || app)`

fn admin() -> Router<Db> {                                    // like express.Router()
    let mut admin = Router::new();
    admin.use_(auth);                                         // for the routes below
    admin.get("/stats", stats);
    admin
}

async fn auth(mut req: Req<Db>, res: Res, next: Next<Db>) -> Result<Sent, HttpError> {
    let user = verify_jwt(req.header("authorization"))?;      // error -> 401 via on_error
    req.locals.insert(user);                                  // like req.user = ...
    next.run(req, res).await
}
```

**Design rules**

- Middleware passes ownership (`Req`, `Res`, `Next` by value), so users never deal with `&mut` borrows across `.await` or higher-ranked lifetimes.
- `res.json()` and `res.send()` consume `res` and return a `Sent` token: sending twice does not compile, and neither does a handler that never sends, because it must return the token.
- Errors use `?` in handlers and middleware, plus one `app.on_error(...)` that maps errors to responses (Express’s `(err, req, res, next)`).
- Middleware for some routes goes on a `Router`, as in Express: `router.use_(auth)` is for the routes added after it. There is no `app.post(path, auth, handler)`: that needs a trait of our own for the handlers, and then Rust cannot infer the types of `async |req, res|`. The names are `use_`, because `use` is a keyword, and `use_path(prefix, router)`, because Rust has no overloading.
- State is `App<S>`, built once per worker; `req.state()` returns `&S` without a lookup. Per-request data goes in `req.locals`, a type map allocated only when used.
- Fast path: synchronous middleware `fn(&mut Req, Res) -> Result<Flow, HttpError>` (`Flow::Continue(res)` or `Flow::Respond(sent)`) for JWT, CORS and size limits, with no boxed future. It gets the `Res` to add headers. Handlers that finish on their first poll are answered inline, without a task.
- Express defaults built in: `:id` path syntax (translated to matchit), non-strict trailing slash, percent-decoded params, `json()` with a 100 KB default limit.
- `Req` is copied once from the shared read buffer, as in the Feed prototype. Typed helpers (`req.json::<T>()`, `req.param_as::<T>(name)`, `req.query_as::<T>()`) answer 400 on failure.

**Checklist**

- [x] Route table (`RouteTable` in `http`): `:param`, `*wildcard` at the end, one tree per method, `HEAD` falls back to `GET`, a `/` at the end makes no difference, except that a wildcard includes it. Unlike in Express, case matters and the order of registration does not: fixed text wins over `:param`, and routes with a wildcard come last. See `docs/adr/0005-matchit.md`.
- [x] `App<S>`, created once per worker in the closure given to `run`; `app.get/post/put/patch/delete/all(path, handler)`, and `app.on(method, path, handler)` for other methods.
- [x] `Router`, like `express.Router()`: its own routes and middleware, mounted with `app.use_path(prefix, router)`, also inside another router. Unlike in Express, its middleware does not run for a path under the prefix that has no route.
- [x] `Req`: `method`, `path` (also from an absolute-form target such as `GET http://a/b`), `param`, `query`, `header`, `body`, `state()`.
- [x] `Req`: `json::<T>()`, from the body. 400 if it does not fit, 415 if the `Content-Type` is not JSON: else a page of another site could send it without a CORS preflight.
- [x] `Req`: `header_all`, `query_as::<T>()`, `params_as::<T>()`, `form`/`form_as::<T>()`: 400 if a value does not fit, 415 if the body is not a form. No middleware is needed for them, nor for `json::<T>()`.
- [x] `Req`: `locals`, one value of each type.
- [x] `Res`: `status()`, `json()`, `send()`, `end()`. They return `Sent`, which holds the answer, and a handler must return it: so one that does not send fails to compile, and no `Drop` has to answer 500.
- [x] `Res`: `header()`. Unlike in Express, a second header with the same name does not replace the first, except for `Content-Type`. A name that is not valid panics, so the answer is 500; so does a header that only the server sets (`Content-Length`, `Transfer-Encoding`, `Connection`, `Date`). A value that is not valid is an error of its step instead (2027-01-01): a 500 that goes to `on_error`, because the value may come from a client. `header` returns no `Result`, which every handler would have to look at: `Headers` remembers it, and `check` is called where a step ends.
- [x] `Res`: streaming body, `res.stream(async |body| { body.write(..).await; Ok(()) })`, chunked. The handler returns its `Sent` at once and the body is written after it, so middleware and `on_error` work as before; with a `res.write()` as in Express, the head would be gone while middleware can still change the answer. The body gets its writer by reference, so it cannot leave it behind in a task that nobody stops.
  - Backpressure: the body is not polled while output is queued, and `write` waits if 16 KiB are left from earlier calls. Cork: what is written between two waits is one chunk.
  - An error or a panic closes the connection without the last chunk. HTTP/1.0 has no chunks: there the body ends with the connection.
  - `handler_timeout` ends with the `Sent`. A stream that writes nothing for `idle_timeout` is cut off.
  - [x] A `Content-Length` for a stream of a known length: `res.stream_sized(length, ...)`. What is too much is left out, and a wrong length closes the connection.
- [x] Errors: handlers and middleware return `Sent` or `Result<Sent, HttpError>`. `?` makes a 500 of any error, `HttpError::new(status, source)` another status. `app.on_error(|error, res| ...)` makes the answer, which keeps the headers that middleware had set, except for `Content-Type`. It gets no `Req`, because the handler has used it up. Without it, a 4xx shows its text to the client, a 5xx goes to stderr.
- [x] Middleware chain with ownership passing (`Next::run`) and the synchronous fast path; for every request (`use_`, `use_sync`), also without a route, and for the routes of a `Router` that are added after it. Unlike in Express, one of the app also runs for routes that were added before it.
- [x] `plugins` crate (`linet-plugins`, folder `plugins/`): optional middleware, not part of `http`. One crate with a module for each, using only the public API of `http`, so an application that does not depend on it pays nothing.
  - [x] `Cors`: also answers the preflight request. Only texts from its settings go into the answer, never what the client has sent.
  - [x] `Logger`: method, path, status and time of each request, given to a function of the application.
- [x] JWT guard, as an example: `examples/auth.rs`.
- [x] ~~`json()` and `urlencoded()` middleware~~: not needed, `req.json()` and `req.form_as()` do it where the value is used.
- [x] Validation: `valid(req.json()?)?` in `plugins`, for any type with `#[derive(validator::Validate)]`, and the same for `query_as`, `params_as` and `form_as`. See `docs/adr/0009-validator.md`. Instead of the middleware of the prototype (`validate::<T>()` and `req.valid::<T>()`), for the same reason as `req.json()` instead of `json()`: a handler checks the value where it uses it, and a route cannot have middleware of its own without a `Router`. `map_err` does what `.on_invalid(...)` did. No `de::js_id`: the challenge wants only digits now.
- [x] 204 and 304 semantics (no body, no `Content-Length`; `HEAD` done in M1).
- [x] A 404 of your own for unknown paths: `app.not_found(handler)` (2027-01-01), also for `OPTIONS *`. Before, it took `app.all("/*rest", handler)` and the same for `/`, which was easy to forget.
- [x] Handlers and middleware are `AsyncFn` (2026-12-31), so `async move |req, res|` can use variables from outside. One that captures nothing costs what it did before; one that does, about 50 instructions more per request, and so does each such middleware (callgrind: `/` 5,453 → 5,504, 16 at a time 2,567 → 2,617). What returns a middleware must say `impl AsyncFn(..)`: Rust does not take an `impl Fn(..) -> Future` for one.
- [x] Graceful shutdown (`linet_rt_tokio::serve_until`): stops accepting, answers the requests that have begun with `Connection: close`, and ends after the last connection or a timeout. A client that does not close its side holds it up for at most 5 s. Pipelined requests behind the one that has begun, and those still on the way, are not answered.
- [x] `catch_unwind` around handlers answers 500. With an `App`, a panic of a handler or a middleware is an error of its step (2027-01-01): so it goes to `on_error`, the answer keeps the headers of middleware, as those for CORS, `logger` sees it, and the connection goes on. It costs nothing that can be measured: `/` has 56,817 instructions before and 56,704 after, and 6,820 and 6,827 pipelined (`benchmark/instructions.py` on an M2, median of 3, ± 220). `Http1` still catches what an `App` cannot, such as a panic of `on_error`.
- [x] Less to write for what most handlers do (2027-01-01): `req.param_as::<T>(name)`, `app.group(prefix, |router| ..)`, which knows the type of the state, `linet::Result`, and `error.public_text()` for an `on_error` that hides the text of a 5xx.
- [x] `TestClient` (2027-01-01): sends requests to an `App` in a test without a port, through all of `Http1`. In `http`, because it needs nothing that is not there already; the plugins test themselves with it.
- [x] Async handlers on any tokio library, without a task: `IoContext::waker` and `ConnectionHandler::on_wake` lead from a waker back to the connection. One request per connection at a time, so pipelined answers stay in order.
- [x] `Upgrade` hook: `res.upgrade(protocol, handler)` answers 101, and the worker swaps the handler of the connection (`IoContext::upgrade`). The new one gets the bytes behind the request, no timeout of the old one, and the stop of the server also if that came first. `req.wants_upgrade(protocol)` tells if the client asked for it.
- [x] Acceptance: the Feed API on this API (`examples/feed-api`).
  - [x] The 42 checks of the challenge pass, with 1 and with 4 workers (2026-12-29, b1f40be). The 56 tests of the prototype are lost with it. 91 more requests (tokens, ids, bodies) were also sent to the reference server in Node: 6 answers differ, none of which `test.sh` checks, see `examples/feed-api/README.md`.
  - [x] CPU per request of a route with the database within ±5% of the same route written with a `match` on `Http1` (`src/bin/by_hand.rs`). Until 2026-12-30 this was the limit for errors without the database too, which is out of reach, as explained below the table. Instructions of the whole process from `examples/feed-api/cpu.py` on an M2, 2026-12-29:

    | Request | By hand | `App` | |
    | --- | --- | --- | --- |
    | `GET /posts/1`, from the database | 136,806 | 141,195 | +3.2% |
    | Unknown path, 404 | 7,818 | 9,348 | +20% |
    | No token, 401 | 8,532 | 9,932 | +16% |
    | `GET /posts/abc`, 400 | 8,010 | 10,700 | +34% |
    | Valid token, but no valid id, 400 | 23,730 | 27,725 | +17% |

    So the route with the database is within the limit, and errors without it are not: 1,400 to 4,000 instructions more. The last optimizations made both faster (`App` 200 to 750 instructions, by hand about 600), so the percentages did not fall. The search of the route and the box of the handler alone are about 600 instructions, and 5% of the small errors by hand is only 400: for those the limit is out of reach with a route table and handlers of any type. Where the rest goes is in the list of optimizations above. The Feed API also listens on two ports, which the other version does not.
  - [x] Compared with other servers of the same API (2026-12-30): `benchmark/feed_api.sh`, results in `benchmark/README.md`.

#### M4. TLS and operations

- [ ] TLS with rustls (`docs/adr/0011-rustls.md`), as a handler around the one of HTTP, so `rt-tokio` does not change:
  - [x] HTTPS with one certificate, the unbuffered API, ALPN `http/1.1`: `Tls`, behind the feature `tls`.
  - [x] Session tickets.
  - [ ] Several certificates (SNI), once an application needs them. Until then: `Tls::new` with a `cert_resolver`.
  - [x] Benchmark: requests per second, and memory per idle connection, compared with no TLS. Results in `benchmark/README.md`.
  - [ ] ALPN `h2`, once there is HTTP/2: `Tls` then has to choose between two handlers after the handshake.
- [x] Hooks for metrics and tracing: `AcceptPolicy`, `WorkerStats`, `logger`, `slow_polls` and `examples/metrics.rs`. A span for each request is a middleware of three lines: see `plugins/README.md`.
- [x] Configuration: `bind` takes the number of workers, `bind_with` also the backlog, and `Config` the limits and timeouts.
- [x] One way to add plugins (2027-01-02): `app.use_plugin(..)`, for everything in `linet-plugins` and for plugins of an application. `Plugin` has a single method, `install`, which gets the `App`: so nothing of a plugin runs for a request but what it adds there. Limits for clients belong to the `App` too, with `App::accept_policy` in place of `Server::accept_policy` (2027-01-01). Who puts a server together by hand has to take them with `take_accept_policies`, or `into_http1` panics: limits that nobody asks must not look as if they worked. Without a plugin, `hello` takes as many instructions as before: 57,506 and 57,499 per request, 134,357 and 134,161 per new connection, only pipelined ones 1.6% more (6,885 and 6,993).
- [x] The address of the client (2027-01-01): `req.ip()`, with the plugin `ClientIp` since 2027-01-02. The connection of HTTP asks `IoContext::peer_ip` once, in `on_open`, and keeps the address: 16 bytes, and a `getpeername` per connection. Without the plugin a connection has no room for it, as `Conn` has a type parameter for that: 209 B per idle connection instead of 225 (30000 of them, median of 3). It makes no difference for the CPU per request: 1659 ns with and without the plugin for an `App`, and 1657 ns before, when the worker kept the address (64 connections of `wrk`, median of 6).
- [x] `listen` takes clients of IPv4 and IPv6 (2027-01-01): `[::]` with one socket for both, and `0.0.0.0` if the system has no IPv6. The worker turns `::ffff:1.2.3.4` into `1.2.3.4`, or no list of addresses in an `AcceptPolicy` would match. Of a name, the first address for IPv4 is used, as in Go: so `localhost` is `127.0.0.1`.
- [x] Documentation and examples: `hello`, `upload` (files), `notes` (JSON and a database with sqlx), `metrics`, and the README.

#### M5. Hardening and release 0.1

- [ ] Nightly fuzzing in CI: `.github/workflows/fuzz.yml` (added 2026-12-31, first run pending) has an hour per target, and each night goes on with the corpus of the last one. 24 hours at a time need a machine of our own: GitHub stops a job after 6.
- [x] Complete smuggling test suite: see "Correctness and security" below.
- [x] Sanitizer runs over the `unsafe` code: AddressSanitizer is a CI step (2026-12-31).
- [ ] Load test with 1M idle connections; a 24-hour soak with stable RSS and no leaks.
- [ ] Release 0.1 (tokio backend only).

#### M6. io\_uring backend (Linux, optional)

- [ ] One ring driver per worker, set up with ntex's chain: `COOP_TASKRUN` + `SINGLE_ISSUER` + `DEFER_TASKRUN` → `SINGLE_ISSUER` → plain ring. Probe opcodes at startup.
- [ ] Embed in tokio `current_thread`: register an eventfd with the ring, wait on it with `AsyncFd`, and drain CQEs in one task. tokio libraries keep running on the same thread.
- [ ] Operation slab with `user_data` as the slab index; at most 1 recv and 1 send in flight per connection.
- [ ] Recv that holds no buffer for idle connections: prefer a provided buffer ring with multishot recv. If the kernel lacks it, use multishot poll and then read into the shared buffer. Check the minimum kernel version for each feature.
- [ ] Vectored sends (`sendmsg`/`writev`); `SendZc` for large payloads (ntex uses a 1536-byte threshold; tune by benchmark).
- [ ] Watch for `POLLRDHUP`; cancel with `AsyncCancel` plus reissue flags; close the fd with io\_uring's close op; free the slot once both sides have dropped.
- [ ] Runtime detection: if `io_uring_setup` returns `EPERM`/`ENOSYS` (seccomp, the `io_uring_disabled` sysctl), fall back to tokio epoll and log the backend in use.
- [ ] The full test suite runs on both backends. Benchmark epoll against io\_uring; keep io\_uring off by default until it wins clearly.

#### After 0.1: new protocols

- [ ] WebSocket: `proto/ws` (frame codec, handshake, permessage-deflate) + `pubsub`; Autobahn suite in CI.
- [ ] SSE: `proto/sse` encoder on top of the M3 streaming response, fed by `pubsub`.
- [ ] HTTP/2: `proto/h2` (frames, HPACK, flow control, or a wrapper around the `h2` crate), selected by ALPN or the cleartext preface; h2spec in CI.
- [ ] gRPC: `grpc` crate on top of `proto/h2`, prost codegen, unary and streaming calls.

### Testing and benchmarks

A milestone is done only when every item below passes on every backend that exists at that point.

#### Correctness and security

- [x] The key invariant: split the same request at every byte position and feed it piece by piece; the result must match feeding it whole.
- [x] ~~Differential tests against `httparse`~~: it is the parser now.
- [x] Fuzzing with `cargo-fuzz`: `h1_head` and `h1_chunked` for the parsers, `h1_connection` for the whole loop (read → parse → respond). The last one checks that the answers depend neither on how the bytes arrive nor on whether the handler waits; 165,000 inputs in 45 s on 2026-12-31 found nothing, and a proptest does the same in CI.
- [x] Smuggling suite, as unit tests: conflicting CL/TE (`finds_the_body`), folded headers and unusual whitespace (`smuggling_tricks_are_refused`), oversized chunk sizes (`invalid_bodies`, `the_limit_counts_all_chunks`), and that the connection closes after it (`refused_requests_close_the_connection`).
- [x] Lifecycle tests: client disconnects mid-request (`a_handler_is_dropped_with_its_connection`, `vanished_client_is_closed`), half-closed peer (`a_client_that_finished_sending_still_gets_the_answer`), handler panic (`a_panic_ends_only_its_own_connection`), graceful shutdown with requests in flight (`a_stopping_server_finishes_its_requests_and_closes_the_rest`).

#### Performance

- [x] Throughput: `wrk`, plaintext, with pipelining (16) and without; p50 and p99 latency without it (`benchmark/helloworld.sh`; `wrk` measures them wrongly with pipelining).
- [ ] Memory: 100k and 1M idle keep-alive connections, RSS divided by connection count. Report kernel memory (socket buffers) separately from userland.
- [ ] Same machine and same sysctl (`somaxconn`, `tcp_rmem`/`tcp_wmem`, `ulimit -n`) for every run.
- [ ] Fixed comparison set: hyper, actix, ntex (`tokio` and `neon-uring`), uWS C++.
- [x] Results are stored in the repo (`benchmark/README.md`), with the date, versions and limits.
- [x] Instruction count per request with callgrind on DB-free routes in CI (`benchmark/instructions.py`); the reliable regression signal on shared machines. The result is shown for each pull request, but does not fail one.
- [ ] Time-based comparisons: median of at least 5 runs with rotated order, on dedicated hardware with Postgres on its own machine.

#### Backend matrix

- [ ] All tests run on tokio (Linux, macOS, Windows) and io\_uring (Linux).
- [ ] A CI job runs the io\_uring build inside a container with the default seccomp profile to prove the epoll fallback works.

### Risks and mitigations

The biggest risks are bugs in the HTTP parsing and the complexity of io\_uring. Both have safeguards that must pass before release.

| Risk | Impact | Mitigation |
| --- | --- | --- |
| Parser bugs in conformance or request smuggling | Security holes when deployed behind a proxy | `httparse`, fuzzing of our stricter checks and of the chunked decoder, smuggling suite (M1, M2, M5) |
| tokio task overhead blocks the memory target | Cannot reach under 1 KB per connection | Resolved by the M0 prototype (65 B per idle connection): worker-owned epoll registered via `AsyncFd` in one task per worker |
| `unsafe` and re-entrancy in the slab and shared buffer | Undefined behaviour, hard-to-reproduce crashes | Keep `unsafe` in small modules, Miri for pure logic, sanitizers in CI, take/put state pattern with a deferred queue |
| io\_uring blocked or disabled (Docker's default seccomp, the `io_uring_disabled` sysctl, security policies) | The framework fails inside containers | Fall back to epoll when `io_uring_setup` fails; io\_uring off by default |
| Cancellation or buffer-lifetime bugs with io\_uring | Use-after-free, leaked fds | Follow ntex's cancel/reissue and two-sided drop patterns; test mid-request disconnects on the io\_uring backend |
| Scope creep (HTTP/2, WebSocket, middleware) | Delays 0.1 | Out of scope until M5 is done; only the `Upgrade` hook, `ConnectionHandler` trait and crate layout are prepared |
| Users need `http` crate types or tower | Hard to integrate with existing crates | After 0.1, add an adapter to `http::Request`/tower, outside the fast path |

### References

- [ntex (GitHub)](https://github.com/ntex-rs/ntex) and [ntex 4.7.0 on docs.rs](https://docs.rs/crate/ntex/4.7.0): runtime selection, feature flags
- [ntex-net: io\_uring backend, stream.rs](https://docs.rs/crate/ntex-net/3.10.0/source/src/uring/stream.rs)
- [ntex-net: tokio backend, io\_impl.rs](https://docs.rs/crate/ntex-net/3.10.0/source/src/tokio/io_impl.rs)
- [ntex-neon: io\_uring driver, iour.rs](https://docs.rs/crate/ntex-neon/0.2.2/source/src/driver/iour.rs)
- [tokio-uring](https://github.com/tokio-rs/tokio-uring): an io\_uring driver running alongside the tokio runtime
- [uWebSockets](https://github.com/uNetworking/uWebSockets) and [uWebSockets.js](https://github.com/uNetworking/uWebSockets.js/): the reference model
- [io\_uring (Wikipedia)](https://en.wikipedia.org/wiki/Io_uring) and [Phoronix: Google restricting io\_uring](https://mail.phoronix.com/news/Google-Restricting-IO_uring): security risk and seccomp
- [hyper](https://github.com/hyperium/hyper): comparison baseline

---

## 4. Minimal server in 7 steps

Seven standalone files; each adds one idea to the previous one. Step 7 is the full minimal server.
Every step has automated checks in `check.py`.

```sh
cargo build --release
ulimit -n 8192
python3 check.py 3              # one step (starts and stops the binary itself; port 8080 must be free)
python3 check.py all            # every step
diff src/step5.rs src/step6.rs  # exactly what a step adds
```

For each step: read the comment at the top of the file, read the diff, tick the checklist, run the checks,
try the manual commands, answer the self-check question.

| Step | Adds | Lines |
| --- | --- | --- |
| 1 | mio basics | 77 |
| 2 | Echo; partial writes | 93 |
| 3 | Output buffer, backpressure, `drive` | 143 |
| 4 | HTTP/1.1 | 262 |
| 5 | mio inside tokio | 314 |
| 6 | Async handlers | 372 |
| 7 | One worker per core | 393 |

### Step 1. mio basics

Accept connections and notice data and closes with nothing but mio (`poll(.., None)` blocks the thread).
New: `Poll`, `register`, `Token`, `Events`, accept and read until `WouldBlock`, `Slab`, `read` = 0 means closed.

- [ ] Listener has its own token (`usize::MAX`); clients use their slab key.
- [ ] `accept` loops until `WouldBlock`: one event can stand for many connections.
- [ ] Reads loop until `WouldBlock`; `Ok(0)` removes and deregisters the connection.

Test: `open_and_close` — 3 connections → 3 `open` lines, 5 bytes → `data ... 5 bytes`, 3 `close` lines ending in `(0 open)`.
Manual: `nc 127.0.0.1 8080`. Self-check: why must `accept` and `read` loop until `WouldBlock`?

### Step 2. Echo and the partial-write problem

Write back what was read. A non-blocking `write` may take only part of the data; this step drops the rest
on purpose and logs `lost ... bytes`.

- [ ] `write_some` returns how many bytes the kernel took.
- [ ] You can explain when `write` returns `WouldBlock`.

Test: `echo_small`. Manual: `head -c 20000000 /dev/urandom | nc -q1 127.0.0.1 8080 | wc -c` prints less than 20000000.
Self-check: why can the server not just wait until `write` succeeds?

### Step 3. Output buffer and backpressure

New: `Conn { out, want_write, close_after }`; one `drive(key)` per event; `WRITABLE` only while `out` is not
empty; reading pauses above `WRITE_HIGH`; owed bytes are still sent after the peer half-closes.

**Edge-triggered trap** (found by the tests): if reading stopped at the limit rather than at `WouldBlock` and
the flush then empties `out`, nothing reports the bytes still waiting in the kernel and the connection hangs.
`drive` loops: read, flush, read again when the limit is gone.

- [ ] Unwritten bytes stay in `out`; `flush` drains only what was written.
- [ ] `WRITABLE` is on only while `out` is not empty.
- [ ] Reading pauses at `WRITE_HIGH` and resumes in the same `drive` call when room appears.
- [ ] Idle connections give back their buffers.

Tests: `echo_small`; `echo_big_slow_reader` (20 MB, reader starts 1 s late, SHA-256 equal, RSS < 20 MB);
`many_idle` (1000 idle connections). Self-check: remove the outer `loop` in `drive`; which check hangs and why?

### Step 4. HTTP/1.1

New: `inbuf` until a whole request is there; httparse (32 headers on the stack); `Content-Length` bodies;
pipelined answers in order; keep-alive rules (1.1 / 1.0); `eof` kept apart from `close_after`;
400 / 413 / 431 / 501; `TCP_NODELAY`.

- [ ] Split requests are answered once complete; `inbuf.drain` once per call.
- [ ] Chunked and conflicting `Content-Length` are refused, not guessed (request smuggling).
- [ ] A request followed by a half-close still gets its answer.

Tests: `get_root`, `not_found`, `post_echo` (30 KB), `pipelined`, `split_request` (7 bytes at a time),
`connection_close`, `http10`, `half_close`, `bad_requests` (400/501/413/413/400/431 + close), `many_clients`
(50 × 20). Manual: `curl -i 127.0.0.1:8080/`, `curl -i -d hello 127.0.0.1:8080/echo`.

### Step 5. mio inside tokio

New: `current_thread` + `LocalSet`; `AsyncFd` on the Poll fd (wrapped in `PollFd`); `afd.readable().await`,
`poll(.., ZERO)` until drained, `clear_ready`; `registry().try_clone()`; `Server` in `Rc<RefCell<..>>`,
borrowed per event, never across `await`; `yield_now` after `EVENTS_CAP`; a stats task.

- [ ] The only wait is `afd.readable().await`.
- [ ] `borrow_mut()` is dropped before every `await`.
- [ ] `clear_ready` only after a short batch.

Tests: all of step 4, `stats_task`, `idle_cpu` (≤ 5 CPU ticks per idle second).
Self-check: what if the loop held `borrow_mut()` across `afd.readable().await`?

### Step 6. Async handlers

New: `handle` returns `Pin<Box<dyn Future<Output = Response>>>` owning its data; `/slow` sleeps 50 ms; poll once
with `Waker::noop()`: `Ready` → inline, `Pending` → `spawn_local` + `busy`; `complete(key, generation, ..)`;
`Server.me` is a `Weak`; no close while `busy`; stats count spawned tasks.

- [ ] `GET /` spawns no task; each `/slow` spawns one.
- [ ] Answers stay in order when a slow request comes first.
- [ ] A task whose connection is gone drops its answer.

Tests: all of step 5, `slow`, `pipelined_slow_first`, `concurrent_slow` (200 in < 1.5 s),
`inline_without_task` (100 × `/` → 0 tasks, 5 × `/slow` → 5), `disconnect_during_slow`.
Self-check: why is polling with a no-op waker safe here?

### Step 7. One worker per core

New: one thread per core, each with the step-6 worker and its own `SO_REUSEPORT` listener on `0.0.0.0:8080`.

- [ ] Workers share no state.

Tests: all of step 6, `workers_share_load` (40 connections spread over workers; measured 20 / 20).
Self-check: how many cores does one keep-alive connection use, and why?

---

## Appendix A. Task: turn m0-notask into the full Feed API

**Out of date** (2026-12-29): `examples/feed-api` does this on the framework, and passes the 42 checks. The
challenge has changed since this was written, and its `SPEC.md` counts. Now an id has only digits (no `Number()`),
`sub` is a string, the 500 characters are code points and not UTF-16 units, the reference uses
Fastify, not Express, and the server listens on two ports. The rest stays for its lists of cases to test.

The next step after M0 turns the `m0-notask` prototype into the Feed API server defined by the [million-users-challenge SPEC](https://github.com/arjaythedev/million-users-challenge), keeping the zero-tasks-per-connection design. It is done when all 42 checks of `test/test.sh` pass, with responses byte-identical to the golden files.

**Open question:** the task text received ends mid-sentence in section D ("Each worker opens `ceil(DB_POOL / workers)` long-lived connections on its"). The rest of section D, and any later sections, still need to be added.

### Context

`m0-notask` is currently a "Hello, World!" server: each worker is a single-threaded tokio runtime, a raw libc epoll is nested into tokio through `AsyncFd`, every connection is a struct in a `Slab`, sockets are read through one shared buffer (edge-triggered), and each thread has its own `SO_REUSEPORT` listener.

If the `bench-axum-actix` repo is available, `mio-opt/` (`src/main.rs` + `src/db.rs`) is a reference that already passes 42/42. Use it as the source of truth for business behavior; keep m0's low-level design.

### A. Keep m0's strengths

1. epoll token = `(generation << 32) | slab_key`; drop events whose generation does not match.
2. Parse directly from the shared receive buffer; copy only an incomplete request into `partial` (`Option<Vec<u8>>`).
3. Batch every response that can be produced synchronously (parse errors, 404, 400, 401…) into `scratch` and write it with one syscall.
4. Backpressure: stop reading when `out` > 64 KiB, resume below 16 KiB. Register `EPOLLOUT` only while `out` is non-empty.
5. Leave the `epoll_wait(…, 0)` drain loop when `n < MAX_EVENTS`; check `EPOLLERR`.
6. N workers = `available_parallelism()` (must respect the container's cpuset), one `SO_REUSEPORT` listener per worker. An idle connection must own no heap memory (`partial`/`out` = `None`).

### B. Add: enough HTTP/1.1

- Parse headers with `httparse` (max 32 headers; header block ≤ 16 KiB, otherwise 431 and close).
- Bodies via `Content-Length`, max 1 MiB (larger → 413). `Transfer-Encoding` → 411. On `Expect: 100-continue` with the body not yet received, send `HTTP/1.1 100 Continue\r\n\r\n` once.
- Header names are case-insensitive. Keep-alive: HTTP/1.1 keeps the connection unless `Connection: close`; HTTP/1.0 keeps it only with `Connection: keep-alive`.
- Strip the query string from the path before routing.
- Response headers: `content-type: application/json; charset=utf-8`, `content-length`, plus `connection: close` when the connection will be closed.
- No TLS, HTTP/2 or chunked bodies.
- Malformed input must only ever lead to an error response or a closed connection, never a panic.

### C. Add: the API (identical to the Node reference)

Routes (a wrong method on an existing path → 404 `{"error":"not found"}`):

- `GET /health` → 200 `{"status":"ok","db":"ok","uptime_s":N}` (N = seconds since start, rounded). If Postgres fails → 503 `{"status":"degraded","db":"unreachable","error":"…"}`.
- `GET /feed` → 200 `{"posts":[…]}` with the 20 newest posts.
- `GET /posts/{id}` → 200 `{"post":{…}}`.
- `POST /posts` (JWT required) → 201 `{"post":{…,"like_count":0}}`.
- `POST /posts/{id}/like` (JWT required; check auth first, then the id) → 201 for a new like, 200 if already liked: `{"liked":true,"already_liked":bool,"post_id":id}`.
- An empty id segment, or one containing `/` → 404.

A post in JSON, with exactly this key order: `{"id":…, "body":…, "created_at":"2025-12-31T23:59:19.409Z", "author":…, "like_count":…}`.

Error bodies are always `{"error":"…"}`, and the messages must match character for character:

| Status | Message |
| --- | --- |
| 404 | not found |
| 400 | invalid post id |
| 404 | post not found |
| 401 | missing bearer token |
| 401 | invalid or expired token |
| 401 | invalid token payload |
| 400 | malformed JSON body |
| 400 | body is required |
| 400 | body must be at most 500 characters |
| 500 | internal server error |

Validation rules:

- An id is valid by JavaScript `Number(s)` semantics: trim, parse as a float, must be finite, > 0, no fractional part. So "1.0" is valid; "abc", "0", "-1" and "1.5" are not.
- JWT: HS256 with `JWT_SECRET` (`jsonwebtoken` crate), header `Authorization: Bearer <token>`. `sub` is a string or number that is a valid id by the rule above; `username` must be a string.
- Body reading like `express.json()`: if the content type is not `application/json`, or the body is empty, there is no body. Otherwise the first non-whitespace byte must be `{` or `[`, else "malformed JSON body". Take `body` as a string and trim it. Empty → "body is required". Length is counted in UTF-16 units (`encode_utf16().count()`); over 500 → "body must be at most 500 characters".
- Liking a post that does not exist: Postgres error 23503 (foreign\_key\_violation) → 404 "post not found".

### D. Add: Postgres (the biggest performance lever)

- Use `tokio-postgres`. Do not use a pool such as deadpool or SQLx: they hand each connection to one request at a time, which removes pipelining.
- Each worker opens `ceil(DB_POOL / workers)` long-lived connections on its … (the task text ends here; see the open question above).

### Review of the task spec

The spec is precise and testable, and section A matches what the M0 prototype measured. Three gaps and several Node-compatibility traps need closing before implementation starts.

**Strengths**

- Section A keeps every lesson from the prototype: generation tokens, parsing on the shared buffer, 64/16 KiB backpressure, `EPOLLOUT` only while needed, no heap for idle connections.
- `tokio-postgres` without a pool is the right call: one `Client` pipelines concurrent queries, and per-worker connections avoid cross-thread coordination.
- Error messages, JSON key order and UTF-16 length counting are pinned down exactly, which is where golden-file diffs usually fail.
- Behavioural details are explicit: auth before id on like, Postgres 23503 → 404 "post not found".

**Gaps**

1. **Response order under pipelining.** A3 (batch every synchronous response) sends a 404 for a second pipelined request before the DB result of the first, which breaks HTTP/1.1 ordering. Fix: one request in flight per connection (the `busy` flag in mio-opt), or an ordered slot queue allocated only while requests are pending.
2. **The async path back to the connection is not specified.** Use a `spawn_local` task per in-flight DB request that returns its result by slab key + generation and is dropped if the connection closed. Also cap in-flight work per connection, and cap events per wake-up with `yield_now`: A5 drains without a budget, which starves the tokio-postgres tasks on the same thread under load.
3. **Section D is truncated.** Missing: how queries are spread over a worker's connections, prepared statements, reconnect behaviour (affects the 503 on `/health`), and timeouts.

**Node-compatibility traps** (library defaults as understood; verify each against the reference with a golden test)

| Area | Node / Express | Rust as usually written | Action |
| --- | --- | --- | --- |
| JWT expiry leeway | 0 s | 60 s (`jsonwebtoken` `Validation` default) | Set `leeway = 0` |
| JWT `exp` claim | Optional | Required by default | Clear `required_spec_claims` |
| JWT `nbf` claim | Checked when present | Not checked by default | Set `validate_nbf = true` |
| `Bearer` prefix | Depends on the reference's check | `strip_prefix("Bearer ")` is case-sensitive | Match the reference exactly |
| Route parameters | Percent-decoded (`req.params`) | Not decoded | Decode the id segment |
| `Number(s)` | Accepts `0x10`, `0b11`, `0o7`; trims `﻿` | `f64::parse` rejects them | Mirror JS or confirm expected statuses |
| Very large ids (`1e20`) | Valid id, then likely a DB error | `as i64` saturates, giving 404 | Confirm the expected status |
| `express.json()` size limit | 100 KB unless configured | Spec says 1 MiB | Confirm the reference configuration |
| `body` not a string | Not specified | Treated as missing | Confirm the expected error |
| Extra response headers | Express adds `Date`, `X-Powered-By`, `ETag` | Not sent | Confirm golden files compare bodies only |

### Review of the mio-opt reference code

Reuse the business layer and the per-request async bridge from mio-opt; rebuild its event loop on m0-notask's worker model and fix the issues below. Reviewed: `src/main.rs`. Not yet reviewed: `src/db.rs`, which holds the Postgres pipelining, the biggest performance lever.

**Keep**

- The whole application layer: `App`, `handle()`, the route handlers, `AppError` with the exact messages, `json_body()` emulating `express.json()`, UTF-16 length counting, auth before id in `like_post`, `DbError::ForeignKey` → "post not found".
- The `busy` flag: one request in flight per connection, the next one parsed only after the previous response. This closes the ordering gap simply.
- The async bridge: `spawn_local` per request, result delivered through `respond(key, generation, …)` with a generation check.
- mio's `Poll` nested into tokio through `AsyncFd`: same trick as m0-notask, but portable to macOS (kqueue) and with less `unsafe`.
- Write path: `respond` → `flush` → `WRITABLE` only while `out` is non-empty; `pending` and `out` freed when empty.

**Fix (most severe first)**

1. **Timer wheel grows with request rate.** Every `respond` calls `arm_timer`, and entries are only removed after 120 s; at 100k req/s that is about 12 million entries (about 190 MB). Arm once per connection; when due, re-arm at `last_active + KEEPALIVE` if the connection was active.
2. **Single thread.** No `SO_REUSEPORT` (`listen()` never calls `set_reuse_port`); it only warns about unused CPUs. Use N workers, each with its own `App` and `Db` holding `ceil(DB_POOL / workers)` connections.
3. **No read-side backpressure while busy.** `on_readable` keeps appending to `pending` and closes the connection past `MAX_HEAD + MAX_BODY`, so a client pipelining valid requests can be cut off, and each busy connection can hold about 1 MiB. Stop reading once a full request is buffered while busy; read again after responding (edge-triggered).
4. **No event budget.** The poll loop drains until empty without yielding, starving the tokio-postgres tasks on the same thread; the extra empty poll also costs a syscall per round. Stop when `n < capacity` and yield after a fixed number of events.
5. **Node mismatches:** default JWT validation (60 s leeway, `exp` required), case-sensitive ` Bearer  `, no percent-decoding, `n as i64` saturating for huge ids, conflicting `Content-Length` headers not rejected and `+5` accepted as a length.
6. **`gzip_body` can `panic!`**, which breaks the never-panic rule. Fall back to an uncompressed response on error.
7. **Every read is copied into `pending`** instead of parsing on `rbuf`. The gain from fixing this is small here, because requests that go to the DB need an owned `Req` anyway; the main win is no `pending` allocation per read and lower idle memory.

**Merge plan**

| From mio-opt | From m0-notask | New or fixed |
| --- | --- | --- |
| `App`, `handle()`, handlers, `AppError`, `json_body`, `auth`, `db.rs` | N workers + `SO_REUSEPORT`, parsing on the shared buffer, 64/16 KiB backpressure | Timer wheel armed once per connection |
| `busy` flag + `spawn_local` + `respond(key, generation)` | Leave the drain loop when `n < MAX_EVENTS` | Stop reading while busy; event budget + `yield_now` |
| mio nested into tokio via `AsyncFd`, `want_write` | Generation in the token | Node-compatible JWT, percent-decoding, conflicting `Content-Length` rejected, no `panic!` |

### Checklist: implementation

Work in `examples/feed-api` so application code stays out of the framework crates. Each step ends with `test/test.sh` still at 42/42, so a regression points at one step.

- [ ] **Baseline:** copy mio-opt (`main.rs`, `db.rs`) unchanged into `examples/feed-api`, confirm 42/42, and record a benchmark run. Every later step is compared to this commit.
- [ ] **Workers:** N = `available_parallelism()` (respects the container cpuset), one `SO_REUSEPORT` listener per worker, an `App` + `Db` per worker with `ceil(DB_POOL / workers)` connections.
- [ ] **Event loop:** mio `Poll` nested into tokio via `AsyncFd`; leave the drain loop when `n < capacity`; handle at most a fixed number of events (start at 256) per wake-up, then `yield_now`.
- [ ] **Reads:** parse on the shared `rbuf`; copy only an incomplete request into `pending`; while `busy`, stop reading once a full request is buffered and read again after responding.
- [ ] **Requests:** one in flight per connection (`busy`); `spawn_local` per DB request; deliver through `respond(key, generation)`; drop the result if the connection is gone.
- [ ] **Writes:** stop reading above 64 KiB queued and resume below 16 KiB; `WRITABLE` only while `out` is non-empty; free `out` and `pending` when empty.
- [ ] **Timer wheel:** one entry per connection; when due, close if idle for `KEEPALIVE_S`, otherwise re-arm at `last_active + KEEPALIVE_S`.
- [ ] **HTTP hardening:** reject conflicting `Content-Length` headers (400); digits-only lengths; 431, 413 and 411 paths; `100 Continue` sent once; no `panic!` anywhere on a request path (including gzip).
- [ ] **Node compatibility:** JWT validation (leeway 0, `exp` optional, `nbf` checked), `Bearer` matching as in the reference, percent-decoded id segment, `Number()` semantics, `express.json()` size limit as configured in the reference.
- [ ] **Idle memory guard:** in debug builds, assert that `pending` and `out` have zero capacity when a connection is idle.
- [ ] **Finish section D** once its full text arrives (query distribution, prepared statements, reconnects, timeouts).

### Checklist: tests that must pass

The merged server is done only when every item below passes, with 1 worker and with N workers, in CI on every commit.

**Conformance**

- [ ] `test/test.sh` passes 42/42.
- [ ] Every response body is byte-identical to its golden file; confirm whether headers are compared too.
- [ ] Differential run: replay one request corpus against the Node reference (or mio-opt) and the new server, and diff status and body.

**Extra golden cases for the compatibility traps**

- [ ] JWT: expired 30 s ago, without `exp`, with a future `nbf`, wrong signature, `sub` as string, number, `"1.0"` and `"0"`, `username` missing or not a string.
- [ ] `Authorization` variants: missing, `bearer` in lower case, extra spaces, empty token.
- [ ] Ids: `/posts/1.0`, `/posts/%201`, `/posts/0x10`, `/posts/1e20`, `/posts/abc`, `/posts/0`, `/posts/-1`, `/posts/1.5`, `/posts/`, `/posts/1/2`.
- [ ] Bodies: wrong content type, empty body, leading whitespace, `"x"` (not an object), `{"body":5}`, `{"body":null}`, `{"body":"   "}`, exactly 500 and 501 UTF-16 units (with emoji), 100 KB and 1 MiB + 1 bodies.
- [ ] Like: new like (201), repeat like (200), missing post (404), auth failure before an invalid id.

**HTTP edge cases**

- [ ] Pipelined mix of DB requests and 404s comes back in request order.
- [ ] A request split at every byte position gives the same response as when sent whole.
- [ ] `Expect: 100-continue` sends `100 Continue` exactly once; HTTP/1.0 with and without `keep-alive`; `Connection: close` closes after the response.
- [ ] Header block over 16 KiB → 431 and close; `Transfer-Encoding` → 411; two different `Content-Length` values → 400; body over the limit → 413.
- [ ] Query string stripped before routing; wrong method on an existing path → 404.

**Robustness**

- [ ] `cargo-fuzz` on the request parser: no panic after 24 hours.
- [ ] Slow reader: 200k pipelined requests all delivered, server RSS stays bounded.
- [ ] Client disconnects while its DB query is in flight: no panic, the slot is freed, the result is dropped.
- [ ] Postgres stopped: `/health` → 503 degraded, other routes → 500; Postgres restarted: the server recovers without a restart.
- [ ] Idle keep-alive connections close after `KEEPALIVE_S` and not before 75 s.

### Checklist: benchmark

A change is accepted only if it beats or matches the previous run under the same conditions; a regression above 5% in throughput or p99 latency blocks it.

**Setup**

- [ ] Same limits as the challenge: CPU cpuset, memory limit, Postgres version and configuration, `DB_POOL`. Record them with every run.
- [ ] Load generator on separate cores (or a separate machine), so it is never the bottleneck; check its own CPU stays below 70%.
- [ ] Seed the database with a fixed, realistic data set before each run.

**Baselines**

- [ ] Node reference, mio-opt (single thread), merged server with 1 worker and with N workers.

**Workloads**

- [ ] One route at a time: `GET /feed`, `GET /posts/{id}`, `POST /posts`, `POST /posts/{id}/like`, `GET /health`.
- [ ] A mixed workload with the read/write ratio the challenge expects.
- [ ] With and without HTTP pipelining; keep-alive on.
- [ ] Idle connections: 100k keep-alive connections (1M where file-descriptor limits allow).

**Metrics**

- [ ] Requests per second, p50, p99 and p99.9 latency, error rate.
- [ ] Server RSS, and RSS per idle connection; confirm idle connections hold no heap.
- [ ] Postgres CPU, active connections, and queries in flight per connection (to see whether pipelining is working).

**Stability and scaling**

- [ ] Soak test of 30–60 minutes at target load: RSS flat (this catches timer-wheel growth), no file-descriptor leaks, no error spikes.
- [ ] Throughput against worker count from 1 to N.
- [ ] `DB_POOL` sweep to find where more connections stop helping.

**Recording**

- [ ] Store every run in `benchmark/README.md` with the commit hash, settings and raw output, so trends can be compared across commits.

---

## Appendix B. Source of the steps

To recreate the project: make a folder, save each block below under the shown path, then
`cargo build --release && python3 check.py all`.

<details>
<summary><code>Cargo.toml</code></summary>

```toml
[package]
name = "server-steps"
version = "0.1.0"
edition = "2021"

[dependencies]
tokio = { version = "1", features = ["rt", "net", "time"] }
mio = { version = "1", features = ["os-poll", "net"] }
socket2 = { version = "0.5", features = ["all"] }
slab = "0.4"
httparse = "1"

[[bin]]
name = "step1"
path = "src/step1.rs"

[[bin]]
name = "step2"
path = "src/step2.rs"

[[bin]]
name = "step3"
path = "src/step3.rs"

[[bin]]
name = "step4"
path = "src/step4.rs"

[[bin]]
name = "step5"
path = "src/step5.rs"

[[bin]]
name = "step6"
path = "src/step6.rs"

[[bin]]
name = "step7"
path = "src/step7.rs"
```

</details>

<details>
<summary><code>src/step1.rs</code></summary>

```rust
//! Step 1 — mio basics: accept connections, notice data and closes.
//!
//! New: Poll, Registry, Token, Interest, Events, accept until WouldBlock, Slab.
//! No tokio yet: `poll.poll(.., None)` blocks this thread until something happens.
//!
//! Try: `nc 127.0.0.1 8080`, type a line, then Ctrl-C. Watch the server log.

use std::io::{self, Read};

use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Token};
use slab::Slab;

const LISTENER: Token = Token(usize::MAX); // slab keys never reach this value

fn main() -> io::Result<()> {
    let mut poll = Poll::new()?;
    let mut listener = TcpListener::bind("127.0.0.1:8080".parse().unwrap())?;
    poll.registry().register(&mut listener, LISTENER, Interest::READABLE)?;

    let mut conns: Slab<TcpStream> = Slab::new(); // key = index = Token of the socket
    let mut events = Events::with_capacity(256);
    let mut buf = [0u8; 4096];
    println!("step1 listening on 127.0.0.1:8080");

    loop {
        poll.poll(&mut events, None)?; // block until at least one event

        for ev in events.iter() {
            if ev.token() == LISTENER {
                // Edge-triggered: one event may stand for many waiting connections.
                loop {
                    match listener.accept() {
                        Ok((mut sock, peer)) => {
                            let entry = conns.vacant_entry();
                            let key = entry.key();
                            poll.registry().register(&mut sock, Token(key), Interest::READABLE)?;
                            entry.insert(sock);
                            println!("open  #{key} from {peer} ({} open)", conns.len());
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            eprintln!("accept: {e}");
                            break;
                        }
                    }
                }
                continue;
            }

            let key = ev.token().0;
            let Some(sock) = conns.get_mut(key) else { continue };
            // Edge-triggered: read until WouldBlock, or we get no event for the rest.
            let mut closed = false;
            loop {
                match sock.read(&mut buf) {
                    Ok(0) => {
                        closed = true; // peer closed its side
                        break;
                    }
                    Ok(n) => println!("data  #{key}: {n} bytes"),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
            if closed {
                let mut sock = conns.remove(key);
                poll.registry().deregister(&mut sock)?;
                println!("close #{key} ({} open)", conns.len());
            } // sock dropped here = fd closed
        }
    }
}
```

</details>

<details>
<summary><code>src/step2.rs</code></summary>

```rust
//! Step 2 — echo: write back what we read.
//!
//! New: `write` on a non-blocking socket. It may take only part of the data, or none
//! (WouldBlock) when the kernel send buffer is full. This step DROPS what does not fit,
//! on purpose, so you can see the problem that step 3 fixes.
//!
//! Try: `nc 127.0.0.1 8080`, type lines, they come back.

use std::io::{self, Read, Write};

use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Token};
use slab::Slab;

const LISTENER: Token = Token(usize::MAX);

fn main() -> io::Result<()> {
    let mut poll = Poll::new()?;
    let mut listener = TcpListener::bind("127.0.0.1:8080".parse().unwrap())?;
    poll.registry().register(&mut listener, LISTENER, Interest::READABLE)?;

    let mut conns: Slab<TcpStream> = Slab::new();
    let mut events = Events::with_capacity(256);
    let mut buf = [0u8; 16 * 1024];
    println!("step2 listening on 127.0.0.1:8080");

    loop {
        poll.poll(&mut events, None)?;
        for ev in events.iter() {
            if ev.token() == LISTENER {
                loop {
                    match listener.accept() {
                        Ok((mut sock, _)) => {
                            let entry = conns.vacant_entry();
                            poll.registry().register(&mut sock, Token(entry.key()), Interest::READABLE)?;
                            println!("open  #{}", entry.key());
                            entry.insert(sock);
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            eprintln!("accept: {e}");
                            break;
                        }
                    }
                }
                continue;
            }

            let key = ev.token().0;
            let Some(sock) = conns.get_mut(key) else { continue };
            let mut closed = false;
            loop {
                match sock.read(&mut buf) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => {
                        let sent = write_some(sock, &buf[..n]);
                        if sent < n {
                            println!("lost  #{key}: {} bytes did not fit (fixed in step 3)", n - sent);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
            if closed {
                let mut sock = conns.remove(key);
                poll.registry().deregister(&mut sock)?;
                println!("close #{key}");
            }
        }
    }
}

/// Write until done or WouldBlock. Returns how many bytes the kernel took.
fn write_some(sock: &mut TcpStream, data: &[u8]) -> usize {
    let mut written = 0;
    while written < data.len() {
        match sock.write(&data[written..]) {
            Ok(0) => break,
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break, // WouldBlock or broken: give up
        }
    }
    written
}
```

</details>

<details>
<summary><code>src/step3.rs</code></summary>

```rust
//! Step 3 — output buffer and backpressure.
//!
//! New:
//! - `Conn` keeps an `out` buffer for bytes the kernel did not take yet.
//! - WRITABLE is registered only while `out` is not empty (`reregister`).
//! - Reading pauses while `out` holds more than WRITE_HIGH, so a client that sends
//!   without reading cannot make the server buffer without limit.
//! - One function, `drive`, handles every event of a connection: read, write, fix interest.
//! - Edge-triggered trap: if reading stopped at the limit (not at WouldBlock) and the
//!   flush then frees room, read again right away. No new event would come for bytes
//!   already waiting in the kernel, and the connection would hang.
//!
//! Try: `head -c 20000000 /dev/urandom | nc -q1 127.0.0.1 8080 | wc -c` prints 20000000.

use std::io::{self, Read, Write};

use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Registry, Token};
use slab::Slab;

const LISTENER: Token = Token(usize::MAX);
const WRITE_HIGH: usize = 64 * 1024; // stop reading above this much queued output

struct Conn {
    sock: TcpStream,
    out: Vec<u8>,      // bytes not written yet
    want_write: bool,  // WRITABLE currently registered
    close_after: bool, // peer finished sending: close once `out` is written
}

fn main() -> io::Result<()> {
    let mut poll = Poll::new()?;
    let mut listener = TcpListener::bind("127.0.0.1:8080".parse().unwrap())?;
    poll.registry().register(&mut listener, LISTENER, Interest::READABLE)?;

    let mut conns: Slab<Conn> = Slab::new();
    let mut events = Events::with_capacity(256);
    let mut rbuf = vec![0u8; 16 * 1024];
    println!("step3 listening on 127.0.0.1:8080");

    loop {
        poll.poll(&mut events, None)?;
        for ev in events.iter() {
            if ev.token() == LISTENER {
                accept(&listener, poll.registry(), &mut conns);
            } else {
                // readable, writable or closed: drive handles all of them
                drive(&mut conns, poll.registry(), &mut rbuf, ev.token().0);
            }
        }
    }
}

fn accept(listener: &TcpListener, registry: &Registry, conns: &mut Slab<Conn>) {
    loop {
        match listener.accept() {
            Ok((mut sock, _)) => {
                let entry = conns.vacant_entry();
                if registry.register(&mut sock, Token(entry.key()), Interest::READABLE).is_ok() {
                    println!("open  #{}", entry.key());
                    entry.insert(Conn { sock, out: Vec::new(), want_write: false, close_after: false });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
            Err(e) => {
                eprintln!("accept: {e}");
                return;
            }
        }
    }
}

fn drive(conns: &mut Slab<Conn>, registry: &Registry, rbuf: &mut [u8], key: usize) {
    let Some(c) = conns.get_mut(key) else { return };
    let mut alive = true;

    loop {
        let mut would_block = false;
        // 1. read until WouldBlock, unless paused by backpressure
        while !c.close_after && c.out.len() < WRITE_HIGH {
            match c.sock.read(rbuf) {
                Ok(0) => {
                    c.close_after = true; // peer done sending; still send back what we owe
                    break;
                }
                Ok(n) => c.out.extend_from_slice(&rbuf[..n]), // "handle" = echo into out
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    would_block = true;
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    alive = false;
                    break;
                }
            }
        }

        // 2. write as much as the kernel takes
        if alive {
            alive = flush(c);
        }
        // Stopped at a limit, not at WouldBlock: unread bytes may still sit in the kernel,
        // and edge-triggered mode will not report them again. Read on if the limit is gone.
        let can_read = !c.close_after && c.out.len() < WRITE_HIGH;
        if !alive || would_block || !can_read {
            break;
        }
    }

    // 3. close, or ask for WRITABLE only while something is queued
    if !alive || (c.close_after && c.out.is_empty()) {
        let mut c = conns.remove(key);
        let _ = registry.deregister(&mut c.sock);
        println!("close #{key}");
        return;
    }
    if c.out.is_empty() {
        c.out = Vec::new(); // idle connection holds no heap memory
    }
    let need_write = !c.out.is_empty();
    if need_write != c.want_write {
        c.want_write = need_write;
        let interest = if need_write { Interest::READABLE | Interest::WRITABLE } else { Interest::READABLE };
        let _ = registry.reregister(&mut c.sock, Token(key), interest);
    }
}

/// Write until done or WouldBlock; keep the rest in `out`. false = connection broken.
fn flush(c: &mut Conn) -> bool {
    let mut written = 0;
    while written < c.out.len() {
        match c.sock.write(&c.out[written..]) {
            Ok(0) => return false,
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    c.out.drain(..written);
    true
}
```

</details>

<details>
<summary><code>src/step4.rs</code></summary>

```rust
//! Step 4 — HTTP/1.1 on top of step 3 (still no tokio, handlers are plain functions).
//!
//! New:
//! - `inbuf` keeps bytes until a whole request (head + Content-Length body) is there.
//! - `process` parses with httparse, calls `handle`, appends the response to `out`.
//!   Several requests in one read (pipelining) are answered in order.
//! - keep-alive, `Connection: close`, 400 / 413 / 431 / 501 answers.
//! - `eof` (peer stopped sending) is kept apart from `close_after` (we decided to close),
//!   so a request followed by a half-close still gets its answer.
//!
//! Try: `curl -i 127.0.0.1:8080/` and `curl -i -d hello 127.0.0.1:8080/echo`.

use std::io::{self, Read, Write};

use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Registry, Token};
use slab::Slab;

const LISTENER: Token = Token(usize::MAX);
const WRITE_HIGH: usize = 64 * 1024; // stop reading above this much queued output
const MAX_INPUT: usize = 64 * 1024; // max unhandled input per connection (head + body)

struct Response {
    status: u16,
    body: Vec<u8>,
}

/// The "app": a plain function for now (async comes in step 6).
fn handle(method: &str, path: &str, body: &[u8]) -> Response {
    match (method, path) {
        ("GET", "/") => Response { status: 200, body: b"Hello, World!".to_vec() },
        ("POST", "/echo") => Response { status: 200, body: body.to_vec() },
        _ => Response { status: 404, body: b"Not Found".to_vec() },
    }
}

struct Conn {
    sock: TcpStream,
    inbuf: Vec<u8>,    // bytes read but not handled yet
    out: Vec<u8>,      // bytes not written yet
    want_write: bool,  // WRITABLE currently registered
    eof: bool,         // peer stopped sending
    close_after: bool, // close once `out` is written
}

fn main() -> io::Result<()> {
    let mut poll = Poll::new()?;
    let mut listener = TcpListener::bind("127.0.0.1:8080".parse().unwrap())?;
    poll.registry().register(&mut listener, LISTENER, Interest::READABLE)?;

    let mut conns: Slab<Conn> = Slab::new();
    let mut events = Events::with_capacity(256);
    let mut rbuf = vec![0u8; 16 * 1024];
    println!("step4 listening on 127.0.0.1:8080");

    loop {
        poll.poll(&mut events, None)?;
        for ev in events.iter() {
            if ev.token() == LISTENER {
                accept(&listener, poll.registry(), &mut conns);
            } else {
                drive(&mut conns, poll.registry(), &mut rbuf, ev.token().0);
            }
        }
    }
}

fn accept(listener: &TcpListener, registry: &Registry, conns: &mut Slab<Conn>) {
    loop {
        match listener.accept() {
            Ok((mut sock, _)) => {
                let _ = sock.set_nodelay(true); // send small responses at once
                let entry = conns.vacant_entry();
                if registry.register(&mut sock, Token(entry.key()), Interest::READABLE).is_ok() {
                    entry.insert(Conn {
                        sock,
                        inbuf: Vec::new(),
                        out: Vec::new(),
                        want_write: false,
                        eof: false,
                        close_after: false,
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
            Err(e) => {
                eprintln!("accept: {e}");
                return;
            }
        }
    }
}

fn drive(conns: &mut Slab<Conn>, registry: &Registry, rbuf: &mut [u8], key: usize) {
    let Some(c) = conns.get_mut(key) else { return };
    let mut alive = true;

    loop {
        let mut would_block = false;
        // 1. read (paused while input or output is too large)
        while !c.eof && !c.close_after && c.inbuf.len() < MAX_INPUT && c.out.len() < WRITE_HIGH {
            match c.sock.read(rbuf) {
                Ok(0) => c.eof = true,
                Ok(n) => c.inbuf.extend_from_slice(&rbuf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    would_block = true;
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    alive = false;
                    break;
                }
            }
        }

        // 2. handle complete requests, 3. write
        if alive {
            process(c);
            alive = flush(c);
        }
        // Stopped at a limit, not at WouldBlock: unread bytes may still sit in the kernel,
        // and edge-triggered mode will not report them again. Read on if the limit is gone.
        let can_read = !c.eof && !c.close_after && c.inbuf.len() < MAX_INPUT && c.out.len() < WRITE_HIGH;
        if !alive || would_block || !can_read {
            break;
        }
    }

    // 4. close, or keep going
    if !alive || ((c.close_after || c.eof) && c.out.is_empty()) {
        let mut c = conns.remove(key);
        let _ = registry.deregister(&mut c.sock);
        return;
    }
    if c.inbuf.is_empty() {
        c.inbuf = Vec::new();
    }
    if c.out.is_empty() {
        c.out = Vec::new();
    }
    let need_write = !c.out.is_empty();
    if need_write != c.want_write {
        c.want_write = need_write;
        let interest = if need_write { Interest::READABLE | Interest::WRITABLE } else { Interest::READABLE };
        let _ = registry.reregister(&mut c.sock, Token(key), interest);
    }
}

/// Answer every complete request in `inbuf`, in order.
fn process(c: &mut Conn) {
    let mut used = 0;
    while !c.close_after && used < c.inbuf.len() {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut req = httparse::Request::new(&mut headers);
        let head_len = match req.parse(&c.inbuf[used..]) {
            Ok(httparse::Status::Complete(n)) => n,
            Ok(httparse::Status::Partial) => {
                if c.inbuf.len() - used >= MAX_INPUT {
                    write_response(&mut c.out, 431, b"Request Header Fields Too Large", false);
                    c.close_after = true;
                }
                break; // wait for more bytes
            }
            Err(_) => {
                write_response(&mut c.out, 400, b"Bad Request", false);
                c.close_after = true;
                break;
            }
        };
        let body_len = match body_length(req.headers) {
            Ok(n) if head_len.saturating_add(n) <= MAX_INPUT => n,
            Ok(_) => {
                write_response(&mut c.out, 413, b"Payload Too Large", false);
                c.close_after = true;
                break;
            }
            Err(status) => {
                write_response(&mut c.out, status, b"Unsupported body", false);
                c.close_after = true;
                break;
            }
        };
        if c.inbuf.len() - used < head_len + body_len {
            break; // body not complete yet
        }

        let keep_alive = keep_alive(&req);
        let body = &c.inbuf[used + head_len..used + head_len + body_len];
        let resp = handle(req.method.unwrap_or(""), req.path.unwrap_or("/"), body);
        write_response(&mut c.out, resp.status, &resp.body, keep_alive);
        if !keep_alive {
            c.close_after = true;
        }
        used += head_len + body_len;
    }
    c.inbuf.drain(..used); // drop handled bytes once, not per request
}

fn flush(c: &mut Conn) -> bool {
    let mut written = 0;
    while written < c.out.len() {
        match c.sock.write(&c.out[written..]) {
            Ok(0) => return false,
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    c.out.drain(..written);
    true
}

// ---------------------------------------------------------------- HTTP helpers

/// Content-Length only. Chunked is refused (501) rather than guessed (request smuggling).
fn body_length(headers: &[httparse::Header]) -> Result<usize, u16> {
    let mut len = None;
    for h in headers {
        if h.name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(501);
        }
        if h.name.eq_ignore_ascii_case("content-length") {
            let n: usize = std::str::from_utf8(h.value).ok().and_then(|s| s.trim().parse().ok()).ok_or(400u16)?;
            if len.is_some_and(|l| l != n) {
                return Err(400);
            }
            len = Some(n);
        }
    }
    Ok(len.unwrap_or(0))
}

fn keep_alive(req: &httparse::Request) -> bool {
    // a list like `keep-alive, close`, maybe over several headers; `close` wins
    let has = |name: &str| {
        let conn = req.headers.iter().filter(|h| h.name.eq_ignore_ascii_case("connection"));
        let mut options = conn.flat_map(|h| h.value.split(|&b| b == b','));
        options.any(|o| o.trim_ascii().eq_ignore_ascii_case(name.as_bytes()))
    };
    !has("close") && (req.version == Some(1) || has("keep-alive"))
}

fn write_response(out: &mut Vec<u8>, status: u16, body: &[u8], keep_alive: bool) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "",
    };
    let connection = if keep_alive { "" } else { "Connection: close\r\n" };
    let _ = write!(
        out,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n{connection}\r\n",
        body.len()
    );
    out.extend_from_slice(body);
}
```

</details>

<details>
<summary><code>src/step5.rs</code></summary>

```rust
//! Step 5 — put the mio loop inside tokio (handlers still plain functions).
//!
//! New:
//! - tokio `current_thread` runtime + `LocalSet` on this thread.
//! - Only the fd of the mio `Poll` is given to tokio (`AsyncFd`). The task sleeps on
//!   `afd.readable().await` and then drains mio with `poll(.., ZERO)`: never blocks.
//! - `Server` lives in `Rc<RefCell<..>>` so other tasks can reach it; here a stats task
//!   prints the number of open connections every second, proving tokio runs other
//!   tasks while the event loop waits.
//! - After EVENTS_CAP events the loop yields so other tasks are not starved.
//!
//! The HTTP part (drive, process, flush, helpers) is unchanged from step 4.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::rc::Rc;
use std::time::Duration;

use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Registry, Token};
use slab::Slab;
use tokio::io::unix::AsyncFd;

const LISTENER: Token = Token(usize::MAX);
const EVENTS_CAP: usize = 256;
const WRITE_HIGH: usize = 64 * 1024;
const MAX_INPUT: usize = 64 * 1024;

struct Response {
    status: u16,
    body: Vec<u8>,
}

fn handle(method: &str, path: &str, body: &[u8]) -> Response {
    match (method, path) {
        ("GET", "/") => Response { status: 200, body: b"Hello, World!".to_vec() },
        ("POST", "/echo") => Response { status: 200, body: body.to_vec() },
        _ => Response { status: 404, body: b"Not Found".to_vec() },
    }
}

struct Conn {
    sock: TcpStream,
    inbuf: Vec<u8>,
    out: Vec<u8>,
    want_write: bool,
    eof: bool,
    close_after: bool,
}

/// Everything a worker owns. Methods replace the free functions of step 4.
struct Server {
    listener: TcpListener,
    registry: Registry,
    conns: Slab<Conn>,
    rbuf: Box<[u8]>,
}

/// Lets tokio watch the Poll's fd without owning (and later closing) it.
struct PollFd(RawFd);
impl AsRawFd for PollFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

fn main() -> io::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let mut poll = Poll::new()?;
        // a separate handle, because `poll.poll()` needs `&mut poll`
        let registry = poll.registry().try_clone()?;
        let mut listener = TcpListener::bind("127.0.0.1:8080".parse().unwrap())?;
        registry.register(&mut listener, LISTENER, Interest::READABLE)?;
        let server = Rc::new(RefCell::new(Server {
            listener,
            registry,
            conns: Slab::new(),
            rbuf: vec![0u8; 16 * 1024].into_boxed_slice(),
        }));
        println!("step5 listening on 127.0.0.1:8080");

        // another task on the same thread
        let stats = server.clone();
        tokio::task::spawn_local(async move {
            let mut every = tokio::time::interval(Duration::from_secs(1));
            loop {
                every.tick().await;
                println!("stats open={}", stats.borrow().conns.len());
            }
        });

        // SAFETY: `poll` owns the fd and outlives `afd` (both live until this future ends).
        let afd = unsafe { AsyncFd::register_with_interest(PollFd(poll.as_raw_fd()), tokio::io::Interest::READABLE) }?;
        let mut events = Events::with_capacity(EVENTS_CAP);
        loop {
            let mut guard = afd.readable().await?; // sleep until mio has events
            loop {
                match poll.poll(&mut events, Some(Duration::ZERO)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
                let mut n = 0;
                for ev in events.iter() {
                    n += 1;
                    let mut s = server.borrow_mut(); // released at the end of each iteration
                    if ev.token() == LISTENER {
                        s.accept();
                    } else {
                        s.drive(ev.token().0);
                    }
                }
                if n < EVENTS_CAP {
                    break;
                }
                tokio::task::yield_now().await; // let other tasks run, then continue
            }
            guard.clear_ready();
        }
    })
}

impl Server {
    fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((mut sock, _)) => {
                    let _ = sock.set_nodelay(true);
                    let entry = self.conns.vacant_entry();
                    if self.registry.register(&mut sock, Token(entry.key()), Interest::READABLE).is_ok() {
                        entry.insert(Conn {
                            sock,
                            inbuf: Vec::new(),
                            out: Vec::new(),
                            want_write: false,
                            eof: false,
                            close_after: false,
                        });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) => {
                    eprintln!("accept: {e}");
                    return;
                }
            }
        }
    }

    fn drive(&mut self, key: usize) {
        // split self so `rbuf` and `conns` can be borrowed at the same time
        let Server { conns, registry, rbuf, .. } = self;
        let Some(c) = conns.get_mut(key) else { return };
        let mut alive = true;

        loop {
            let mut would_block = false;
            while !c.eof && !c.close_after && c.inbuf.len() < MAX_INPUT && c.out.len() < WRITE_HIGH {
                match c.sock.read(rbuf) {
                    Ok(0) => c.eof = true,
                    Ok(n) => c.inbuf.extend_from_slice(&rbuf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        would_block = true;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        alive = false;
                        break;
                    }
                }
            }
            if alive {
                process(c);
                alive = flush(c);
            }
            // Stopped at a limit, not at WouldBlock: unread bytes may still sit in the kernel,
            // and edge-triggered mode will not report them again. Read on if the limit is gone.
            let can_read = !c.eof && !c.close_after && c.inbuf.len() < MAX_INPUT && c.out.len() < WRITE_HIGH;
            if !alive || would_block || !can_read {
                break;
            }
        }
        if !alive || ((c.close_after || c.eof) && c.out.is_empty()) {
            let mut c = conns.remove(key);
            let _ = registry.deregister(&mut c.sock);
            return;
        }
        if c.inbuf.is_empty() {
            c.inbuf = Vec::new();
        }
        if c.out.is_empty() {
            c.out = Vec::new();
        }
        let need_write = !c.out.is_empty();
        if need_write != c.want_write {
            c.want_write = need_write;
            let interest = if need_write { Interest::READABLE | Interest::WRITABLE } else { Interest::READABLE };
            let _ = registry.reregister(&mut c.sock, Token(key), interest);
        }
    }
}

fn process(c: &mut Conn) {
    let mut used = 0;
    while !c.close_after && used < c.inbuf.len() {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut req = httparse::Request::new(&mut headers);
        let head_len = match req.parse(&c.inbuf[used..]) {
            Ok(httparse::Status::Complete(n)) => n,
            Ok(httparse::Status::Partial) => {
                if c.inbuf.len() - used >= MAX_INPUT {
                    write_response(&mut c.out, 431, b"Request Header Fields Too Large", false);
                    c.close_after = true;
                }
                break;
            }
            Err(_) => {
                write_response(&mut c.out, 400, b"Bad Request", false);
                c.close_after = true;
                break;
            }
        };
        let body_len = match body_length(req.headers) {
            Ok(n) if head_len.saturating_add(n) <= MAX_INPUT => n,
            Ok(_) => {
                write_response(&mut c.out, 413, b"Payload Too Large", false);
                c.close_after = true;
                break;
            }
            Err(status) => {
                write_response(&mut c.out, status, b"Unsupported body", false);
                c.close_after = true;
                break;
            }
        };
        if c.inbuf.len() - used < head_len + body_len {
            break;
        }
        let keep_alive = keep_alive(&req);
        let body = &c.inbuf[used + head_len..used + head_len + body_len];
        let resp = handle(req.method.unwrap_or(""), req.path.unwrap_or("/"), body);
        write_response(&mut c.out, resp.status, &resp.body, keep_alive);
        if !keep_alive {
            c.close_after = true;
        }
        used += head_len + body_len;
    }
    c.inbuf.drain(..used);
}

fn flush(c: &mut Conn) -> bool {
    let mut written = 0;
    while written < c.out.len() {
        match c.sock.write(&c.out[written..]) {
            Ok(0) => return false,
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    c.out.drain(..written);
    true
}

fn body_length(headers: &[httparse::Header]) -> Result<usize, u16> {
    let mut len = None;
    for h in headers {
        if h.name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(501);
        }
        if h.name.eq_ignore_ascii_case("content-length") {
            let n: usize = std::str::from_utf8(h.value).ok().and_then(|s| s.trim().parse().ok()).ok_or(400u16)?;
            if len.is_some_and(|l| l != n) {
                return Err(400);
            }
            len = Some(n);
        }
    }
    Ok(len.unwrap_or(0))
}

fn keep_alive(req: &httparse::Request) -> bool {
    // a list like `keep-alive, close`, maybe over several headers; `close` wins
    let has = |name: &str| {
        let conn = req.headers.iter().filter(|h| h.name.eq_ignore_ascii_case("connection"));
        let mut options = conn.flat_map(|h| h.value.split(|&b| b == b','));
        options.any(|o| o.trim_ascii().eq_ignore_ascii_case(name.as_bytes()))
    };
    !has("close") && (req.version == Some(1) || has("keep-alive"))
}

fn write_response(out: &mut Vec<u8>, status: u16, body: &[u8], keep_alive: bool) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "",
    };
    let connection = if keep_alive { "" } else { "Connection: close\r\n" };
    let _ = write!(
        out,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n{connection}\r\n",
        body.len()
    );
    out.extend_from_slice(body);
}
```

</details>

<details>
<summary><code>src/step6.rs</code></summary>

```rust
//! Step 6 — async handlers: poll once inline, spawn a task only when the handler waits.
//!
//! New:
//! - `handle` returns a boxed future (`ResponseFuture`). `/slow` waits on a timer.
//! - `process` polls the future ONCE with a no-op waker. Ready -> answer inline, no task.
//!   Pending -> `spawn_local` a task for that request and mark the connection `busy`;
//!   later pipelined requests wait in `inbuf` so answers stay in order.
//! - The task calls `Server::complete(key, generation, ..)` when done. `generation`
//!   tells a reused slab slot apart from the connection the task was started for.
//! - `Server.me` is a `Weak` pointer to itself, handed to tasks (Rc would be a cycle).
//! - stats also prints how many tasks were spawned: `GET /` must not add any.
//!
//! Try: `curl -i 127.0.0.1:8080/slow`.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll as TaskPoll, Waker};
use std::time::Duration;

use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Registry, Token};
use slab::Slab;
use tokio::io::unix::AsyncFd;

const LISTENER: Token = Token(usize::MAX);
const EVENTS_CAP: usize = 256;
const WRITE_HIGH: usize = 64 * 1024;
const MAX_INPUT: usize = 64 * 1024;

struct Response {
    status: u16,
    body: Vec<u8>,
}

type ResponseFuture = Pin<Box<dyn Future<Output = Response>>>;

/// The futures own their data: they may outlive the bytes in `inbuf`.
fn handle(method: &str, path: &str, body: &[u8]) -> ResponseFuture {
    match (method, path) {
        // ready on the first poll -> answered inline
        ("GET", "/") => Box::pin(async { Response { status: 200, body: b"Hello, World!".to_vec() } }),
        // pending on the first poll -> becomes a task
        ("GET", "/slow") => Box::pin(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Response { status: 200, body: b"slow done".to_vec() }
        }),
        ("POST", "/echo") => {
            let body = body.to_vec();
            Box::pin(async move { Response { status: 200, body } })
        }
        _ => Box::pin(async { Response { status: 404, body: b"Not Found".to_vec() } }),
    }
}

struct Conn {
    sock: TcpStream,
    generation: u32, // which connection this slot holds right now
    busy: bool,      // a handler task is running for this connection
    inbuf: Vec<u8>,
    out: Vec<u8>,
    want_write: bool,
    eof: bool,
    close_after: bool,
}

struct Server {
    listener: TcpListener,
    registry: Registry,
    conns: Slab<Conn>,
    rbuf: Box<[u8]>,
    next_generation: u32,
    spawned: u64,              // request tasks created so far (for the stats line)
    me: Weak<RefCell<Server>>, // handed to request tasks so they can call `complete`
}

/// Lets tokio watch the Poll's fd without owning (and later closing) it.
struct PollFd(RawFd);
impl AsRawFd for PollFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

fn main() -> io::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async {
        let mut poll = Poll::new()?;
        // a separate handle, because `poll.poll()` needs `&mut poll`
        let registry = poll.registry().try_clone()?;
        let mut listener = TcpListener::bind("127.0.0.1:8080".parse().unwrap())?;
        registry.register(&mut listener, LISTENER, Interest::READABLE)?;
        let server = Rc::new_cyclic(|me| {
            RefCell::new(Server {
                listener,
                registry,
                conns: Slab::new(),
                rbuf: vec![0u8; 16 * 1024].into_boxed_slice(),
                next_generation: 0,
                spawned: 0,
                me: me.clone(),
            })
        });
        println!("step6 listening on 127.0.0.1:8080");

        // another task on the same thread
        let stats = server.clone();
        tokio::task::spawn_local(async move {
            let mut every = tokio::time::interval(Duration::from_secs(1));
            loop {
                every.tick().await;
                let s = stats.borrow();
                println!("stats open={} spawned={}", s.conns.len(), s.spawned);
            }
        });

        // SAFETY: `poll` owns the fd and outlives `afd` (both live until this future ends).
        let afd = unsafe { AsyncFd::register_with_interest(PollFd(poll.as_raw_fd()), tokio::io::Interest::READABLE) }?;
        let mut events = Events::with_capacity(EVENTS_CAP);
        loop {
            let mut guard = afd.readable().await?; // sleep until mio has events
            loop {
                match poll.poll(&mut events, Some(Duration::ZERO)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
                let mut n = 0;
                for ev in events.iter() {
                    n += 1;
                    let mut s = server.borrow_mut(); // released at the end of each iteration
                    if ev.token() == LISTENER {
                        s.accept();
                    } else {
                        s.drive(ev.token().0);
                    }
                }
                if n < EVENTS_CAP {
                    break;
                }
                tokio::task::yield_now().await; // let other tasks run, then continue
            }
            guard.clear_ready();
        }
    })
}

impl Server {
    fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((mut sock, _)) => {
                    let _ = sock.set_nodelay(true);
                    let entry = self.conns.vacant_entry();
                    if self.registry.register(&mut sock, Token(entry.key()), Interest::READABLE).is_ok() {
                        self.next_generation = self.next_generation.wrapping_add(1);
                        entry.insert(Conn {
                            sock,
                            generation: self.next_generation,
                            busy: false,
                            inbuf: Vec::new(),
                            out: Vec::new(),
                            want_write: false,
                            eof: false,
                            close_after: false,
                        });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) => {
                    eprintln!("accept: {e}");
                    return;
                }
            }
        }
    }

    fn drive(&mut self, key: usize) {
        // split self so `rbuf` and `conns` can be borrowed at the same time
        let Server { conns, registry, rbuf, me, spawned, .. } = self;
        let Some(c) = conns.get_mut(key) else { return };
        let mut alive = true;

        loop {
            let mut would_block = false;
            while !c.eof && !c.close_after && c.inbuf.len() < MAX_INPUT && c.out.len() < WRITE_HIGH {
                match c.sock.read(rbuf) {
                    Ok(0) => c.eof = true,
                    Ok(n) => c.inbuf.extend_from_slice(&rbuf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        would_block = true;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        alive = false;
                        break;
                    }
                }
            }
            if alive {
                process(c, key, me, spawned);
                alive = flush(c);
            }
            // Stopped at a limit, not at WouldBlock: unread bytes may still sit in the kernel,
            // and edge-triggered mode will not report them again. Read on if the limit is gone.
            let can_read = !c.eof && !c.close_after && c.inbuf.len() < MAX_INPUT && c.out.len() < WRITE_HIGH;
            if !alive || would_block || !can_read {
                break;
            }
        }
        // a running task still owes an answer: do not close before it is written
        if !alive || ((c.close_after || c.eof) && c.out.is_empty() && !c.busy) {
            let mut c = conns.remove(key);
            let _ = registry.deregister(&mut c.sock);
            return;
        }
        if c.inbuf.is_empty() {
            c.inbuf = Vec::new();
        }
        if c.out.is_empty() {
            c.out = Vec::new();
        }
        let need_write = !c.out.is_empty();
        if need_write != c.want_write {
            c.want_write = need_write;
            let interest = if need_write { Interest::READABLE | Interest::WRITABLE } else { Interest::READABLE };
            let _ = registry.reregister(&mut c.sock, Token(key), interest);
        }
    }

    /// Called by a request task. Drops the answer if its connection is gone.
    fn complete(&mut self, key: usize, generation: u32, resp: Response, keep_alive: bool) {
        let Some(c) = self.conns.get_mut(key).filter(|c| c.generation == generation) else { return };
        write_response(&mut c.out, resp.status, &resp.body, keep_alive);
        c.busy = false;
        if !keep_alive {
            c.close_after = true;
        }
        self.drive(key); // write it, then handle pipelined requests waiting in inbuf
    }
}

fn process(c: &mut Conn, key: usize, me: &Weak<RefCell<Server>>, spawned: &mut u64) {
    let mut used = 0;
    while !c.busy && !c.close_after && used < c.inbuf.len() {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut req = httparse::Request::new(&mut headers);
        let head_len = match req.parse(&c.inbuf[used..]) {
            Ok(httparse::Status::Complete(n)) => n,
            Ok(httparse::Status::Partial) => {
                if c.inbuf.len() - used >= MAX_INPUT {
                    write_response(&mut c.out, 431, b"Request Header Fields Too Large", false);
                    c.close_after = true;
                }
                break;
            }
            Err(_) => {
                write_response(&mut c.out, 400, b"Bad Request", false);
                c.close_after = true;
                break;
            }
        };
        let body_len = match body_length(req.headers) {
            Ok(n) if head_len.saturating_add(n) <= MAX_INPUT => n,
            Ok(_) => {
                write_response(&mut c.out, 413, b"Payload Too Large", false);
                c.close_after = true;
                break;
            }
            Err(status) => {
                write_response(&mut c.out, status, b"Unsupported body", false);
                c.close_after = true;
                break;
            }
        };
        if c.inbuf.len() - used < head_len + body_len {
            break;
        }
        let keep_alive = keep_alive(&req);
        let body = &c.inbuf[used + head_len..used + head_len + body_len];
        let mut fut = handle(req.method.unwrap_or(""), req.path.unwrap_or("/"), body);
        used += head_len + body_len;

        // poll once inline; the task (if any) polls again with a real waker
        match fut.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            TaskPoll::Ready(resp) => {
                write_response(&mut c.out, resp.status, &resp.body, keep_alive);
                if !keep_alive {
                    c.close_after = true;
                }
            }
            TaskPoll::Pending => {
                c.busy = true;
                *spawned += 1;
                let (generation, me) = (c.generation, me.clone());
                tokio::task::spawn_local(async move {
                    let resp = fut.await;
                    if let Some(server) = me.upgrade() {
                        server.borrow_mut().complete(key, generation, resp, keep_alive);
                    }
                });
            }
        }
    }
    c.inbuf.drain(..used);
}

fn flush(c: &mut Conn) -> bool {
    let mut written = 0;
    while written < c.out.len() {
        match c.sock.write(&c.out[written..]) {
            Ok(0) => return false,
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    c.out.drain(..written);
    true
}

fn body_length(headers: &[httparse::Header]) -> Result<usize, u16> {
    let mut len = None;
    for h in headers {
        if h.name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(501);
        }
        if h.name.eq_ignore_ascii_case("content-length") {
            let n: usize = std::str::from_utf8(h.value).ok().and_then(|s| s.trim().parse().ok()).ok_or(400u16)?;
            if len.is_some_and(|l| l != n) {
                return Err(400);
            }
            len = Some(n);
        }
    }
    Ok(len.unwrap_or(0))
}

fn keep_alive(req: &httparse::Request) -> bool {
    // a list like `keep-alive, close`, maybe over several headers; `close` wins
    let has = |name: &str| {
        let conn = req.headers.iter().filter(|h| h.name.eq_ignore_ascii_case("connection"));
        let mut options = conn.flat_map(|h| h.value.split(|&b| b == b','));
        options.any(|o| o.trim_ascii().eq_ignore_ascii_case(name.as_bytes()))
    };
    !has("close") && (req.version == Some(1) || has("keep-alive"))
}

fn write_response(out: &mut Vec<u8>, status: u16, body: &[u8], keep_alive: bool) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "",
    };
    let connection = if keep_alive { "" } else { "Connection: close\r\n" };
    let _ = write!(
        out,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n{connection}\r\n",
        body.len()
    );
    out.extend_from_slice(body);
}
```

</details>

<details>
<summary><code>src/step7.rs</code></summary>

```rust
//! Step 7 — one worker per core with SO_REUSEPORT. This is the full simple server.
//!
//! New:
//! - `main` starts one thread per core; each runs the step-6 worker unchanged.
//! - Each worker binds its own listener with SO_REUSEPORT (socket2), so the kernel
//!   spreads new connections across workers. Workers share nothing.
//! - Listens on 0.0.0.0:8080; the stats line names the worker.
//!
//! Try: `curl -i 127.0.0.1:8080/` from several shells and watch the stats lines.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, RawFd};
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::task::{Context, Poll as TaskPoll, Waker};
use std::time::Duration;

use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Registry, Token};
use slab::Slab;
use tokio::io::unix::AsyncFd;

const LISTENER: Token = Token(usize::MAX);
const EVENTS_CAP: usize = 256;
const WRITE_HIGH: usize = 64 * 1024;
const MAX_INPUT: usize = 64 * 1024;

struct Response {
    status: u16,
    body: Vec<u8>,
}

type ResponseFuture = Pin<Box<dyn Future<Output = Response>>>;

/// The futures own their data: they may outlive the bytes in `inbuf`.
fn handle(method: &str, path: &str, body: &[u8]) -> ResponseFuture {
    match (method, path) {
        // ready on the first poll -> answered inline
        ("GET", "/") => Box::pin(async { Response { status: 200, body: b"Hello, World!".to_vec() } }),
        // pending on the first poll -> becomes a task
        ("GET", "/slow") => Box::pin(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Response { status: 200, body: b"slow done".to_vec() }
        }),
        ("POST", "/echo") => {
            let body = body.to_vec();
            Box::pin(async move { Response { status: 200, body } })
        }
        _ => Box::pin(async { Response { status: 404, body: b"Not Found".to_vec() } }),
    }
}

struct Conn {
    sock: TcpStream,
    generation: u32, // which connection this slot holds right now
    busy: bool,      // a handler task is running for this connection
    inbuf: Vec<u8>,
    out: Vec<u8>,
    want_write: bool,
    eof: bool,
    close_after: bool,
}

struct Server {
    listener: TcpListener,
    registry: Registry,
    conns: Slab<Conn>,
    rbuf: Box<[u8]>,
    next_generation: u32,
    spawned: u64,              // request tasks created so far (for the stats line)
    me: Weak<RefCell<Server>>, // handed to request tasks so they can call `complete`
}

/// Lets tokio watch the Poll's fd without owning (and later closing) it.
struct PollFd(RawFd);
impl AsRawFd for PollFd {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

fn main() -> io::Result<()> {
    let addr: SocketAddr = "0.0.0.0:8080".parse().unwrap();
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    // all of them before the message: from then on, the kernel keeps clients until a worker accepts
    let listeners = (0..workers).map(|_| reuseport_listener(addr)).collect::<io::Result<Vec<_>>>()?;
    println!("step7 listening on {addr} with {workers} workers");
    let threads: Vec<_> =
        listeners.into_iter().enumerate().map(|(i, l)| std::thread::spawn(move || worker(i, l))).collect();
    for t in threads {
        t.join().expect("worker panicked")?;
    }
    Ok(())
}

fn reuseport_listener(addr: SocketAddr) -> io::Result<TcpListener> {
    use socket2::{Domain, Socket, Type};
    let s = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    s.set_reuse_address(true)?;
    s.set_reuse_port(true)?; // every worker binds the same port; the kernel balances
    s.set_nonblocking(true)?;
    s.bind(&addr.into())?;
    s.listen(1024)?;
    Ok(TcpListener::from_std(s.into()))
}

/// The step-6 event loop, one per thread.
fn worker(index: usize, mut listener: TcpListener) -> io::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let mut poll = Poll::new()?;
        // a separate handle, because `poll.poll()` needs `&mut poll`
        let registry = poll.registry().try_clone()?;
        registry.register(&mut listener, LISTENER, Interest::READABLE)?;
        let server = Rc::new_cyclic(|me| {
            RefCell::new(Server {
                listener,
                registry,
                conns: Slab::new(),
                rbuf: vec![0u8; 16 * 1024].into_boxed_slice(),
                next_generation: 0,
                spawned: 0,
                me: me.clone(),
            })
        });

        // another task on the same thread
        let stats = server.clone();
        tokio::task::spawn_local(async move {
            let mut every = tokio::time::interval(Duration::from_secs(1));
            loop {
                every.tick().await;
                let s = stats.borrow();
                println!("stats worker={index} open={} spawned={}", s.conns.len(), s.spawned);
            }
        });

        // SAFETY: `poll` owns the fd and outlives `afd` (both live until this future ends).
        let afd = unsafe { AsyncFd::register_with_interest(PollFd(poll.as_raw_fd()), tokio::io::Interest::READABLE) }?;
        let mut events = Events::with_capacity(EVENTS_CAP);
        loop {
            let mut guard = afd.readable().await?; // sleep until mio has events
            loop {
                match poll.poll(&mut events, Some(Duration::ZERO)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
                let mut n = 0;
                for ev in events.iter() {
                    n += 1;
                    let mut s = server.borrow_mut(); // released at the end of each iteration
                    if ev.token() == LISTENER {
                        s.accept();
                    } else {
                        s.drive(ev.token().0);
                    }
                }
                if n < EVENTS_CAP {
                    break;
                }
                tokio::task::yield_now().await; // let other tasks run, then continue
            }
            guard.clear_ready();
        }
    })
}

impl Server {
    fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((mut sock, _)) => {
                    let _ = sock.set_nodelay(true);
                    let entry = self.conns.vacant_entry();
                    if self.registry.register(&mut sock, Token(entry.key()), Interest::READABLE).is_ok() {
                        self.next_generation = self.next_generation.wrapping_add(1);
                        entry.insert(Conn {
                            sock,
                            generation: self.next_generation,
                            busy: false,
                            inbuf: Vec::new(),
                            out: Vec::new(),
                            want_write: false,
                            eof: false,
                            close_after: false,
                        });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) => {
                    eprintln!("accept: {e}");
                    return;
                }
            }
        }
    }

    fn drive(&mut self, key: usize) {
        // split self so `rbuf` and `conns` can be borrowed at the same time
        let Server { conns, registry, rbuf, me, spawned, .. } = self;
        let Some(c) = conns.get_mut(key) else { return };
        let mut alive = true;

        loop {
            let mut would_block = false;
            while !c.eof && !c.close_after && c.inbuf.len() < MAX_INPUT && c.out.len() < WRITE_HIGH {
                match c.sock.read(rbuf) {
                    Ok(0) => c.eof = true,
                    Ok(n) => c.inbuf.extend_from_slice(&rbuf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        would_block = true;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        alive = false;
                        break;
                    }
                }
            }
            if alive {
                process(c, key, me, spawned);
                alive = flush(c);
            }
            // Stopped at a limit, not at WouldBlock: unread bytes may still sit in the kernel,
            // and edge-triggered mode will not report them again. Read on if the limit is gone.
            let can_read = !c.eof && !c.close_after && c.inbuf.len() < MAX_INPUT && c.out.len() < WRITE_HIGH;
            if !alive || would_block || !can_read {
                break;
            }
        }
        // a running task still owes an answer: do not close before it is written
        if !alive || ((c.close_after || c.eof) && c.out.is_empty() && !c.busy) {
            let mut c = conns.remove(key);
            let _ = registry.deregister(&mut c.sock);
            return;
        }
        if c.inbuf.is_empty() {
            c.inbuf = Vec::new();
        }
        if c.out.is_empty() {
            c.out = Vec::new();
        }
        let need_write = !c.out.is_empty();
        if need_write != c.want_write {
            c.want_write = need_write;
            let interest = if need_write { Interest::READABLE | Interest::WRITABLE } else { Interest::READABLE };
            let _ = registry.reregister(&mut c.sock, Token(key), interest);
        }
    }

    /// Called by a request task. Drops the answer if its connection is gone.
    fn complete(&mut self, key: usize, generation: u32, resp: Response, keep_alive: bool) {
        let Some(c) = self.conns.get_mut(key).filter(|c| c.generation == generation) else { return };
        write_response(&mut c.out, resp.status, &resp.body, keep_alive);
        c.busy = false;
        if !keep_alive {
            c.close_after = true;
        }
        self.drive(key); // write it, then handle pipelined requests waiting in inbuf
    }
}

fn process(c: &mut Conn, key: usize, me: &Weak<RefCell<Server>>, spawned: &mut u64) {
    let mut used = 0;
    while !c.busy && !c.close_after && used < c.inbuf.len() {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut req = httparse::Request::new(&mut headers);
        let head_len = match req.parse(&c.inbuf[used..]) {
            Ok(httparse::Status::Complete(n)) => n,
            Ok(httparse::Status::Partial) => {
                if c.inbuf.len() - used >= MAX_INPUT {
                    write_response(&mut c.out, 431, b"Request Header Fields Too Large", false);
                    c.close_after = true;
                }
                break;
            }
            Err(_) => {
                write_response(&mut c.out, 400, b"Bad Request", false);
                c.close_after = true;
                break;
            }
        };
        let body_len = match body_length(req.headers) {
            Ok(n) if head_len.saturating_add(n) <= MAX_INPUT => n,
            Ok(_) => {
                write_response(&mut c.out, 413, b"Payload Too Large", false);
                c.close_after = true;
                break;
            }
            Err(status) => {
                write_response(&mut c.out, status, b"Unsupported body", false);
                c.close_after = true;
                break;
            }
        };
        if c.inbuf.len() - used < head_len + body_len {
            break;
        }
        let keep_alive = keep_alive(&req);
        let body = &c.inbuf[used + head_len..used + head_len + body_len];
        let mut fut = handle(req.method.unwrap_or(""), req.path.unwrap_or("/"), body);
        used += head_len + body_len;

        // poll once inline; the task (if any) polls again with a real waker
        match fut.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            TaskPoll::Ready(resp) => {
                write_response(&mut c.out, resp.status, &resp.body, keep_alive);
                if !keep_alive {
                    c.close_after = true;
                }
            }
            TaskPoll::Pending => {
                c.busy = true;
                *spawned += 1;
                let (generation, me) = (c.generation, me.clone());
                tokio::task::spawn_local(async move {
                    let resp = fut.await;
                    if let Some(server) = me.upgrade() {
                        server.borrow_mut().complete(key, generation, resp, keep_alive);
                    }
                });
            }
        }
    }
    c.inbuf.drain(..used);
}

fn flush(c: &mut Conn) -> bool {
    let mut written = 0;
    while written < c.out.len() {
        match c.sock.write(&c.out[written..]) {
            Ok(0) => return false,
            Ok(n) => written += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    c.out.drain(..written);
    true
}

fn body_length(headers: &[httparse::Header]) -> Result<usize, u16> {
    let mut len = None;
    for h in headers {
        if h.name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(501);
        }
        if h.name.eq_ignore_ascii_case("content-length") {
            let n: usize = std::str::from_utf8(h.value).ok().and_then(|s| s.trim().parse().ok()).ok_or(400u16)?;
            if len.is_some_and(|l| l != n) {
                return Err(400);
            }
            len = Some(n);
        }
    }
    Ok(len.unwrap_or(0))
}

fn keep_alive(req: &httparse::Request) -> bool {
    // a list like `keep-alive, close`, maybe over several headers; `close` wins
    let has = |name: &str| {
        let conn = req.headers.iter().filter(|h| h.name.eq_ignore_ascii_case("connection"));
        let mut options = conn.flat_map(|h| h.value.split(|&b| b == b','));
        options.any(|o| o.trim_ascii().eq_ignore_ascii_case(name.as_bytes()))
    };
    !has("close") && (req.version == Some(1) || has("keep-alive"))
}

fn write_response(out: &mut Vec<u8>, status: u16, body: &[u8], keep_alive: bool) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "",
    };
    let connection = if keep_alive { "" } else { "Connection: close\r\n" };
    let _ = write!(
        out,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n{connection}\r\n",
        body.len()
    );
    out.extend_from_slice(body);
}
```

</details>

<details>
<summary><code>check.py</code></summary>

```python
#!/usr/bin/env python3
"""Checks for each step.

Usage:
    cargo build --release
    python3 check.py 4        # starts target/release/step4, runs its checks, stops it
    python3 check.py all      # every step in turn

Each step runs the checks of the features it has (see STEPS at the bottom).
Needs only Python 3 and Linux (RSS is read from /proc).
"""

import hashlib
import os
import re
import socket
import subprocess
import sys
import threading
import time

ADDR = ("127.0.0.1", 8080)


# ------------------------------------------------------------------ helpers

class Server:
    """Start a step binary, collect its stdout lines in the background."""

    def __init__(self, step):
        path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "target", "release", f"step{step}")
        self.proc = subprocess.Popen([path], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        self.log = []
        threading.Thread(target=self._read, daemon=True).start()
        deadline = time.time() + 5
        while not any("listening" in l for l in self.log):
            if time.time() > deadline or self.proc.poll() is not None:
                raise RuntimeError("server did not start: " + "".join(self.log))
            time.sleep(0.02)

    def _read(self):
        for line in self.proc.stdout:
            self.log.append(line.rstrip("\n"))

    def rss_kb(self):
        with open(f"/proc/{self.proc.pid}/status") as f:
            return int(re.search(r"VmRSS:\s+(\d+)", f.read()).group(1))

    def alive(self):
        return self.proc.poll() is None

    def stats(self):
        """Latest stats line per worker -> {worker: {"open": n, "spawned": n}}."""
        out = {}
        for line in self.log:
            if line.startswith("stats"):
                fields = dict(kv.split("=") for kv in line.split()[1:])
                out[fields.get("worker", "0")] = {k: int(v) for k, v in fields.items() if k != "worker"}
        return out

    def stop(self):
        self.proc.kill()
        self.proc.wait()


def connect():
    s = socket.create_connection(ADDR, timeout=5)
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    return s


class Http:
    """Keep-alive HTTP client that reads responses by Content-Length."""

    def __init__(self):
        self.sock = connect()
        self.buf = b""

    def send(self, data):
        self.sock.sendall(data)

    def _fill(self):
        chunk = self.sock.recv(65536)
        if not chunk:
            raise EOFError("connection closed")
        self.buf += chunk

    def response(self):
        while b"\r\n\r\n" not in self.buf:
            self._fill()
        head, self.buf = self.buf.split(b"\r\n\r\n", 1)
        lines = head.decode().split("\r\n")
        status = int(lines[0].split()[1])
        headers = {k.lower(): v.strip() for k, v in (l.split(":", 1) for l in lines[1:])}
        n = int(headers.get("content-length", "0"))
        while len(self.buf) < n:
            self._fill()
        body, self.buf = self.buf[:n], self.buf[n:]
        return status, headers, body

    def closed(self):
        """True if the server closes the connection (EOF) within the timeout."""
        try:
            return self.buf == b"" and self.sock.recv(1) == b""
        except ConnectionResetError:
            return True  # closed while our unread bytes were still in its buffer: RST
        except socket.timeout:
            return False

    def close(self):
        self.sock.close()


def get(path="/"):
    return f"GET {path} HTTP/1.1\r\nHost: x\r\n\r\n".encode()


def post(path, body):
    return f"POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body


def expect(cond, msg):
    if not cond:
        raise AssertionError(msg)


# ------------------------------------------------------------------ checks: raw TCP (steps 1-3)

def open_and_close(srv):
    """Connections show up in the log when opened, when they send data, when closed."""
    socks = [connect() for _ in range(3)]
    socks[0].sendall(b"hello")
    time.sleep(0.3)
    for s in socks:
        s.close()
    time.sleep(0.3)
    expect(sum(l.startswith("open") for l in srv.log) == 3, "3 'open' lines")
    expect(any(re.match(r"data\s+#\d+: 5 bytes", l) for l in srv.log), "a 'data ... 5 bytes' line")
    expect(sum(l.startswith("close") for l in srv.log) == 3, "3 'close' lines")
    expect(srv.log[-1].endswith("(0 open)"), "last line says 0 open")


def echo_small(srv):
    """A short line comes back unchanged."""
    s = connect()
    s.sendall(b"hello\n")
    got = b""
    while len(got) < 6:
        chunk = s.recv(100)
        expect(chunk, f"closed after {got!r}")
        got += chunk
    s.close()
    expect(got == b"hello\n", f"echo returned {got!r}")


def echo_big_slow_reader(srv):
    """20 MB echoed to a client that starts reading late: all bytes back, server RSS stays small."""
    data = os.urandom(20_000_000)
    s = connect()
    received = []

    def reader():
        time.sleep(1.0)  # do not read at first: the server must pause, not buffer
        while True:
            chunk = s.recv(1 << 20)
            if not chunk:
                break
            received.append(chunk)

    t = threading.Thread(target=reader)
    t.start()
    rss = []
    sampler = threading.Thread(target=lambda: [rss.append(srv.rss_kb()) or time.sleep(0.1) for _ in range(9)])
    sampler.start()
    s.sendall(data)
    s.shutdown(socket.SHUT_WR)  # tell the server we are done; it must still send everything back
    t.join(30)
    sampler.join()
    s.close()
    got = b"".join(received)
    expect(len(got) == len(data), f"received {len(got)} of {len(data)} bytes")
    expect(hashlib.sha256(got).digest() == hashlib.sha256(data).digest(), "bytes differ")
    expect(max(rss) < 20_000, f"server RSS peaked at {max(rss)} KB (limit 20000 KB)")
    print(f"      (server RSS peak {max(rss)} KB while 20 MB went through)")


def many_idle(srv):
    """1000 idle connections, then the server still answers."""
    socks = [connect() for _ in range(1000)]
    time.sleep(0.3)
    print(f"      (server RSS with 1000 idle connections: {srv.rss_kb()} KB)")
    for s in socks:
        s.close()
    echo_small(srv)


# ------------------------------------------------------------------ checks: HTTP (steps 4-7)

def get_root(srv):
    c = Http()
    c.send(get("/"))
    status, _, body = c.response()
    expect((status, body) == (200, b"Hello, World!"), f"got {status} {body!r}")
    c.send(get("/"))  # same connection again: keep-alive
    expect(c.response()[0] == 200, "second request on the same connection")
    c.close()


def not_found(srv):
    c = Http()
    c.send(get("/nope"))
    expect(c.response()[0] == 404, "404 for an unknown path")
    c.close()


def post_echo(srv):
    c = Http()
    body = os.urandom(30_000)
    c.send(post("/echo", body))
    status, _, got = c.response()
    expect(status == 200 and got == body, "POST /echo returns the body")
    c.close()


def pipelined(srv):
    """Three requests in one write: three answers in order."""
    c = Http()
    c.send(get("/") + post("/echo", b"abc") + get("/nope"))
    answers = [c.response() for _ in range(3)]
    expect([a[0] for a in answers] == [200, 200, 404], f"statuses {[a[0] for a in answers]}")
    expect(answers[1][2] == b"abc", "second answer is the echo")
    c.close()


def split_request(srv):
    """A request that arrives in pieces is answered once it is whole."""
    c = Http()
    raw = post("/echo", b"hello world")
    for i in range(0, len(raw), 7):
        c.send(raw[i:i + 7])
        time.sleep(0.02)
    status, _, body = c.response()
    expect(status == 200 and body == b"hello world", "answer after the last piece")
    c.close()


def connection_close(srv):
    for lines in [b"Connection: close", b"Connection: keep-alive, Close",
                  b"Connection: keep-alive\r\nConnection: close"]:
        c = Http()
        c.send(b"GET / HTTP/1.1\r\nHost: x\r\n" + lines + b"\r\n\r\n")
        status, headers, _ = c.response()
        expect(status == 200 and headers.get("connection") == "close", f"{lines!r}: close in the answer")
        expect(c.closed(), "server closes afterwards")


def half_close(srv):
    """Client sends a request and shuts its write side: it still gets the answer."""
    c = Http()
    c.send(get("/"))
    c.sock.shutdown(socket.SHUT_WR)
    expect(c.response()[0] == 200, "answer after half-close")
    expect(c.closed(), "then the server closes")


def http10(srv):
    c = Http()
    c.send(b"GET / HTTP/1.0\r\n\r\n")
    expect(c.response()[0] == 200, "HTTP/1.0 answered")
    expect(c.closed(), "HTTP/1.0 without keep-alive is closed")


def bad_requests(srv):
    cases = [
        (b"garbage\r\n\r\n", 400),
        (b"POST /echo HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n", 501),
        (b"POST /echo HTTP/1.1\r\nContent-Length: 100000\r\n\r\n", 413),
        (b"POST /echo HTTP/1.1\r\nContent-Length: 18446744073709551615\r\n\r\n", 413),
        (b"POST /echo HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n", 400),
        (b"GET / HTTP/1.1\r\nX: " + b"a" * 70_000, 431),
    ]
    for raw, want in cases:
        c = Http()
        c.send(raw)
        status = c.response()[0]
        expect(status == want, f"{raw[:30]!r}...: got {status}, want {want}")
        expect(c.closed(), f"closed after {want}")


def many_clients(srv):
    """50 keep-alive connections x 20 requests from threads."""
    errors = []

    def client():
        try:
            c = Http()
            for _ in range(20):
                c.send(get("/"))
                if c.response()[0] != 200:
                    errors.append("status")
            c.close()
        except Exception as e:  # noqa: BLE001
            errors.append(repr(e))

    threads = [threading.Thread(target=client) for _ in range(50)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    expect(not errors, f"{len(errors)} failures, first: {errors[:1]}")


# ------------------------------------------------------------------ checks: tokio (steps 5-7)

def stats_task(srv):
    """Another tokio task (stats) runs while the event loop waits."""
    time.sleep(1.2)
    expect(srv.stats(), "a 'stats ...' line appears every second")


def idle_cpu(srv):
    """An idle server does not spin: the loop sleeps on afd.readable().await."""
    def ticks():
        with open(f"/proc/{srv.proc.pid}/stat") as f:
            fields = f.read().rsplit(")", 1)[1].split()
            return int(fields[11]) + int(fields[12])  # utime + stime
    before = ticks()
    time.sleep(1.0)
    used = ticks() - before
    expect(used <= 5, f"{used} CPU ticks in 1 s of idle (limit 5)")


# ------------------------------------------------------------------ checks: async (steps 6-7)

def slow(srv):
    c = Http()
    c.send(get("/slow"))
    status, _, body = c.response()
    expect((status, body) == (200, b"slow done"), f"got {status} {body!r}")
    c.close()


def pipelined_slow_first(srv):
    """A slow request first: the fast ones behind it wait, answers stay in order."""
    c = Http()
    c.send(get("/slow") + get("/") + post("/echo", b"xyz"))
    bodies = [c.response()[2] for _ in range(3)]
    expect(bodies == [b"slow done", b"Hello, World!", b"xyz"], f"order {bodies}")
    c.close()


def concurrent_slow(srv):
    """200 slow requests on 200 connections run at the same time, not one after another."""
    conns = [Http() for _ in range(200)]
    start = time.time()
    for c in conns:
        c.send(get("/slow"))
    ok = sum(c.response()[0] == 200 for c in conns)
    took = time.time() - start
    for c in conns:
        c.close()
    expect(ok == 200, f"{ok}/200 answered")
    expect(took < 1.5, f"took {took:.2f}s (200 x 50 ms would be 10 s if serial)")


def inline_without_task(srv):
    """GET / is answered inline (no task); each /slow spawns exactly one task."""
    def total_spawned():
        time.sleep(1.1)  # wait for fresh stats lines
        return sum(w["spawned"] for w in srv.stats().values())
    before = total_spawned()
    c = Http()
    for _ in range(100):
        c.send(get("/"))
        c.response()
    after_fast = total_spawned()
    for _ in range(5):
        c.send(get("/slow"))
        c.response()
    after_slow = total_spawned()
    c.close()
    expect(after_fast == before, f"100 x GET / spawned {after_fast - before} tasks (want 0)")
    expect(after_slow - after_fast == 5, f"5 x GET /slow spawned {after_slow - after_fast} tasks (want 5)")


def disconnect_during_slow(srv):
    """Clients that leave while their handler runs: late answers are dropped, no crash."""
    for _ in range(20):
        c = Http()
        c.send(get("/slow"))
        c.close()
    time.sleep(0.2)  # the tasks finish and find their connection gone
    expect(srv.alive(), "server still running")
    get_root(srv)


# ------------------------------------------------------------------ checks: workers (step 7)

def workers_share_load(srv):
    """Connections are spread over the workers by SO_REUSEPORT."""
    conns = [connect() for _ in range(40)]
    time.sleep(1.2)
    st = srv.stats()
    for s in conns:
        s.close()
    total = sum(w["open"] for w in st.values())
    busy = sum(1 for w in st.values() if w["open"] > 0)
    print(f"      (open per worker: { {k: v['open'] for k, v in st.items()} })")
    expect(total >= 40, f"{total} open, want 40")
    expect(busy >= min(2, len(st)), f"only {busy} worker(s) got connections")


# ------------------------------------------------------------------ steps

HTTP = [get_root, not_found, post_echo, pipelined, split_request, connection_close,
        half_close, http10, bad_requests, many_clients]
ASYNC = [slow, pipelined_slow_first, concurrent_slow, inline_without_task, disconnect_during_slow]

STEPS = {
    1: [open_and_close],
    2: [echo_small],
    3: [echo_small, echo_big_slow_reader, many_idle],
    4: HTTP,
    5: HTTP + [stats_task, idle_cpu],
    6: HTTP + [stats_task, idle_cpu] + ASYNC,
    7: HTTP + [stats_task, idle_cpu] + ASYNC + [workers_share_load],
}


def run(step):
    print(f"step{step}")
    srv = Server(step)
    failed = 0
    try:
        for check in STEPS[step]:
            try:
                check(srv)
                print(f"  PASS {check.__name__}")
            except Exception as e:  # noqa: BLE001
                failed += 1
                print(f"  FAIL {check.__name__}: {e}")
        if not srv.alive():
            failed += 1
            print("  FAIL server exited")
    finally:
        srv.stop()
    time.sleep(0.2)  # let the port go
    return failed


if __name__ == "__main__":
    arg = sys.argv[1] if len(sys.argv) > 1 else "all"
    steps = sorted(STEPS) if arg == "all" else [int(arg)]
    failures = sum(run(s) for s in steps)
    print("OK" if failures == 0 else f"{failures} FAILED")
    sys.exit(1 if failures else 0)
```

</details>

