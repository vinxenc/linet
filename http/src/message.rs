use std::borrow::Cow;
use std::mem;
use std::net::IpAddr;
use std::range::Range;
use std::rc::Rc;

use linet_core::header::{
    CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, DATE, TRANSFER_ENCODING, UPGRADE,
};
use linet_core::{HeaderName, HeaderValue, StatusCode};
use linet_h1::Head;
use linet_io::ConnectionHandler;

use crate::body::Arriving;
use crate::{Body, BodyStream, BodyWriter, HttpError};

/// The type of the body that an HTML form sends, unless it has files.
pub(crate) const FORM: &str = "application/x-www-form-urlencoded";

/// The value of the first `name`, decoded.
fn find<'a>(form: &'a [u8], name: &str) -> Option<Cow<'a, str>> {
    let mut pairs = form_urlencoded::parse(form);
    pairs.find(|(key, _)| key == name).map(|(_, value)| value)
}

/// A request. It owns its bytes, so a handler can keep it for as long as it needs. It is complete,
/// except for a handler that reads the body while it arrives: see [`read_body`](Self::read_body).
pub struct Request {
    /// Set by the connection, if the app wants it.
    pub(crate) ip: Option<IpAddr>,
    /// The bytes of the head as they came. The ranges are places in it.
    pub(crate) head: Vec<u8>,
    method: Range<usize>,
    target: Range<usize>,
    /// Name and value of each header. Found once: to search `head` again for every header that
    /// is read takes as long as parsing it.
    headers: Vec<(Range<usize>, Range<usize>)>,
    pub(crate) body: Vec<u8>,
    /// In place of `body`, if the handler reads it while it arrives.
    pub(crate) arriving: Option<Arriving>,
}

impl Request {
    /// Copies `bytes`, which `head` was parsed from.
    pub(crate) fn new(head: &Head, bytes: &[u8], body: &[u8]) -> Self {
        // An empty value may be a slice of something else: then any empty range will do.
        let range = |part| bytes.subslice_range(part).unwrap_or_default();
        let headers = head.headers.iter();
        Self {
            ip: None,
            method: range(head.method.as_bytes()),
            target: range(head.target.as_bytes()),
            headers: headers
                .map(|h| (range(h.name.as_bytes()), range(h.value)))
                .collect(),
            head: bytes.to_vec(),
            body: body.to_vec(),
            arriving: None,
        }
    }

    /// The address that the connection comes from. Behind a proxy, that is the one of the proxy, which
    /// may tell the one of the client in a header such as `X-Forwarded-For`. Every client can send that
    /// too, so believe it only if this is the address of your proxy.
    ///
    /// A client of IPv4 always has an address of IPv4, also if the server listens on `[::]`.
    ///
    /// # Panics
    /// Without the plugin `ClientIp` of `linet-plugins`, or [`App::client_ip`](crate::App::client_ip).
    pub fn ip(&self) -> IpAddr {
        self.ip.expect("`req.ip()` needs the plugin `ClientIp`")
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
        find(self.path_and_query().1.as_bytes(), name)
    }

    /// The value of the first `name` in a body of the type `application/x-www-form-urlencoded`,
    /// as an HTML form sends it. Decoded like [`query`](Self::query). `None` also if the body has
    /// another type.
    pub fn form(&self, name: &str) -> Option<Cow<'_, str>> {
        find(self.form_body()?, name)
    }

    /// The body, if it is a form.
    pub(crate) fn form_body(&self) -> Option<&[u8]> {
        let is_form = self.content_type().eq_ignore_ascii_case(FORM);
        is_form.then_some(self.body())
    }

    /// Without parameters such as `charset`. Empty if there is none.
    pub(crate) fn content_type(&self) -> &str {
        let value = self.header("content-type").unwrap_or_default();
        value.split(';').next().unwrap_or_default().trim()
    }

    pub(crate) fn path_and_query(&self) -> (&str, &str) {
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
        str::from_utf8(self.values(name).next()?).ok()
    }

    /// The values of all headers called `name`, in any case, as they came: one value may be a list
    /// with commas. Leaves out those that are not UTF-8.
    pub fn header_all<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.values(name).filter_map(|v| str::from_utf8(v).ok())
    }

    fn values<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a [u8]> {
        let headers = self.headers.iter();
        let named = headers.filter(|(n, _)| self.head[*n].eq_ignore_ascii_case(name.as_bytes()));
        named.map(|(_, value)| &self.head[*value])
    }

    /// True if the client offers to go on with `protocol` on this connection, e.g. `websocket`:
    /// only then may the answer be [`Response::upgrade`]. Never with HTTP/1.0, where a proxy may
    /// have passed the offer on without understanding it.
    pub fn wants_upgrade(&self, protocol: &str) -> bool {
        let lists = |name, item: &str| {
            let mut items = self.header_all(name).flat_map(|value| value.split(','));
            // Not `trim`: that also takes other spaces than HTTP allows.
            items.any(|i| i.trim_matches([' ', '\t']).eq_ignore_ascii_case(item))
        };
        // The version is right behind the target.
        !self.head[self.target.end..].starts_with(b" HTTP/1.0")
            && lists("connection", "upgrade")
            && lists("upgrade", protocol)
    }

    /// Empty if the request has none.
    ///
    /// # Panics
    /// If the body is still arriving, as for a route of [`App::on_upload`](crate::App::on_upload):
    /// that needs [`read_body`](Self::read_body).
    pub fn body(&self) -> &[u8] {
        assert!(self.arriving.is_none(), "the body is still arriving");
        &self.body
    }

    /// The next part of the body, `None` after the last one. Waits until the client has sent more,
    /// if this is the request of an [upload](crate::App::on_upload). For all others, the only part
    /// is the whole body, and [`body`](Self::body) is empty after that.
    ///
    /// # Errors
    /// If the rest will not come: 408 if the client sends nothing for too long, 400 if it stops in
    /// the middle or the chunks are not valid.
    pub async fn read_body(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        match &self.arriving {
            Some(arriving) => arriving.read().await,
            None => Ok(Some(mem::take(&mut self.body)).filter(|body| !body.is_empty())),
        }
    }
}

/// An answer. `Date`, `Connection` and the header about the length of the body are added when it is
/// sent. Start from [`text`](Self::text) or [`stream`](Self::stream) and change what is different.
pub struct Response {
    /// The body is left out for 204 and 304. 1xx is no answer and becomes 500, except for the 101
    /// of [`upgrade`](Self::upgrade).
    pub status: StatusCode,
    /// Sent unless a `Content-Type` is added with [`header`](Self::header).
    pub content_type: &'static str,
    pub body: Body,
    pub(crate) headers: Headers,
}

impl Response {
    /// Status 200 with a plain text body.
    pub fn text(body: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status: StatusCode::OK,
            content_type: "text/plain; charset=utf-8",
            body: Body::Full(match body.into() {
                Cow::Borrowed(text) => text.as_bytes().into(),
                Cow::Owned(text) => text.into_bytes().into(),
            }),
            headers: Headers::default(),
        }
    }

    /// Status 200 with a body that `write` makes while it is sent, for one that is large or not
    /// known yet. The `Content-Type` is `application/octet-stream`.
    ///
    /// `write` starts after the head is made, and runs like a handler: on the worker's thread, and
    /// dropped where it waits if the connection breaks. It does not run for a `HEAD` request, or
    /// with a status that has no body. `Config::handler_timeout` does not count for it, but the
    /// connection is closed if nothing is written for `Config::idle_timeout`.
    ///
    /// If it returns an error or panics, it is too late for another answer. So the error goes to
    /// stderr and the connection is closed without the end of the body, which tells the client that
    /// something is missing. Not an HTTP/1.0 client: for that one, every body ends that way.
    pub fn stream<F>(write: F) -> Self
    where
        F: AsyncFnOnce(&mut BodyWriter) -> Result<(), HttpError> + 'static,
    {
        Self {
            status: StatusCode::OK,
            content_type: "application/octet-stream",
            body: Body::Stream(BodyStream::new(None, write)),
            headers: Headers::default(),
        }
    }

    /// [`stream`](Self::stream) with a `Content-Length`, so that the client knows how much is still to
    /// come, and also an HTTP/1.0 client sees if something is missing.
    ///
    /// `write` must write exactly `length` bytes. If it wants to write more, those are left out; in that
    /// case and if it writes less, the connection is closed.
    pub fn stream_sized<F>(length: u64, write: F) -> Self
    where
        F: AsyncFnOnce(&mut BodyWriter) -> Result<(), HttpError> + 'static,
    {
        Self {
            body: Body::Stream(BodyStream::new(Some(length), write)),
            ..Self::stream(async |_| Ok(()))
        }
    }

    /// Status 101: the connection goes on with `protocol`, and `handler` takes it over as soon as
    /// this is sent. It gets what the client has sent after the request, and the timeouts of
    /// [`Config`](crate::Config) do not count for it.
    ///
    /// Only if [`Request::wants_upgrade`] is true for the same `protocol`: else the client takes
    /// what `handler` sends for something else. Add what the protocol needs, such as
    /// `Sec-WebSocket-Accept`, with [`header`](Self::header). Another status than 101 becomes 500.
    ///
    /// A `protocol` that cannot be the value of a header also becomes 500.
    pub fn upgrade(protocol: &str, handler: Box<dyn ConnectionHandler>) -> Self {
        let mut headers = Headers::default();
        headers.add(UPGRADE.as_str(), protocol);
        Self {
            status: StatusCode::SWITCHING_PROTOCOLS,
            content_type: "",
            body: Body::Upgrade(handler),
            headers,
        }
    }

    /// Adds a header. A second one with the same name does not replace the first: both are sent,
    /// as `Set-Cookie` needs it. Only `Content-Type` is replaced, also the one of
    /// [`content_type`](Self::content_type).
    ///
    /// If `value` has other characters than visible ASCII, spaces and tabs, the answer becomes a 500:
    /// so a line break from a client cannot start a header of its own. With an [`App`](crate::App),
    /// that is an error like any other: see [`Res::header`](crate::Res::header).
    ///
    /// # Panics
    /// If `name` is not a valid name. Also for `Connection`, `Content-Length`, `Date` and
    /// `Transfer-Encoding`, which only the server sets: a wrong one would let the client take a part
    /// of a body for the next answer.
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
///
/// Shared, because every step keeps a clone for the case that it fails. The list is copied only if
/// a step adds to it while there is such a clone.
#[derive(Clone, Debug, Default)]
pub(crate) struct Headers(Option<Rc<Added>>);

#[derive(Clone, Debug, Default)]
struct Added {
    list: Vec<(HeaderName, HeaderValue)>,
    /// One that is not in the list, because its value is not valid. Not a panic: the value may come
    /// from a client. Not a `Result` of `add` either, which every handler would have to look at.
    invalid: Option<HeaderName>,
}

impl Headers {
    /// See [`Response::header`]. Call [`check`](Self::check) before the headers are used.
    pub(crate) fn add(&mut self, name: &str, value: &str) {
        let name = HeaderName::from_bytes(name.as_bytes()).expect("the header name is not valid");
        assert!(
            ![CONNECTION, CONTENT_LENGTH, DATE, TRANSFER_ENCODING].contains(&name),
            "only the server sets {name}"
        );
        let Added { list, invalid } = Rc::make_mut(self.0.get_or_insert_default());
        let Ok(value) = HeaderValue::from_str(value) else {
            *invalid = Some(name);
            return;
        };
        if name == CONTENT_TYPE {
            list.retain(|(name, _)| name != CONTENT_TYPE);
        }
        list.push((name, value));
    }

    /// Fails once if a value was not valid. The other headers can still be used after that.
    pub(crate) fn check(&mut self) -> Result<(), HttpError> {
        let added = self.0.as_mut().filter(|added| added.invalid.is_some());
        let invalid = added.and_then(|added| Rc::make_mut(added).invalid.take());
        invalid.map_or(Ok(()), |name| {
            let text = format!("the value of the header {name} is not valid");
            Err(HttpError::new(500, text))
        })
    }

    /// Without `Content-Type`, which belongs to a body that is not sent.
    pub(crate) fn without_content_type(mut self) -> Self {
        if let Some(added) = &mut self.0 {
            Rc::make_mut(added)
                .list
                .retain(|(name, _)| name != CONTENT_TYPE);
        }
        self
    }

    pub(crate) fn as_slice(&self) -> &[(HeaderName, HeaderValue)] {
        self.0.as_deref().map_or(&[], |added| &added.list)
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
        for (name, values) in [
            ("X-Name", &["first: 1", "second"][..]),
            ("bytes", &["text"]), // the other one is not UTF-8
            ("empty", &[""]),
            ("none", &[]),
        ] {
            assert!(
                request.header_all(name).eq(values.iter().copied()),
                "{name}"
            );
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
    fn wants_upgrade() {
        for (version, headers, expected) in [
            ("1.1", "Connection: Upgrade\r\nUpgrade: WebSocket", true),
            (
                "1.1",
                "Connection: keep-alive, upgrade\r\nUpgrade: h2c\r\nUpgrade: a,\t websocket",
                true,
            ),
            ("1.0", "Connection: Upgrade\r\nUpgrade: websocket", false),
            // A proxy that does not know the header would pass on just this one.
            ("1.1", "Upgrade: websocket", false),
            ("1.1", "Connection: Upgrade", false),
            (
                "1.1",
                "Connection: Upgrade\r\nUpgrade: \u{a0}websocket",
                false,
            ),
            ("1.1", "Connection: Upgrade\r\nUpgrade: websocket2", false),
        ] {
            let bytes = format!("GET / HTTP/{version}\r\nHost: a\r\n{headers}\r\n\r\n");
            let mut room = [const { MaybeUninit::uninit() }; 8];
            let head = parse_head(bytes.as_bytes(), &mut room).unwrap().unwrap();
            let request = Request::new(&head, bytes.as_bytes(), b"");
            assert_eq!(request.wants_upgrade("websocket"), expected, "{bytes}");
        }
    }

    #[test]
    fn headers_that_would_break_the_answer_are_refused() {
        for (name, value) in [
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
        // Not a panic, because these may come from a client.
        for value in ["b\r\nX-C: d", "b\nX-C: d", "\0", "é"] {
            let mut headers = Headers::default();
            headers.add("X-A", value);
            headers.add("X-B", "valid");
            let error = headers.check().unwrap_err().to_string();
            assert_eq!(
                error, "the value of the header x-a is not valid",
                "{value:?}"
            );
            let names: Vec<_> = headers.as_slice().iter().map(|(name, _)| name).collect();
            assert_eq!(names, ["x-b"]);
            assert!(headers.check().is_ok(), "only once");
        }
    }
}
