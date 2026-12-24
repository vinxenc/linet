use httparse::{Error, Header, Request, Status};

/// A parsed request head, borrowed from the buffer that was parsed.
#[derive(Debug, PartialEq, Eq)]
pub struct Head<'h, 'b> {
    /// Case-sensitive. Unknown methods are valid here; refusing them is up to the router.
    pub method: &'b str,
    /// Raw target, ASCII only, not percent-decoded; its form (`/path`, `*`, ...) is not checked.
    pub target: &'b str,
    /// HTTP/1.0 instead of HTTP/1.1.
    pub http10: bool,
    /// In the order they were sent; a name may appear more than once.
    pub headers: &'h [Header<'b>],
    /// Bytes used, including the empty line: the body or the next request starts here.
    pub len: usize,
}

/// Parses the request line and all headers at the start of `buf`.
///
/// `headers` is the room for the result, usually an array on the stack; a request with more
/// headers than that is refused. `Ok(None)` means valid so far but incomplete: call again with
/// the same bytes and more after them. There is no length limit here; the caller must cap how
/// much it buffers.
///
/// This is `httparse`, but stricter where a proxy in front may read a lenient case differently
/// (request smuggling): lines must end with CRLF, and the target must be ASCII.
pub fn parse_head<'h, 'b>(
    buf: &'b [u8],
    headers: &'h mut [Header<'b>],
) -> Result<Option<Head<'h, 'b>>, Error> {
    let mut request = Request::new(headers);
    let Status::Complete(len) = request.parse(buf)? else {
        return Ok(None);
    };
    // No early exit, so that the compiler can check many bytes per instruction.
    let bare_lf = |bad, (&a, &b): (&u8, &u8)| bad | (a != b'\r' && b == b'\n');
    if buf[0] == b'\n' || buf[..len].iter().zip(&buf[1..len]).fold(false, bare_lf) {
        return Err(Error::NewLine);
    }
    // A complete request has all of them.
    let (method, target) = (request.method.unwrap(), request.path.unwrap());
    if !target.is_ascii() {
        return Err(Error::Token);
    }
    Ok(Some(Head {
        method,
        target,
        http10: request.version == Some(0),
        headers: request.headers,
        len,
    }))
}

impl<'b> Head<'_, 'b> {
    /// The values of every header called `name`, in any case.
    fn values(&self, name: &str) -> impl Iterator<Item = &'b [u8]> {
        let headers = self.headers.iter();
        headers
            .filter(move |h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value)
    }

    /// True if the client wants to send more requests on this connection.
    ///
    /// The default is yes for HTTP/1.1 and no for HTTP/1.0; `close` wins over `keep-alive`.
    pub fn keep_alive(&self) -> bool {
        let mut keep = !self.http10;
        for option in self
            .values("connection")
            .flat_map(|v| v.split(|&b| b == b','))
        {
            let option = option.trim_ascii();
            if option.eq_ignore_ascii_case(b"close") {
                return false;
            }
            keep |= option.eq_ignore_ascii_case(b"keep-alive");
        }
        keep
    }

    /// True if bytes of a body may follow the head, or if that is not clear.
    ///
    /// Reading a body as the next request would let a client smuggle one past a proxy, so
    /// only a missing `Content-Length`, or one that is plainly zero, counts as no body.
    pub fn has_body(&self) -> bool {
        self.values("transfer-encoding").next().is_some()
            || self
                .values("content-length")
                .any(|v| v.is_empty() || v.iter().any(|&b| b != b'0'))
    }
}

/// Unit tests: what we refuse although `httparse` may not, and what the headers mean.
#[cfg(test)]
mod tests {
    use httparse::EMPTY_HEADER;

    use super::*;

    /// Runs `check` on a parsed request made of `line` and `headers`.
    fn with_head<T>(line: &str, headers: &str, check: impl Fn(&Head) -> T) -> T {
        let buf = format!("{line}\r\n{headers}\r\n");
        let mut room = [EMPTY_HEADER; 8];
        let head = parse_head(buf.as_bytes(), &mut room).unwrap().unwrap();
        assert_eq!(head.len, buf.len());
        check(&head)
    }

    #[test]
    fn splits_the_head() {
        with_head("GET /a?b=1 HTTP/1.0", "Host: a\r\nX:\t b c \r\n", |head| {
            assert_eq!((head.method, head.target), ("GET", "/a?b=1"));
            assert!(head.http10);
            let headers: Vec<_> = head.headers.iter().map(|h| (h.name, h.value)).collect();
            assert_eq!(headers, [("Host", &b"a"[..]), ("X", b"b c")]);
        });
    }

    #[test]
    fn smuggling_tricks_are_refused() {
        for buf in [
            &b"GET / HTTP/1.1\nA: b\r\n\r\n"[..],
            b"GET / HTTP/1.1\r\nA: b\nC: d\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: b\r\n\n",
            b"\nGET / HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: b\rC: d\r\n\r\n",
            b"GET / HTTP/1.1\r\nA : b\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: b\r\n c\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: b\0\r\n\r\n",
            b"GET  / HTTP/1.1\r\n\r\n",
            b"GET /\xc4\x91 HTTP/1.1\r\n\r\n",
        ] {
            let result = parse_head(buf, &mut [EMPTY_HEADER; 8]).map(|head| head.is_some());
            assert!(result.is_err(), "{:?}", buf.escape_ascii().to_string());
        }
    }

    #[test]
    fn keep_alive() {
        for (headers, http11, http10) in [
            ("", true, false),
            ("Connection: close\r\n", false, false),
            ("cONNECTION: Keep-Alive\r\n", true, true),
            ("Connection: upgrade , CLOSE\r\n", false, false),
            (
                "Connection: keep-alive\r\nConnection: close\r\n",
                false,
                false,
            ),
            ("Connection: closed\r\n", true, false), // not the same word
        ] {
            let keep = |line| with_head(line, headers, |head| head.keep_alive());
            assert_eq!(keep("GET / HTTP/1.1"), http11, "1.1 {headers:?}");
            assert_eq!(keep("GET / HTTP/1.0"), http10, "1.0 {headers:?}");
        }
    }

    #[test]
    fn has_body() {
        for (headers, expected) in [
            ("Host: a\r\n", false),
            ("Content-Length: 0\r\n", false),
            ("content-length: 5\r\n", true),
            ("Content-Length: 0\r\nContent-Length: 5\r\n", true),
            ("Content-Length:\r\n", true),
            ("Content-Length: 0, 5\r\n", true),
            ("Transfer-Encoding: chunked\r\n", true),
            ("Transfer-Encoding:\r\n", true),
        ] {
            let got = with_head("POST / HTTP/1.1", headers, |head| head.has_body());
            assert_eq!(got, expected, "{headers:?}");
        }
    }
}
