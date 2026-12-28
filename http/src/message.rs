use std::borrow::Cow;
use std::range::Range;

use linet_core::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, DATE, TRANSFER_ENCODING};
use linet_core::{HeaderName, HeaderValue, StatusCode};
use linet_h1::Head;

/// A complete request. It owns its bytes, so a handler can keep it for as long as it needs.
pub struct Request {
    /// The bytes of the head as they came. The ranges are places in it.
    pub(crate) head: Vec<u8>,
    method: Range<usize>,
    target: Range<usize>,
    /// Name and value of each header. Found once: to search `head` again for every header that
    /// is read takes as long as parsing it.
    headers: Vec<(Range<usize>, Range<usize>)>,
    pub(crate) body: Vec<u8>,
}

impl Request {
    /// Copies `bytes`, which `head` was parsed from.
    pub(crate) fn new(head: &Head, bytes: &[u8], body: &[u8]) -> Self {
        // An empty value may be a slice of something else: then any empty range will do.
        let range = |part| bytes.subslice_range(part).unwrap_or_default();
        let headers = head.headers.iter();
        Self {
            method: range(head.method.as_bytes()),
            target: range(head.target.as_bytes()),
            headers: headers
                .map(|h| (range(h.name.as_bytes()), range(h.value)))
                .collect(),
            head: bytes.to_vec(),
            body: body.to_vec(),
        }
    }

    /// Case-sensitive, e.g. `GET`.
    pub fn method(&self) -> &str {
        self.text(self.method)
    }

    /// Path and query as sent, not percent-decoded. ASCII only.
    pub fn target(&self) -> &str {
        self.text(self.target)
    }

    /// The path as sent, not percent-decoded. Also if the target is a whole URL, as a client
    /// sends it to a proxy (RFC 9112 section 3.2.2). `*` for a request about the whole server.
    pub fn path(&self) -> &str {
        self.path_and_query().0
    }

    /// The value of the first `name` in the query, decoded: `%20` and `+` are spaces, and U+FFFD
    /// stands for what is not UTF-8. Empty if there is no `=`.
    pub fn query(&self, name: &str) -> Option<Cow<'_, str>> {
        let mut pairs = form_urlencoded::parse(self.path_and_query().1.as_bytes());
        pairs.find(|(key, _)| key == name).map(|(_, value)| value)
    }

    fn path_and_query(&self) -> (&str, &str) {
        let split = |text| str::split_once(text, '?').unwrap_or((text, ""));
        let target = self.target();
        if target.starts_with('/') {
            return split(target);
        }
        match target.split_once("://") {
            Some((scheme, rest))
                if ["http", "https"]
                    .iter()
                    .any(|s| scheme.eq_ignore_ascii_case(s)) =>
            {
                let host_end = rest.find(['/', '?']).unwrap_or(rest.len());
                let (path, query) = split(&rest[host_end..]);
                (if path.is_empty() { "/" } else { path }, query)
            }
            _ => split(target),
        }
    }

    /// For the parts that `httparse` gives as `str`.
    fn text(&self, range: Range<usize>) -> &str {
        str::from_utf8(&self.head[range]).expect("it was a str before")
    }

    /// The value of the first header called `name`, in any case. `None` also if that value is
    /// not UTF-8.
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers.iter();
        let (_, value) =
            headers.find(|(n, _)| self.head[*n].eq_ignore_ascii_case(name.as_bytes()))?;
        str::from_utf8(&self.head[*value]).ok()
    }

    /// Empty if the request has none.
    pub fn body(&self) -> &[u8] {
        &self.body
    }
}

/// An answer whose body is in memory. `Date`, `Content-Length` and `Connection` are added
/// when it is sent. Start from [`text`](Self::text) and change what is different.
pub struct Response {
    /// The body is left out for 204 and 304. 1xx is no answer and becomes 500.
    pub status: StatusCode,
    /// Sent unless a `Content-Type` is added with [`header`](Self::header).
    pub content_type: &'static str,
    pub body: Cow<'static, [u8]>,
    pub(crate) headers: Headers,
}

impl Response {
    /// Status 200 with a plain text body.
    pub fn text(body: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status: StatusCode::OK,
            content_type: "text/plain; charset=utf-8",
            body: match body.into() {
                Cow::Borrowed(text) => text.as_bytes().into(),
                Cow::Owned(text) => text.into_bytes().into(),
            },
            headers: Headers::default(),
        }
    }

    /// Adds a header. A second one with the same name does not replace the first: both are sent,
    /// as `Set-Cookie` needs it. Only `Content-Type` is replaced, also the one of
    /// [`content_type`](Self::content_type).
    ///
    /// # Panics
    /// If `name` is not a valid name, or `value` has other characters than visible ASCII, spaces
    /// and tabs. So a line break from a client cannot start a header of its own.
    ///
    /// Also for `Connection`, `Content-Length`, `Date` and `Transfer-Encoding`, which only the
    /// server sets: a wrong one would let the client take a part of a body for the next answer.
    pub fn header(&mut self, name: &str, value: &str) {
        self.headers.add(name, value);
    }

    /// An error with the text of its status as the body.
    pub(crate) fn error(status: StatusCode) -> Self {
        Self {
            status,
            ..Self::text(status.canonical_reason().unwrap_or_default())
        }
    }
}

/// The headers that a handler has added. Every one went through the checks of `add`.
///
/// Only a pointer, because answers are moved through several futures: with a `Vec` in its place,
/// each request to an `App` took 12 ns (5%) longer, also without any header.
#[derive(Clone, Debug, Default)]
#[expect(
    clippy::box_collection,
    reason = "a Vec has the size of three pointers"
)]
pub(crate) struct Headers(Option<Box<Vec<(HeaderName, HeaderValue)>>>);

impl Headers {
    /// See [`Response::header`].
    pub(crate) fn add(&mut self, name: &str, value: &str) {
        let name = HeaderName::from_bytes(name.as_bytes()).expect("the header name is not valid");
        let value = HeaderValue::from_str(value).expect("the header value is not valid");
        assert!(
            ![CONNECTION, CONTENT_LENGTH, DATE, TRANSFER_ENCODING].contains(&name),
            "only the server sets {name}"
        );
        let headers = self.0.get_or_insert_default();
        if name == CONTENT_TYPE {
            headers.retain(|(name, _)| name != CONTENT_TYPE);
        }
        headers.push((name, value));
    }

    /// Without `Content-Type`, which belongs to a body that is not sent.
    pub(crate) fn without_content_type(mut self) -> Self {
        if let Some(headers) = &mut self.0 {
            headers.retain(|(name, _)| name != CONTENT_TYPE);
        }
        self
    }

    pub(crate) fn as_slice(&self) -> &[(HeaderName, HeaderValue)] {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use std::mem::MaybeUninit;

    use linet_h1::parse_head;

    use super::*;

    #[test]
    fn a_request_has_what_was_parsed() {
        let bytes = b"POST /a?b=c:d HTTP/1.1\r\nHost: a:80\r\nEmpty:\r\nX-Name:\t first: 1 \r\n\
            x-name: second\r\nBytes: \xff\r\nBYTES: text\r\n\r\n";
        let mut room = [const { MaybeUninit::uninit() }; 8];
        let head = parse_head(bytes, &mut room).unwrap().unwrap();
        let request = Request::new(&head, bytes, b"body");
        assert_eq!((request.method(), request.target()), ("POST", "/a?b=c:d"));
        assert_eq!(request.body(), b"body");
        for (name, value) in [
            ("host", Some("a:80")),
            ("empty", Some("")),
            ("X-NAME", Some("first: 1")),
            ("bytes", None), // the first one counts, and it is not UTF-8
            ("x-nam", None),
            ("", None),
        ] {
            assert_eq!(request.header(name), value, "{name:?}");
        }
    }

    fn get(target: &str) -> Request {
        let bytes = format!("GET {target} HTTP/1.1\r\nHost: a\r\n\r\n");
        let mut room = [const { MaybeUninit::uninit() }; 8];
        let head = parse_head(bytes.as_bytes(), &mut room).unwrap().unwrap();
        Request::new(&head, bytes.as_bytes(), b"")
    }

    #[test]
    fn path() {
        for (target, path, a) in [
            ("/", "/", None),
            ("/b%20c/?a=1", "/b%20c/", Some("1")),
            ("/b://c/d?a=1", "/b://c/d", Some("1")),
            ("http://b", "/", None),
            ("HTTPS://b:80/c/d?a=1", "/c/d", Some("1")),
            ("http://b?a=/c", "/", Some("/c")),
            // Not a URL of ours: no route may match what follows the host.
            ("ftp://b/c", "ftp://b/c", None),
            ("b?a=http://c/d", "b", Some("http://c/d")),
            ("*", "*", None),
        ] {
            let request = get(target);
            assert_eq!(request.path(), path, "{target}");
            assert_eq!(request.query("a").as_deref(), a, "{target}");
        }
    }

    #[test]
    fn query() {
        let request = get("/?a=1&a=2&b=x+y%26z%3D&c&d=&%65=e=f&g=%ff?");
        for (name, value) in [
            ("a", Some("1")),
            ("b", Some("x y&z=")),
            ("c", Some("")),
            ("d", Some("")),
            ("e", Some("e=f")),
            ("g", Some("\u{fffd}?")),
            ("A", None),
            ("", None),
        ] {
            assert_eq!(request.query(name).as_deref(), value, "{name:?}");
        }
    }

    #[test]
    fn headers_that_would_break_the_answer_are_refused() {
        for (name, value) in [
            ("X-A", "b\r\nX-C: d"),
            ("X-A", "b\nX-C: d"),
            ("X-A", "\0"),
            ("X-A", "é"),
            ("X-A: b\r\nX-C", "d"),
            ("X A", "b"),
            ("", "b"),
            ("Connection", "close"),
            ("content-length", "1"),
            ("DATE", "now"),
            ("Transfer-Encoding", "chunked"),
        ] {
            let add = || Response::text("").header(name, value);
            assert!(
                std::panic::catch_unwind(add).is_err(),
                "{name:?}: {value:?}"
            );
        }
    }
}
