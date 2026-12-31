//! Numbers for Prometheus, clients that are refused when there are too many, and a warning if a
//! handler holds up its worker:
//!
//! ```sh
//! cargo run --release -p linet-plugins --example metrics
//! curl http://127.0.0.1:8080/
//! curl http://127.0.0.1:8080/block # and see the warning of the server
//! curl http://127.0.0.1:8080/metrics
//! ```

use std::fmt::Write;
use std::future::pending;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;
use std::{io, thread};

use linet_http::{App, Http1};
use linet_io::{AcceptPolicy, Admit, Watermarks, WorkerStats};
use linet_plugins::{AcceptLimits, Entry, logger, slow_polls};
use linet_rt_tokio::{bind, run, serve_with};

/// Of each worker, not of the whole server.
const MAX_OPEN: usize = 10_000;
const MAX_PER_SECOND: u32 = 2_000;

/// Of one worker. Only that one writes, and whichever gets the request for `/metrics` reads all.
#[derive(Default)]
struct Metrics {
    open: AtomicU64,
    accepted: AtomicU64,
    /// By the first digit of the status, from 1 on.
    requests: [AtomicU64; 5],
    micros: AtomicU64,
}

impl Metrics {
    fn connections(&self, stats: &WorkerStats) {
        self.open.store(stats.open as u64, Relaxed);
        self.accepted.store(stats.accepted, Relaxed);
    }

    fn request(&self, entry: Entry) {
        if let Some(count) = self
            .requests
            .get(usize::from(entry.status / 100).wrapping_sub(1))
        {
            count.fetch_add(1, Relaxed);
        }
        self.micros
            .fetch_add(entry.time.as_micros() as u64, Relaxed);
    }
}

/// The limits, and a copy of the numbers of the worker.
struct Counted {
    limits: AcceptLimits,
    metrics: Arc<Vec<Metrics>>,
    worker: usize,
}

impl AcceptPolicy for Counted {
    fn on_accept(&mut self, peer: SocketAddr, stats: &WorkerStats) -> Admit {
        // Not open yet, but it will be, unless it is closed at once, which `limits` never does.
        self.metrics[self.worker].connections(&WorkerStats {
            open: stats.open + 1,
            ..*stats
        });
        self.limits.on_accept(peer, stats)
    }

    fn on_close(&mut self, stats: &WorkerStats) {
        self.metrics[self.worker].connections(stats);
    }
}

/// The text format of Prometheus.
fn report(workers: &[Metrics]) -> String {
    let sum = |value: fn(&Metrics) -> &AtomicU64| -> u64 {
        workers.iter().map(|m| value(m).load(Relaxed)).sum()
    };
    let mut text = format!(
        "# TYPE connections_open gauge\nconnections_open {}\n\
         # TYPE connections_accepted_total counter\nconnections_accepted_total {}\n\
         # TYPE request_seconds_total counter\nrequest_seconds_total {}\n\
         # TYPE requests_total counter\n",
        sum(|m| &m.open),
        sum(|m| &m.accepted),
        sum(|m| &m.micros) as f64 / 1e6,
    );
    for class in 0..5 {
        let count: u64 = workers
            .iter()
            .map(|m| m.requests[class].load(Relaxed))
            .sum();
        let _ = writeln!(text, "requests_total{{status=\"{}xx\"}} {count}", class + 1);
    }
    text
}

fn main() -> io::Result<()> {
    let workers = thread::available_parallelism()?;
    let metrics: Arc<Vec<_>> = Arc::new((0..workers.get()).map(|_| Metrics::default()).collect());
    let started = Arc::new(AtomicUsize::new(0));
    let listeners = bind(([127, 0, 0, 1], 8080).into(), workers)?;
    println!("listening on http://127.0.0.1:8080 with {workers} workers");
    run(listeners, move |listener| async move {
        let worker = started.fetch_add(1, Relaxed);
        let mut app = App::with_state(metrics.clone());
        let counted = metrics.clone();
        app.use_(logger(move |entry| counted[worker].request(entry)));
        app.use_(slow_polls(Duration::from_millis(10), |slow| {
            eprintln!("held up for {:?}: {} {}", slow.time, slow.method, slow.path);
        }));
        app.get("/", async |_, res| res.send("Hello, World!"));
        #[expect(clippy::disallowed_methods, reason = "shows what not to do")]
        app.get("/block", async |_, res| {
            thread::sleep(Duration::from_millis(50));
            res.send("the other clients of this worker had to wait")
        });
        app.get("/metrics", async |req, res| {
            let res = res.header("Content-Type", "text/plain; version=0.0.4");
            res.send(report(req.state()))
        });
        let http = Http1::new(app.into_handler());
        let policy = Counted {
            limits: AcceptLimits::new(MAX_OPEN, MAX_PER_SECOND),
            metrics,
            worker,
        };
        let wm = Watermarks::default();
        serve_with(
            listener,
            wm,
            policy,
            || http.handler(),
            pending(),
            Duration::ZERO,
        )
        .await
    })
}
