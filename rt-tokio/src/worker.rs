use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::time::Duration;

use linet_core::{GenSlab, Handle};
use linet_io::{ConnectionHandler, Readiness, Watermarks};
use mio::event::Event;
use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Registry, Token};
use tokio::io::unix::AsyncFd;

use crate::Conn;

/// Never a connection: that would need 2^32 of them open at once.
const LISTENER: Token = Token(usize::MAX);
/// Events handled before other tasks on this thread get a turn. Tiny in unit tests, so that
/// a few connections already need several batches.
const EVENTS_CAP: usize = if cfg!(test) { 2 } else { 256 };
/// Reads from one connection before the others get a turn.
const READS_CAP: usize = 16;
/// Size of the read buffer shared by all connections of a worker.
const READ_BUF: usize = 16 * 1024;

/// One connection with its protocol logic.
struct Slot {
    conn: Conn<TcpStream>,
    handler: Box<dyn ConnectionHandler>,
    /// The socket is currently registered for `WRITABLE`.
    watching_write: bool,
    /// Already in `Worker::queue`.
    queued: bool,
}

/// Budget per connection, generation included; the handler's own data comes on top.
const _: () = assert!(size_of::<(u32, Slot)>() <= 128);

struct Worker<F> {
    listener: TcpListener,
    registry: Registry,
    conns: GenSlab<Slot>,
    /// Connections with something to do, each at most once.
    queue: VecDeque<Handle>,
    rbuf: Box<[u8]>,
    wm: Watermarks,
    new_handler: F,
}

/// Accepts connections and runs their handlers, all in this one future.
///
/// `new_handler` makes the handler of each new connection. Returns only if the event loop
/// itself fails. Dropping the future closes every connection without calling `on_close`.
///
/// # Panics
/// If called outside a tokio runtime with I/O enabled.
pub async fn serve<F>(
    listener: std::net::TcpListener,
    wm: Watermarks,
    new_handler: F,
) -> io::Result<()>
where
    F: FnMut() -> Box<dyn ConnectionHandler>,
{
    listener.set_nonblocking(true)?;
    let mut listener = TcpListener::from_std(listener);
    let poll = Poll::new()?;
    poll.registry()
        .register(&mut listener, LISTENER, Interest::READABLE)?;
    let mut worker = Worker {
        listener,
        registry: poll.registry().try_clone()?,
        conns: GenSlab::new(),
        queue: VecDeque::new(),
        rbuf: vec![0; READ_BUF].into(),
        wm,
        new_handler,
    };

    let mut poll = watch(poll)?;
    let mut events = Events::with_capacity(EVENTS_CAP);
    loop {
        // Sleeps until mio has events; returns at once while the ready flag is still set.
        let mut guard = poll.readable_mut().await?;
        let more = worker.turn(guard.get_inner_mut(), &mut events)?;
        if more {
            // Keep the flag: tokio reports only new events, not the ones left behind.
            tokio::task::yield_now().await;
        } else {
            guard.clear_ready();
        }
    }
}

/// Lets tokio wake this task when `poll` has events.
#[expect(
    unsafe_code,
    reason = "tokio has no safe way to watch a file descriptor"
)]
fn watch(poll: Poll) -> io::Result<AsyncFd<Poll>> {
    // SAFETY: the `AsyncFd` owns `poll`, which keeps the same descriptor open until it is
    // dropped. `serve` only calls `Poll::poll` through the `AsyncFd`; it never replaces it.
    let fd = unsafe { AsyncFd::register_with_interest(poll, tokio::io::Interest::READABLE) }?;
    Ok(fd)
}

impl<F: FnMut() -> Box<dyn ConnectionHandler>> Worker<F> {
    /// Handles one batch of events without blocking. True if there is more to do right now.
    fn turn(&mut self, poll: &mut Poll, events: &mut Events) -> io::Result<bool> {
        match poll.poll(events, Some(Duration::ZERO)) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => return Ok(true),
            Err(e) => return Err(e),
        }
        let mut count = 0;
        for event in events.iter() {
            count += 1;
            if event.token() == LISTENER {
                self.accept();
            } else {
                self.wake(Handle::from_token(event.token().0), readiness(event));
            }
        }
        // Only what is queued now: a busy connection queues itself again for the next turn.
        for _ in 0..self.queue.len() {
            if let Some(handle) = self.queue.pop_front() {
                self.drive(handle);
            }
        }
        // A full batch may have left events behind, and they are not reported to tokio again.
        Ok(count == EVENTS_CAP || !self.queue.is_empty())
    }

    /// Accepts until `WouldBlock`: one event can stand for many connections.
    fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((sock, _)) => self.open(sock),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                // Only this client is gone; others may be waiting behind it.
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::ConnectionAborted | ErrorKind::Interrupted
                    ) => {}
                // ponytail: out of file descriptors. Clients already waiting are accepted
                // only once another one connects; retry from the timer wheel when it exists.
                Err(_) => return,
            }
        }
    }

    fn open(&mut self, sock: TcpStream) {
        let _ = sock.set_nodelay(true); // only a latency hint
        let handle = self.conns.insert(Slot {
            conn: Conn::new(sock),
            handler: (self.new_handler)(),
            watching_write: false,
            queued: false,
        });
        self.watch_conn(handle, true);
    }

    /// Registers a connection's socket, or updates what it is watched for.
    fn watch_conn(&mut self, handle: Handle, new: bool) {
        let Some(slot) = self.conns.get_mut(handle) else {
            return;
        };
        let interest = if slot.watching_write {
            Interest::READABLE | Interest::WRITABLE
        } else {
            Interest::READABLE
        };
        let token = Token(handle.to_token());
        let sock = slot.conn.socket_mut();
        let result = if new {
            self.registry.register(sock, token, interest)
        } else {
            self.registry.reregister(sock, token, interest)
        };
        if result.is_err() {
            self.close(handle); // without events it would hang forever
        }
    }

    /// Records an event and queues its connection. A stale handle is ignored.
    fn wake(&mut self, handle: Handle, ready: Readiness) {
        let Some(slot) = self.conns.get_mut(handle) else {
            return;
        };
        slot.conn.set_ready(ready);
        if !slot.queued {
            slot.queued = true;
            self.queue.push_back(handle);
        }
    }

    /// Moves a connection forward as far as it can go, up to `READS_CAP`.
    fn drive(&mut self, handle: Handle) {
        let Some(slot) = self.conns.get_mut(handle) else {
            return;
        };
        slot.queued = false;
        let Slot { conn, handler, .. } = slot;

        if conn.flush(self.wm) {
            handler.on_writable(&mut conn.io(self.wm));
        }
        let mut reads = 0;
        while reads < READS_CAP && conn.read(&mut self.rbuf) {
            handler.on_data(&mut conn.io(self.wm));
            reads += 1;
        }

        if conn.is_finished() {
            self.close(handle);
            return;
        }
        let wants_write = conn.wants_write();
        if reads == READS_CAP {
            slot.queued = true;
            self.queue.push_back(handle);
        }
        if wants_write != slot.watching_write {
            slot.watching_write = wants_write;
            self.watch_conn(handle, false);
        }
    }

    /// Forgets a connection. Dropping its socket closes it, which also ends its registration.
    fn close(&mut self, handle: Handle) {
        if let Some(mut slot) = self.conns.remove(handle) {
            slot.handler.on_close();
        }
    }
}

/// What an event means for `Conn`. Hang-ups and errors count as ready, so that the next read
/// or write runs into them.
fn readiness(event: &Event) -> Readiness {
    let mut ready = Readiness::EMPTY;
    if event.is_readable() || event.is_read_closed() || event.is_error() {
        ready |= Readiness::READABLE;
    }
    if event.is_writable() || event.is_write_closed() || event.is_error() {
        ready |= Readiness::WRITABLE;
    }
    ready
}

/// Unit tests: real sockets, with the clients as tokio tasks on the server's own thread.
#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Write;
    use std::net::SocketAddr;
    use std::rc::Rc;
    use std::thread;

    use linet_io::IoContext;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream as Client;
    use tokio::time::{sleep, timeout};

    use super::*;

    /// Echoes, taking `delay` per call; counts how often `on_close` runs.
    #[derive(Clone, Default)]
    struct Echo {
        closed: Rc<Cell<usize>>,
        delay: Duration,
    }

    impl ConnectionHandler for Echo {
        fn on_data(&mut self, io: &mut dyn IoContext) {
            thread::sleep(self.delay);
            let data = io.read_buf().to_vec();
            io.write(&data);
            io.consume(data.len());
            if io.readiness().contains(Readiness::READ_CLOSED) {
                io.shutdown();
            }
        }

        fn on_timeout(&mut self, io: &mut dyn IoContext) {
            io.stop();
        }

        fn on_close(&mut self) {
            self.closed.set(self.closed.get() + 1);
        }
    }

    /// Runs `client` against a server on the same thread; fails if it takes too long.
    async fn with_server<T>(echo: &Echo, client: impl AsyncFnOnce(SocketAddr) -> T) -> T {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = serve(listener, Watermarks::default(), || Box::new(echo.clone()));
        tokio::select! {
            result = server => panic!("server ended: {result:?}"),
            out = timeout(Duration::from_secs(10), client(addr)) => out.expect("client is stuck"),
        }
    }

    async fn echo_once(client: &mut Client, message: &[u8]) {
        client.write_all(message).await.unwrap();
        let mut got = vec![0; message.len()];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(got, message);
    }

    #[tokio::test]
    async fn echoes_and_closes_once_the_peer_is_done() {
        let echo = Echo::default();
        with_server(&echo, async |addr| {
            for _ in 0..3 {
                let mut c = Client::connect(addr).await.unwrap();
                echo_once(&mut c, b"hello").await;
                echo_once(&mut c, b"again").await;
                c.shutdown().await.unwrap();
                assert_eq!(c.read(&mut [0; 8]).await.unwrap(), 0);
            }
        })
        .await;
        assert_eq!(echo.closed.get(), 3);
    }

    #[tokio::test]
    async fn more_ready_connections_than_one_batch_holds() {
        with_server(&Echo::default(), async |addr| {
            let mut clients = Vec::new();
            for _ in 0..EVENTS_CAP * 5 {
                clients.push(Client::connect(addr).await.unwrap());
            }
            for _ in 0..3 {
                for c in &mut clients {
                    c.write_all(b"ping").await.unwrap(); // all ready before the server runs
                }
                for c in &mut clients {
                    let mut got = [0; 4];
                    c.read_exact(&mut got).await.unwrap();
                    assert_eq!(&got, b"ping");
                }
            }
        })
        .await;
    }

    #[tokio::test]
    async fn slow_reader_gets_everything() {
        let sent: Vec<u8> = (0..8_000_000u32).map(|i| (i % 251) as u8).collect();
        let got = with_server(&Echo::default(), async |addr| {
            let (mut rd, mut wr) = Client::connect(addr).await.unwrap().into_split();
            let mut got = Vec::new();
            let write = async {
                wr.write_all(&sent).await.unwrap();
                wr.shutdown().await.unwrap();
            };
            let read = async {
                sleep(Duration::from_millis(100)).await; // let output pile up
                rd.read_to_end(&mut got).await.unwrap();
            };
            tokio::join!(write, read);
            got
        })
        .await;
        assert!(got == sent, "echoed bytes differ");
    }

    #[tokio::test]
    async fn a_client_that_never_pauses_does_not_starve_the_others() {
        // The handler is slower than the sender, so reads never end in `WouldBlock`.
        let echo = Echo {
            delay: Duration::from_micros(500),
            ..Echo::default()
        };
        with_server(&echo, async |addr| {
            let flood = std::net::TcpStream::connect(addr).unwrap();
            let mut flood_in = flood.try_clone().unwrap();
            // Both threads end when the server closes the connection.
            thread::spawn(move || io::copy(&mut flood_in, &mut io::sink()));
            thread::spawn(move || while (&flood).write_all(&[0; 64 * 1024]).is_ok() {});
            sleep(Duration::from_millis(50)).await;

            let mut c = Client::connect(addr).await.unwrap();
            for _ in 0..5 {
                echo_once(&mut c, b"still served").await;
            }
        })
        .await;
    }

    #[tokio::test]
    async fn vanished_client_is_closed() {
        let echo = Echo::default();
        with_server(&echo, async |addr| {
            let mut c = Client::connect(addr).await.unwrap();
            c.write_all(&[1; 1000]).await.unwrap();
            c.readable().await.unwrap();
            drop(c); // with unread input: the server may see a reset instead of an end
            while echo.closed.get() == 0 {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert_eq!(echo.closed.get(), 1);
    }
}
