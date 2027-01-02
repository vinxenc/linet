use std::future::poll_fn;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::task::{Poll, Waker};
use std::time::Duration;

use linet_h1::Chunked;
use linet_io::{ConnectionHandler, IoContext, Readiness};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{App, Config};

/// Sends requests to an [`App`] in a test, without a port. They go through all of HTTP/1.1, so the
/// answers are those that a real client gets.
///
/// ```
/// use linet_http::{App, TestClient};
/// use serde_json::{Value, json};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// let mut app = App::new();
/// app.post("/posts", async |req, res| {
///     let post: Value = req.json()?;
///     Ok(res.status(201).json(&post["title"]))
/// });
///
/// let client = TestClient::new(app);
/// let answer = client.post("/posts").json(&json!({ "title": "a" })).await;
/// assert_eq!(answer.status(), 201);
/// assert_eq!(answer.json::<String>(), "a");
/// assert_eq!(client.get("/none").await.status(), 404);
/// # }
/// ```
///
/// The limits are those of [`Config::default`], but its timeouts do not count. Each request has a
/// connection of its own, from `127.0.0.1`.
pub struct TestClient(Box<dyn Fn() -> Box<dyn ConnectionHandler>>);

impl TestClient {
    pub fn new<S: 'static>(mut app: App<S>) -> Self {
        drop(app.take_accept_policies()); // nobody connects
        let http = app.into_http1(Config::default());
        Self(Box::new(move || http.handler()))
    }

    pub fn get(&self, target: &str) -> TestRequest<'_> {
        self.request("GET", target)
    }

    pub fn post(&self, target: &str) -> TestRequest<'_> {
        self.request("POST", target)
    }

    pub fn put(&self, target: &str) -> TestRequest<'_> {
        self.request("PUT", target)
    }

    pub fn patch(&self, target: &str) -> TestRequest<'_> {
        self.request("PATCH", target)
    }

    pub fn delete(&self, target: &str) -> TestRequest<'_> {
        self.request("DELETE", target)
    }

    /// `target` is the path, and the query if there is one. Both are sent as they are, so encode them.
    pub fn request(&self, method: &str, target: &str) -> TestRequest<'_> {
        TestRequest {
            client: self,
            method: method.to_owned(),
            target: target.to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }
}

/// A request of a [`TestClient`]. To `await` it sends it.
///
/// # Panics
/// To `await` it panics if the body of the answer is not complete, because a stream has failed. Also if
/// there is no answer, because the body is shorter than a `Content-Length` of your own.
#[must_use = "it is not sent until it is awaited"]
pub struct TestRequest<'a> {
    client: &'a TestClient,
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl TestRequest<'_> {
    /// Adds a header. `Connection: close` is always there. So are `Host` and `Content-Length`, unless they
    /// are added here, or a `Transfer-Encoding` in place of the length: then `body` is sent as it is.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    /// Sends `value` as JSON, with the `Content-Type` for it.
    pub fn json(self, value: &impl Serialize) -> Self {
        let body = serde_json::to_vec(value).expect("the value cannot be JSON");
        self.header("Content-Type", "application/json").body(body)
    }

    async fn send(mut self) -> TestAnswer {
        let has = |name: &str| {
            let mut headers = self.headers.iter();
            headers.any(|(n, _)| n.eq_ignore_ascii_case(name))
        };
        let has_host = has("host");
        let has_length = has("content-length") || has("transfer-encoding");
        if !has_host {
            self = self.header("Host", "localhost");
        }
        if !has_length {
            let length = self.body.len().to_string();
            self = self.header("Content-Length", &length);
        }
        // So the end of the connection is the end of the answer.
        self = self.header("Connection", "close");
        let mut input = format!("{} {} HTTP/1.1\r\n", self.method, self.target);
        for (name, value) in &self.headers {
            input += &format!("{name}: {value}\r\n");
        }
        input += "\r\n";
        let mut io = Io {
            input: [input.as_bytes(), &self.body].concat(),
            output: Vec::new(),
            waker: Waker::noop().clone(),
            done: false,
        };
        let mut handler = (self.client.0)();
        let mut started = false;
        poll_fn(|context| {
            io.waker.clone_from(context.waker());
            if started {
                handler.on_wake(&mut io);
            } else {
                started = true;
                handler.on_open(&mut io);
                handler.on_data(&mut io);
            }
            if io.done {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
        handler.on_close();
        TestAnswer::parse(&io.output, self.method == "HEAD")
    }
}

impl<'a> IntoFuture for TestRequest<'a> {
    type Output = TestAnswer;
    type IntoFuture = Pin<Box<dyn Future<Output = TestAnswer> + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

/// What a [`TestClient`] gets back.
#[derive(Debug)]
pub struct TestAnswer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl TestAnswer {
    fn parse(output: &[u8], is_head: bool) -> Self {
        let end = output.windows(4).position(|bytes| bytes == b"\r\n\r\n");
        let end = end.expect("no answer: the request is not complete");
        let (head, rest) = output.split_at(end + 4);
        let head = str::from_utf8(head).expect("only ASCII can be in a header");
        // Not `trim_end`: the last header may be empty, and ends with a space then.
        let mut lines = head.trim_end_matches("\r\n").lines();
        let status = lines.next().and_then(|line| line.split(' ').nth(1));
        let status = status.and_then(|status| status.parse().ok());
        let headers = lines.filter_map(|line| line.split_once(": "));
        let mut answer = Self {
            status: status.expect("an answer has a status"),
            headers: headers
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
            body: Vec::new(),
        };
        let complete = if answer.header("transfer-encoding").is_some() && !is_head {
            let decoded = Chunked::default().decode(rest, &mut answer.body, usize::MAX);
            decoded.is_ok_and(|(_, done)| done)
        } else {
            answer.body = rest.to_vec();
            let length = answer.header("content-length");
            is_head || length.is_none_or(|length| length == rest.len().to_string())
        };
        assert!(complete, "the body of the answer is not complete");
        answer
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    /// The value of the first header called `name`, in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers();
        headers
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    /// Name and value of all headers, in the order in which they were sent.
    pub fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.headers.iter().map(|(name, value)| (&**name, &**value))
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// # Panics
    /// If the body is not UTF-8.
    pub fn text(&self) -> &str {
        str::from_utf8(&self.body).expect("the body is not UTF-8")
    }

    /// # Panics
    /// If the body is not JSON, or does not fit `T`.
    pub fn json<T: DeserializeOwned>(&self) -> T {
        let value = serde_json::from_slice(&self.body);
        value.unwrap_or_else(|e| panic!("{e}: {}", self.body.escape_ascii()))
    }
}

/// A connection that takes everything, and has the whole request from the start.
struct Io {
    input: Vec<u8>,
    output: Vec<u8>,
    waker: Waker,
    done: bool,
}

impl IoContext for Io {
    fn read_buf(&self) -> &[u8] {
        &self.input
    }

    fn consume(&mut self, n: usize) {
        self.input.drain(..n);
    }

    fn write(&mut self, bytes: &[u8]) {
        self.output.extend_from_slice(bytes);
    }

    fn peer_ip(&self) -> io::Result<IpAddr> {
        Ok([127, 0, 0, 1].into())
    }

    fn readiness(&self) -> Readiness {
        // All of the request is here: one that is not complete must not wait for the rest.
        Readiness::WRITABLE | Readiness::READ_CLOSED
    }

    fn set_timeout(&mut self, _after: Duration) {}

    fn waker(&self) -> Waker {
        self.waker.clone()
    }

    /// The 101 is the answer. What comes after it is not HTTP.
    fn upgrade(&mut self, _handler: Box<dyn ConnectionHandler>) {
        self.done = true;
    }

    fn shutdown(&mut self) {
        self.done = true;
    }

    fn stop(&mut self) {
        self.done = true;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::HttpError;

    fn client() -> TestClient {
        let mut app = App::new();
        app.on_upload("PUT", "/size", async |mut req, res| {
            let mut size = 0;
            while let Some(part) = req.read_body().await? {
                tokio::task::yield_now().await; // so the rest has to wait
                size += part.len();
            }
            Ok(res.send(size.to_string()))
        });
        app.post(
            "/json",
            async |req, res| Ok(res.json(&req.json::<Value>()?)),
        );
        app.all("/echo", async |req, res| {
            let text = format!("{} {}", req.method(), req.target());
            let host = req.header("host").unwrap_or_default();
            let res = res.header("X-Host", host).header("X-A", "1");
            res.header("X-A", "2").header("X-Empty", "").send(text)
        });
        app.get("/stream", async |_, res| {
            res.stream(async |body| {
                for part in ["a", "b"] {
                    body.write(part).await;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Ok(())
            })
        });
        app.get("/broken", async |_, res| {
            res.stream(async |_| Err(HttpError::new(500, "for the test")))
        });
        app.get("/short", async |_, res| {
            res.stream_sized(2, async |body| {
                body.write("a").await;
                Ok(())
            })
        });
        app.get("/empty", async |_, res| res.status(204).end());
        app.on_error(|error, res| match error.status() {
            404 => panic!("for the test"),
            status => res.status(status).send(error.public_text()),
        });
        app.not_found(async |_, _| Err(HttpError::new(404, "")));
        TestClient::new(app)
    }

    #[tokio::test]
    async fn requests_arrive_as_they_were_made() {
        let client = client();
        for (request, text) in [
            (client.get("/echo?a=b"), "GET /echo?a=b"),
            (client.post("/echo"), "POST /echo"),
            (client.put("/echo"), "PUT /echo"),
            (client.patch("/echo"), "PATCH /echo"),
            (client.delete("/echo"), "DELETE /echo"),
            (client.request("HEAD", "/echo"), ""),
        ] {
            let answer = request.await;
            assert_eq!((answer.status(), answer.text()), (200, text));
            assert_eq!(answer.header("X-HOST"), Some("localhost"));
            assert_eq!(answer.header("x-empty"), Some(""));
            let all = answer.headers().filter(|(name, _)| *name == "x-a");
            assert!(all.eq([("x-a", "1"), ("x-a", "2")]));
        }
        let answer = client.get("/echo").header("host", "a.com").await;
        assert_eq!(answer.header("x-host"), Some("a.com"));
        assert_eq!(answer.header("x-none"), None);
    }

    #[tokio::test]
    async fn a_handler_knows_the_address_of_the_client_if_the_app_wants_it() {
        let answer = async |wanted: bool| {
            let mut app = App::new();
            if wanted {
                app.client_ip();
            }
            app.get("/", async |req, res| res.send(req.ip().to_string()));
            let answer = TestClient::new(app).get("/").await;
            (answer.status(), answer.text().to_owned())
        };
        assert_eq!(answer(true).await, (200, "127.0.0.1".to_owned()));
        assert_eq!(answer(false).await.0, 500);
    }

    #[tokio::test]
    async fn bodies_arrive_in_both_directions() {
        let client = client();
        let value = json!({ "a": [1, "é"] });
        let answer = client.post("/json").json(&value).await;
        assert_eq!(answer.json::<Value>(), value);
        assert_eq!(client.post("/json").body("{}").await.status(), 415);
        // With a length, or chunks, of the test itself.
        for (name, value, body) in [
            ("content-length", "3", "abc"),
            ("transfer-encoding", "chunked", "3\r\nabc\r\n0\r\n\r\n"),
        ] {
            let answer = client.put("/size").header(name, value).body(body).await;
            assert_eq!((answer.status(), answer.text()), (200, "3"), "{name}");
        }
        let short = client.put("/size").header("content-length", "9");
        assert_eq!(short.body("abc").await.status(), 400);
        // More than what may wait for the handler.
        let answer = client.put("/size").body(vec![0; 100_000]).await;
        assert_eq!(answer.text(), "100000");
        assert_eq!(client.get("/stream").await.body(), b"ab");
        let answer = client.request("HEAD", "/stream").await;
        assert_eq!((answer.status(), answer.text()), (200, ""));
        let answer = client.get("/empty").await;
        assert_eq!((answer.status(), answer.text()), (204, ""));
    }

    #[tokio::test]
    #[should_panic(expected = "not complete")]
    async fn a_stream_that_fails_is_not_an_answer() {
        client().get("/broken").await;
    }

    #[tokio::test]
    #[should_panic(expected = "not complete")]
    async fn nor_is_one_that_is_too_short() {
        client().get("/short").await;
    }

    #[tokio::test]
    #[should_panic(expected = "no answer")]
    async fn a_request_that_is_too_short_has_no_answer() {
        let client = client();
        let request = client.post("/json").header("content-length", "9");
        request.body("{}").await;
    }

    /// `on_error` cannot help there, so `Http1` does.
    #[tokio::test]
    async fn a_panic_of_on_error_is_a_500() {
        let answer = client().get("/none").await;
        assert_eq!(answer.status(), 500);
        assert_eq!(answer.text(), "Internal Server Error");
    }

    #[tokio::test]
    async fn an_upgrade_is_an_answer() {
        struct Silent;
        impl ConnectionHandler for Silent {
            fn on_data(&mut self, _io: &mut dyn IoContext) {}
            fn on_timeout(&mut self, _io: &mut dyn IoContext) {}
        }
        let mut app = App::new();
        app.get("/", async |req, res| {
            assert!(req.wants_upgrade("echo"));
            res.upgrade("echo", Box::new(Silent))
        });
        let client = TestClient::new(app);
        let request = client.get("/").header("Connection", "Upgrade");
        let answer = request.header("Upgrade", "echo").await;
        assert_eq!(answer.status(), 101);
        assert_eq!(answer.header("upgrade"), Some("echo"));
    }
}
