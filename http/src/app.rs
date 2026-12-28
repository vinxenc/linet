use std::borrow::Cow;
use std::future::ready;
use std::ops::Deref;
use std::pin::Pin;
use std::rc::Rc;

use linet_core::StatusCode;
use percent_encoding::percent_decode_str;
use serde::Serialize;

use crate::message::Headers;
use crate::router::ALL;
use crate::{Request, Response, Router};

type Answer = Pin<Box<dyn Future<Output = Response>>>;
type Handler<S> = Box<dyn Fn(Req<S>, Res) -> Answer>;

/// An application in the style of Express: handlers by method and path, and the state they
/// share. Create one per worker, so that the state needs no lock.
///
/// ```
/// use linet_http::{App, Http1};
///
/// let mut app = App::with_state("Hello");
/// app.get("/hello/:name", async |req, res| {
///     match req.param("name") {
///         Some(name) => res.send(format!("{}, {name}!", req.state())),
///         None => res.status(400).send("the name is not UTF-8"),
///     }
/// });
/// let http = Http1::new(app.into_handler());
/// ```
///
/// [`Router`] describes the paths, and which route wins. A request without a route gets a 404.
pub struct App<S = ()> {
    state: S,
    routes: Router<Handler<S>>,
}

impl App {
    pub fn new() -> Self {
        Self::with_state(())
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

/// The methods that only pass their name to `on`.
macro_rules! routes {
    ($($(#[$doc:meta])* $name:ident $method:expr,)*) => {$(
        $(#[$doc])*
        pub fn $name<H, Fut>(&mut self, path: &str, handler: H)
        where
            H: Fn(Req<S>, Res) -> Fut + 'static,
            Fut: Future<Output = Sent> + 'static,
        {
            self.on($method, path, handler);
        }
    )*};
}

impl<S: 'static> App<S> {
    /// Handlers get `state` from [`Req::state`].
    pub fn with_state(state: S) -> Self {
        Self {
            state,
            routes: Router::default(),
        }
    }

    routes! {
        /// [`on`](Self::on) for `GET`, and for `HEAD` if that has no route of its own.
        get "GET",
        /// [`on`](Self::on) for `POST`.
        post "POST",
        /// [`on`](Self::on) for `PUT`.
        put "PUT",
        /// [`on`](Self::on) for `PATCH`.
        patch "PATCH",
        /// [`on`](Self::on) for `DELETE`.
        delete "DELETE",
        /// [`on`](Self::on) for all methods. A route for the method of the request wins over it.
        all ALL,
    }

    /// Registers a handler for one method, which is case-sensitive.
    ///
    /// # Panics
    /// If the path is not valid, or conflicts with an earlier one for this method.
    pub fn on<H, Fut>(&mut self, method: &str, path: &str, handler: H)
    where
        H: Fn(Req<S>, Res) -> Fut + 'static,
        Fut: Future<Output = Sent> + 'static,
    {
        let handler = move |req, res| -> Answer {
            let sent = handler(req, res);
            // ponytail: `Http1` puts this box into one of its own, so a request takes two
            // allocations. It could take a boxed future as it is, if that ever matters.
            Box::pin(async { sent.await.0 })
        };
        self.routes.add(method, path, Box::new(handler));
    }

    /// The function that [`Http1`](crate::Http1) calls for each request.
    pub fn into_handler(self) -> impl Fn(Request) -> Answer {
        let app = Rc::new(self);
        move |request| {
            let found = app.routes.find(request.method(), request.path());
            match found.map(|(handler, _)| handler) {
                Some(handler) => {
                    let app = app.clone();
                    handler(Req { request, app }, Res::new())
                }
                None => Box::pin(ready(Response::error(StatusCode::NOT_FOUND))),
            }
        }
    }
}

/// A [`Request`] that has a route in an [`App`].
pub struct Req<S = ()> {
    request: Request,
    app: Rc<App<S>>,
}

impl<S> Req<S> {
    /// The part of the path that `:name` or `*name` of the route stands for, percent-decoded.
    /// `None` if the route has no such name, or if the result is not UTF-8.
    ///
    /// A decoded value may contain any character, also `/` and `..`: check it before using it
    /// in a file path.
    pub fn param(&self, name: &str) -> Option<Cow<'_, str>> {
        // ponytail: searches the route again for every call. To keep the places of the values
        // would cost an allocation in each request, also if nobody asks for them.
        let (_, params) = self.app.routes.find(self.method(), self.path())?;
        percent_decode_str(params.get(name)?).decode_utf8().ok()
    }

    pub fn state(&self) -> &S {
        &self.app.state
    }
}

impl<S> Deref for Req<S> {
    type Target = Request;

    fn deref(&self) -> &Request {
        &self.request
    }
}

/// The answer to a request, until it is sent. The status is 200 unless [`status`](Self::status)
/// changes it.
#[must_use]
pub struct Res {
    // Not a whole `Response`: this is moved into the future of the handler, and one of that size
    // made each request 20% slower.
    status: StatusCode,
    headers: Headers,
}

/// Proof that a handler has sent its answer. Only the methods of [`Res`] that send make one, and
/// they use up the `Res`: a handler that sends nothing, or twice, does not compile.
#[must_use = "a handler must return it"]
pub struct Sent(Response);

impl Res {
    fn new() -> Self {
        Self {
            status: StatusCode::OK,
            headers: Headers::default(),
        }
    }

    /// # Panics
    /// If `code` is not between 100 and 999.
    pub fn status(mut self, code: u16) -> Self {
        self.status = StatusCode::from_u16(code).expect("a status has three digits");
        self
    }

    /// Adds a header. Unlike in Express, a second one with the same name does not replace the
    /// first: both are sent, as `Set-Cookie` needs it. A `Content-Type` replaces the one that
    /// [`send`](Self::send) or [`json`](Self::json) would set.
    ///
    /// ```
    /// # let mut app = linet_http::App::new();
    /// app.get("/old", async |_, res| res.status(301).header("Location", "/new").end());
    /// ```
    ///
    /// # Panics
    /// If the name or the value is not valid, or if only the server sets this header: see
    /// [`Response::header`]. Check or encode a value that comes from a client.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.add(name, value);
        self
    }

    /// Sends plain text. Unlike in Express, not HTML: text from a client could then run scripts.
    pub fn send(self, text: impl Into<Cow<'static, str>>) -> Sent {
        Sent(Response {
            status: self.status,
            headers: self.headers,
            ..Response::text(text)
        })
    }

    /// Sends `value` as JSON.
    ///
    /// # Panics
    /// If `value` cannot be JSON, for example a map whose keys are not strings or numbers.
    pub fn json(self, value: &impl Serialize) -> Sent {
        let body = serde_json::to_vec(value).expect("the value cannot be JSON");
        Sent(Response {
            status: self.status,
            content_type: "application/json; charset=utf-8",
            body: body.into(),
            headers: self.headers,
        })
    }

    /// Sends an empty body.
    pub fn end(self) -> Sent {
        self.send("")
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::mem::MaybeUninit;
    use std::task::{Context, Poll, Waker};

    use linet_h1::parse_head;
    use serde_json::json;

    use super::*;

    /// What `app` answers with. No handler here waits.
    fn respond(app: &impl Fn(Request) -> Answer, method: &str, target: &str) -> Response {
        let bytes = format!("{method} {target} HTTP/1.1\r\nHost: a\r\nX-A: b\r\n\r\n");
        let mut room = [const { MaybeUninit::uninit() }; 8];
        let head = parse_head(bytes.as_bytes(), &mut room).unwrap().unwrap();
        let mut answer = app(Request::new(&head, bytes.as_bytes(), b"body"));
        let mut context = Context::from_waker(Waker::noop());
        let Poll::Ready(response) = answer.as_mut().poll(&mut context) else {
            panic!("{method} {target} waits");
        };
        response
    }

    /// The status, content type and body that `app` answers with.
    fn answer(app: &impl Fn(Request) -> Answer, method: &str, target: &str) -> (u16, String) {
        let response = respond(app, method, target);
        let body = str::from_utf8(&response.body).unwrap();
        let kind = response.content_type.split(';').next().unwrap();
        (response.status.as_u16(), format!("{kind}: {body}"))
    }

    #[test]
    fn each_method_has_its_routes() {
        let mut app = App::default();
        app.get("/a", async |_, res| res.send("get"));
        app.post("/a", async |_, res| res.send("post"));
        app.put("/a", async |_, res| res.send("put"));
        app.patch("/a", async |_, res| res.send("patch"));
        app.delete("/a", async |_, res| res.send("delete"));
        app.on("PURGE", "/a", async |_, res| res.send("purge"));
        app.all("/a", async |_, res| res.send("all"));
        app.get("/b", async |_, res| res.send("b"));
        let app = app.into_handler();
        for (method, target, status, body) in [
            ("GET", "/a", 200, "get"),
            ("GET", "/a/?b=c", 200, "get"),
            ("GET", "http://host/a?b=c", 200, "get"),
            ("HEAD", "/a", 200, "get"),
            ("POST", "/a", 200, "post"),
            ("PUT", "/a", 200, "put"),
            ("PATCH", "/a", 200, "patch"),
            ("DELETE", "/a", 200, "delete"),
            ("PURGE", "/a", 200, "purge"),
            ("OPTIONS", "/a", 200, "all"),
            ("POST", "/b", 404, "Not Found"),
            ("GET", "/", 404, "Not Found"),
            ("OPTIONS", "*", 404, "Not Found"),
        ] {
            let expected = (status, format!("text/plain: {body}"));
            assert_eq!(answer(&app, method, target), expected, "{method} {target}");
        }
    }

    #[test]
    fn params() {
        let mut app = App::new();
        app.get("/:a/x/:b", async |req, res| {
            let params = ["a", "b", "c"].map(|name| req.param(name));
            res.send(format!("{params:?}"))
        });
        app.get("/files/*path", async |req, res| {
            res.send(format!("{:?}", req.param("path")))
        });
        let app = app.into_handler();
        for (target, expected) in [
            ("/1/x/2?a=3", r#"[Some("1"), Some("2"), None]"#),
            ("http://host/1/x/2", r#"[Some("1"), Some("2"), None]"#),
            // An encoded `/` does not split a segment. `+` is a space only in a query.
            ("/a%2Fb+c/x/%C3%A9", r#"[Some("a/b+c"), Some("é"), None]"#),
            // Not UTF-8, then not an encoding at all.
            ("/%ff/x/%zz", r#"[None, Some("%zz"), None]"#),
            ("/files/a/b%20c", r#"Some("a/b c")"#),
        ] {
            let expected = (200, format!("text/plain: {expected}"));
            assert_eq!(answer(&app, "GET", target), expected, "{target}");
        }
    }

    #[test]
    fn handlers_share_the_state_and_read_the_request() {
        let mut app = App::with_state(Cell::new(0));
        app.post("/", async |req, res| {
            req.state().set(req.state().get() + 1);
            let body = str::from_utf8(req.body()).unwrap();
            let (count, header) = (req.state().get(), req.header("x-a").unwrap());
            res.send(format!("{count} {header} {body}"))
        });
        app.get("/", async |req, res| {
            res.send(req.state().get().to_string())
        });
        let app = app.into_handler();
        answer(&app, "POST", "/");
        let second = answer(&app, "POST", "/");
        assert_eq!(second, (200, "text/plain: 2 b body".to_owned()));
        assert_eq!(answer(&app, "GET", "/").1, "text/plain: 2");
    }

    #[test]
    fn answers() {
        let mut app = App::new();
        app.get("/json", async |_, res| {
            res.status(404).json(&json!({ "error": "no \"a\"" }))
        });
        app.get("/end", async |_, res| res.status(204).end());
        let app = app.into_handler();
        let json = r#"application/json: {"error":"no \"a\""}"#;
        assert_eq!(answer(&app, "GET", "/json"), (404, json.to_owned()));
        assert_eq!(
            answer(&app, "GET", "/end"),
            (204, "text/plain: ".to_owned())
        );
    }

    #[test]
    fn headers() {
        let mut app = App::new();
        app.get("/", async |_, res| {
            let res = res.header("Set-Cookie", "a=1").header("Location", "/b");
            res.status(302).header("set-cookie", "c=2").end()
        });
        app.get("/none", async |_, res| res.send(""));
        app.get("/html", async |_, res| {
            let res = res.header("Content-Type", "text/css");
            res.header("content-type", "text/html").send("<p>")
        });
        app.get("/problem", async |_, res| {
            let res = res.header("Content-Type", "application/problem+json");
            res.json(&json!({}))
        });
        let app = app.into_handler();
        for (target, status, expected) in [
            (
                "/",
                302,
                &["set-cookie: a=1", "location: /b", "set-cookie: c=2"][..],
            ),
            ("/none", 200, &[]),
            // Replaced, not added.
            ("/html", 200, &["content-type: text/html"]),
            ("/problem", 200, &["content-type: application/problem+json"]),
        ] {
            let response = respond(&app, "GET", target);
            let headers = response.headers.as_slice().iter();
            let headers: Vec<_> = headers
                .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap()))
                .collect();
            assert_eq!(headers, expected, "{target}");
            assert_eq!(response.status, status, "{target}");
        }
    }
}
