use std::fmt;
use std::time::{Duration, Instant};

use linet_http::{HttpError, Next, Req, Res, Sent};

/// What [`logger`] knows of a request and its answer. As text: `GET /posts/1 200 1.234ms`.
#[derive(Clone, Copy, Debug)]
pub struct Entry<'a> {
    pub method: &'a str,
    /// As sent, so it has no spaces or line breaks. Without the query, which may hold secrets.
    pub path: &'a str,
    /// Of an error, the one it has before `on_error`.
    pub status: u16,
    /// Until the answer is there, but not until it is sent. A streamed body comes after it.
    pub time: Duration,
}

impl fmt::Display for Entry<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (method, path, status) = (self.method, self.path, self.status);
        write!(f, "{method} {path} {status} {:.3?}", self.time)
    }
}

/// A middleware that calls `log` after each request. Add it first, so that the time includes what
/// the others take.
///
/// ```
/// use linet_http::App;
/// use linet_plugins::logger;
///
/// let mut app = App::new();
/// app.use_(logger(|entry| println!("{entry}")));
/// ```
///
/// `log` runs in the event loop: a slow one holds up all connections of the worker. It is not
/// called for requests without an answer from the app: those that [`Http1`](linet_http::Http1)
/// refuses, and those whose handler takes too long or loses its client.
pub fn logger<S: 'static>(
    log: impl Fn(Entry) + 'static,
) -> impl AsyncFn(Req<S>, Res, Next<S>) -> Result<Sent, HttpError> {
    async move |req: Req<S>, res, next: Next<S>| {
        let start = Instant::now();
        let (method, path) = (req.method().to_owned(), req.path().to_owned());
        let result = next.run(req, res).await;
        log(Entry {
            method: &method,
            path: &path,
            status: result.as_ref().map_or_else(|e| e.status(), Sent::status),
            time: start.elapsed(),
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use linet_http::{App, TestClient};

    use super::*;

    #[tokio::test]
    async fn one_entry_for_each_request() {
        let lines = Rc::new(RefCell::new(Vec::new()));
        for target in ["/a?token=secret", "/error", "/panic", "/none"] {
            let mut app = App::new();
            let log = lines.clone();
            app.use_(logger(move |entry: Entry| {
                assert!(entry.time < Duration::from_secs(10));
                let time = Duration::from_micros(1500);
                log.borrow_mut().push(Entry { time, ..entry }.to_string());
            }));
            app.get("/a", async |_, res| res.status(201).send("a"));
            app.get("/error", async |_, _| Err(HttpError::new(418, "tea")));
            app.get("/panic", async |_, _| -> Sent { panic!("for the test") });
            TestClient::new(app).get(target).await;
        }
        let expected = [
            "GET /a 201 1.500ms",
            "GET /error 418 1.500ms",
            "GET /panic 500 1.500ms",
            "GET /none 404 1.500ms",
        ];
        assert_eq!(*lines.borrow(), expected);
    }
}
