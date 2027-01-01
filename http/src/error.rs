use std::any::Any;
use std::borrow::Cow;
use std::error::Error;
use std::{fmt, result};

use linet_core::StatusCode;

use crate::message::Headers;
use crate::{Res, Sent};

/// What a handler or a middleware returns if it can fail. With another type than [`Sent`] for a function
/// that they use, e.g. `Result<User>`.
///
/// ```
/// use linet_http::{Req, Res};
///
/// async fn post(req: Req, res: Res) -> linet_http::Result {
///     let id: u64 = req.param_as("id")?;
///     Ok(res.send(format!("post {id}")))
/// }
/// ```
pub type Result<T = Sent, E = HttpError> = result::Result<T, E>;

/// Why a handler or a middleware has no answer. [`App::on_error`](crate::App::on_error) makes one
/// from it.
///
/// `?` turns any other error into one with status 500. For another status, say so:
///
/// ```
/// use linet_http::{App, HttpError};
///
/// let mut app = App::new();
/// app.get("/even", async |req, res| {
///     let n = req.query("n").ok_or(HttpError::new(400, "n is missing"))?;
///     let n: u32 = n.parse().map_err(|e| HttpError::new(400, e))?;
///     Ok(res.send((n % 2 == 0).to_string()))
/// });
/// ```
///
/// It is not an [`Error`] itself: then `?` could not take all others.
#[derive(Debug)]
pub struct HttpError {
    status: StatusCode,
    source: Source,
    /// What the `Res` had when it went to the step that failed.
    headers: Headers,
}

// So it needs no box: every handler returns a `Result` with a `Sent`, which is no smaller.
const _: () = assert!(size_of::<HttpError>() <= size_of::<Sent>());

#[derive(Debug)]
enum Source {
    /// The usual case, and it needs no allocation.
    Text(Text),
    Other(Box<dyn Error>),
}

/// A fixed text as an error. Looks like the error that `std` makes from a `&str`.
struct Text(&'static str);

impl Error for Text {}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(self.0, f)
    }
}

impl HttpError {
    /// `source` is a text or another error. The client gets to see it if `status` is below 500,
    /// unless `on_error` decides otherwise.
    ///
    /// A fixed text costs no allocation of its own. One that is not `'static` must be a `String`.
    ///
    /// # Panics
    /// If `status` is not between 100 and 999.
    pub fn new(status: u16, source: impl Into<Box<dyn Error>> + 'static) -> Self {
        // Decided when it is compiled, for each type of `source`.
        let source = match (&source as &dyn Any).downcast_ref::<&'static str>() {
            Some(text) => Source::Text(Text(text)),
            None => Source::Other(source.into()),
        };
        Self {
            status: StatusCode::from_u16(status).expect("a status has three digits"),
            source,
            headers: Headers::default(),
        }
    }

    pub fn status(&self) -> u16 {
        self.status.as_u16()
    }

    /// What the client may see, also without an `on_error`: the text of the error if the status is below
    /// 500. Else only the name of the status, as the text may tell about the inside of the application.
    pub fn public_text(&self) -> Cow<'static, str> {
        if self.status() >= 500 {
            return self.status.canonical_reason().unwrap_or_default().into();
        }
        match self.source {
            Source::Text(Text(text)) => text.into(),
            Source::Other(ref error) => error.to_string().into(),
        }
    }

    /// The error that this one was made from. `downcast_ref` tells which type it has.
    pub fn source(&self) -> &(dyn Error + 'static) {
        match &self.source {
            Source::Text(text) => text,
            Source::Other(error) => &**error,
        }
    }

    /// Keeps `headers` for the answer, unless a later step has left its own, which include them.
    pub(crate) fn keep(mut self, headers: Headers) -> Self {
        if self.headers.as_slice().is_empty() {
            self.headers = headers;
        }
        self
    }

    /// The `Res` for the answer to this error.
    pub(crate) fn take_res(&mut self) -> Res {
        Res::new(std::mem::take(&mut self.headers).without_content_type())
    }

    /// The answer without an `on_error`.
    pub(crate) fn answer(self, res: Res) -> Sent {
        if self.status() >= 500 {
            // The client does not see it, and it must not get lost. `Debug` keeps a line break in a
            // text from faking a line.
            eprintln!("{}: {:?}", self.status, self.source());
        }
        res.status(self.status()).send(self.public_text())
    }
}

/// The text of [`source`](Self::source).
impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(self.source(), f)
    }
}

impl<E: Error + 'static> From<E> for HttpError {
    fn from(error: E) -> Self {
        Self::new(500, error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixed_text_is_like_any_other_but_not_copied() {
        let fixed = HttpError::new(400, "a\nb");
        let made = HttpError::new(400, String::from("a\nb"));
        assert!(matches!(fixed.source, Source::Text(Text("a\nb"))));
        assert!(matches!(made.source, Source::Other(_)));
        assert_eq!(fixed.to_string(), "a\nb");
        assert_eq!(fixed.to_string(), made.to_string());
        assert_eq!(
            format!("{:?}", fixed.source()),
            format!("{:?}", made.source())
        );
        assert_eq!(fixed.source().to_string(), "a\nb");
        for error in [fixed, made] {
            assert_eq!(error.public_text(), "a\nb");
        }
    }

    #[test]
    fn the_text_of_an_error_of_the_server_is_not_public() {
        for (status, text) in [
            (499, "a secret"),
            (500, "Internal Server Error"),
            (503, "Service Unavailable"),
            (600, ""), // it has no name
        ] {
            let error = HttpError::new(status, "a secret");
            assert_eq!(error.public_text(), text, "{status}");
        }
    }

    #[test]
    fn other_errors_keep_their_type() {
        let error = HttpError::from("x".parse::<u32>().unwrap_err());
        assert_eq!(error.status(), 500);
        assert!(error.source().is::<std::num::ParseIntError>());
    }
}
