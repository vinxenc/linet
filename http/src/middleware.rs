use std::any::Any;
use std::future::ready;
use std::mem;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, ready};

use pin_project_lite::pin_project;

use crate::http1::caught;
use crate::message::Headers;
use crate::{HttpError, Req, Res, Sent};

pub(crate) type Answer = Pin<Box<dyn Future<Output = Result<Sent, HttpError>>>>;
/// A handler, with or without middleware in front of it.
pub(crate) type Endpoint<S> = Rc<dyn Fn(Req<S>, Res) -> Answer>;
/// A middleware: puts itself in front of an endpoint.
pub(crate) type Layer<S> = Box<dyn Fn(Endpoint<S>) -> Endpoint<S>>;

/// What comes after a middleware: the next one, or the handler.
pub struct Next<S = ()>(Endpoint<S>);

impl<S> Next<S> {
    /// Goes on, and gives back the answer or the error of what comes after. Both can be looked at
    /// or replaced; return an error to leave it to [`App::on_error`](crate::App::on_error).
    ///
    /// The answer to an error that this middleware makes itself, also in place of another one, has
    /// only the headers that `res` had when it came here. So add a middleware whose headers
    /// must be on every answer, as for CORS, before those that replace errors.
    pub fn run(self, req: Req<S>, mut res: Res) -> impl Future<Output = Result<Sent, HttpError>> {
        match res.headers.check() {
            Ok(()) => (self.0)(req, res),
            Err(error) => Box::pin(ready(Err(error))),
        }
    }
}

/// How a middleware of [`App::use_sync`](crate::App::use_sync) ends.
pub enum Flow {
    /// Go on, with this `Res`: it may have new headers.
    Continue(Res),
    /// This is the answer.
    Respond(Sent),
}

impl Flow {
    /// An error in place of a header that is not valid: what comes after it must not run.
    fn check(mut self) -> Result<Self, HttpError> {
        match &mut self {
            Self::Continue(res) => res.headers.check()?,
            Self::Respond(sent) => sent.0.headers.check()?,
        }
        Ok(self)
    }
}

/// Puts `layers` in front of `endpoint`. The first one runs first.
pub(crate) fn stack<S>(layers: &[Layer<S>], endpoint: Endpoint<S>) -> Endpoint<S> {
    let layers = layers.iter().rev();
    layers.fold(endpoint, |next, layer| layer(next))
}

pub(crate) fn endpoint<S, H, O>(handler: H) -> Endpoint<S>
where
    S: 'static,
    H: AsyncFn(Req<S>, Res) -> O + 'static,
    O: Into<Result<Sent, HttpError>> + 'static,
{
    if size_of::<H>() == 0 && !mem::needs_drop::<H>() {
        // It captures nothing, as most do. So this allocates and leaks nothing, and the future can
        // borrow it: 50 instructions less than below, a fiftieth of a small request. What has no
        // size may still have a `Drop`, and that must run.
        let handler: &'static H = Box::leak(Box::new(handler));
        return Rc::new(move |req, res| attempt(res, |res| handler(req, res)));
    }
    let handler = Rc::new(handler);
    Rc::new(move |req, res| {
        let handler = handler.clone();
        attempt(res, |res| async move { handler(req, res).await })
    })
}

pub(crate) fn layer<S, M, O>(middleware: M) -> Layer<S>
where
    S: 'static,
    M: AsyncFn(Req<S>, Res, Next<S>) -> O + 'static,
    O: Into<Result<Sent, HttpError>> + 'static,
{
    if size_of::<M>() == 0 && !mem::needs_drop::<M>() {
        // As in `endpoint`.
        let middleware: &'static M = Box::leak(Box::new(middleware));
        return Box::new(move |next| {
            Rc::new(move |req, res| attempt(res, |res| middleware(req, res, Next(next.clone()))))
        });
    }
    let middleware = Rc::new(middleware);
    Box::new(move |next| {
        let middleware = middleware.clone();
        Rc::new(move |req, res| {
            let (middleware, next) = (middleware.clone(), Next(next.clone()));
            attempt(res, |res| async move { middleware(req, res, next).await })
        })
    })
}

pub(crate) fn sync_layer<S, M>(middleware: M) -> Layer<S>
where
    S: 'static,
    M: Fn(&mut Req<S>, Res) -> Result<Flow, HttpError> + 'static,
{
    let middleware = Rc::new(middleware);
    Box::new(move |next| {
        let middleware = middleware.clone();
        Rc::new(move |mut req, res| {
            let headers = res.headers.clone();
            let flow = caught(|| middleware(&mut req, res)).unwrap_or_else(|| Err(panicked()));
            match flow.and_then(Flow::check) {
                // No future of its own: this is what makes it faster than `layer`.
                Ok(Flow::Continue(res)) => next(req, res),
                Ok(Flow::Respond(sent)) => Box::pin(ready(Ok(sent))),
                Err(error) => Box::pin(ready(Err(error.keep(headers)))),
            }
        })
    })
}

/// What a step that panicked becomes: so the answer is made as for all other errors, and a middleware in
/// front of it goes on.
fn panicked() -> HttpError {
    HttpError::new(500, "a handler or a middleware panicked")
}

/// Runs a step that uses up `res`. If it fails, the error keeps the headers that `res` had, as
/// those for CORS must also be in the answer to an error.
fn attempt<Fut>(res: Res, step: impl FnOnce(Res) -> Fut) -> Answer
where
    Fut: Future<Output: Into<Result<Sent, HttpError>>> + 'static,
{
    let headers = res.headers.clone(); // no allocation if there are none
    let step = step(res);
    Box::pin(Attempt { step, headers })
}

pin_project! {
    /// The future of `attempt`. By hand, because an `async` block has room for `step` twice, and
    /// copies the request one more time: a tenth of all instructions of a small request.
    struct Attempt<Fut> {
        #[pin]
        step: Fut,
        headers: Headers,
    }
}

impl<Fut> Future for Attempt<Fut>
where
    Fut: Future<Output: Into<Result<Sent, HttpError>>>,
{
    type Output = Result<Sent, HttpError>;

    fn poll(self: Pin<&mut Self>, context: &mut Context) -> Poll<Self::Output> {
        let this = self.project();
        let result = match caught(|| this.step.poll(context)) {
            Some(polled) => ready!(polled).into(),
            None => Err(panicked()),
        };
        let result = result.and_then(|mut sent| sent.0.headers.check().map(|()| sent));
        Poll::Ready(result.map_err(|error| error.keep(mem::take(this.headers))))
    }
}

/// Values that a middleware leaves for what comes after it, one of each type.
// Not `http::Extensions`: its values must be `Send + Sync + Clone`, so no `Rc` of the worker.
#[derive(Default)]
#[expect(
    clippy::box_collection,
    reason = "a Vec has the size of three pointers, and every request moves this"
)]
pub struct Locals(Option<Box<Vec<Box<dyn Any>>>>);

impl Locals {
    /// Replaces an earlier value of the same type.
    pub fn insert<T: 'static>(&mut self, value: T) {
        let values = self.0.get_or_insert_default();
        values.retain(|old| !old.is::<T>());
        values.push(Box::new(value));
    }

    pub fn get<T: 'static>(&self) -> Option<&T> {
        self.0
            .as_ref()?
            .iter()
            .find_map(|value| value.downcast_ref())
    }
}
