use std::borrow::Cow;
use std::range::Range;

use linet_core::StatusCode;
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
/// when it is sent.
pub struct Response {
    /// The body is left out for 204 and 304. 1xx is no answer and becomes 500.
    pub status: StatusCode,
    pub content_type: &'static str,
    pub body: Cow<'static, [u8]>,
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
        }
    }

    /// An error with the text of its status as the body.
    pub(crate) fn error(status: StatusCode) -> Self {
        Self {
            status,
            ..Self::text(status.canonical_reason().unwrap_or_default())
        }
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
}
