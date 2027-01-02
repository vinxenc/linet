use std::future::poll_fn;
use std::pin::pin;
use std::time::{Duration, Instant};

use linet_http::{App, Next, Plugin, Req};

/// A part of a handler that has held up the event loop. See [`SlowPolls`].
#[derive(Clone, Copy, Debug)]
pub struct SlowPoll<'a> {
    pub method: &'a str,
    /// Without the query, which may hold secrets.
    pub path: &'a str,
    /// Without a wait, so no other connection of the worker went on.
    pub time: Duration,
}

/// Calls a function of yours each time a handler runs for `limit` or longer without waiting:
/// computing for long, or a blocking call, which belongs in `tokio::task::spawn_blocking`. The time
/// it waits, e.g. for a database, does not count.
///
/// ```
/// use std::time::Duration;
///
/// use linet_http::App;
/// use linet_plugins::SlowPolls;
///
/// let mut app = App::new();
/// app.use_plugin(SlowPolls::new(Duration::from_millis(10), |slow| eprintln!("{slow:?}")));
/// ```
///
/// It sees the handler and the middleware added after it, but not the body of `res.stream`, which is
/// written later.
pub struct SlowPolls<F> {
    limit: Duration,
    log: F,
}

impl<F: Fn(SlowPoll) + 'static> SlowPolls<F> {
    pub fn new(limit: Duration, log: F) -> Self {
        Self { limit, log }
    }
}

impl<S: 'static, F: Fn(SlowPoll) + 'static> Plugin<S> for SlowPolls<F> {
    fn install(self, app: &mut App<S>) {
        let Self { limit, log } = self;
        app.use_(async move |req: Req<S>, res, next: Next<S>| {
            let (method, path) = (req.method().to_owned(), req.path().to_owned());
            let check = |start: Instant| {
                let time = start.elapsed();
                if time >= limit {
                    let (method, path) = (&method, &path);
                    log(SlowPoll { method, path, time });
                }
            };
            let mut start = Some(Instant::now()); // the first poll begins with the call itself
            let mut rest = pin!(next.run(req, res));
            poll_fn(|cx| {
                let start = start.take().unwrap_or_else(Instant::now);
                let result = rest.as_mut().poll(cx);
                check(start);
                result
            })
            .await
        });
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::thread;

    use linet_http::TestClient;
    use tokio::time::sleep;

    use super::*;

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "plays a handler that blocks")]
    async fn only_polls_that_block_are_reported() {
        const LIMIT: Duration = Duration::from_millis(100);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut app = App::new();
        let log = seen.clone();
        app.use_plugin(SlowPolls::new(LIMIT, move |slow| {
            assert!(slow.time >= LIMIT);
            log.borrow_mut()
                .push(format!("{} {}", slow.method, slow.path));
        }));
        app.get("/waits", async |_, res| {
            sleep(LIMIT * 2).await;
            res.send("a")
        });
        app.get("/blocks", async |_, res| {
            tokio::task::yield_now().await;
            thread::sleep(LIMIT); // not in the first poll
            res.send("b")
        });
        let client = TestClient::new(app);
        assert_eq!(client.get("/waits").await.text(), "a");
        assert_eq!(client.get("/blocks?secret").await.text(), "b");
        assert_eq!(*seen.borrow(), ["GET /blocks"]);
    }
}
