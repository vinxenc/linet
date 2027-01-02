use std::borrow::Cow;
use std::error::Error;
use std::fmt::Display;
use std::mem;
use std::ops::Deref;
use std::pin::Pin;
use std::rc::Rc;
use std::str::FromStr;
use std::task::{Context, Poll, ready};

use linet_core::StatusCode;
use linet_core::header::UPGRADE;
use linet_io::{AcceptPolicy, ConnectionHandler};
use percent_encoding::percent_decode_str;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::http1::IsUpload;
use crate::message::{FORM, Headers};
use crate::middleware::{Answer, Endpoint, Layer, endpoint, layer, stack, sync_layer};
use crate::route_table::ALL;
use crate::{
    Body, BodyWriter, Config, Flow, Http1, HttpError, Locals, Next, Request, Response, RouteTable,
};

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
/// [`RouteTable`] describes the paths, and which route wins. A request without a route gets a 404:
/// see [`not_found`](Self::not_found) for one of your own.
/// A [`Router`] groups routes.
///
/// A handler returns the [`Sent`] of its answer, or a `Result` with it: see [`HttpError`].
pub struct App<S = ()> {
    state: S,
    routes: RouteTable<Route<S>>,
    /// At least one route is for an upload.
    uploads: bool,
    /// In front of all routes.
    layers: Vec<Layer<S>>,
    /// For a request without a route.
    not_found: Endpoint<S>,
    on_error: Box<dyn Fn(HttpError, Res) -> Sent>,
    client_ip: bool,
    /// For whoever accepts the clients: see `take_accept_policies`.
    accept_policies: Vec<Box<dyn AcceptPolicy>>,
}

/// The handler of a route with its middleware, and whether it reads the body while that arrives.
type Route<S> = (Endpoint<S>, bool);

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

/// So that a function that makes an app and cannot fail returns just the `App`.
impl<S> From<App<S>> for Result<App<S>, Box<dyn Error + Send + Sync>> {
    fn from(app: App<S>) -> Self {
        Ok(app)
    }
}

/// The methods that only pass their name to `on`.
macro_rules! routes {
    () => {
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
            /// [`on`](Self::on) for all methods. A route for the method of the request wins over
            /// it.
            all ALL,
        }
    };
    ($($(#[$doc:meta])* $name:ident $method:expr,)+) => {$(
        $(#[$doc])*
        pub fn $name<H, O>(&mut self, path: &str, handler: H)
        where
            H: AsyncFn(Req<S>, Res) -> O + 'static,
            O: Into<Result<Sent, HttpError>> + 'static,
        {
            self.on($method, path, handler);
        }
    )+};
}

impl<S: 'static> App<S> {
    /// Handlers get `state` from [`Req::state`].
    pub fn with_state(state: S) -> Self {
        Self {
            state,
            routes: RouteTable::default(),
            uploads: false,
            layers: Vec::new(),
            not_found: endpoint(async |_, res: Res| res.status(404).send("Not Found")),
            on_error: Box::new(HttpError::answer),
            client_ip: false,
            accept_policies: Vec::new(),
        }
    }

    /// Adds a [`Plugin`], e.g. one of `linet-plugins`. Those with a middleware run in the order in which
    /// they were added, as with [`use_`](Self::use_).
    ///
    /// ```
    /// use linet_http::{App, Plugin};
    ///
    /// /// Says who has answered, and has a page for monitoring.
    /// struct Named(&'static str);
    ///
    /// impl<S: 'static> Plugin<S> for Named {
    ///     fn install(self, app: &mut App<S>) {
    ///         app.use_sync(move |_, res| Ok(linet_http::Flow::Continue(res.header("Server", self.0))));
    ///         app.get("/health", async |_, res| res.send("ok"));
    ///     }
    /// }
    ///
    /// let mut app = App::new();
    /// app.use_plugin(Named("a")).get("/", async |_, res| res.send("Hello"));
    /// ```
    pub fn use_plugin(&mut self, plugin: impl Plugin<S>) -> &mut Self {
        plugin.install(self);
        self
    }

    /// Lets handlers use [`Request::ip`]. The plugin `ClientIp` of `linet-plugins` does this. It costs every
    /// connection a system call and 16 bytes.
    pub fn client_ip(&mut self) {
        self.client_ip = true;
    }

    /// Decides about each new client of this worker, for example to limit how many connections there
    /// are: without one, only the system limits them, and each can hold a body of [`Config::max_body`].
    /// This is for a [`Plugin`] to call, as `AcceptLimits` of `linet-plugins` does.
    ///
    /// Of several, the first that refuses a client decides. Every worker has an app of its own, so a
    /// limit for the whole server has to be divided by the number of workers.
    pub fn accept_policy(&mut self, policy: impl AcceptPolicy + 'static) {
        self.accept_policies.push(Box::new(policy));
    }

    /// For a server that is put together by hand: give them to `serve_with`. `Server` of `linet` does.
    pub fn take_accept_policies(&mut self) -> Vec<Box<dyn AcceptPolicy>> {
        mem::take(&mut self.accept_policies)
    }

    /// Adds a middleware for every request, also for one without a route. They run in the order
    /// in which they were added. Unlike in Express, a route that was added before is no exception:
    /// for only some routes, use a [`Router`].
    ///
    /// ```
    /// # let mut app = linet_http::App::new();
    /// app.use_(async |req, res, next| {
    ///     let line = format!("{} {}", req.method(), req.path());
    ///     let result = next.run(req, res).await;
    ///     let status = result.as_ref().map_or_else(|e| e.status(), |sent| sent.status());
    ///     println!("{line}: {status}");
    ///     result
    /// });
    /// ```
    pub fn use_<M, O>(&mut self, middleware: M)
    where
        M: AsyncFn(Req<S>, Res, Next<S>) -> O + 'static,
        O: Into<Result<Sent, HttpError>> + 'static,
    {
        self.layers.push(layer(middleware));
    }

    /// Like [`use_`](Self::use_), for a middleware that neither waits nor looks at the answer. It
    /// is faster, because it needs no future.
    ///
    /// ```
    /// # let mut app = linet_http::App::new();
    /// use linet_http::Flow;
    ///
    /// app.use_sync(|req, res| {
    ///     let res = res.header("Access-Control-Allow-Origin", "*");
    ///     if req.method() == "OPTIONS" {
    ///         return Ok(Flow::Respond(res.status(204).end()));
    ///     }
    ///     Ok(Flow::Continue(res))
    /// });
    /// ```
    pub fn use_sync<M>(&mut self, middleware: M)
    where
        M: Fn(&mut Req<S>, Res) -> Result<Flow, HttpError> + 'static,
    {
        self.layers.push(sync_layer(middleware));
    }

    /// Mounts `router`: its paths are for what comes after `prefix`, which may have parameters.
    /// Like `app.use(prefix, router)` of Express; Rust cannot have two forms of `use_`.
    ///
    /// # Panics
    /// If a path is not valid with the prefix, or conflicts with an earlier one for its method.
    pub fn use_path(&mut self, prefix: &str, router: Router<S>) {
        for (method, path, route) in router.routes {
            self.uploads |= route.1;
            self.routes.add(&method, &join(prefix, &path), route);
        }
    }

    /// [`use_path`](Self::use_path) for a router that is made in place. It knows the state of the app,
    /// so its type need not be named.
    ///
    /// ```
    /// # let mut app = linet_http::App::with_state(7);
    /// app.group("/posts", |posts| {
    ///     posts.get("/", async |req, res| res.send(format!("{} posts", req.state())));
    ///     posts.get("/:id", async |_, res| res.send("one post"));
    /// });
    /// ```
    ///
    /// # Panics
    /// As for `use_path`.
    pub fn group(&mut self, prefix: &str, routes: impl FnOnce(&mut Router<S>)) {
        self.use_path(prefix, Router::with(routes));
    }

    /// Sets what answers a request without a route, in place of the one before. The middleware of the
    /// app runs first. Not only for unknown paths: also for a known one with another method.
    ///
    /// ```
    /// # let mut app = linet_http::App::new();
    /// app.not_found(async |_, res| res.status(404).send("nothing here"));
    /// ```
    pub fn not_found<H, O>(&mut self, handler: H)
    where
        H: AsyncFn(Req<S>, Res) -> O + 'static,
        O: Into<Result<Sent, HttpError>> + 'static,
    {
        self.not_found = endpoint(handler);
    }

    /// Sets what answers when a handler or a middleware returns an error, in place of the one
    /// before. A middleware sees the error first, and may answer itself.
    ///
    /// The `Res` has the headers that middleware had added before the step that failed, except for
    /// `Content-Type`. Unlike in Express, there is no request: the handler has used it up. A
    /// middleware can look at it, and at the error after that.
    ///
    /// Without this, a status below 500 is sent with the text of the error. For all others the
    /// client only gets the name of the status, and the error goes to stderr.
    ///
    /// A handler or a middleware that panics is an error with the status 500 too. Not so a body that is
    /// streamed, `answer` itself, or a plain `fn` that panics before it returns its future: see
    /// [`Http1`](crate::Http1).
    ///
    /// ```
    /// # let mut app = linet_http::App::new();
    /// use serde_json::json;
    ///
    /// app.on_error(|error, res| {
    ///     if error.source().is::<std::num::ParseIntError>() {
    ///         return res.status(400).json(&json!({ "error": "not a number" }));
    ///     }
    ///     if error.status() >= 500 {
    ///         eprintln!("{error:?}");
    ///     }
    ///     res.status(error.status()).json(&json!({ "error": error.public_text() }))
    /// });
    /// ```
    pub fn on_error(&mut self, answer: impl Fn(HttpError, Res) -> Sent + 'static) {
        self.on_error = Box::new(answer);
    }

    routes! {}

    /// Registers a handler for one method, which is case-sensitive.
    ///
    /// # Panics
    /// If the path is not valid, or conflicts with an earlier one for this method.
    pub fn on<H, O>(&mut self, method: &str, path: &str, handler: H)
    where
        H: AsyncFn(Req<S>, Res) -> O + 'static,
        O: Into<Result<Sent, HttpError>> + 'static,
    {
        self.routes.add(method, path, (endpoint(handler), false));
    }

    /// [`on`](Self::on) for a handler that reads the body while it arrives, with [`Req::read_body`].
    /// So a large body need not fit into memory, and a request can be refused before its body is sent.
    ///
    /// ```
    /// # let mut app = linet_http::App::new();
    /// app.on_upload("PUT", "/size", async |mut req, res| {
    ///     let mut size = 0;
    ///     while let Some(part) = req.read_body().await? {
    ///         size += part.len();
    ///         if size > 1_000_000_000 {
    ///             return Ok(res.status(413).send("too long"));
    ///         }
    ///     }
    ///     Ok(res.send(size.to_string()))
    /// });
    /// let http = app.into_http1(linet_http::Config::default());
    /// ```
    ///
    /// - The app needs [`into_http1`](Self::into_http1) instead of [`into_handler`](Self::into_handler).
    /// - [`Config::max_body`] does not count: the handler has to limit what it takes.
    /// - Middleware runs before the body is there too. It and the handler cannot use [`Request::body`],
    ///   nor what needs it, such as [`Req::json`]: that panics.
    /// - [`Config::body_timeout`] is for each part, not for the whole body, and
    ///   [`Config::handler_timeout`] starts again with each part. So a slow client can take as long as it
    ///   likes, unless the handler has a limit of its own, e.g. `tokio::time::timeout`.
    /// - An answer before the end of the body closes the connection after it.
    ///
    /// # Panics
    /// As for `on`.
    pub fn on_upload<H, O>(&mut self, method: &str, path: &str, handler: H)
    where
        H: AsyncFn(Req<S>, Res) -> O + 'static,
        O: Into<Result<Sent, HttpError>> + 'static,
    {
        self.uploads = true;
        self.routes.add(method, path, (endpoint(handler), true));
    }

    /// HTTP/1.1 for this app. Also with routes for uploads and with [`client_ip`](Self::client_ip), which
    /// [`Http1::new`] cannot see.
    ///
    /// # Panics
    /// If the app still has an [`accept_policy`](Self::accept_policy), which would do nothing:
    /// [take](Self::take_accept_policies) them first.
    pub fn into_http1(
        self,
        config: Config,
    ) -> Http1<impl Fn(Request) -> Responding<S>, Responding<S>> {
        let (uploads, client_ip) = (self.uploads, self.client_ip);
        let (app, respond) = self.responder();
        let is_upload = move |request: &Request| {
            let route = app.routes.find(request.method(), request.path());
            route.is_some_and(|((_, upload), _)| *upload)
        };
        let is_upload = uploads.then(|| Box::new(is_upload) as IsUpload);
        Http1::build(config, is_upload, client_ip, respond)
    }

    /// The function that [`Http1`](crate::Http1) calls for each request.
    ///
    /// # Panics
    /// If the app has a route for an [upload](Self::on_upload), or [`client_ip`](Self::client_ip): that
    /// needs [`into_http1`](Self::into_http1). Also as `into_http1` does.
    pub fn into_handler(self) -> impl Fn(Request) -> Responding<S> {
        let simple = !self.uploads && !self.client_ip;
        assert!(
            simple,
            "an app with uploads or `client_ip` needs `into_http1`"
        );
        self.responder().1
    }

    fn responder(mut self) -> (Rc<Self>, impl Fn(Request) -> Responding<S>) {
        let taken = self.accept_policies.is_empty();
        assert!(
            taken,
            "nobody asks the accept policies: see `take_accept_policies`"
        );
        let first = stack(&mem::take(&mut self.layers), Rc::new(route));
        let app = Rc::new(self);
        let respond = {
            let app = app.clone();
            move |request| {
                let req = Req {
                    request,
                    app: app.clone(),
                    locals: Locals::default(),
                };
                Responding {
                    answer: first(req, Res::new(Headers::default())),
                    app: app.clone(),
                }
            }
        };
        (app, respond)
    }
}

/// Something ready-made for an [`App`]: see [`App::use_plugin`]. It can do whatever the methods of the app
/// do: add middleware and routes, limit the clients, or use other plugins.
pub trait Plugin<S = ()> {
    fn install(self, app: &mut App<S>);
}

/// Calls the handler for a request, with the middleware of its own.
fn route<S>(req: Req<S>, res: Res) -> Answer {
    let found = req.app.routes.find(req.method(), req.path());
    let endpoint = found.map_or(&req.app.not_found, |((endpoint, _), _)| endpoint);
    endpoint.clone()(req, res)
}

/// The future of [`App::into_handler`]: takes an error to `on_error`. By hand, because an `async`
/// block has no name, so it would need one more box.
pub struct Responding<S> {
    answer: Answer,
    app: Rc<App<S>>,
}

impl<S> Future for Responding<S> {
    type Output = Response;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context) -> Poll<Response> {
        let result = ready!(self.answer.as_mut().poll(context));
        let sent = result.unwrap_or_else(|mut error| {
            let res = error.take_res();
            (self.app.on_error)(error, res)
        });
        Poll::Ready(sent.0)
    }
}

/// Routes with their own middleware, like `express.Router()`. They do nothing until the router is
/// mounted with [`App::use_path`].
///
/// ```
/// use linet_http::{App, HttpError, Next, Req, Res, Router};
///
/// struct User(String);
///
/// async fn auth(mut req: Req, res: Res, next: Next) -> linet_http::Result {
///     let name = req.header("x-user").ok_or(HttpError::new(401, "who are you?"))?;
///     let user = User(name.to_owned());
///     req.locals.insert(user);
///     next.run(req, res).await
/// }
///
/// /// Can be in a module of its own.
/// fn posts() -> Router {
///     let mut posts = Router::new();
///     posts.get("/", async |_, res| res.send("all posts"));
///     posts.use_(auth); // only for the routes below
///     posts.post("/", async |req, res| {
///         let User(name) = req.locals.get().expect("auth has set it");
///         res.status(201).send(format!("a post by {name}"))
///     });
///     posts
/// }
///
/// let mut app = App::new();
/// app.use_path("/posts", posts());
/// ```
///
/// If its handlers use the state of the app, name its type: `Router::<State>::new()`. Or use
/// [`App::group`], which knows it.
pub struct Router<S = ()> {
    /// Method, path, and the handler with its middleware.
    routes: Vec<(String, String, Route<S>)>,
    layers: Vec<Layer<S>>,
}

impl<S> Default for Router<S> {
    fn default() -> Self {
        Self {
            routes: Vec::new(),
            layers: Vec::new(),
        }
    }
}

impl<S: 'static> Router<S> {
    pub fn new() -> Self {
        Self::default()
    }

    fn with(routes: impl FnOnce(&mut Self)) -> Self {
        let mut router = Self::new();
        routes(&mut router);
        router
    }

    /// Adds a middleware for all routes that are added to this router from now on, as in Express.
    /// It runs after those of the app. Unlike in Express, not for a request without a route.
    pub fn use_<M, O>(&mut self, middleware: M)
    where
        M: AsyncFn(Req<S>, Res, Next<S>) -> O + 'static,
        O: Into<Result<Sent, HttpError>> + 'static,
    {
        self.layers.push(layer(middleware));
    }

    /// [`use_`](Self::use_) for a middleware as in [`App::use_sync`].
    pub fn use_sync<M>(&mut self, middleware: M)
    where
        M: Fn(&mut Req<S>, Res) -> Result<Flow, HttpError> + 'static,
    {
        self.layers.push(sync_layer(middleware));
    }

    /// [`App::use_path`] for a router inside this one. The middleware that this one has so far
    /// runs first.
    ///
    /// # Panics
    /// If `prefix` does not start with `/`.
    pub fn use_path(&mut self, prefix: &str, router: Self) {
        for (method, path, route) in router.routes {
            self.add(&method, join(prefix, &path), route);
        }
    }

    /// [`App::group`] for a router inside this one.
    ///
    /// # Panics
    /// As for [`use_path`](Self::use_path).
    pub fn group(&mut self, prefix: &str, routes: impl FnOnce(&mut Self)) {
        self.use_path(prefix, Self::with(routes));
    }

    routes! {}

    /// Registers a handler for one method, which is case-sensitive. The path `/` stands for the
    /// prefix alone.
    ///
    /// # Panics
    /// If the path does not start with `/`. What else can be wrong with it shows when the router
    /// is mounted in an app.
    pub fn on<H, O>(&mut self, method: &str, path: &str, handler: H)
    where
        H: AsyncFn(Req<S>, Res) -> O + 'static,
        O: Into<Result<Sent, HttpError>> + 'static,
    {
        self.add(method, join("", path), (endpoint(handler), false));
    }

    /// [`App::on_upload`] for a route of this router.
    ///
    /// # Panics
    /// As for [`on`](Self::on).
    pub fn on_upload<H, O>(&mut self, method: &str, path: &str, handler: H)
    where
        H: AsyncFn(Req<S>, Res) -> O + 'static,
        O: Into<Result<Sent, HttpError>> + 'static,
    {
        self.add(method, join("", path), (endpoint(handler), true));
    }

    fn add(&mut self, method: &str, path: String, (endpoint, upload): Route<S>) {
        let route = (stack(&self.layers, endpoint), upload);
        self.routes.push((method.to_owned(), path, route));
    }
}

/// The path of a route behind `prefix`.
fn join(prefix: &str, path: &str) -> String {
    // Else `/posts` and `:id` would become `/posts:id`.
    assert!(path.starts_with('/'), "route {path}: must start with /");
    let joined = prefix.strip_suffix('/').unwrap_or(prefix).to_owned() + path;
    assert!(joined.starts_with('/'), "route {joined}: must start with /");
    joined
}

/// A [`Request`] to an [`App`].
pub struct Req<S = ()> {
    request: Request,
    app: Rc<App<S>>,
    /// What middleware has left for this request, for example the user.
    pub locals: Locals,
}

impl<S> Req<S> {
    /// The part of the path that `:name` or `*name` of the route stands for, percent-decoded.
    /// `None` if the route has no such name, or if the result is not UTF-8. A middleware sees the
    /// same as the handler.
    ///
    /// A decoded value may contain any character, also `/` and `..`: check it before using it
    /// in a file path.
    pub fn param(&self, name: &str) -> Option<Cow<'_, str>> {
        // ponytail: searches the route again for every call. To keep the places of the values
        // would cost an allocation in each request, also if nobody asks for them.
        let (_, params) = self.app.routes.find(self.method(), self.path())?;
        percent_decode_str(params.get(name)?).decode_utf8().ok()
    }

    /// One [`param`](Self::param), turned into a number or whatever else can be parsed. For several at
    /// once there is [`params_as`](Self::params_as).
    ///
    /// ```
    /// # let mut app = linet_http::App::new();
    /// app.get("/posts/:id", async |req, res| {
    ///     let id: u64 = req.param_as("id")?;
    ///     Ok(res.send(format!("post {id}")))
    /// });
    /// ```
    ///
    /// # Errors
    /// 400 if the value does not fit or is not UTF-8. Also if the route has no such name.
    pub fn param_as<T: FromStr<Err: Display>>(&self, name: &str) -> Result<T, HttpError> {
        let invalid =
            |why: &dyn Display| HttpError::new(400, format!("invalid param {name}: {why}"));
        let value = self.param(name);
        let value = value.ok_or_else(|| invalid(&"missing or not UTF-8"))?;
        value.parse().map_err(|e| invalid(&e))
    }

    /// The body, read as JSON. `T` may borrow from it.
    ///
    /// ```
    /// #[derive(serde::Deserialize)]
    /// struct NewPost {
    ///     title: String,
    /// }
    ///
    /// # let mut app = linet_http::App::new();
    /// app.post("/posts", async |req, res| {
    ///     let post: NewPost = req.json()?;
    ///     Ok(res.status(201).send(post.title))
    /// });
    /// ```
    ///
    /// # Errors
    /// 400 if the body is not JSON or does not fit `T`; the text says where. 415 if the
    /// `Content-Type` is not `application/json` or one that ends in `+json`: a browser sends
    /// other types, with any body, from a page of another site without asking the server first.
    pub fn json<'a, T: Deserialize<'a>>(&'a self) -> Result<T, HttpError> {
        let kind = self.content_type();
        let suffix = kind.rsplit_once('+').map_or("", |(_, suffix)| suffix);
        if !kind.eq_ignore_ascii_case("application/json") && !suffix.eq_ignore_ascii_case("json") {
            return Err(HttpError::new(
                415,
                "the Content-Type must be application/json",
            ));
        }
        serde_json::from_slice(self.body()).map_err(|e| HttpError::new(400, e))
    }

    /// The query, with its values turned into what `T` has: numbers, `Option`, or an enum whose
    /// variants are the names. What `T` does not have is ignored.
    ///
    /// ```
    /// #[derive(serde::Deserialize)]
    /// struct Page {
    ///     limit: Option<u32>,
    /// }
    ///
    /// # let mut app = linet_http::App::new();
    /// app.get("/posts", async |req, res| {
    ///     let page: Page = req.query_as()?;
    ///     Ok(res.send(format!("{} posts", page.limit.unwrap_or(20))))
    /// });
    /// ```
    ///
    /// # Errors
    /// 400 if a value is missing, does not fit or is there twice. `?limit=` is an empty value, not
    /// a missing one, so it is no number.
    pub fn query_as<T: DeserializeOwned>(&self) -> Result<T, HttpError> {
        from_form(self.path_and_query().1.as_bytes(), "query")
    }

    /// All that [`param`](Self::param) finds, turned into what `T` has, as with
    /// [`query_as`](Self::query_as).
    ///
    /// # Errors
    /// 400 if a value does not fit or is not UTF-8. Also if the route has no parameter for a
    /// field of `T`.
    pub fn params_as<T: DeserializeOwned>(&self) -> Result<T, HttpError> {
        // ponytail: written as a form to be read again. A deserializer of our own would save that,
        // if it ever matters.
        let mut form = form_urlencoded::Serializer::new(String::new());
        if let Some((_, params)) = self.app.routes.find(self.method(), self.path()) {
            for (name, value) in params.iter() {
                let value = percent_decode_str(value).decode_utf8();
                let value =
                    value.map_err(|e| HttpError::new(400, format!("invalid params: {e}")))?;
                form.append_pair(name, &value);
            }
        }
        from_form(form.finish().as_bytes(), "params")
    }

    /// The body of an HTML form, turned into what `T` has, as with [`query_as`](Self::query_as).
    /// For a single value there is [`form`](Request::form).
    ///
    /// # Errors
    /// 400 as for `query_as`, 415 if the body has another `Content-Type` than
    /// `application/x-www-form-urlencoded`.
    pub fn form_as<T: DeserializeOwned>(&self) -> Result<T, HttpError> {
        let form = self.form_body();
        let form =
            form.ok_or_else(|| HttpError::new(415, format!("the Content-Type must be {FORM}")))?;
        from_form(form, "form")
    }

    /// The next part of the body: see [`Request::read_body`].
    ///
    /// # Errors
    /// 408 or 400 if the rest will not come.
    pub async fn read_body(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        self.request.read_body().await
    }

    pub fn state(&self) -> &S {
        &self.app.state
    }
}

fn from_form<T: DeserializeOwned>(form: &[u8], what: &str) -> Result<T, HttpError> {
    // The error alone may be only "invalid digit found in string".
    serde_urlencoded::from_bytes(form)
        .map_err(|e| HttpError::new(400, format!("invalid {what}: {e}")))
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
    pub(crate) headers: Headers,
}

/// Proof that a handler has sent its answer. Only the methods of [`Res`] that send make one, and
/// they use up the `Res`: a handler that sends nothing, or twice, does not compile.
#[must_use = "a handler must return it"]
pub struct Sent(pub(crate) Response);

impl Sent {
    pub fn status(&self) -> u16 {
        self.0.status.as_u16()
    }
}

/// So that a handler that cannot fail returns just its `Sent`.
impl From<Sent> for Result<Sent, HttpError> {
    fn from(sent: Sent) -> Self {
        Ok(sent)
    }
}

impl Res {
    pub(crate) fn new(headers: Headers) -> Self {
        Self {
            status: StatusCode::OK,
            headers,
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
    /// A value may have only visible ASCII, spaces and tabs. For any other, the step that has added it
    /// fails with a 500, which goes to [`App::on_error`] like all errors. So encode a value that comes
    /// from a client, or check it for an answer of your own.
    ///
    /// # Panics
    /// If the name is not valid, or if only the server sets this header: see [`Response::header`].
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
            body: Body::Full(body.into()),
            headers: self.headers,
        })
    }

    /// Sends a body that `write` makes while it is sent, for one that is large or not known yet.
    /// Set its `Content-Type` with [`header`](Self::header).
    ///
    /// ```
    /// # let mut app = linet_http::App::new();
    /// app.get("/numbers", async |_, res| {
    ///     let res = res.header("Content-Type", "text/csv");
    ///     res.stream(async |body| {
    ///         for n in 0..1_000_000 {
    ///             body.write(format!("{n}\n")).await; // waits for a slow client
    ///         }
    ///         Ok(())
    ///     })
    /// });
    /// ```
    ///
    /// What it uses of the handler must be moved into it: `async move |body| ...`.
    ///
    /// The handler is done at once, and so are the middleware: `write` runs after them. An error in
    /// it does not go to [`App::on_error`], as the head is on its way: see [`Response::stream`].
    pub fn stream<F>(self, write: F) -> Sent
    where
        F: AsyncFnOnce(&mut BodyWriter) -> Result<(), HttpError> + 'static,
    {
        Sent(Response {
            status: self.status,
            headers: self.headers,
            ..Response::stream(write)
        })
    }

    /// [`stream`](Self::stream) with a `Content-Length`: see [`Response::stream_sized`]. `write` must write
    /// exactly `length` bytes.
    pub fn stream_sized<F>(self, length: u64, write: F) -> Sent
    where
        F: AsyncFnOnce(&mut BodyWriter) -> Result<(), HttpError> + 'static,
    {
        Sent(Response {
            status: self.status,
            headers: self.headers,
            ..Response::stream_sized(length, write)
        })
    }

    /// Answers with 101 and gives the connection to `handler`, which goes on with `protocol`. Only
    /// if [`wants_upgrade`](Request::wants_upgrade) is true for it: see [`Response::upgrade`].
    ///
    /// ```
    /// use linet_io::{ConnectionHandler, IoContext};
    ///
    /// /// Sends everything back.
    /// struct Echo;
    ///
    /// impl ConnectionHandler for Echo {
    ///     fn on_data(&mut self, io: &mut dyn IoContext) {
    ///         let bytes = io.read_buf().to_vec();
    ///         io.write(&bytes);
    ///         io.consume(bytes.len());
    ///     }
    ///
    ///     fn on_timeout(&mut self, io: &mut dyn IoContext) {
    ///         io.stop();
    ///     }
    /// }
    ///
    /// # let mut app = linet_http::App::new();
    /// app.get("/echo", async |req, res| {
    ///     if !req.wants_upgrade("echo") {
    ///         return res.status(426).header("Upgrade", "echo").end();
    ///     }
    ///     res.upgrade("echo", Box::new(Echo))
    /// });
    /// ```
    ///
    /// A status set before does not count. Middleware sees 101, and may still replace the answer.
    pub fn upgrade(mut self, protocol: &str, handler: Box<dyn ConnectionHandler>) -> Sent {
        self.headers.add(UPGRADE.as_str(), protocol);
        Sent(Response {
            headers: self.headers,
            ..Response::upgrade(protocol, handler)
        })
    }

    /// Sends an empty body.
    pub fn end(self) -> Sent {
        self.send("")
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::mem::MaybeUninit;
    use std::pin::pin;
    use std::task::Waker;

    use linet_h1::parse_head;
    use serde_json::json;

    use super::*;

    /// What `app` answers with. No handler here waits.
    fn respond<S>(app: &impl Fn(Request) -> Responding<S>, method: &str, target: &str) -> Response {
        respond_to(app, method, target, "X-A: b", b"body")
    }

    fn respond_to<S>(
        app: &impl Fn(Request) -> Responding<S>,
        method: &str,
        target: &str,
        header: &str,
        body: &[u8],
    ) -> Response {
        let bytes = format!("{method} {target} HTTP/1.1\r\nHost: a\r\n{header}\r\n\r\n");
        let mut room = [const { MaybeUninit::uninit() }; 8];
        let head = parse_head(bytes.as_bytes(), &mut room).unwrap().unwrap();
        let mut answer = pin!(app(Request::new(&head, bytes.as_bytes(), body)));
        let mut context = Context::from_waker(Waker::noop());
        let Poll::Ready(response) = answer.as_mut().poll(&mut context) else {
            panic!("{method} {target} waits");
        };
        response
    }

    /// The status, content type and body that `app` answers with.
    fn answer<S>(
        app: &impl Fn(Request) -> Responding<S>,
        method: &str,
        target: &str,
    ) -> (u16, String) {
        let response = respond(app, method, target);
        let body = str::from_utf8(response.body.bytes()).unwrap();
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
    fn handlers_and_middleware_can_capture() {
        let (name, greeting) = (String::from("X-Name"), String::from("hi"));
        let mut app = App::new();
        app.use_(async move |req, res, next| next.run(req, res.header(&name, "a")).await);
        app.get("/", async move |_, res| res.send(greeting.clone()));
        let app = app.into_handler();
        for _ in 0..2 {
            let response = respond(&app, "GET", "/");
            assert_eq!(response.body.bytes(), b"hi");
            assert_eq!(response.headers.as_slice().len(), 1);
        }
    }

    #[test]
    fn captured_values_are_dropped_with_the_app() {
        thread_local!(static DROPPED: Cell<u32> = const { Cell::new(0) });
        /// Has no size, so a closure that captures only this has none either.
        struct Guard;
        impl Guard {
            fn touch(&self) {}
        }
        impl Drop for Guard {
            fn drop(&mut self) {
                DROPPED.set(DROPPED.get() + 1);
            }
        }

        let (first, second) = (Guard, Guard);
        let mut app = App::new();
        app.use_(async move |req, res, next| {
            first.touch();
            next.run(req, res).await
        });
        app.get("/", async move |_, res| {
            second.touch();
            res.send("a")
        });
        let app = app.into_handler();
        respond(&app, "GET", "/");
        assert_eq!(DROPPED.get(), 0);
        drop(app);
        assert_eq!(DROPPED.get(), 2);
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
    fn a_404_of_your_own() {
        async fn not_found(_: Req, res: Res) -> Sent {
            res.status(404).send("own")
        }
        let mut app = App::new();
        app.not_found(not_found);
        app.get("/a", async |_, res| res.send("a"));
        app.get("/files/*path", async |_, res| res.send("file"));
        let app = app.into_handler();
        for (method, target, status, body) in [
            ("GET", "/a", 200, "a"),
            ("HEAD", "/a", 200, "a"),
            ("GET", "/files/b", 200, "file"),
            ("GET", "/", 404, "own"),
            ("GET", "/b/c?d=e", 404, "own"),
            ("POST", "/a", 404, "own"),
            // Not a path, so no route can have it.
            ("OPTIONS", "*", 404, "own"),
        ] {
            let expected = (status, format!("text/plain: {body}"));
            assert_eq!(answer(&app, method, target), expected, "{method} {target}");
        }
    }

    #[test]
    fn one_param_as_a_type() {
        let mut app = App::new();
        app.get("/number/:n", async |req, res| {
            let n: u8 = req.param_as("n")?;
            Ok(res.send(n.to_string()))
        });
        app.get("/text/:text", async |req, res| {
            Ok(res.send(req.param_as::<String>("text")?))
        });
        app.get("/none", async |req, res| {
            Ok(res.send(req.param_as::<String>("n")?))
        });
        let app = app.into_handler();
        for (target, status, body) in [
            ("/number/7", 200, "7"),
            ("/number/%37", 200, "7"),
            (
                "/number/a",
                400,
                "invalid param n: invalid digit found in string",
            ),
            (
                "/number/256",
                400,
                "invalid param n: number too large to fit in target type",
            ),
            ("/text/a%20b", 200, "a b"),
            ("/text/%ff", 400, "invalid param text: missing or not UTF-8"),
            ("/none", 400, "invalid param n: missing or not UTF-8"),
        ] {
            let expected = (status, format!("text/plain: {body}"));
            assert_eq!(answer(&app, "GET", target), expected, "{target}");
        }
    }

    #[test]
    fn groups_know_the_state_and_have_their_own_middleware() {
        let mut app = App::with_state("state");
        app.group("/posts", |posts| {
            posts.get("/", async |req, res| res.send(*req.state()));
            posts.use_sync(trace("posts"));
            posts.group("/:id/comments", |comments| {
                comments.use_sync(trace("comments"));
                comments.get("/", async |req, res| {
                    res.send(req.param("id").unwrap().into_owned())
                });
            });
        });
        let app = app.into_handler();
        for (target, body, expected) in [
            ("/posts", "state", &[][..]),
            ("/posts/7/comments", "7", &["posts", "comments"]),
        ] {
            let response = respond(&app, "GET", target);
            assert_eq!(response.body.bytes(), body.as_bytes(), "{target}");
            assert_eq!(traced(&response), expected, "{target}");
        }
    }

    #[test]
    fn a_panic_is_an_error_like_any_other() {
        let seen = Rc::new(RefCell::new(Vec::new()));
        let mut app = App::new();
        app.on_error(|error, res| {
            let text = format!("{}: {error}", error.public_text());
            res.status(error.status()).send(text)
        });
        app.use_sync(trace("kept"));
        let log = seen.clone();
        app.use_(async move |req, res, next| {
            let result = next.run(req, res).await;
            let status = result.as_ref().map_or_else(|e| e.status(), Sent::status);
            log.borrow_mut().push(status);
            result
        });
        app.get("/handler", async |_, _| -> Sent { panic!("for the test") });
        app.not_found(async |_, _| -> Sent { panic!("for the test") });
        app.group("/sync", |router| {
            router.use_sync(|_, _| panic!("for the test"));
            router.get("/", async |_, res| res.end());
        });
        app.group("/async", |router| {
            router.use_(async |_, _, _| -> Sent { panic!("for the test") });
            router.get("/", async |_, res| res.end());
        });
        let app = app.into_handler();
        for target in ["/handler", "/none", "/sync", "/async"] {
            let response = respond(&app, "GET", target);
            assert_eq!(response.status, 500, "{target}");
            let text = str::from_utf8(response.body.bytes()).unwrap();
            let expected = "Internal Server Error: a handler or a middleware panicked";
            assert_eq!(text, expected, "{target}");
            assert_eq!(traced(&response), ["kept"], "{target}");
        }
        assert_eq!(*seen.borrow(), [500; 4]);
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
    fn an_upgrade_has_the_headers_of_middleware() {
        struct Next;
        impl ConnectionHandler for Next {
            fn on_data(&mut self, _io: &mut dyn linet_io::IoContext) {}
            fn on_timeout(&mut self, _io: &mut dyn linet_io::IoContext) {}
        }
        let mut app = App::new();
        app.use_sync(|_, res| Ok(Flow::Continue(res.header("X-A", "b"))));
        app.get("/", async |_, res| {
            res.status(200).upgrade("echo", Box::new(Next))
        });
        let response = respond(&app.into_handler(), "GET", "/");
        assert_eq!(response.status, 101);
        assert!(matches!(response.body, Body::Upgrade(_)));
        let headers = response.headers.as_slice().iter();
        let headers: Vec<_> = headers
            .map(|(n, v)| (n.as_str(), v.to_str().unwrap()))
            .collect();
        assert_eq!(headers, [("x-a", "b"), ("upgrade", "echo")]);
    }

    #[test]
    fn json_bodies() {
        #[derive(Deserialize)]
        struct Post<'a> {
            id: u8,
            title: &'a str,
        }
        let mut app = App::new();
        app.post("/", async |req, res| {
            let Post { id, title } = req.json()?;
            Ok(res.send(format!("{id} {title}")))
        });
        let app = app.into_handler();
        let good = r#"{"id":1,"title":"é","more":[]}"#.as_bytes();
        let json = "Content-Type: application/json";
        let not_json = "the Content-Type must be application/json";
        for (header, body, status, expected) in [
            (json, good, 200, "1 é"),
            (
                "content-type: Application/JSON ; charset=utf-8",
                good,
                200,
                "1 é",
            ),
            (
                "Content-Type: application/merge-patch+json",
                good,
                200,
                "1 é",
            ),
            ("Content-Type: text/plain", good, 415, not_json),
            (
                "Content-Type: text/plain; a=application/json",
                good,
                415,
                not_json,
            ),
            ("Content-Type: application/jsonp", good, 415, not_json),
            ("Content-Type: json", good, 415, not_json),
            ("X-A: b", good, 415, not_json),
            (json, b"", 400, "EOF while parsing a value"),
            (json, b"{", 400, "EOF while parsing an object"),
            (json, br#"{"id":1}"#, 400, "missing field `title`"),
            (json, br#"{"id":256,"title":""}"#, 400, "invalid value"),
            (
                json,
                br#"{"id":1,"title":""} x"#,
                400,
                "trailing characters",
            ),
            (
                json,
                b"{\"id\":1,\"title\":\"\xff\"}",
                400,
                "invalid unicode",
            ),
        ] {
            let response = respond_to(&app, "POST", "/", header, body);
            let text = str::from_utf8(response.body.bytes()).unwrap();
            let case = format!("{header} {}: {text}", body.escape_ascii());
            assert_eq!(response.status, status, "{case}");
            assert!(text.starts_with(expected), "{case}");
        }
    }

    #[test]
    fn queries_params_and_forms() {
        #[derive(Debug, Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum Sort {
            New,
        }
        #[derive(Debug, Deserialize)]
        struct Fields {
            id: u8,
            name: Option<String>,
            sort: Option<Sort>,
        }
        fn show(fields: &Fields) -> String {
            let Fields { id, name, sort } = fields;
            format!("{id} {name:?} {sort:?}")
        }
        let mut app = App::new();
        app.get("/query", async |req, res| {
            Ok(res.send(show(&req.query_as()?)))
        });
        app.get("/params/:id/:name", async |req, res| {
            Ok(res.send(show(&req.params_as()?)))
        });
        app.post(
            "/form",
            async |req, res| Ok(res.send(show(&req.form_as()?))),
        );
        app.post("/form/name", async |req, res| {
            res.send(format!("{:?}", req.form("name")))
        });
        let app = app.into_handler();
        let form = "Content-Type: Application/x-www-form-urlencoded; charset=utf-8";
        let other = "Content-Type: application/json";
        for (method, target, header, body, status, expected) in [
            (
                "GET",
                "/query?id=7&name=a+%C3%A9%26&more=1&sort=new",
                other,
                "",
                200,
                r#"7 Some("a é&") Some(New)"#,
            ),
            ("GET", "/query?id=7", other, "id=8", 200, "7 None None"),
            (
                "GET",
                "/query",
                other,
                "",
                400,
                "invalid query: missing field `id`",
            ),
            (
                "GET",
                "/query?id=x",
                other,
                "",
                400,
                "invalid query: invalid digit found in string",
            ),
            ("GET", "/query?id=", other, "", 400, "invalid query: "),
            (
                "GET",
                "/query?id=1&id=2",
                other,
                "",
                400,
                "invalid query: duplicate field `id`",
            ),
            (
                "GET",
                "/query?id=1&sort=old",
                other,
                "",
                400,
                "invalid query: unknown variant `old`",
            ),
            // A `+` is a space only in a query, and what is encoded cannot add a field.
            (
                "GET",
                "/params/7/a+b%20%26id=8%2F?id=9",
                other,
                "",
                200,
                r#"7 Some("a+b &id=8/") None"#,
            ),
            (
                "GET",
                "/params/256/a",
                other,
                "",
                400,
                "invalid params: number too large",
            ),
            (
                "GET",
                "/params/7/%ff",
                other,
                "",
                400,
                "invalid params: invalid utf-8",
            ),
            (
                "POST",
                "/form?id=9",
                form,
                "id=7&name=a+b",
                200,
                r#"7 Some("a b") None"#,
            ),
            (
                "POST",
                "/form",
                form,
                "name=a",
                400,
                "invalid form: missing field `id`",
            ),
            (
                "POST",
                "/form",
                other,
                "id=7",
                415,
                "the Content-Type must be application/x-www-form-urlencoded",
            ),
            (
                "POST",
                "/form/name",
                form,
                "id=7&name=a%26&name=b",
                200,
                r#"Some("a&")"#,
            ),
            ("POST", "/form/name", form, "id=7", 200, "None"),
            ("POST", "/form/name", other, "name=a", 200, "None"),
            ("POST", "/form/name", "X-A: b", "name=a", 200, "None"),
        ] {
            let response = respond_to(&app, method, target, header, body.as_bytes());
            let text = str::from_utf8(response.body.bytes()).unwrap();
            let case = format!("{method} {target} {header} {body}: {text}");
            assert_eq!(response.status, status, "{case}");
            assert!(text.starts_with(expected), "{case}");
        }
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

    /// Adds `name` to what `x-trace` has, so that the answer shows which steps ran, in order.
    fn trace<S>(name: &'static str) -> impl Fn(&mut Req<S>, Res) -> Result<Flow, HttpError> {
        move |_, res| Ok(Flow::Continue(res.header("x-trace", name)))
    }

    /// The values of `x-trace`.
    fn traced(response: &Response) -> Vec<&str> {
        let headers = response.headers.as_slice().iter();
        let headers = headers.filter(|(name, _)| name == "x-trace");
        headers.map(|(_, value)| value.to_str().unwrap()).collect()
    }

    #[test]
    fn errors() {
        fn fails() -> Result<Sent, HttpError> {
            Err(std::io::Error::other("a secret"))?
        }
        fn failing() -> App {
            let mut app = App::new();
            app.get("/parse/:n", async |req, res| {
                let n: u32 = req.param("n").unwrap().parse()?;
                Ok(res.send(n.to_string()))
            });
            app.get("/io", async |_, _| fails());
            app.get("/own", async |_, _| {
                Err(HttpError::new(404, "no such post"))
            });
            app.get("/own/503", async |_, _| {
                Err(HttpError::new(503, "a secret"))
            });
            app.get("/own/600", async |_, _| {
                Err(HttpError::new(600, "a secret"))
            });
            app
        }
        let expected = [
            ("/parse/7", 200, "7", "7"),
            ("/parse/x", 500, "Internal Server Error", "number"),
            ("/io", 500, "Internal Server Error", "500 a secret"),
            ("/own", 404, "no such post", "404 no such post"),
            ("/own/503", 503, "Service Unavailable", "503 a secret"),
            // Not a status that exists, so it has no name.
            ("/own/600", 600, "", "600 a secret"),
            // Not an error.
            ("/none", 404, "Not Found", "Not Found"),
        ];
        let default = failing().into_handler();
        for (target, status, body, _) in expected {
            let expected = (status, format!("text/plain: {body}"));
            assert_eq!(answer(&default, "GET", target), expected, "{target}");
        }

        let mut app = failing();
        app.on_error(|error, res| {
            if error.source().is::<std::num::ParseIntError>() {
                return res.status(400).send("number");
            }
            let text = format!("{} {error}", error.status());
            res.status(error.status()).send(text)
        });
        let own = app.into_handler();
        for (target, _, _, body) in expected {
            let (_, answer) = answer(&own, "GET", target);
            assert_eq!(answer, format!("text/plain: {body}"), "{target}");
        }
        assert_eq!(answer(&own, "GET", "/parse/x").0, 400);
    }

    #[test]
    fn a_header_that_is_not_valid_is_an_error_of_its_step() {
        let mut app = App::new();
        app.on_error(|error, res| res.status(error.status()).send(error.to_string()));
        app.use_sync(trace("kept"));
        // A middleware sees the error, not an answer that is never sent.
        app.use_(async |req, res, next| {
            let result = next.run(req, res).await;
            result.inspect(|_| panic!("the answer cannot be sent"))
        });
        app.use_(async |req, res, next| match req.path() {
            "/middleware" => Ok(res.header("X-A", "\n").end()),
            _ => next.run(req, res).await,
        });
        app.get("/handler", async |_, res| res.header("X-A", "\n").end());
        let mut router = Router::new();
        router.use_sync(|req, res| {
            let res = res.header("X-A", "\n");
            Ok(match req.path() {
                "/respond" => Flow::Respond(res.end()),
                _ => Flow::Continue(res),
            })
        });
        router.use_sync(|_, _| panic!("the one before has failed"));
        router.get("/respond", async |_, res| res.end());
        router.get("/continue", async |_, res| res.end());
        app.use_path("/", router);
        let app = app.into_handler();
        for target in ["/middleware", "/handler", "/respond", "/continue"] {
            let response = respond(&app, "GET", target);
            let text = str::from_utf8(response.body.bytes()).unwrap();
            assert_eq!(text, "the value of the header x-a is not valid", "{target}");
            assert_eq!(response.status, 500, "{target}");
            assert_eq!(traced(&response), ["kept"], "{target}");
        }

        // Also from a middleware that waits for what comes next, and without a route.
        let mut app = App::new();
        app.use_(async |req, res, next| {
            let res = res.header("X-Step", "added").header("X-A", "\n");
            let result = next.run(req, res).await;
            result.inspect(|_| panic!("the answer cannot be sent"))
        });
        let response = respond(&app.into_handler(), "GET", "/none");
        assert_eq!(response.status, 500);
        assert!(response.headers.as_slice().is_empty(), "of the failed step");
    }

    #[test]
    fn an_answer_to_an_error_keeps_the_headers_of_middleware() {
        let mut app = App::new();
        app.use_sync(trace("sync"));
        app.use_(async |req, res, next| next.run(req, res.header("x-trace", "async")).await);
        app.get("/handler", async |_, res| {
            let _lost = res.header("x-trace", "handler");
            Err(HttpError::new(400, ""))
        });
        let mut router = Router::new();
        router.use_sync(|_, _| Err(HttpError::new(400, "")));
        router.get("/sync", async |_, res| res.end());
        app.use_path("/", router);
        let mut router = Router::new();
        router.use_(async |_, _, _| Err(HttpError::new(400, "")));
        router.get("/async", async |_, res| res.end());
        app.use_path("/", router);
        let app = app.into_handler();
        for target in ["/handler", "/sync", "/async"] {
            let response = respond(&app, "GET", target);
            assert_eq!(response.status, 400, "{target}");
            assert_eq!(traced(&response), ["sync", "async"], "{target}");
        }
    }

    /// The text of an error may come from the client: as HTML it could run scripts.
    #[test]
    fn an_answer_to_an_error_has_a_content_type_of_its_own() {
        let mut app = App::new();
        app.use_sync(|_, res| {
            let res = res.header("Content-Type", "text/html");
            Ok(Flow::Continue(res.header("x-trace", "kept")))
        });
        app.get("/", async |_, _| Err(HttpError::new(400, "<script>")));
        let response = respond(&app.into_handler(), "GET", "/");
        assert_eq!(response.content_type, "text/plain; charset=utf-8");
        let headers = response.headers.as_slice().iter();
        let names: Vec<_> = headers.map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["x-trace"]);
    }

    #[test]
    fn middleware_runs_in_order_and_before_its_routes_only() {
        let mut app = App::new();
        app.get("/early", async |_, res| res.end());
        app.use_sync(trace("1"));
        app.use_(async |req, res, next| next.run(req, res.header("x-trace", "2")).await);
        app.get("/plain", async |_, res| res.end());
        let mut router = Router::new();
        router.use_sync(trace("3"));
        router.get("/one", async |_, res| res.end());
        router.use_(async |req, res, next| next.run(req, res.header("x-trace", "4")).await);
        router.get("/two/:id", async |_, res| res.end());
        router.post("/two/:id", async |_, res| res.end());
        app.use_path("/", router);
        let app = app.into_handler();
        for (method, target, status, expected) in [
            ("GET", "/early", 200, &["1", "2"][..]),
            ("GET", "/plain", 200, &["1", "2"]),
            ("GET", "/one", 200, &["1", "2", "3"]),
            ("GET", "/two/7", 200, &["1", "2", "3", "4"]),
            ("POST", "/two/7", 200, &["1", "2", "3", "4"]),
            ("GET", "/none", 404, &["1", "2"]),
            ("OPTIONS", "*", 404, &["1", "2"]),
        ] {
            let response = respond(&app, method, target);
            assert_eq!(response.status, status, "{method} {target}");
            assert_eq!(traced(&response), expected, "{method} {target}");
        }
    }

    #[test]
    fn routers_have_a_prefix_and_their_own_middleware() {
        async fn param(req: Req<&'static str>, res: Res) -> Sent {
            let params = ["org", "id", "path"].map(|name| req.param(name));
            let params: Vec<_> = params.into_iter().flatten().collect();
            res.send(format!("{} {}", req.state(), params.join(" ")))
        }

        let mut comments = Router::new();
        comments.use_sync(trace("comments"));
        comments.get("/", async |_, res| res.send("comments"));

        let mut posts = Router::new();
        posts.get("/", async |_, res| res.send("list"));
        posts.get("/:id", param);
        posts.use_sync(trace("auth"));
        posts.post("/", async |_, res| res.send("create"));
        posts.use_path("/:id/comments", comments);
        posts.use_sync(trace("owner"));
        posts.delete("/:id", param);

        let mut org = Router::new();
        org.get("/files/*path", param);

        let mut app = App::with_state("state");
        app.use_sync(trace("app"));
        app.use_path("/posts", posts);
        app.use_path("/orgs/:org/", org); // a `/` too much
        app.get("/after", async |_, res| res.send("after"));
        let app = app.into_handler();
        for (method, target, status, body, expected) in [
            ("GET", "/posts", 200, "list", &["app"][..]),
            ("GET", "/posts/", 200, "list", &["app"]),
            ("GET", "/posts/7", 200, "state 7", &["app"]),
            ("POST", "/posts", 200, "create", &["app", "auth"]),
            (
                "GET",
                "/posts/7/comments",
                200,
                "comments",
                &["app", "auth", "comments"],
            ),
            (
                "DELETE",
                "/posts/7",
                200,
                "state 7",
                &["app", "auth", "owner"],
            ),
            ("PUT", "/posts/7", 404, "Not Found", &["app"]),
            ("GET", "/orgs/a/files/b/c", 200, "state a b/c", &["app"]),
            ("GET", "/after", 200, "after", &["app"]),
            ("GET", "/7", 404, "Not Found", &["app"]),
        ] {
            let response = respond(&app, method, target);
            assert_eq!(response.status, status, "{method} {target}");
            assert_eq!(response.body.bytes(), body.as_bytes(), "{method} {target}");
            assert_eq!(traced(&response), expected, "{method} {target}");
        }
    }

    #[test]
    fn a_bad_path_in_a_router_panics_at_once() {
        for (outer, inner, path) in [
            ("/a", "/posts", ":id"),
            ("/a", "/posts", ""),
            ("/a", "posts", "/:id"),
            ("a", "/posts", "/:id"),
            ("/a", "/b/*c", "/d"),
            ("/a", "/orgs/:id", "/posts/:id"),
        ] {
            let add = || {
                let (mut app, mut a, mut b) = (App::new(), Router::new(), Router::new());
                b.get(path, async |_, res| res.end());
                a.use_path(inner, b);
                app.use_path(outer, a);
            };
            let result = std::panic::catch_unwind(add);
            assert!(result.is_err(), "{outer} {inner} {path}");
        }
    }

    #[test]
    fn middleware_can_answer_itself_or_change_what_comes_back() {
        let mut app = App::new();
        app.use_(async |req, res, next| {
            let id = req.param("id").map(|id| id.into_owned());
            match next.run(req, res).await {
                Err(error) if error.status() == 409 => Err(HttpError::new(400, "changed")),
                Ok(sent) if sent.status() == 201 => {
                    Ok(Res::new(Headers::default()).send(id.unwrap()))
                }
                result => result,
            }
        });
        app.get("/created/:id", async |_, res| res.status(201).end());
        app.get("/conflict", async |_, _| {
            Err(HttpError::new(409, "conflict"))
        });
        let mut router = Router::new();
        router.use_sync(|_, res| Ok(Flow::Respond(res.send("sync"))));
        router.get("/sync", async |_, res| res.send("must not run"));
        app.use_path("/", router);
        let mut router = Router::new();
        router.use_(async |_, res, _| res.send("async"));
        router.get("/async", async |_, res| res.send("must not run"));
        app.use_path("/", router);
        let app = app.into_handler();
        for (target, status, body) in [
            ("/created/7", 200, "7"),
            ("/conflict", 400, "changed"),
            ("/sync", 200, "sync"),
            ("/async", 200, "async"),
        ] {
            let expected = (status, format!("text/plain: {body}"));
            assert_eq!(answer(&app, "GET", target), expected, "{target}");
        }
    }

    #[test]
    fn locals_hold_one_value_of_each_type() {
        let mut app = App::new();
        app.use_sync(|req, res| {
            assert_eq!(req.locals.get::<u32>(), None);
            req.locals.insert(1_u32);
            req.locals.insert("text");
            Ok(Flow::Continue(res))
        });
        app.use_(async |mut req, res, next| {
            let old = *req.locals.get::<u32>().unwrap();
            req.locals.insert(old + 1);
            next.run(req, res).await
        });
        app.get("/", async |req, res| {
            let (number, text) = (req.locals.get::<u32>(), req.locals.get::<&str>());
            res.send(format!("{number:?} {text:?} {:?}", req.locals.get::<u8>()))
        });
        let expected = r#"text/plain: Some(2) Some("text") None"#;
        // Twice: nothing is left from the request before.
        let app = app.into_handler();
        for _ in 0..2 {
            assert_eq!(answer(&app, "GET", "/").1, expected);
        }
    }

    #[test]
    fn only_routes_for_uploads_get_a_request_without_its_body() {
        let mut app = App::new();
        app.post("/a", async |req, res| {
            res.send(req.body().len().to_string())
        });
        let mut router = Router::new();
        router.on_upload("POST", "/:id", async |mut req, res| {
            let part = req.read_body().await?.unwrap_or_default();
            Ok(res.send(format!("{:?} {}", req.param("id"), part.len())))
        });
        let mut outer = Router::new();
        outer.use_path("/c", router);
        app.use_path("/b", outer);
        let (app, respond) = app.responder();
        let uploads = |method, path| app.routes.find(method, path).is_some_and(|(r, _)| r.1);
        assert!(uploads("POST", "/b/c/1") && app.uploads);
        assert!(!uploads("POST", "/a") && !uploads("GET", "/b/c/1") && !uploads("POST", "/d"));
        // One that has come as a whole.
        let (_, text) = answer(&respond, "POST", "/b/c/1");
        assert_eq!(text, "text/plain: Some(\"1\") 4");
    }

    #[test]
    fn a_plugin_can_do_what_the_app_can() {
        struct Tag(&'static str);

        impl<S: 'static> Plugin<S> for Tag {
            fn install(self, app: &mut App<S>) {
                app.use_sync(move |_, res| Ok(Flow::Continue(res.header("X-Tag", self.0))));
                app.get(self.0, async |_, res| res.send("of the plugin"));
            }
        }

        let mut app = App::with_state(7);
        app.use_plugin(Tag("/a")).use_plugin(Tag("/b"));
        let response = respond(&app.into_handler(), "GET", "/b");
        let tags = response.headers.as_slice().iter().map(|(_, value)| value);
        assert!(tags.eq(["/a", "/b"])); // in this order
        assert!(matches!(response.body, Body::Full(body) if *body == *b"of the plugin"));
    }

    #[test]
    #[should_panic(expected = "nobody asks the accept policies")]
    fn limits_that_nobody_would_ask_are_refused() {
        let mut app = App::new();
        app.accept_policy(());
        let _ = app.into_http1(Config::default());
    }

    #[test]
    #[should_panic(expected = "needs `into_http1`")]
    fn an_app_with_uploads_is_no_plain_function() {
        let mut app = App::new();
        app.on_upload("PUT", "/", async |_, res| res.end());
        let _ = app.into_handler();
    }
}
