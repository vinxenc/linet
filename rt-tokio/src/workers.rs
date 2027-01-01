use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::mpsc;
use std::thread;

use socket2::{Domain, Socket, Type};
use tokio::runtime;
use tokio::task::LocalSet;

/// The backlog of [`bind`]: what Linux allows by default.
const BACKLOG: i32 = 4096;

/// Opens one listener per worker, all on the same address.
///
/// The kernel gives each new client to one of them: spread evenly on Linux, but not on macOS,
/// where one listener may get them all. With port 0 the system picks one port for all; read
/// it with `local_addr`.
///
/// `::` is for clients of IPv4 too, and the same as `0.0.0.0` if the system has no IPv6.
///
/// The address is shared through `SO_REUSEPORT`, so starting the server twice as the same user
/// is not an error: both processes then get a part of the clients.
pub fn bind(addr: SocketAddr, workers: NonZeroUsize) -> io::Result<Vec<TcpListener>> {
    bind_with(addr, workers, BACKLOG)
}

/// [`bind`] with another `backlog`: how many clients the kernel keeps waiting per listener until
/// they are accepted. [`bind`] has 4096. The system may have a lower limit of its own:
/// `net.core.somaxconn` on Linux, and 128 by default on macOS.
pub fn bind_with(
    addr: SocketAddr,
    workers: NonZeroUsize,
    backlog: i32,
) -> io::Result<Vec<TcpListener>> {
    let first = listen_first(addr, backlog)?;
    let addr = first.local_addr()?; // the real port, if `addr` left it open
    let mut listeners = vec![first];
    for _ in 1..workers.get() {
        listeners.push(listen(addr, backlog)?);
    }
    Ok(listeners)
}

/// What [`bind`] says about `::`.
fn listen_first(addr: SocketAddr, backlog: i32) -> io::Result<TcpListener> {
    if addr.ip() != Ipv6Addr::UNSPECIFIED {
        return listen(addr, backlog);
    }
    let in_use = |e: &io::Error| e.kind() == ErrorKind::AddrInUse;
    let ipv4 = SocketAddr::from((Ipv4Addr::UNSPECIFIED, addr.port()));
    // macOS does not mind if another server has the port for IPv4. All clients of IPv4 would then go
    // to that one.
    if addr.port() != 0
        && let Err(e) = open(ipv4)
        && in_use(&e)
    {
        return Err(e);
    }
    match listen(addr, backlog) {
        Err(e) if !in_use(&e) => listen(ipv4, backlog),
        result => result,
    }
}

fn listen(addr: SocketAddr, backlog: i32) -> io::Result<TcpListener> {
    let sock = open(addr)?;
    sock.listen(backlog)?;
    Ok(sock.into())
}

/// A socket with this address that does not listen yet.
fn open(addr: SocketAddr) -> io::Result<Socket> {
    let sock = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    // As the standard library does: a restart need not wait for old connections to expire.
    sock.set_reuse_address(true)?;
    sock.set_reuse_port(true)?;
    if addr.is_ipv6() {
        sock.set_only_v6(false)?; // the default depends on the system
    }
    sock.bind(&addr.into())?;
    Ok(sock)
}

/// Runs `worker` once per listener, each on its own thread, and blocks until they end.
///
/// `worker` usually sets up the state of its thread, then calls [`serve`](crate::serve). Its
/// future never leaves that thread, so it may use `Rc` and `tokio::task::spawn_local`.
///
/// Returns the first error at once, without waiting for the other workers. They are not
/// stopped: they keep running until the process exits.
///
/// # Panics
/// If a worker panics, also at once.
pub fn run<W, Fut>(listeners: Vec<TcpListener>, worker: W) -> io::Result<()>
where
    W: FnOnce(TcpListener) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = io::Result<()>>,
{
    // A channel, not `join` in order: that would miss a failure behind a healthy worker.
    let (done, results) = mpsc::channel();
    for (i, listener) in listeners.into_iter().enumerate() {
        let (worker, done) = (worker.clone(), done.clone());
        let rt = runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        thread::Builder::new()
            .name(format!("linet-worker-{i}"))
            .spawn(move || {
                // Nothing the worker used is touched again after a panic.
                let result = catch_unwind(AssertUnwindSafe(|| {
                    LocalSet::new().block_on(&rt, async { worker(listener).await })
                }));
                let _ = done.send(result); // fails if `run` has already returned
                // Waits for `spawn_blocking` work, so only after a failure is reported.
                // `done` goes last: without a failure, `run` waits for that work too.
                drop(rt);
                drop(done);
            })?;
    }
    drop(done); // or `results` would never end
    for result in results {
        result.unwrap_or_else(|panic| resume_unwind(panic))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::pending;
    use std::net::TcpStream;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;

    const LOCALHOST: &str = "127.0.0.1:0";

    fn listeners(n: usize) -> Vec<TcpListener> {
        bind(LOCALHOST.parse().unwrap(), NonZeroUsize::new(n).unwrap()).unwrap()
    }

    #[test]
    fn all_listeners_share_the_port_the_system_picked() {
        let addrs: Vec<_> = listeners(3)
            .iter()
            .map(|l| l.local_addr().unwrap())
            .collect();
        assert_ne!(addrs[0].port(), 0);
        assert_eq!(addrs, [addrs[0]; 3]);
    }

    #[test]
    fn a_port_owned_by_another_server_is_refused() {
        let other = TcpListener::bind(LOCALHOST).unwrap(); // without `SO_REUSEPORT`
        let err = bind(other.local_addr().unwrap(), NonZeroUsize::MIN).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    }

    #[test]
    fn the_address_for_all_is_for_ipv4_and_ipv6() {
        let listeners = bind((Ipv6Addr::UNSPECIFIED, 0).into(), NonZeroUsize::MIN).unwrap();
        let addr = listeners[0].local_addr().unwrap();
        TcpStream::connect((Ipv4Addr::LOCALHOST, addr.port())).unwrap();
        // Not on a system without IPv6.
        if TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
            TcpStream::connect((Ipv6Addr::LOCALHOST, addr.port())).unwrap();
        }
        // A second server with the same port is no error, as `bind` says.
        bind(addr, NonZeroUsize::MIN).unwrap();
    }

    #[test]
    fn a_port_owned_by_another_server_for_ipv4_is_refused_for_all() {
        let other = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap(); // without `SO_REUSEPORT`
        let port = other.local_addr().unwrap().port();
        let err = bind((Ipv6Addr::UNSPECIFIED, port).into(), NonZeroUsize::MIN).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    }

    #[test]
    fn a_full_backlog_makes_clients_wait() {
        let connects = |backlog| {
            let addr = LOCALHOST.parse().unwrap();
            let listeners = bind_with(addr, NonZeroUsize::MIN, backlog).unwrap();
            let addr = listeners[0].local_addr().unwrap();
            // Nobody accepts them, so each takes a place.
            let clients: Vec<_> = (0..20)
                .map_while(|_| TcpStream::connect_timeout(&addr, Duration::from_millis(200)).ok())
                .collect();
            clients.len()
        };
        // macOS connects them all the same.
        assert!(connects(1) < 20 || !cfg!(target_os = "linux"));
        assert_eq!(connects(BACKLOG), 20);
    }

    #[test]
    fn each_worker_has_its_own_thread_and_can_spawn_local_tasks() {
        let (seen, names) = mpsc::channel();
        run(listeners(3), move |_| async move {
            let shared = Rc::new(Cell::new(0)); // not `Send`: must stay on this thread
            let task = shared.clone();
            tokio::task::spawn_local(async move { task.set(1) })
                .await
                .unwrap();
            assert_eq!(shared.get(), 1);
            seen.send(thread::current().name().unwrap().to_owned())
                .unwrap();
            Ok(())
        })
        .unwrap();
        let mut names: Vec<_> = names.iter().collect();
        names.sort();
        assert_eq!(
            names,
            ["linet-worker-0", "linet-worker-1", "linet-worker-2"]
        );
    }

    /// Runs three workers of which only the last ends, by calling `fail`.
    fn run_with_one_failure(fail: fn() -> io::Result<()>) -> io::Result<()> {
        run(listeners(3), move |_| async move {
            if thread::current().name() == Some("linet-worker-2") {
                return fail();
            }
            pending().await
        })
    }

    #[test]
    fn an_error_is_returned_while_other_workers_run() {
        let err = run_with_one_failure(|| Err(io::Error::other("no database"))).unwrap_err();
        assert_eq!(err.to_string(), "no database");
    }

    #[test]
    #[should_panic(expected = "worker bug")]
    fn a_panic_is_passed_on_while_other_workers_run() {
        let _ = run_with_one_failure(|| panic!("worker bug"));
    }

    /// Runs one worker that ends with `end` while its blocking task still runs. Returns what
    /// `run` did, and whether the blocking task was still running after it.
    fn run_with_blocking_work(
        end: fn() -> io::Result<()>,
    ) -> (thread::Result<io::Result<()>>, bool) {
        let (release, released) = mpsc::channel::<()>();
        let released = Arc::new(Mutex::new(Some(released)));
        let result = catch_unwind(|| {
            run(listeners(1), move |_| async move {
                let released = released.lock().unwrap().take().unwrap();
                let (start, started) = mpsc::channel();
                tokio::task::spawn_blocking(move || {
                    start.send(()).unwrap();
                    let _ = released.recv_timeout(Duration::from_secs(1));
                });
                started.recv().unwrap(); // a task that has not started would be cancelled
                end()
            })
        });
        // Fails if the task has ended and dropped its receiver.
        (result, release.send(()).is_ok())
    }

    #[test]
    fn an_error_does_not_wait_for_blocking_work() {
        let (result, running) = run_with_blocking_work(|| Err(io::Error::other("no database")));
        assert_eq!(result.unwrap().unwrap_err().to_string(), "no database");
        assert!(running);
    }

    #[test]
    fn a_panic_does_not_wait_for_blocking_work() {
        let (result, running) = run_with_blocking_work(|| panic!("worker bug"));
        assert!(result.is_err());
        assert!(running);
    }

    #[test]
    fn a_worker_that_ends_well_finishes_its_blocking_work() {
        let (result, running) = run_with_blocking_work(|| Ok(()));
        result.unwrap().unwrap();
        assert!(!running);
    }
}
