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
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;
use std::{io, thread};

use linet::{AcceptPolicy, Admit, App, Plugin, Server, WorkerStats};
use linet_plugins::{AcceptLimits, Entry, Logger, SlowPolls};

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

/// Counts the connections and the requests of one worker, and has a page with the numbers of all.
#[derive(Clone)]
struct Prometheus {
    workers: Arc<Vec<Metrics>>,
    worker: usize,
}

impl Prometheus {
    fn mine(&self) -> &Metrics {
        &self.workers[self.worker]
    }
}

impl<S: 'static> Plugin<S> for Prometheus {
    fn install(self, app: &mut App<S>) {
        let counted = self.clone();
        app.use_plugin(Logger::new(move |entry| counted.mine().request(entry)));
        app.accept_policy(self.clone());
        app.get("/metrics", async move |_, res| {
            let res = res.header("Content-Type", "text/plain; version=0.0.4");
            res.send(report(&self.workers))
        });
    }
}

impl AcceptPolicy for Prometheus {
    fn on_accept(&mut self, _peer: SocketAddr, stats: &WorkerStats) -> Admit {
        // Not open yet, but it will be, unless it is closed at once, which `AcceptLimits` never does.
        self.mine().connections(&WorkerStats {
            open: stats.open + 1,
            ..*stats
        });
        Admit::Accept
    }

    fn on_close(&mut self, stats: &WorkerStats) {
        self.mine().connections(stats);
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
    let count = thread::available_parallelism()?.get();
    let workers: Arc<Vec<_>> = Arc::new((0..count).map(|_| Metrics::default()).collect());
    let started = Arc::new(AtomicUsize::new(0));
    println!("listening on http://127.0.0.1:8080 with {count} workers");
    let server = Server::new().workers(count);
    server.listen("127.0.0.1:8080", async move || {
        let worker = started.fetch_add(1, Relaxed);
        let mut app = App::new();
        app.use_plugin(Prometheus { workers, worker })
            .use_plugin(AcceptLimits::new(MAX_OPEN, MAX_PER_SECOND))
            .use_plugin(SlowPolls::new(Duration::from_millis(10), |slow| {
                eprintln!("held up for {:?}: {} {}", slow.time, slow.method, slow.path);
            }));
        app.get("/", async |_, res| res.send("Hello, World!"));
        #[expect(clippy::disallowed_methods, reason = "shows what not to do")]
        app.get("/block", async |_, res| {
            thread::sleep(Duration::from_millis(50));
            res.send("the other clients of this worker had to wait")
        });
        app
    })
}
