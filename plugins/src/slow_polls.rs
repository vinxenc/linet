use std::future::poll_fn;
use std::pin::{Pin, pin};
use std::time::{Duration, Instant};

use linet_http::{HttpError, Next, Req, Res, Sent};

/// A part of a handler that has held up the event loop. See [`slow_polls`].
#[derive(Clone, Copy, Debug)]
pub struct SlowPoll<'a> {
    pub method: &'a str,
    /// Without the query, which may hold secrets.
    pub path: &'a str,
    /// Without a wait, so no other connection of the worker went on.
    pub time: Duration,
}

type Answer = Pin<Box<dyn Future<Output = Result<Sent, HttpError>>>>;

/// A middleware that calls `log` each time a handler runs for `limit` or longer without waiting:
/// computing for long, or a blocking call, which belongs in `tokio::task::spawn_blocking`. The time
/// it waits, e.g. for a database, does not count.
///
/// ```
/// use std::time::Duration;
///
/// use linet_http::App;
/// use linet_plugins::slow_polls;
///
/// let mut app = App::new();
/// app.use_(slow_polls(Duration::from_millis(10), |slow| eprintln!("{slow:?}")));
/// ```
///
/// It sees the handler and the middleware added after it, but not the body of `res.stream`, which is
/// written later.
pub fn slow_polls<S: 'static>(
    limit: Duration,
    log: impl Fn(SlowPoll) + Clone + 'static,
) -> impl Fn(Req<S>, Res, Next<S>) -> Answer {
    move |req, res, next| {
        let log = log.clone();
        let (method, path) = (req.method().to_owned(), req.path().to_owned());
        Box::pin(async move {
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
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::thread;

    use linet_http::App;
    use linet_http::Http1;
    use linet_io::Watermarks;
    use linet_rt_tokio::serve;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::sleep;

    use super::*;

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "plays a handler that blocks")]
    async fn only_polls_that_block_are_reported() {
        const LIMIT: Duration = Duration::from_millis(100);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut app = App::new();
        let log = seen.clone();
        app.use_(slow_polls(LIMIT, move |slow| {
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
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let http = Http1::new(app.into_handler());
        let client = async {
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            let requests = "GET /waits HTTP/1.1\r\nHost: a\r\n\r\n\
                GET /blocks?secret HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n";
            client.write_all(requests.as_bytes()).await.unwrap();
            client.read_to_end(&mut Vec::new()).await.unwrap();
        };
        tokio::select! {
            result = serve(listener, Watermarks::default(), || http.handler()) => panic!("{result:?}"),
            () = client => {}
        }
        assert_eq!(*seen.borrow(), ["GET /blocks"]);
    }
}
