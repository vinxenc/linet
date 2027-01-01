use std::collections::VecDeque;
use std::future::{pending, poll_fn};
use std::io::{self, ErrorKind};
use std::mem;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll as TaskPoll, Wake, Waker};
use std::time::Duration;

use linet_core::{GenSlab, Handle};
use linet_io::{
    AcceptPolicy, Admit, ConnectionHandler, IoContext, Readiness, Watermarks, WorkerStats,
};
use mio::event::Event;
use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Registry, Token};
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::Instant;
use tokio_util::time::{DelayQueue, delay_queue};

use crate::Conn;
use crate::conn::MAX_TIMEOUT;

/// Never a connection: that would need 2^32 of them open at once.
const LISTENER: Token = Token(usize::MAX);
/// Per turn, at most this many events, accepted clients and driven connections; then other
/// tasks on this thread run. Tiny in unit tests, so that a few clients need several turns.
const EVENTS_CAP: usize = if cfg!(test) { 2 } else { 256 };
/// Reads from one connection before the others get a turn. Low, because one read can hold a
/// thousand pipelined requests: with 2, the others waited twice as long for a client that never
/// stops sending them.
const READS_CAP: usize = 1;
/// How long a closing connection waits for the peer to finish. A peer still sending after
/// that gets a reset and may lose the end of the output; without a limit it could hold the
/// connection forever.
const LINGER: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 5000 });
/// Pause before accepting again when it failed, e.g. out of file descriptors.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// Size of the read buffer shared by all connections of a worker. One read of this size
/// is as fair as two of 16 KiB, and an upload takes 5 to 10% less CPU time.
const READ_BUF: usize = 32 * 1024;

/// One connection with its protocol logic.
struct Slot {
    conn: Conn<TcpStream>,
    handler: Box<dyn ConnectionHandler>,
    /// The socket is currently registered for `WRITABLE`.
    watching_write: bool,
    /// Already in `Worker::queue`.
    queued: bool,
    /// Only waiting for the peer to finish; `timer` limits that, not the handler's timeout.
    lingering: bool,
    /// The handler's timeout is over: tell it in the next `drive`, unless that starts a new one.
    overdue: bool,
    /// A waker of this connection was woken: tell the handler in the next `drive`.
    woken: bool,
    /// The server is stopping: tell the handler in the next `drive`.
    draining: bool,
    timer: Timer,
}

impl Slot {
    /// Puts this connection into the queue of its worker, unless it is there.
    fn enqueue(&mut self, handle: Handle, queue: &mut VecDeque<Handle>) {
        if !self.queued {
            self.queued = true;
            queue.push_back(handle);
        }
    }
}

/// The timeout of a connection, or the time it has to linger.
enum Timer {
    Off,
    On {
        /// In `Worker::timers`. Due at `deadline` or before; then it starts again. To move it
        /// whenever the timeout starts again, so for every request, took 94 ns.
        entry: delay_queue::Key,
        /// In ms after `Worker::start`: see `millis_since`.
        deadline: u32,
    },
}

/// Budget per connection, generation included; the handler's own data comes on top. The socket
/// of `mio` is larger in debug builds. 16 of them are for the address of the client.
const _: () = assert!(size_of::<(u32, Slot)>() <= if cfg!(debug_assertions) { 152 } else { 136 });

/// Wakes one connection, from any thread. The handle may be stale: then nothing happens.
struct ConnWaker {
    handle: Handle,
    woken: UnboundedSender<Arc<ConnWaker>>,
    /// In the channel already. So waking again and again does not fill the memory.
    sent: AtomicBool,
}

impl Wake for ConnWaker {
    fn wake(self: Arc<Self>) {
        if !self.sent.swap(true, Ordering::AcqRel) {
            let _ = self.woken.send(self.clone()); // fails if the worker is gone
        }
    }
}

struct Worker<P, F> {
    /// `None` once the server stops: then `run` ends with the last connection.
    listener: Option<TcpListener>,
    /// Clients may be waiting: `accept` has not answered `WouldBlock` since the last event.
    can_accept: bool,
    /// Accepting failed, or `policy` wants a pause; the entry of `LISTENER` in `timers` ends it.
    accept_paused: bool,
    registry: Registry,
    conns: GenSlab<Slot>,
    /// Connections with something to do, each at most once.
    queue: VecDeque<Handle>,
    /// At most one entry per connection, and one for `LISTENER`.
    timers: DelayQueue<Handle>,
    /// Connections whose waker was woken. A channel, because that can happen on any thread.
    woken: UnboundedReceiver<Arc<ConnWaker>>,
    /// To be cloned for each waker.
    waker: UnboundedSender<Arc<ConnWaker>>,
    start: Instant,
    rbuf: Box<[u8]>,
    wm: Watermarks,
    stats: WorkerStats,
    policy: P,
    new_handler: F,
}

/// Accepts connections and runs their handlers, all in this one future.
///
/// `new_handler` makes the handler of each new connection. Returns only if the event loop
/// itself fails: see [`serve_until`] for a server that can stop. Dropping the future closes every
/// connection without calling `on_close`.
///
/// # Panics
/// If called outside a tokio runtime with I/O and time enabled.
pub async fn serve<F>(
    listener: std::net::TcpListener,
    wm: Watermarks,
    new_handler: F,
) -> io::Result<()>
where
    F: FnMut() -> Box<dyn ConnectionHandler>,
{
    serve_until(listener, wm, new_handler, pending(), Duration::ZERO).await
}

/// Like [`serve`], until `stop` is done. Then it closes the listener, tells the handlers of the
/// open connections to finish (`on_drain`), and returns `Ok` once the last connection has ended,
/// or after `grace`.
///
/// A connection that its handler has shut down ends once the client closes too, or after 5 s.
/// Connections still open after `grace` are closed without calling `on_close`. Clients that the
/// kernel has connected, but that were not accepted yet, may get a reset.
///
/// # Panics
/// If called outside a tokio runtime with I/O and time enabled.
pub async fn serve_until<F>(
    listener: std::net::TcpListener,
    wm: Watermarks,
    new_handler: F,
    stop: impl Future<Output = ()>,
    grace: Duration,
) -> io::Result<()>
where
    F: FnMut() -> Box<dyn ConnectionHandler>,
{
    serve_with(listener, wm, (), new_handler, stop, grace).await
}

/// Like [`serve_until`], with a `policy` that decides about each new client, and is told when a
/// connection ends. For a server that never stops, `stop` is [`pending()`].
///
/// # Panics
/// If called outside a tokio runtime with I/O and time enabled.
pub async fn serve_with<P, F>(
    listener: std::net::TcpListener,
    wm: Watermarks,
    policy: P,
    new_handler: F,
    stop: impl Future<Output = ()>,
    grace: Duration,
) -> io::Result<()>
where
    P: AcceptPolicy,
    F: FnMut() -> Box<dyn ConnectionHandler>,
{
    // Panics now if the runtime has no timer, not at the first deadline hours later.
    drop(tokio::time::sleep(Duration::ZERO));
    let (mut worker, poll) = Worker::new(listener, wm, policy, new_handler)?;
    let mut poll = watch(poll)?;
    {
        let mut stop = pin!(stop);
        let mut running = pin!(worker.run(&mut poll));
        // `stop` first, and `run` pauses after every turn: so it also counts under full load.
        poll_fn(|cx| match stop.as_mut().poll(cx) {
            TaskPoll::Ready(()) => TaskPoll::Ready(Ok(())),
            TaskPoll::Pending => running.as_mut().poll(cx),
        })
        .await?;
    }
    worker.drain();
    let drained = tokio::time::timeout(grace, worker.run(&mut poll)).await;
    drained.unwrap_or(Ok(()))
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

impl<P: AcceptPolicy, F: FnMut() -> Box<dyn ConnectionHandler>> Worker<P, F> {
    /// A worker without connections, and the `Poll` that watches its listener.
    fn new(
        listener: std::net::TcpListener,
        wm: Watermarks,
        policy: P,
        new_handler: F,
    ) -> io::Result<(Self, Poll)> {
        listener.set_nonblocking(true)?;
        let mut listener = TcpListener::from_std(listener);
        let poll = Poll::new()?;
        poll.registry()
            .register(&mut listener, LISTENER, Interest::READABLE)?;
        let (waker, woken) = mpsc::unbounded_channel();
        let worker = Self {
            listener: Some(listener),
            can_accept: false,
            accept_paused: false,
            registry: poll.registry().try_clone()?,
            conns: GenSlab::new(),
            queue: VecDeque::new(),
            timers: DelayQueue::new(),
            woken,
            waker,
            start: Instant::now(),
            rbuf: vec![0; READ_BUF].into(),
            wm,
            stats: WorkerStats::default(),
            policy,
            new_handler,
        };
        Ok((worker, poll))
    }

    /// The event loop. Ends if it fails, or without a listener once there are no connections.
    /// May be dropped at any `await` and called again.
    async fn run(&mut self, poll: &mut AsyncFd<Poll>) -> io::Result<()> {
        let mut events = Events::with_capacity(EVENTS_CAP);
        let mut more = true; // an earlier call may have left something behind
        while !self.is_done() {
            // Sleeps until there are events, a timer is due or a waker was woken. Events first:
            // bytes that are already here count before a timeout does.
            let has_events = poll_fn(|cx| match poll.poll_read_ready(cx) {
                TaskPoll::Ready(guard) => TaskPoll::Ready(guard.map(|_| true)),
                // Last, because `collect` may close the last connection.
                TaskPoll::Pending if more || self.collect(cx) || self.is_done() => {
                    TaskPoll::Ready(Ok(false))
                }
                TaskPoll::Pending => TaskPoll::Pending,
            })
            .await?;
            if has_events {
                let mut guard = poll.readable_mut().await?; // at once
                more = self.turn(guard.get_inner_mut(), &mut events)?;
                if !more {
                    // Not otherwise: tokio reports only new events, not the ones left behind.
                    guard.clear_ready();
                }
            } else {
                more = self.turn(poll.get_mut(), &mut events)?;
            }
            if more {
                // Timers and wakers also count if there is never a pause.
                poll_fn(|cx| TaskPoll::Ready(self.collect(cx))).await;
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }

    /// No connections, and there will be no new ones.
    fn is_done(&self) -> bool {
        self.listener.is_none() && self.conns.is_empty()
    }

    /// Takes no new clients from now on, and queues all connections to be told.
    fn drain(&mut self) {
        // Closed, not just ignored: the kernel would go on giving it clients.
        self.listener = None;
        for (handle, slot) in self.conns.iter_mut() {
            slot.draining = true;
            // Maybe not true, then one read finds out. A request can be here without its event.
            slot.conn.set_ready(Readiness::READABLE);
            slot.enqueue(handle, &mut self.queue);
        }
    }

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
                // While waiting to retry, accepting would only fail again, and on macOS each
                // failure drops a waiting client. The retry covers this event too.
                self.can_accept = !self.accept_paused;
            } else {
                let hung_up = event.is_read_closed() || event.is_error();
                let handle = Handle::from_token(event.token().0);
                self.wake(handle, readiness(event), hung_up);
            }
        }
        self.accept();
        // Only what is queued now: a busy connection queues itself again for the next turn.
        for _ in 0..self.queue.len().min(EVENTS_CAP) {
            if let Some(handle) = self.queue.pop_front() {
                self.drive(handle);
            }
        }
        // A full batch may have left events behind, and they are not reported to tokio again.
        // A handler that wakes itself all the time must not keep other tasks from running.
        Ok(count == EVENTS_CAP
            || self.can_accept
            || !self.queue.is_empty()
            || !self.woken.is_empty())
    }

    /// Queues the connections whose waker was woken, and up to `EVENTS_CAP` whose timer is due.
    /// True if that may have left work for the next turn; if not, `cx` is woken for the next one.
    fn collect(&mut self, cx: &mut Context) -> bool {
        // Ends in any case: tokio lets a task receive only so much before it has to yield.
        while let TaskPoll::Ready(Some(waker)) = self.woken.poll_recv(cx) {
            // Before the handler runs, so that what happens from now on counts again. A swap, not
            // a store, to see all that was done before a wake that was not sent.
            waker.sent.swap(false, Ordering::AcqRel);
            let handle = waker.handle;
            if let Some(slot) = self.conns.get_mut(handle) {
                slot.woken = true;
                slot.enqueue(handle, &mut self.queue);
            }
        }
        for _ in 0..EVENTS_CAP {
            let TaskPoll::Ready(Some(due)) = self.timers.poll_expired(cx) else {
                return self.can_accept || !self.queue.is_empty();
            };
            let handle = due.into_inner();
            if handle.to_token() == LISTENER.0 {
                self.accept_paused = false;
                self.can_accept = true;
                continue;
            }
            let Some(slot) = self.conns.get_mut(handle) else {
                continue;
            };
            if let Timer::On { deadline, .. } = slot.timer {
                let left = until(deadline, millis_since(self.start));
                if left > 0 {
                    let entry = self
                        .timers
                        .insert(handle, Duration::from_millis(left.into()));
                    slot.timer = Timer::On { entry, deadline };
                    continue;
                }
            }
            slot.timer = Timer::Off;
            if slot.lingering {
                self.close(handle);
                continue;
            }
            // Not at once: bytes that are already here count before the timeout does.
            slot.overdue = true;
            slot.enqueue(handle, &mut self.queue);
        }
        true
    }

    /// Accepts up to `EVENTS_CAP` clients: one event can stand for many of them.
    fn accept(&mut self) {
        for _ in 0..EVENTS_CAP {
            let Some(listener) = self.listener.as_ref().filter(|_| self.can_accept) else {
                self.can_accept = false; // the end of a pause may have set it after the stop
                return;
            };
            match listener.accept() {
                Ok((sock, mut peer)) => {
                    // A client of IPv4 that comes to `::` has the address `::ffff:1.2.3.4`, which is
                    // not equal to the one that a list of addresses has.
                    peer.set_ip(peer.ip().to_canonical());
                    self.admit(sock, peer);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => self.can_accept = false,
                // Only this client is gone; others may be waiting behind it.
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::ConnectionAborted | ErrorKind::Interrupted
                    ) => {}
                // Out of file descriptors, usually. No event will come for the clients that
                // are already waiting, so try again later.
                Err(_) => self.pause_accept(ACCEPT_RETRY),
            }
        }
    }

    fn pause_accept(&mut self, time: Duration) {
        self.can_accept = false;
        self.accept_paused = true;
        // `DelayQueue` panics if it is too long.
        let time = time.min(Duration::from_millis(MAX_TIMEOUT.into()));
        self.timers.insert(Handle::from_token(LISTENER.0), time);
    }

    /// Does what `policy` decides about a new client.
    fn admit(&mut self, sock: TcpStream, peer: SocketAddr) {
        self.stats.accepted += 1;
        let handler = match self.policy.on_accept(peer, &self.stats) {
            Admit::Accept => (self.new_handler)(),
            Admit::Close => return,
            Admit::Respond(answer) => Box::new(Refusal(answer)),
            Admit::Pause(time) => {
                self.pause_accept(time);
                (self.new_handler)()
            }
        };
        self.open(sock, peer.ip(), handler);
    }

    fn open(&mut self, sock: TcpStream, peer: IpAddr, handler: Box<dyn ConnectionHandler>) {
        self.stats.open += 1;
        let _ = sock.set_nodelay(true); // only a latency hint
        let handle = self.conns.insert(Slot {
            conn: Conn::new(sock, peer),
            handler,
            watching_write: false,
            queued: false,
            lingering: false,
            overdue: false,
            woken: false,
            draining: false,
            timer: Timer::Off,
        });
        if let Some(slot) = self.conns.get_mut(handle) {
            let (waker, mut next) = (|| waker(&self.waker, handle), None);
            let mut io = slot.conn.io(self.wm, &[], &waker, &mut next);
            slot.handler.on_open(&mut io);
            drop(io);
            hand_over(slot, self.wm, &waker, next);
        }
        self.watch_conn(handle, true);
        self.drive(handle); // for what `on_open` did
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
    fn wake(&mut self, handle: Handle, ready: Readiness, hung_up: bool) {
        let Some(slot) = self.conns.get_mut(handle) else {
            return;
        };
        slot.conn.set_ready(ready);
        if hung_up {
            slot.conn.set_hung_up();
        }
        slot.enqueue(handle, &mut self.queue);
    }

    /// Moves a connection forward as far as it can go, up to `READS_CAP`.
    fn drive(&mut self, handle: Handle) {
        let Some(slot) = self.conns.get_mut(handle) else {
            return;
        };
        slot.queued = false;
        let Slot { conn, handler, .. } = slot;
        let waker = || waker(&self.waker, handle);
        // Once this is there, `handler` is not called any more.
        let mut next = None;

        if conn.flush(self.wm) {
            handler.on_writable(&mut conn.io(self.wm, &[], &waker, &mut next));
        }
        // Before reading: that may be on hold until the handler takes some input.
        if next.is_none() && mem::take(&mut slot.woken) && conn.is_open() {
            handler.on_wake(&mut conn.io(self.wm, &[], &waker, &mut next));
        }
        let mut reads = 0;
        while reads < READS_CAP
            && next.is_none()
            && let Some(new) = conn.read(&mut self.rbuf)
        {
            handler.on_data(&mut conn.io(self.wm, new, &waker, &mut next));
            reads += 1;
        }
        if next.is_none() && mem::take(&mut slot.draining) && conn.is_open() {
            handler.on_drain(&mut conn.io(self.wm, &[], &waker, &mut next));
        }
        if !conn.is_open() {
            next = None; // the old handler ends the connection, so it also gets the timeout
        }
        let mut timeout = conn.restarted_timeout();
        if next.is_none() && mem::take(&mut slot.overdue) && timeout.is_none() {
            handler.on_timeout(&mut conn.io(self.wm, &[], &waker, &mut next));
            timeout = conn.restarted_timeout();
        }
        // Else the old handler ends the connection, and keeps its timeout for that.
        let upgraded = next.is_some() && conn.is_open();
        if upgraded {
            if let Timer::On { entry, .. } = mem::replace(&mut slot.timer, Timer::Off) {
                self.timers.remove(&entry);
            }
            slot.overdue = false;
            // The old handler may have been told already, but not the new one.
            slot.draining = self.listener.is_none();
            hand_over(slot, self.wm, &waker, next);
            timeout = slot.conn.restarted_timeout();
        }
        let conn = &mut slot.conn;
        // At least once, also after a read: this tells the peer that nothing more will come.
        while conn.discard(&mut self.rbuf) && reads < READS_CAP {
            reads += 1;
        }

        if conn.is_finished() {
            self.close(handle);
            return;
        }
        // Not after the usual short read: a turn for nothing costs system calls.
        let may_have_more = conn.is_readable();
        let wants_write = conn.wants_write();
        if conn.is_lingering() && !slot.lingering {
            slot.lingering = true;
            timeout = Some(LINGER);
        }
        if let Some(after) = timeout {
            let now = millis_since(self.start);
            let deadline = now.wrapping_add(after.as_millis() as u32);
            match &mut slot.timer {
                Timer::On {
                    entry,
                    deadline: old,
                } => {
                    if until(deadline, now) < until(*old, now) {
                        self.timers.reset(entry, after);
                    }
                    *old = deadline;
                }
                Timer::Off => {
                    let entry = self.timers.insert(handle, after);
                    slot.timer = Timer::On { entry, deadline };
                }
            }
        }
        // What was left out above for a new handler is done in the next turn.
        if reads == READS_CAP && may_have_more || upgraded {
            slot.enqueue(handle, &mut self.queue);
        }
        if wants_write != slot.watching_write {
            slot.watching_write = wants_write;
            self.watch_conn(handle, false);
        }
    }

    /// Forgets a connection. Dropping its socket closes it, which also ends its registration.
    fn close(&mut self, handle: Handle) {
        if let Some(mut slot) = self.conns.remove(handle) {
            if let Timer::On { entry, .. } = &slot.timer {
                self.timers.remove(entry);
            }
            slot.handler.on_close();
            self.stats.open -= 1;
            self.policy.on_close(&self.stats);
        }
    }
}

/// Answers a client that `AcceptPolicy` does not want. Not just a write and a close: that could
/// reset the connection before the client has read the answer.
struct Refusal(&'static [u8]);

impl ConnectionHandler for Refusal {
    fn on_open(&mut self, io: &mut dyn IoContext) {
        io.set_timeout(LINGER); // for a client that does not even read this
        io.write(self.0);
        io.shutdown();
    }

    fn on_data(&mut self, _io: &mut dyn IoContext) {} // never, after `shutdown`

    fn on_timeout(&mut self, io: &mut dyn IoContext) {
        io.stop();
    }
}

/// Gives a connection to the handler `next`, if there is one. That may pass it on at once.
fn hand_over(
    slot: &mut Slot,
    wm: Watermarks,
    waker: &dyn Fn() -> Waker,
    mut next: Option<Box<dyn ConnectionHandler>>,
) {
    let Slot { conn, handler, .. } = slot;
    while conn.is_open()
        && let Some(new) = next.take()
    {
        *handler = new;
        conn.clear_timeout();
        handler.on_open(&mut conn.io(wm, &[], waker, &mut next));
        // `read` would not report these again.
        if next.is_none() && conn.is_open() && conn.has_input() {
            handler.on_data(&mut conn.io(wm, &[], waker, &mut next));
        }
    }
}

/// Starts at 0 again after 49 days, so only `until` may compare two of them.
fn millis_since(start: Instant) -> u32 {
    start.elapsed().as_millis() as u32
}

/// How long it is from `now` to `deadline`, 0 if that is over. Right for up to `MAX_TIMEOUT`.
fn until(deadline: u32, now: u32) -> u32 {
    let left = deadline.wrapping_sub(now);
    if left > MAX_TIMEOUT { 0 } else { left }
}

fn waker(woken: &UnboundedSender<Arc<ConnWaker>>, handle: Handle) -> Waker {
    let (woken, sent) = (woken.clone(), AtomicBool::new(false));
    Arc::new(ConnWaker {
        handle,
        woken,
        sent,
    })
    .into()
}

/// What an event means for `Conn`, apart from `set_hung_up`. Errors count as writable, so that
/// the next write runs into them.
fn readiness(event: &Event) -> Readiness {
    let mut ready = Readiness::EMPTY;
    if event.is_readable() {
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
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::num::NonZeroUsize;
    use std::rc::Rc;
    use std::task::Waker;
    use std::thread;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream as Client;
    use tokio::time::{Instant, sleep, timeout};

    use super::*;

    /// Echoes, taking `delay` per call; counts how often `on_close` runs.
    #[derive(Clone, Default)]
    struct Echo {
        closed: Rc<Cell<usize>>,
        delay: Duration,
    }

    impl ConnectionHandler for Echo {
        #[expect(clippy::disallowed_methods, reason = "plays a slow handler")]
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
    async fn with_server<T, H: ConnectionHandler + Clone + 'static>(
        handler: &H,
        client: impl AsyncFnOnce(SocketAddr) -> T,
    ) -> T {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = serve(listener, Watermarks::default(), || {
            Box::new(handler.clone())
        });
        tokio::select! {
            result = server => panic!("server ended: {result:?}"),
            out = timeout(Duration::from_secs(10), client(addr)) => out.expect("client is stuck"),
        }
    }

    /// Runs a server that stops once `client` is done, then `after` with what `client` returned.
    /// Returns how long the server took to end after the stop.
    async fn stop_after<T>(
        echo: &Echo,
        grace: Duration,
        client: impl AsyncFnOnce(SocketAddr) -> T,
        after: impl AsyncFnOnce(SocketAddr, T),
    ) -> Duration {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = async {
            let new_handler = || Box::new(echo.clone()) as Box<dyn ConnectionHandler>;
            let stop = async { stopped.await.unwrap() };
            let result = serve_until(listener, Watermarks::default(), new_handler, stop, grace);
            result.await.unwrap();
            Instant::now()
        };
        let client = async {
            let out = client(addr).await;
            let start = Instant::now();
            stop.send(()).unwrap();
            after(addr, out).await;
            start
        };
        let both = async { tokio::join!(server, client) };
        let (end, start) = timeout(Duration::from_secs(10), both).await.expect("stuck");
        end - start
    }

    /// Longer than `stop_after` waits for the server.
    const LONG: Duration = Duration::from_secs(60);

    async fn connect_and_echo(addr: SocketAddr) -> Client {
        let mut c = Client::connect(addr).await.unwrap();
        echo_once(&mut c, b"before").await;
        c
    }

    #[tokio::test]
    async fn a_server_without_connections_stops_at_once() {
        stop_after(&Echo::default(), LONG, async |_| (), async |_, ()| ()).await;
    }

    #[tokio::test]
    async fn a_stopping_server_goes_on_with_its_connections_but_takes_no_new_ones() {
        let echo = Echo::default();
        stop_after(&echo, LONG, connect_and_echo, async |addr, mut c| {
            while Client::connect(addr).await.is_ok() {
                sleep(Duration::from_millis(1)).await; // the listener is not closed yet
            }
            echo_once(&mut c, b"after").await;
            assert_eq!(echo.closed.get(), 0);
            c.shutdown().await.unwrap();
            assert_eq!(c.read(&mut [0; 8]).await.unwrap(), 0);
        })
        .await;
        assert_eq!(echo.closed.get(), 1);
    }

    /// Answers `on_drain` with how many bytes came before it, and closes.
    struct Drained(usize);

    impl ConnectionHandler for Drained {
        fn on_data(&mut self, io: &mut dyn IoContext) {
            self.0 += io.read_buf().len();
            io.consume(usize::MAX);
        }

        fn on_timeout(&mut self, _io: &mut dyn IoContext) {}

        fn on_drain(&mut self, io: &mut dyn IoContext) {
            io.write(&[self.0 as u8]);
            io.shutdown();
        }
    }

    #[tokio::test]
    async fn more_connections_than_one_batch_holds_are_all_told_of_the_stop() {
        // One more, so that the last timers to end them are not a full batch.
        const CLIENTS: usize = EVENTS_CAP * 5 + 1;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Cell::new(0);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let new_handler = || {
            accepted.set(accepted.get() + 1);
            Box::new(Drained(0)) as Box<dyn ConnectionHandler>
        };
        let stopped = async { stopped.await.unwrap() };
        let server = serve_until(listener, Watermarks::default(), new_handler, stopped, LONG);
        let clients = async {
            let mut clients = Vec::new();
            for _ in 0..CLIENTS {
                clients.push(Client::connect(addr).await.unwrap());
            }
            while accepted.get() < CLIENTS {
                sleep(Duration::from_millis(1)).await;
            }
            stop.send(()).unwrap();
            for c in &mut clients {
                assert_eq!(read_all(c).await, [0]);
            }
            clients // open until the end: the server must not wait for them longer than `LINGER`
        };
        let both = async { tokio::join!(server, clients) };
        let (result, _clients) = timeout(Duration::from_secs(10), both).await.expect("stuck");
        result.unwrap();
    }

    #[tokio::test] // the timer needs a runtime
    async fn bytes_without_their_event_count_before_the_stop() {
        let limit = Duration::from_secs(10);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(limit)).unwrap();
        let new_handler = || Box::new(Drained(0)) as Box<dyn ConnectionHandler>;
        let (mut worker, mut poll) =
            Worker::new(listener, Watermarks::default(), (), new_handler).unwrap();
        let mut events = Events::with_capacity(EVENTS_CAP);
        let deadline = Instant::now() + limit;
        while worker.conns.is_empty() {
            assert!(Instant::now() < deadline, "not accepted");
            worker.turn(&mut poll, &mut events).unwrap();
        }
        client.write_all(b"abc").unwrap();
        let (handle, slot) = worker.conns.iter_mut().next().unwrap();
        // They may arrive a little later.
        while !matches!(slot.conn.socket_mut().peek(&mut [0; 8]), Ok(3)) {
            assert!(Instant::now() < deadline, "the bytes did not arrive");
        }
        worker.drain();
        worker.drive(handle); // without a look at the events
        let mut got = Vec::new();
        client.read_to_end(&mut got).unwrap();
        assert_eq!(got, [3]);
    }

    #[tokio::test]
    async fn a_connection_that_stays_is_closed_after_the_grace() {
        let grace = Duration::from_millis(200);
        let took = stop_after(
            &Echo::default(),
            grace,
            connect_and_echo,
            async |_, mut c| {
                assert_eq!(c.read(&mut [0; 8]).await.unwrap(), 0);
            },
        )
        .await;
        assert!(took >= grace, "{took:?}");
    }

    #[tokio::test]
    async fn a_client_that_never_pauses_does_not_hold_up_the_stop() {
        // Reads never end in `WouldBlock`, so there is always more to do.
        let echo = Echo {
            delay: Duration::from_micros(500),
            ..Echo::default()
        };
        let flood = async |addr| {
            let flood = std::net::TcpStream::connect(addr).unwrap();
            let mut flood_in = flood.try_clone().unwrap();
            // Both threads end when the server closes the connection.
            thread::spawn(move || io::copy(&mut flood_in, &mut io::sink()));
            thread::spawn(move || while (&flood).write_all(&[0; 64 * 1024]).is_ok() {});
            sleep(Duration::from_millis(50)).await;
        };
        let grace = Duration::from_millis(200);
        stop_after(&echo, grace, flood, async |_, ()| ()).await;
    }

    /// Gives the connection to an `Echo` once it gets `!`, or once it is told to stop. Else it
    /// ends the connection soon.
    struct Switch(Echo);

    impl ConnectionHandler for Switch {
        fn on_open(&mut self, io: &mut dyn IoContext) {
            io.set_timeout(Duration::from_millis(300));
        }

        fn on_data(&mut self, io: &mut dyn IoContext) {
            assert_eq!(io.read_buf()[0], b'!');
            io.consume(1);
            io.write(b"ok");
            io.upgrade(Box::new(Through(self.0.clone())));
        }

        fn on_timeout(&mut self, io: &mut dyn IoContext) {
            io.stop();
        }

        fn on_drain(&mut self, io: &mut dyn IoContext) {
            io.upgrade(Box::new(Farewell));
        }

        fn on_close(&mut self) {
            panic!("the connection was passed on");
        }
    }

    /// Passes the connection on at once.
    struct Through(Echo);

    impl ConnectionHandler for Through {
        fn on_open(&mut self, io: &mut dyn IoContext) {
            io.upgrade(Box::new(self.0.clone()));
        }

        fn on_data(&mut self, _io: &mut dyn IoContext) {
            panic!("the connection was passed on");
        }

        fn on_timeout(&mut self, _io: &mut dyn IoContext) {}
    }

    /// Answers the stop of the server.
    struct Farewell;

    impl ConnectionHandler for Farewell {
        fn on_data(&mut self, _io: &mut dyn IoContext) {}

        fn on_timeout(&mut self, _io: &mut dyn IoContext) {}

        fn on_drain(&mut self, io: &mut dyn IoContext) {
            io.write(b"bye");
            io.shutdown();
        }
    }

    /// Runs `client` against a server that stops when it gets the sender's message.
    async fn with_switch(
        echo: &Echo,
        client: impl AsyncFnOnce(SocketAddr, tokio::sync::oneshot::Sender<()>),
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let new_handler = || Box::new(Switch(echo.clone())) as Box<dyn ConnectionHandler>;
        let stopped = async { drop(stopped.await) };
        let server = serve_until(listener, Watermarks::default(), new_handler, stopped, LONG);
        let both = async { tokio::join!(server, client(addr, stop)) };
        let (result, ()) = timeout(Duration::from_secs(10), both).await.expect("stuck");
        result.unwrap();
    }

    #[tokio::test]
    async fn another_handler_can_take_over_the_connection() {
        let echo = Echo::default();
        with_switch(&echo, async |addr, _stop| {
            let mut c = Client::connect(addr).await.unwrap();
            // The new handler gets what came right behind.
            c.write_all(b"!first").await.unwrap();
            let mut got = [0; 7];
            c.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"okfirst");
            // The timeout of the old one is off.
            sleep(Duration::from_millis(500)).await;
            echo_once(&mut c, b"second").await;
            assert_eq!(echo.closed.get(), 0);
            c.shutdown().await.unwrap();
            assert_eq!(read_all(&mut c).await, b"");
        })
        .await;
        assert_eq!(echo.closed.get(), 1);
    }

    #[tokio::test]
    async fn a_new_handler_sees_an_end_of_input_that_came_before_it() {
        let echo = Echo::default();
        with_switch(&echo, async |addr, _stop| {
            let mut c = Client::connect(addr).await.unwrap();
            c.write_all(b"!all").await.unwrap();
            c.shutdown().await.unwrap();
            assert_eq!(read_all(&mut c).await, b"okall");
        })
        .await;
        assert_eq!(echo.closed.get(), 1);
    }

    /// Passes the connection on, but also ends it, after far more output than a socket takes.
    struct Undecided {
        sets_timeout: bool,
        timed_out: Rc<Cell<bool>>,
    }

    impl ConnectionHandler for Undecided {
        fn on_data(&mut self, io: &mut dyn IoContext) {
            if self.sets_timeout {
                io.set_timeout(LONG);
            }
            io.write(&vec![0; 20_000_000]);
            io.upgrade(Box::new(Farewell));
            io.shutdown();
        }

        fn on_timeout(&mut self, _io: &mut dyn IoContext) {
            self.timed_out.set(true);
        }
    }

    #[tokio::test] // the timer needs a runtime
    async fn a_connection_that_ends_keeps_its_timeout_and_is_not_passed_on() {
        for sets_timeout in [true, false] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let timed_out = Rc::new(Cell::new(false));
            let new_handler = || {
                let timed_out = timed_out.clone();
                Box::new(Undecided {
                    sets_timeout,
                    timed_out,
                }) as Box<dyn ConnectionHandler>
            };
            let (mut worker, mut poll) =
                Worker::new(listener, Watermarks::default(), (), new_handler).unwrap();
            let mut events = Events::with_capacity(EVENTS_CAP);
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut accepted = false;
            loop {
                assert!(Instant::now() < deadline, "the byte did not arrive");
                worker.turn(&mut poll, &mut events).unwrap();
                let Some((_, slot)) = worker.conns.iter_mut().next() else {
                    continue;
                };
                if !accepted {
                    accepted = true;
                    slot.overdue = true; // the timeout is over just before the byte is read
                    client.write_all(b"x").unwrap(); // and never reads
                }
                // In the same turn: a client that never reads may cause no other.
                if !slot.conn.is_open() {
                    assert!(slot.conn.wants_write());
                    // It has a new timeout, or was told that the old one is over.
                    assert_eq!(matches!(slot.timer, Timer::On { .. }), sets_timeout);
                    assert_eq!(timed_out.get(), !sets_timeout);
                    break;
                }
            }
        }
    }

    #[tokio::test]
    async fn a_new_handler_is_told_of_the_stop() {
        with_switch(&Echo::default(), async |addr, stop| {
            let mut c = Client::connect(addr).await.unwrap();
            // Accepted, before the server stops.
            sleep(Duration::from_millis(50)).await;
            stop.send(()).unwrap();
            assert_eq!(read_all(&mut c).await, b"bye");
        })
        .await;
    }

    #[test]
    fn the_end_of_an_accept_pause_does_not_matter_after_the_stop() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let new_handler = || Box::new(Echo::default()) as Box<dyn ConnectionHandler>;
        let (mut worker, mut poll) =
            Worker::new(listener, Watermarks::default(), (), new_handler).unwrap();
        worker.listener = None;
        worker.can_accept = true; // as `collect` does when the pause is over
        let mut events = Events::with_capacity(EVENTS_CAP);
        assert!(!worker.turn(&mut poll, &mut events).unwrap()); // or it would never sleep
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

    /// Counts the bytes it gets, and answers nothing.
    struct Count(Rc<Cell<usize>>);

    impl ConnectionHandler for Count {
        fn on_data(&mut self, io: &mut dyn IoContext) {
            let n = io.read_buf().len();
            io.consume(n);
            self.0.set(self.0.get() + n);
        }

        fn on_timeout(&mut self, _io: &mut dyn IoContext) {}
    }

    #[test]
    fn one_turn_takes_a_limited_amount_from_one_connection() {
        const SENT: usize = 8 * READ_BUF;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let sender = thread::spawn(move || {
            client.write_all(&[0; SENT]).unwrap();
            client // open until the end: a hang-up would be an event
        });
        let got = Rc::new(Cell::new(0));
        let (mut worker, mut poll) = Worker::new(listener, Watermarks::default(), (), || {
            Box::new(Count(got.clone())) as Box<dyn ConnectionHandler>
        })
        .unwrap();
        let mut events = Events::with_capacity(EVENTS_CAP);
        let deadline = Instant::now() + Duration::from_secs(10);
        while got.get() < SENT {
            assert!(
                Instant::now() < deadline,
                "only {} bytes arrived",
                got.get()
            );
            let before = got.get();
            worker.turn(&mut poll, &mut events).unwrap();
            assert!(got.get() - before <= READS_CAP * READ_BUF);
        }
        drop(sender.join().unwrap());
    }

    #[test]
    fn one_turn_accepts_and_drives_a_fixed_number_of_connections() {
        const CLIENTS: usize = EVENTS_CAP * 5;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Cell::new(0);
        let (mut worker, mut poll) = Worker::new(listener, Watermarks::default(), (), || {
            accepted.set(accepted.get() + 1);
            Box::new(Echo::default()) as Box<dyn ConnectionHandler>
        })
        .unwrap();
        let mut events = Events::with_capacity(EVENTS_CAP);

        let clients: Vec<_> = (0..CLIENTS)
            .map(|_| std::net::TcpStream::connect(addr).unwrap())
            .collect();
        // Connected clients may reach the listener a little later, so do not count turns.
        let deadline = Instant::now() + Duration::from_secs(10);
        while accepted.get() < CLIENTS {
            assert!(Instant::now() < deadline, "clients are not accepted");
            let before = accepted.get();
            worker.turn(&mut poll, &mut events).unwrap();
            assert!(accepted.get() - before <= EVENTS_CAP);
        }

        // Queue them all at once. In a fresh slab, both numbers of a handle just count up.
        for i in 0..CLIENTS as u32 {
            let handle = Handle {
                key: i,
                generation: i,
            };
            worker.wake(handle, Readiness::READABLE, false);
        }
        while !worker.queue.is_empty() {
            let before = worker.queue.len();
            let more = worker.turn(&mut poll, &mut events).unwrap();
            assert_eq!(worker.queue.len(), before - EVENTS_CAP);
            assert_eq!(more, !worker.queue.is_empty());
        }
        drop(clients); // open until here: a hang-up would be an event
    }

    #[tokio::test]
    async fn an_overdue_connection_gets_one_more_turn() {
        // What arrives in that turn, and how many timeouts there are after it.
        for (bytes, fired) in [(&b"again"[..], 0), (b"x", 1), (b"", 1)] {
            for lingering in [false, true] {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let mut client =
                    std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                let (sock, _) = listener.accept().unwrap();
                sock.set_nonblocking(true).unwrap();
                let timed = Timed::default();
                let (mut worker, _poll) = Worker::new(listener, Watermarks::default(), (), || {
                    Box::new(timed.clone()) as Box<dyn ConnectionHandler>
                })
                .unwrap();
                worker.admit(TcpStream::from_std(sock), ([127, 0, 0, 1], 0).into());
                let handle = Handle {
                    key: 0,
                    generation: 0,
                };
                client.write_all(bytes).unwrap();
                worker.wake(handle, Readiness::READABLE, false);
                let slot = worker.conns.get_mut(handle).unwrap();
                slot.lingering = lingering;
                let Timer::On { entry, deadline } = &mut slot.timer else {
                    panic!("`on_open` has set a timeout");
                };
                worker.timers.reset(entry, Duration::ZERO);
                *deadline = millis_since(worker.start);
                sleep(Duration::from_millis(5)).await; // timers count in ms
                worker.collect(&mut Context::from_waker(Waker::noop()));
                assert_eq!(timed.0.get(), 0, "it still has work");
                // Even then the time to linger is over, or it could go on forever.
                assert_eq!(worker.conns.get_mut(handle).is_none(), lingering);
                worker.drive(handle);
                assert_eq!(
                    timed.0.get(),
                    if lingering { 0 } else { fired },
                    "{bytes:?}"
                );
            }
        }
    }

    #[test]
    fn deadlines_work_when_the_clock_starts_again() {
        for (deadline, now, left) in [
            (5, 5, 0),
            (6, 5, 1),
            (5, 6, 0),
            (3, u32::MAX, 4),
            (u32::MAX, 3, 0),
            (4 + MAX_TIMEOUT, 4, MAX_TIMEOUT),
        ] {
            assert_eq!(until(deadline, now), left, "{deadline} {now}");
        }
    }

    #[test]
    #[should_panic(expected = "timers are disabled")]
    fn a_runtime_without_timers_is_refused_at_once() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = serve(
            listener,
            Watermarks::default(),
            || Box::new(Echo::default()),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let _ = runtime.block_on(async {
            // Without the check, `serve` would just wait for clients.
            tokio::select! { result = server => result, () = tokio::task::yield_now() => Ok(()) }
        });
    }

    #[tokio::test]
    async fn clients_that_connect_all_at_once_are_all_accepted() {
        with_server(&Echo::default(), async |addr| {
            // Blocking connects: the server cannot run in between, so they pile up.
            let mut clients: Vec<_> = (0..EVENTS_CAP * 5)
                .map(|_| {
                    let c = std::net::TcpStream::connect(addr).unwrap();
                    c.set_nonblocking(true).unwrap();
                    Client::from_std(c).unwrap()
                })
                .collect();
            // Last one first: no other client may wake the server up on its behalf.
            for c in clients.iter_mut().rev() {
                echo_once(c, b"hello").await;
            }
        })
        .await;
    }

    /// Answers the first bytes with `ANSWER` and closes, whatever else the client sends.
    struct Reject(Rc<Cell<usize>>);

    static ANSWER: [u8; 100_000] = [7; 100_000];

    impl ConnectionHandler for Reject {
        fn on_data(&mut self, io: &mut dyn IoContext) {
            io.write(&ANSWER);
            io.shutdown();
        }

        fn on_timeout(&mut self, _io: &mut dyn IoContext) {}

        fn on_close(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[tokio::test]
    async fn a_reader_slower_than_the_linger_limit_still_gets_the_answer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let closed = Rc::new(Cell::new(0));
        let server = serve(listener, Watermarks::default(), || {
            Box::new(Reject(closed.clone()))
        });
        let client = async {
            let mut c = Client::connect(addr).await.unwrap();
            c.write_all(b"x").await.unwrap();
            while closed.get() == 0 {
                sleep(Duration::from_millis(5)).await;
            }
            // The server gave up waiting and closed; the kernel still delivers the answer.
            let mut got = Vec::new();
            c.read_to_end(&mut got).await.unwrap();
            assert!(got == ANSWER, "got {} bytes", got.len());
        };
        tokio::select! {
            result = server => panic!("server ended: {result:?}"),
            out = timeout(Duration::from_secs(10), client) => out.expect("client is stuck"),
        }
    }

    #[tokio::test]
    async fn closing_early_does_not_cut_off_the_answer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let closed = Rc::new(Cell::new(0));
        let server = serve(listener, Watermarks::default(), || {
            Box::new(Reject(closed.clone()))
        });
        let client = async {
            let mut c = Client::connect(addr).await.unwrap();
            for _ in 0..50 {
                c.write_all(&[1; 10_000]).await.unwrap(); // never read by the handler
                tokio::task::yield_now().await;
            }
            let mut got = Vec::new();
            c.read_to_end(&mut got).await.unwrap();
            assert!(got == ANSWER, "got {} bytes", got.len());

            // `c` stays open: the server gives up on it after `LINGER`.
            assert_eq!(closed.get(), 0);
            while closed.get() == 0 {
                sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            result = server => panic!("server ended: {result:?}"),
            out = timeout(Duration::from_secs(10), client) => out.expect("client is stuck"),
        }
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

    /// Gives each connection `TIMEOUT` from its start, and again after bytes that are not `x`;
    /// after `soon` only a part of it.
    /// At the timeout it says so and closes.
    #[derive(Clone, Default)]
    struct Timed(Rc<Cell<usize>>);

    const TIMEOUT: Duration = Duration::from_millis(300);

    impl ConnectionHandler for Timed {
        fn on_open(&mut self, io: &mut dyn IoContext) {
            io.set_timeout(TIMEOUT);
        }

        fn on_data(&mut self, io: &mut dyn IoContext) {
            match io.read_buf() {
                b"x" => {}
                b"soon" => io.set_timeout(TIMEOUT / 10),
                b"large" => io.write(&vec![b'l'; LARGE]),
                _ => io.set_timeout(TIMEOUT),
            }
            io.consume(usize::MAX);
        }

        fn on_timeout(&mut self, io: &mut dyn IoContext) {
            self.0.set(self.0.get() + 1);
            if io.readiness().contains(Readiness::WRITABLE) {
                io.write(b"timeout");
                io.shutdown();
            } else {
                io.stop();
            }
        }
    }

    /// Far more than the socket buffers of both sides hold.
    const LARGE: usize = 20_000_000;

    /// Runs `client` against `Timed`. Returns how many timeouts there were.
    async fn with_timeouts(client: impl AsyncFnOnce(SocketAddr)) -> usize {
        let timed = Timed::default();
        with_server(&timed, client).await;
        timed.0.get()
    }

    /// Reads until the server closes.
    async fn read_all(c: &mut Client) -> Vec<u8> {
        let mut got = Vec::new();
        c.read_to_end(&mut got).await.unwrap();
        got
    }

    #[tokio::test]
    async fn silent_connections_time_out_all_of_them() {
        let fired = with_timeouts(async |addr| {
            let start = Instant::now();
            let mut clients = Vec::new();
            for _ in 0..EVENTS_CAP * 5 {
                clients.push(Client::connect(addr).await.unwrap());
            }
            for c in &mut clients {
                assert_eq!(read_all(c).await, b"timeout");
            }
            assert!(start.elapsed() >= TIMEOUT);
        })
        .await;
        assert_eq!(fired, EVENTS_CAP * 5);
    }

    #[tokio::test]
    async fn a_timeout_moves_only_when_the_handler_sets_it() {
        with_timeouts(async |addr| {
            let mut moved = Client::connect(addr).await.unwrap();
            let mut fixed = Client::connect(addr).await.unwrap();
            let start = Instant::now();
            while start.elapsed() < TIMEOUT * 2 {
                moved.write_all(b"again").await.unwrap();
                let _ = fixed.write_all(b"x").await; // fails once it is closed
                sleep(TIMEOUT / 6).await;
            }
            let last = Instant::now();
            let mut got = [0; 7];
            fixed.read_exact(&mut got).await.unwrap();
            assert_eq!(&got, b"timeout");
            assert!(last.elapsed() < TIMEOUT * 2 / 3, "a byte moved it");
            assert_eq!(read_all(&mut moved).await, b"timeout");
        })
        .await;
    }

    #[tokio::test]
    async fn a_shorter_timeout_counts_at_once() {
        with_timeouts(async |addr| {
            let start = Instant::now();
            let mut client = Client::connect(addr).await.unwrap();
            client.write_all(b"soon").await.unwrap();
            assert_eq!(read_all(&mut client).await, b"timeout");
            assert!(
                start.elapsed() < TIMEOUT,
                "the first one was still in force"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_slow_reader_does_not_time_out_but_one_that_stopped_does() {
        let fired = with_timeouts(async |addr| {
            let mut slow = Client::connect(addr).await.unwrap();
            slow.write_all(b"large").await.unwrap();
            let start = Instant::now();
            let (mut got, mut buf) = (Vec::new(), vec![0; LARGE / 32]);
            while let n @ 1.. = slow.read(&mut buf).await.unwrap() {
                got.extend_from_slice(&buf[..n]);
                sleep(TIMEOUT / 10).await;
            }
            assert!(start.elapsed() > TIMEOUT, "too fast to prove anything");
            // All of it, and only then the timeout.
            assert_eq!(got.len(), LARGE + b"timeout".len());
            assert!(got.ends_with(b"timeout"));

            let mut stopped = Client::connect(addr).await.unwrap();
            stopped.write_all(b"large").await.unwrap();
            sleep(TIMEOUT * 3).await;
            let mut got = 0;
            while let Ok(n @ 1..) = stopped.read(&mut buf).await {
                got += n;
            }
            assert!(got < LARGE, "the output was dropped");
        })
        .await;
        assert_eq!(fired, 2);
    }

    /// `wait` leaves a waker for the test, `bye` too and then closes, `spin` wakes itself again and
    /// again. Counts the calls of `on_wake` and answers the first one.
    #[derive(Clone, Default)]
    struct Woken {
        waker: Rc<Cell<Option<Waker>>>,
        calls: Rc<Cell<usize>>,
        spin: bool,
    }

    impl Woken {
        /// Sends `message` and waits for the waker that it leaves.
        async fn waker_after(&self, c: &mut Client, message: &[u8]) -> Waker {
            c.write_all(message).await.unwrap();
            loop {
                if let Some(waker) = self.waker.take() {
                    return waker;
                }
                tokio::task::yield_now().await;
            }
        }
    }

    impl ConnectionHandler for Woken {
        fn on_data(&mut self, io: &mut dyn IoContext) {
            self.waker.set(Some(io.waker()));
            self.spin = io.read_buf() == b"spin";
            if self.spin {
                io.waker().wake();
            }
            if io.read_buf() == b"bye" {
                io.waker().wake();
                io.shutdown();
            }
            io.consume(usize::MAX);
        }

        fn on_wake(&mut self, io: &mut dyn IoContext) {
            self.calls.set(self.calls.get() + 1);
            if self.spin {
                io.waker().wake();
            } else {
                io.write(b"woken");
            }
        }

        fn on_timeout(&mut self, io: &mut dyn IoContext) {
            io.stop();
        }
    }

    #[tokio::test]
    async fn a_waker_works_on_any_thread_and_does_nothing_once_it_is_stale() {
        let woken = Woken::default();
        with_server(&woken, async |addr| {
            let mut c = Client::connect(addr).await.unwrap();
            let old = woken.waker_after(&mut c, b"wait").await;
            thread::spawn({
                let old = old.clone();
                move || old.wake()
            });
            let mut got = [0; 5];
            c.read_exact(&mut got).await.unwrap();
            assert_eq!((&got, woken.calls.get()), (b"woken", 1));

            // Closed by the handler, with a wake on its way.
            woken.waker_after(&mut c, b"bye").await;
            assert_eq!(c.read(&mut got).await.unwrap(), 0);
            drop(c);
            sleep(Duration::from_millis(20)).await;
            // The next connection takes the same slot.
            let mut c = Client::connect(addr).await.unwrap();
            let new = woken.waker_after(&mut c, b"wait").await;
            old.wake();
            sleep(Duration::from_millis(20)).await;
            assert_eq!(woken.calls.get(), 1);
            new.wake();
            c.read_exact(&mut got).await.unwrap();
            assert_eq!(woken.calls.get(), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn waking_many_times_counts_once_until_the_worker_has_seen_it() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (mut worker, _poll) = Worker::new(listener, Watermarks::default(), (), || {
            Box::new(Echo::default()) as Box<dyn ConnectionHandler>
        })
        .unwrap();
        let waker = waker(&worker.waker, Handle::from_token(0));
        for _ in 0..2 {
            for _ in 0..1000 {
                waker.wake_by_ref();
            }
            assert_eq!(worker.woken.len(), 1);
            worker.collect(&mut Context::from_waker(Waker::noop()));
            assert_eq!(worker.woken.len(), 0);
        }
    }

    #[tokio::test]
    async fn a_handler_that_wakes_itself_does_not_stop_the_others() {
        let woken = Woken::default();
        with_server(&woken, async |addr| {
            let mut spinning = Client::connect(addr).await.unwrap();
            spinning.write_all(b"spin").await.unwrap();
            while woken.calls.get() < 1000 {
                tokio::task::yield_now().await;
            }
            woken.waker.take(); // of the first connection
            let mut other = Client::connect(addr).await.unwrap();
            woken.waker_after(&mut other, b"wait").await.wake();
            let mut got = [0; 5];
            other.read_exact(&mut got).await.unwrap();
        })
        .await;
    }

    /// Refuses, closes or accepts by the number of the client. Keeps the last stats, and counts
    /// the calls of `on_close`.
    struct Picky(Rc<Cell<(WorkerStats, usize)>>);

    impl AcceptPolicy for Picky {
        fn on_accept(&mut self, peer: SocketAddr, stats: &WorkerStats) -> Admit {
            assert!(peer.ip().is_loopback());
            self.0.set((*stats, self.0.get().1));
            match stats.accepted {
                1 => Admit::Accept,
                2 => Admit::Close,
                3 => Admit::Respond(b"full"),
                _ => Admit::Pause(Duration::MAX),
            }
        }

        fn on_close(&mut self, stats: &WorkerStats) {
            self.0.set((*stats, self.0.get().1 + 1));
        }
    }

    #[tokio::test]
    async fn a_policy_decides_about_each_client() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, echo) = (Rc::new(Cell::default()), Echo::default());
        let server = serve_with(
            listener,
            Watermarks::default(),
            Picky(seen.clone()),
            || Box::new(echo.clone()),
            pending(),
            Duration::ZERO,
        );
        let stats = |open, accepted, closed| (WorkerStats { open, accepted }, closed);
        let clients = async {
            let mut first = connect_and_echo(addr).await;
            assert_eq!(seen.get(), stats(0, 1, 0));
            let mut closed = Client::connect(addr).await.unwrap();
            assert_eq!(closed.read(&mut [0; 8]).await.unwrap(), 0);
            assert_eq!(seen.get(), stats(1, 2, 0)); // no `on_close` for it
            let mut refused = Client::connect(addr).await.unwrap();
            refused.write_all(b"a request").await.unwrap(); // must not reset the answer
            assert_eq!(read_all(&mut refused).await, b"full");
            drop(refused);
            while seen.get() != stats(1, 3, 1) {
                sleep(Duration::from_millis(1)).await;
            }
            // Accepted itself, but nobody after it. The open connections go on.
            let _last = connect_and_echo(addr).await;
            assert_eq!(seen.get(), stats(1, 4, 1));
            let mut waiting = Client::connect(addr).await.unwrap();
            waiting.write_all(b"x").await.unwrap();
            let answer = timeout(Duration::from_millis(100), waiting.read_u8()).await;
            assert!(answer.is_err(), "accepted during the pause");
            echo_once(&mut first, b"after").await;
        };
        tokio::select! {
            result = server => panic!("server ended: {result:?}"),
            out = timeout(Duration::from_secs(10), clients) => out.expect("client is stuck"),
        }
    }

    /// Keeps the address of the last client that a policy got.
    struct Last(Rc<Cell<Option<IpAddr>>>);

    impl AcceptPolicy for Last {
        fn on_accept(&mut self, peer: SocketAddr, _stats: &WorkerStats) -> Admit {
            self.0.set(Some(peer.ip()));
            Admit::Accept
        }
    }

    /// Sends the address of the client.
    struct WhoAmI;

    impl ConnectionHandler for WhoAmI {
        fn on_open(&mut self, io: &mut dyn IoContext) {
            let ip = io.peer_ip().to_string();
            io.write(ip.as_bytes());
            io.shutdown();
        }

        fn on_data(&mut self, _io: &mut dyn IoContext) {}

        fn on_timeout(&mut self, _io: &mut dyn IoContext) {}
    }

    #[tokio::test]
    async fn a_client_of_ipv4_has_its_own_address_on_a_listener_for_all() {
        let all = (Ipv6Addr::UNSPECIFIED, 0).into();
        let listener = crate::bind(all, NonZeroUsize::MIN).unwrap().remove(0);
        let addr = listener.local_addr().unwrap();
        let last = Rc::new(Cell::new(None));
        let server = serve_with(
            listener,
            Watermarks::default(),
            Last(last.clone()),
            || Box::new(WhoAmI),
            pending(),
            Duration::ZERO,
        );
        let clients = async {
            let ips: [IpAddr; 2] = [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()];
            // Without `::1` on a system without IPv6.
            let known = |ip: &IpAddr| std::net::TcpListener::bind((*ip, 0)).is_ok();
            for ip in ips.into_iter().filter(known) {
                let mut client = Client::connect((ip, addr.port())).await.unwrap();
                assert_eq!(read_all(&mut client).await, ip.to_string().as_bytes());
                assert_eq!(last.get(), Some(ip));
            }
        };
        tokio::select! {
            result = server => panic!("server ended: {result:?}"),
            out = timeout(Duration::from_secs(10), clients) => out.expect("client is stuck"),
        }
    }

    /// Pauses after each client.
    struct Slow(Duration);

    impl AcceptPolicy for Slow {
        fn on_accept(&mut self, _peer: SocketAddr, _stats: &WorkerStats) -> Admit {
            Admit::Pause(self.0)
        }
    }

    #[tokio::test]
    async fn clients_that_wait_during_a_pause_are_accepted_after_it() {
        const PAUSE: Duration = Duration::from_millis(50);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let echo = Echo::default();
        let new_handler = || Box::new(echo.clone()) as Box<dyn ConnectionHandler>;
        let wm = Watermarks::default();
        let server = serve_with(listener, wm, Slow(PAUSE), new_handler, pending(), PAUSE);
        let clients = async {
            let start = Instant::now();
            let mut clients = Vec::new();
            for _ in 0..3 {
                clients.push(Client::connect(addr).await.unwrap()); // no event after the pause
            }
            for c in &mut clients {
                echo_once(c, b"hi").await;
            }
            assert!(start.elapsed() >= PAUSE * 2);
        };
        tokio::select! {
            result = server => panic!("server ended: {result:?}"),
            out = timeout(Duration::from_secs(10), clients) => out.expect("client is stuck"),
        }
    }

    /// Refuses everyone with an answer that no socket takes at once, and counts who is gone.
    struct Wordy(Rc<Cell<usize>>);

    impl AcceptPolicy for Wordy {
        fn on_accept(&mut self, _peer: SocketAddr, _stats: &WorkerStats) -> Admit {
            static ANSWER: [u8; 32 << 20] = [0; 32 << 20];
            Admit::Respond(&ANSWER)
        }

        fn on_close(&mut self, _stats: &WorkerStats) {
            self.0.set(self.0.get() + 1);
        }
    }

    #[tokio::test]
    async fn a_refused_client_that_does_not_read_is_closed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (gone, echo) = (Rc::new(Cell::new(0)), Echo::default());
        let new_handler = || Box::new(echo.clone()) as Box<dyn ConnectionHandler>;
        let policy = Wordy(gone.clone());
        let wm = Watermarks::default();
        let server = serve_with(listener, wm, policy, new_handler, pending(), LINGER);
        let client = async {
            let _silent = Client::connect(addr).await.unwrap();
            while gone.get() == 0 {
                sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            result = server => panic!("server ended: {result:?}"),
            out = timeout(LINGER * 8, client) => out.expect("still open"),
        }
    }
}
