use std::error::Error;
use std::fmt;

use linet_core::StatusCode;

use crate::message::Headers;
use crate::{Res, Sent};

/// Why a handler or a middleware has no answer. [`App::on_error`](crate::App::on_error) makes one
/// from it.
///
/// `?` turns any other error into one with status 500. For another status, say so:
///
/// ```
/// use linet_http::{App, HttpError};
///
/// let mut app = App::new();
/// app.get("/double/:n", async |req, res| {
///     let n = req.param("n").ok_or(HttpError::new(400, "not UTF-8"))?;
///     let n: u32 = n.parse().map_err(|e| HttpError::new(400, e))?;
///     Ok(res.send((u64::from(n) * 2).to_string()))
/// });
/// ```
///
/// It is not an [`Error`] itself: then `?` could not take all others.
#[derive(Debug)]
pub struct HttpError(Box<Failure>); // a pointer, because it is moved through several futures

#[derive(Debug)]
struct Failure {
    status: StatusCode,
    source: Box<dyn Error>,
    /// What the `Res` had when it went to the step that failed.
    headers: Headers,
}

impl HttpError {
    /// `source` is a text or another error. The client gets to see it if `status` is below 500,
    /// unless `on_error` decides otherwise.
    ///
    /// # Panics
    /// If `status` is not between 100 and 999.
    pub fn new(status: u16, source: impl Into<Box<dyn Error>>) -> Self {
        Self(Box::new(Failure {
            status: StatusCode::from_u16(status).expect("a status has three digits"),
            source: source.into(),
            headers: Headers::default(),
        }))
    }

    pub fn status(&self) -> u16 {
        self.0.status.as_u16()
    }

    /// The error that this one was made from. `downcast_ref` tells which type it has.
    pub fn source(&self) -> &(dyn Error + 'static) {
        &*self.0.source
    }

    /// Keeps `headers` for the answer, unless a later step has left its own, which include them.
    pub(crate) fn keep(mut self, headers: Headers) -> Self {
        if self.0.headers.as_slice().is_empty() {
            self.0.headers = headers;
        }
        self
    }

    /// The `Res` for the answer to this error.
    pub(crate) fn take_res(&mut self) -> Res {
        Res::new(std::mem::take(&mut self.0.headers).without_content_type())
    }

    /// The answer without an `on_error`.
    pub(crate) fn answer(self, res: Res) -> Sent {
        let status = self.0.status;
        let text = if status.is_server_error() {
            // Not for the client: it may tell about the inside of the application. Like a panic,
            // it must not get lost. `Debug` keeps a line break in a text from faking a line.
            eprintln!("{status}: {:?}", self.0.source);
            status.canonical_reason().unwrap_or_default().to_owned()
        } else {
            self.to_string()
        };
        res.status(status.as_u16()).send(text)
    }
}

/// The text of [`source`](Self::source).
impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.source.fmt(f)
    }
}

impl<E: Error + 'static> From<E> for HttpError {
    fn from(error: E) -> Self {
        Self::new(500, error)
    }
}
