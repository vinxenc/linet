use std::error::Error;
use std::net::{Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::num::NonZeroUsize;
use std::time::Duration;
use std::{io, process, thread};

#[cfg(feature = "tls")]
use linet_http::Tls;
use linet_http::{App, Config};
use linet_io::{AcceptPolicy, Watermarks};
use linet_rt_tokio::{bind, run, serve_with};
use tokio::runtime;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

/// Serves an app on `port`, for clients from everywhere, as Express does: with IPv4 and IPv6, if the
/// system has it. The same as [`Server::listen`] on `[::]` with the default settings.
///
/// ```no_run
/// # use linet::App;
/// linet::listen(8080, async || {
///     let mut app = App::new();
///     app.get("/", async |_, res| res.send("Hello, World!"));
///     app
/// })
/// # .unwrap();
/// ```
///
/// # Errors
/// As for [`Server::listen`].
pub fn listen<S, F, O>(port: u16, app: F) -> io::Result<()>
where
    S: 'static,
    F: AsyncFnOnce() -> O + Clone + Send + 'static,
    O: Into<Result<App<S>, Box<dyn Error + Send + Sync>>>,
{
    Server::new().listen((Ipv6Addr::UNSPECIFIED, port), app)
}

/// The settings of a server, all with a default.
///
/// ```no_run
/// use linet::{App, Config, Server};
///
/// let config = Config { max_body: 10 * 1024 * 1024, ..Config::default() };
/// Server::new()
///     .workers(2)
///     .config(config)
///     .listen("127.0.0.1:8080", async || App::new())
/// # .unwrap();
/// ```
#[derive(Clone, Debug)]
#[must_use = "it does nothing until `listen`"]
pub struct Server<P = ()> {
    workers: Option<NonZeroUsize>,
    config: Config,
    grace: Duration,
    policy: P,
    #[cfg(feature = "tls")]
    tls: Option<Tls>,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            workers: None,
            config: Config::default(),
            // Less than the 10 s after which `docker stop` kills.
            grace: Duration::from_secs(8),
            policy: (),
            #[cfg(feature = "tls")]
            tls: None,
        }
    }
}

impl Server {
    pub fn new() -> Self {
        Self::default()
    }
}

impl<P> Server<P> {
    /// How many threads serve clients, each with an app of its own. The default is one per core.
    ///
    /// # Panics
    /// If it is 0.
    pub fn workers(mut self, workers: usize) -> Self {
        self.workers = Some(NonZeroUsize::new(workers).expect("at least one worker"));
        self
    }

    /// Limits and timeouts of a connection.
    pub fn config(mut self, config: Config) -> Self {
        self.config = config;
        self
    }

    /// How long open requests may still take after a signal to stop. The default is 8 s.
    pub fn grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// Decides about each new client, for example to limit how many connections there are: without one,
    /// only the system limits them, and each can hold a body of [`Config::max_body`]. `AcceptLimits` of
    /// `linet-plugins` is a ready one.
    ///
    /// Every worker gets a clone, and counts only its own connections. So a limit for the whole server
    /// has to be divided by the number of workers.
    ///
    /// ```no_run
    /// use std::net::SocketAddr;
    ///
    /// use linet::{AcceptPolicy, Admit, App, Server, WorkerStats};
    ///
    /// #[derive(Clone)]
    /// struct AtMost(usize);
    ///
    /// impl AcceptPolicy for AtMost {
    ///     fn on_accept(&mut self, _peer: SocketAddr, stats: &WorkerStats) -> Admit {
    ///         if stats.open < self.0 { Admit::Accept } else { Admit::Close }
    ///     }
    /// }
    ///
    /// Server::new()
    ///     .accept_policy(AtMost(1000))
    ///     .listen("127.0.0.1:8080", async || App::new())
    /// # .unwrap();
    /// ```
    ///
    /// With `tls`, [`Admit::Respond`](linet_io::Admit::Respond) does not reach the client: it is not
    /// encrypted.
    pub fn accept_policy<Q: AcceptPolicy>(self, policy: Q) -> Server<Q> {
        Server {
            workers: self.workers,
            config: self.config,
            grace: self.grace,
            policy,
            #[cfg(feature = "tls")]
            tls: self.tls,
        }
    }

    /// HTTPS instead of HTTP.
    #[cfg(feature = "tls")]
    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Serves until the process gets SIGINT (Ctrl-C) or SIGTERM (`kill`, `docker stop`). Then it
    /// answers the requests that have begun, for at most [`grace`](Self::grace), and returns. A
    /// second signal ends the process at once, with status 130.
    ///
    /// `[::]:8080` is for clients from everywhere, and `0.0.0.0:8080` for those with IPv4. Of a name
    /// with several addresses only one is used, the first for IPv4 if there is one: so `localhost` is
    /// `127.0.0.1`.
    ///
    /// `app` runs once per worker, on its thread: so the state of an app needs no lock, but every
    /// worker has its own. It can await, e.g. a connection to a database, and return the [`App`], or a
    /// `Result` with it if that can fail. What all workers share goes in from outside:
    ///
    /// ```no_run
    /// use std::sync::Arc;
    /// use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    ///
    /// use linet::App;
    ///
    /// let hits = Arc::new(AtomicU64::new(0));
    /// linet::listen(8080, async move || {
    ///     let motd = tokio::fs::read_to_string("motd.txt").await?;
    ///     let mut app = App::with_state(hits);
    ///     app.get("/", async move |req, res| {
    ///         let hit = req.state().fetch_add(1, Relaxed) + 1;
    ///         res.send(format!("{motd}\nvisitor {hit}"))
    ///     });
    ///     Ok(app)
    /// })
    /// # .unwrap();
    /// ```
    ///
    /// # Errors
    /// If the address cannot be used, or `app` fails in one of the workers. The others are not stopped
    /// then: end the process.
    ///
    /// # Panics
    /// If `app` panics, or a value of the [`Config`] is not possible.
    pub fn listen<S, F, O>(self, addr: impl ToSocketAddrs, app: F) -> io::Result<()>
    where
        P: AcceptPolicy + Clone + Send + 'static,
        S: 'static,
        F: AsyncFnOnce() -> O + Clone + Send + 'static,
        O: Into<Result<App<S>, Box<dyn Error + Send + Sync>>>,
    {
        let addr = one_of(addr.to_socket_addrs()?);
        let addr = addr.ok_or_else(|| io::Error::other("the name has no address"))?;
        let workers = self
            .workers
            .map_or_else(thread::available_parallelism, Ok)?;
        let listeners = bind(addr, workers)?;
        let stopping = stop_signal()?;
        run(listeners, move |listener| async move {
            let mut stopping = stopping;
            let app = tokio::select! {
                app = app() => app.into().map_err(into_io)?,
                // Else Ctrl-C would do nothing while `app` waits for a database that is down.
                _ = stopping.wait_for(|&stop| stop) => return Ok(()),
            };
            let http = app.into_http1(self.config);
            let handler = || {
                #[cfg(feature = "tls")]
                if let Some(tls) = &self.tls {
                    return tls.handler(http.handler());
                }
                http.handler()
            };
            let stop = async { drop(stopping.wait_for(|&stop| stop).await) };
            let wm = Watermarks::default();
            serve_with(listener, wm, self.policy, handler, stop, self.grace).await
        })
    }
}

/// What [`Server::listen`] says about names. A client that gets both addresses of `localhost` tries the
/// other one if `::1` refuses it, but one that asks for `127.0.0.1` has no other.
fn one_of(addrs: impl Iterator<Item = SocketAddr>) -> Option<SocketAddr> {
    addrs.min_by_key(SocketAddr::is_ipv6) // the first of those that are equal
}

fn into_io(error: Box<dyn Error + Send + Sync>) -> io::Error {
    let error = error.downcast::<io::Error>();
    error.map_or_else(io::Error::other, |error| *error)
}

/// Turns true at the first SIGINT or SIGTERM. One place waits for them, and the channel keeps it for
/// workers that start later.
fn stop_signal() -> io::Result<watch::Receiver<bool>> {
    let rt = runtime::Builder::new_current_thread().enable_io().build()?;
    let (mut interrupt, mut terminate) = {
        let _context = rt.enter();
        (
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        )
    };
    let (stop, stopping) = watch::channel(false);
    let wait = async move {
        loop {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
            // The server has failed, or this is the second one: nobody would stop. The default
            // action of the signals is gone for good, so that is up to us. `is_closed` first: after
            // `send_replace`, workers that have just stopped look the same as failed ones.
            if stop.is_closed() || stop.send_replace(true) {
                process::exit(130);
            }
        }
    };
    thread::Builder::new()
        .name("linet-signals".to_owned())
        .spawn(move || rt.block_on(wait))?;
    Ok(stopping)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::pending;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::Arc;

    use linet_io::{Admit, WorkerStats};

    use super::*;

    const HOST: &str = "127.0.0.1";

    /// A server in a process of its own, because signals are for a whole process: this test binary
    /// again, with only the test `server_process`.
    struct Process {
        child: Child,
        port: u16,
        lines: std::io::Lines<BufReader<std::process::ChildStdout>>,
    }

    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Process {
        fn start(kind: &str) -> Self {
            let free = TcpListener::bind((HOST, 0)).unwrap();
            let port = free.local_addr().unwrap().port();
            drop(free);
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "server::tests::server_process", "--nocapture"])
                .env("LINET_TEST_SERVER", kind)
                .env("LINET_TEST_PORT", port.to_string())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let lines = BufReader::new(child.stdout.take().unwrap()).lines();
            Self { child, port, lines }
        }

        /// Waits until the server prints `text`.
        fn wait_for(&mut self, text: &str) {
            let found = self.lines.any(|line| line.unwrap().ends_with(text));
            assert!(found, "the server ended without {text}");
        }

        fn send(&self, path: &str) -> TcpStream {
            let mut client = TcpStream::connect((HOST, self.port)).unwrap();
            let time = Some(Duration::from_secs(10));
            client.set_read_timeout(time).unwrap();
            let head = format!("GET {path} HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n");
            client.write_all(head.as_bytes()).unwrap();
            client
        }

        fn signal(&self, name: &str) {
            let id = self.child.id().to_string();
            let status = Command::new("kill").args([name, &id]).status().unwrap();
            assert!(status.success());
        }

        fn end(mut self) -> ExitStatus {
            self.child.wait().unwrap()
        }
    }

    #[derive(Clone)]
    struct AtMost(usize);

    impl AcceptPolicy for AtMost {
        fn on_accept(&mut self, _peer: SocketAddr, stats: &WorkerStats) -> Admit {
            if stats.open < self.0 {
                Admit::Accept
            } else {
                Admit::Respond(b"full")
            }
        }
    }

    fn answer(mut client: TcpStream) -> String {
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        answer
    }

    /// Not a test of its own: see [`Process`].
    #[test]
    fn server_process() {
        let Ok(kind) = std::env::var("LINET_TEST_SERVER") else {
            return;
        };
        let port: u16 = std::env::var("LINET_TEST_PORT").unwrap().parse().unwrap();
        let server = Server::new().workers(1).grace(Duration::from_secs(60));
        let server = server.accept_policy(AtMost(if kind == "full" { 1 } else { 1000 }));
        let result = server.listen((HOST, port), async move || {
            if kind == "setup" {
                println!("\nsetup");
                pending::<()>().await;
            }
            let mut app = App::with_state(Cell::new(0));
            app.get("/count", async |req, res| {
                req.state().set(req.state().get() + 1);
                res.send(req.state().get().to_string())
            });
            app.get("/slow", async |_, res| {
                println!("\nslow");
                tokio::time::sleep(Duration::from_millis(300)).await;
                res.send("done")
            });
            app.get("/never", async |_, _| {
                println!("\nnever");
                pending::<linet_http::Sent>().await
            });
            println!("\nready");
            app
        });
        result.unwrap();
    }

    #[test]
    fn a_signal_lets_open_requests_finish() {
        for signal in ["-INT", "-TERM"] {
            let mut server = Process::start("app");
            server.wait_for("ready");
            for n in 1..=2 {
                let answer = answer(server.send("/count"));
                assert!(answer.ends_with(&format!("\r\n\r\n{n}")), "{answer}");
            }
            let slow = server.send("/slow");
            server.wait_for("slow");
            server.signal(signal);
            let answer = answer(slow);
            assert!(answer.ends_with("\r\n\r\ndone"), "{answer}");
            assert!(server.end().success(), "{signal}");
        }
    }

    #[test]
    fn a_policy_limits_the_connections() {
        let mut server = Process::start("full");
        server.wait_for("ready");
        let _first = server.send("/never");
        server.wait_for("never");
        assert_eq!(answer(server.send("/count")), "full");
    }

    #[test]
    fn a_second_signal_ends_the_process() {
        let mut server = Process::start("app");
        server.wait_for("ready");
        let _client = server.send("/never");
        server.wait_for("never");
        server.signal("-INT");
        // Two signals at once may count as one. So wait until the first has closed the listener.
        let start = std::time::Instant::now();
        while TcpStream::connect((HOST, server.port)).is_ok() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "it still accepts"
            );
            thread::yield_now();
        }
        server.signal("-INT");
        assert_eq!(server.end().code(), Some(130));
    }

    #[test]
    fn a_name_stands_for_its_first_address_for_ipv4() {
        for (addrs, expected) in [
            (
                &["[::1]:1", "127.0.0.1:1", "127.0.0.2:1"][..],
                Some("127.0.0.1:1"),
            ),
            (&["[::1]:1", "[::2]:1"], Some("[::1]:1")),
            (&[], None),
        ] {
            let addrs = addrs.iter().map(|addr| addr.parse().unwrap());
            assert_eq!(one_of(addrs), expected.map(|addr| addr.parse().unwrap()));
        }
    }

    #[test]
    fn a_signal_also_ends_the_setup() {
        let mut server = Process::start("setup");
        server.wait_for("setup");
        server.signal("-TERM");
        assert!(server.end().success());
    }

    #[test]
    fn an_app_that_cannot_be_made_is_an_error() {
        let server = Server::new().workers(2);
        let shared = Arc::new("no database".to_owned()); // each worker gets a clone
        let error = server.clone().listen((HOST, 0), async move || {
            if !shared.is_empty() {
                Err(io::Error::other(shared.as_str()))?;
            }
            Ok(App::new())
        });
        assert_eq!(error.unwrap_err().to_string(), "no database");

        // Not one error inside another.
        let error = server.listen((HOST, 0), async || {
            std::fs::read("/no/such/file")?;
            Ok(App::new())
        });
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    #[should_panic(expected = "at least one worker")]
    fn no_workers() {
        let _ = Server::new().workers(0);
    }
}
