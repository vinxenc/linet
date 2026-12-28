use std::mem::{self, MaybeUninit};

use httparse::{Error, Header, Request, Status};

/// How to find the end of a request's body, which starts right after the head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    /// Exactly this many bytes. 0 also when no header announces a body.
    Length(u64),
    /// Chunks, each with its own length, until an empty one.
    Chunked,
}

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
    /// What follows the head. Read or refuse it, but never parse it as the next request.
    pub body: Body,
    /// Bytes used, including the empty line: the body or the next request starts here.
    pub len: usize,
}

/// Parses the request line and all headers at the start of `buf`.
///
/// `headers` is the room for the result, usually an array on the stack, which need not be filled
/// first; a request with more headers than that is refused. `Ok(None)` means valid so far but incomplete: call again with
/// the same bytes and more after them. There is no length limit here; the caller must cap how
/// much it buffers.
///
/// This is `httparse`, but stricter where a proxy in front may read a lenient case differently
/// (request smuggling): lines must end with CRLF, the target must be ASCII, and `Host`,
/// `Content-Length` and `Transfer-Encoding` must leave no doubt (see [`Body`]).
pub fn parse_head<'h, 'b>(
    buf: &'b [u8],
    headers: &'h mut [MaybeUninit<Header<'b>>],
) -> Result<Option<Head<'h, 'b>>, Error> {
    let mut request = Request::new(&mut []);
    let Status::Complete(len) = request.parse_with_uninit_headers(buf, headers)? else {
        return Ok(None);
    };
    if has_bare_lf(&buf[..len]) {
        return Err(Error::NewLine);
    }
    // A complete request has all of them.
    let (method, target) = (request.method.unwrap(), request.path.unwrap());
    if !target.is_ascii() {
        return Err(Error::Token);
    }
    let http10 = request.version == Some(0);
    Ok(Some(Head {
        method,
        target,
        http10,
        body: check_headers(http10, request.headers)?,
        headers: request.headers,
        len,
    }))
}

/// True if a line in `buf`, which is not empty, ends with LF alone. `httparse` allows that.
pub(crate) fn has_bare_lf(buf: &[u8]) -> bool {
    // No early exit and no `&&`, so that the compiler can check many bytes per instruction. For
    // the 670 bytes of a browser that takes 17 ns; with `&&` it took 416, with `memchr` 89.
    let bare_lf = |bad, (&a, &b): (&u8, &u8)| bad | ((a != b'\r') & (b == b'\n'));
    buf[0] == b'\n' || buf.iter().zip(&buf[1..]).fold(false, bare_lf)
}

/// Finds the body, and refuses what another server may understand differently.
///
/// Stricter than RFC 9112 where that is simpler: a repeated `Content-Length` is refused even if
/// the values agree, and `chunked` is the only transfer coding.
fn check_headers(http10: bool, headers: &[Header]) -> Result<Body, Error> {
    let (mut host, mut length, mut chunked) = (false, None, false);
    for &Header { name, value } in headers {
        let valid = if name.eq_ignore_ascii_case("host") {
            !mem::replace(&mut host, true) && value.iter().all(|&b| is_host_byte(b))
        } else if name.eq_ignore_ascii_case("content-length") {
            length.replace(parse_length(value)?).is_none()
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            !mem::replace(&mut chunked, true) && value.eq_ignore_ascii_case(b"chunked")
        } else {
            true
        };
        if !valid {
            return Err(Error::HeaderValue);
        }
    }
    match (length, chunked) {
        _ if !host && !http10 => Err(Error::HeaderName),
        (None, true) if !http10 => Ok(Body::Chunked),
        // Both headers, or chunks in HTTP/1.0, which does not have them.
        (_, true) => Err(Error::HeaderValue),
        (length, false) => Ok(Body::Length(length.unwrap_or(0))),
    }
}

fn parse_length(value: &[u8]) -> Result<u64, Error> {
    // `parse` alone would also accept `+5`. It refuses an empty value and an overflow.
    let digits = str::from_utf8(value).ok();
    let digits = digits.filter(|v| v.bytes().all(|b| b.is_ascii_digit()));
    digits
        .and_then(|v| v.parse().ok())
        .ok_or(Error::HeaderValue)
}

/// True for what a host and port may contain (RFC 3986 section 3.2.2). So no `/`, `@` or
/// space, which could make a proxy see another host than we do.
fn is_host_byte(b: u8) -> bool {
    // Not `contains` on a list, which took 41 ns more per request, nor `matches!` alone: 9 ns.
    const TABLE: [bool; 256] = {
        let mut table = [false; 256];
        let mut b = 0;
        while b < table.len() {
            table[b] = matches!(b as u8, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9'
                | b'-' | b'.' | b'_' | b'~' | b'%' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')'
                | b'*' | b'+' | b',' | b';' | b'=' | b':' | b'[' | b']');
            b += 1;
        }
        table
    };
    TABLE[usize::from(b)]
}

impl<'b> Head<'_, 'b> {
    /// The values of every header called `name`, in any case.
    fn values(&self, name: &str) -> impl Iterator<Item = &'b [u8]> {
        let headers = self.headers.iter();
        headers
            .filter(move |h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value)
    }

    /// The parts of every header called `name`, whose value is a list separated by commas.
    fn list(&self, name: &str) -> impl Iterator<Item = &'b [u8]> {
        let values = self.values(name);
        values.flat_map(|v| v.split(|&b| b == b',').map(<[u8]>::trim_ascii))
    }

    /// True if the client wants to send more requests on this connection.
    ///
    /// The default is yes for HTTP/1.1 and no for HTTP/1.0; `close` wins over `keep-alive`.
    pub fn keep_alive(&self) -> bool {
        let mut keep = !self.http10;
        for option in self.list("connection") {
            if option.eq_ignore_ascii_case(b"close") {
                return false;
            }
            keep |= option.eq_ignore_ascii_case(b"keep-alive");
        }
        keep
    }

    /// True if the client waits for [`CONTINUE`](crate::CONTINUE) before it sends the body.
    /// Other expectations are ignored, and so is this one in HTTP/1.0 (RFC 9110 section 10.1.1).
    pub fn expects_continue(&self) -> bool {
        !self.http10
            && self
                .list("expect")
                .any(|v| v.eq_ignore_ascii_case(b"100-continue"))
    }
}

/// Unit tests: what we refuse although `httparse` may not, and what the headers mean.
#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `check` on a parsed request made of `line` and `headers`.
    fn with_head<T>(line: &str, headers: &str, check: impl Fn(&Head) -> T) -> T {
        let buf = format!("{line}\r\n{headers}\r\n");
        let mut room = [const { MaybeUninit::uninit() }; 8];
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
    fn host_bytes() {
        for b in 0..=u8::MAX {
            let expected = b.is_ascii_alphanumeric() || b"-._~%!$&'()*+,;=:[]".contains(&b);
            assert_eq!(is_host_byte(b), expected, "{b}");
        }
    }

    #[test]
    fn smuggling_tricks_are_refused() {
        // Each has a `Host`, so that a missing one is never the reason.
        for buf in [
            &b"GET / HTTP/1.1\nHost: a\r\nA: b\r\n\r\n"[..],
            b"GET / HTTP/1.1\r\nHost: a\r\nA: b\nC: d\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: a\r\nA: b\r\n\n",
            b"\nGET / HTTP/1.1\r\nHost: a\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: a\r\nA: b\rC: d\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: a\r\nA : b\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: a\r\nA: b\r\n c\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: a\r\nA: b\0\r\n\r\n",
            b"GET  / HTTP/1.1\r\nHost: a\r\n\r\n",
            b"GET /\xc4\x91 HTTP/1.1\r\nHost: a\r\n\r\n",
        ] {
            let result = parse_head(buf, &mut [const { MaybeUninit::uninit() }; 8])
                .map(|head| head.is_some());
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
            let headers = &format!("Host: a\r\n{headers}");
            let keep = |line| with_head(line, headers, |head| head.keep_alive());
            assert_eq!(keep("GET / HTTP/1.1"), http11, "1.1 {headers:?}");
            assert_eq!(keep("GET / HTTP/1.0"), http10, "1.0 {headers:?}");
        }
    }

    #[test]
    fn expects_continue() {
        for (line, headers, expected) in [
            ("GET / HTTP/1.1", "Host: a\r\n", false),
            (
                "GET / HTTP/1.1",
                "Host: a\r\nEXPECT: 100-Continue\r\n",
                true,
            ),
            ("GET / HTTP/1.1", "Host: a\r\nExpect: 200-ok\r\n", false),
            (
                "GET / HTTP/1.1",
                "Host: a\r\nExpect: x , 100-continue\r\n",
                true,
            ),
            ("GET / HTTP/1.0", "Expect: 100-continue\r\n", false),
        ] {
            let expects = with_head(line, headers, |head| head.expects_continue());
            assert_eq!(expects, expected, "{line} {headers:?}");
        }
    }

    /// The body announced by `headers`, or `None` if the request is refused.
    fn body(version: &str, headers: &str) -> Option<Body> {
        let buf = format!("POST / HTTP/{version}\r\n{headers}\r\n");
        let mut room = [const { MaybeUninit::uninit() }; 8];
        let head = parse_head(buf.as_bytes(), &mut room).ok()?;
        Some(head.expect("complete").body)
    }

    #[test]
    fn finds_the_body() {
        for (headers, expected) in [
            ("", Some(Body::Length(0))),
            ("Content-Length: 0\r\n", Some(Body::Length(0))),
            ("content-length: \t005 \r\n", Some(Body::Length(5))),
            (
                "Content-Length: 18446744073709551615\r\n",
                Some(Body::Length(u64::MAX)),
            ),
            ("Content-Length: 18446744073709551616\r\n", None),
            ("Content-Length:\r\n", None),
            ("Content-Length: +5\r\n", None),
            ("Content-Length: -5\r\n", None),
            ("Content-Length: 0x5\r\n", None),
            ("Content-Length: 5 5\r\n", None),
            ("Content-Length: 5, 5\r\n", None),
            ("Content-Length: 5\r\nContent-Length: 5\r\n", None),
            ("Content-Length: 0\r\nContent-Length: 5\r\n", None),
            ("Transfer-Encoding: chunked\r\n", Some(Body::Chunked)),
            ("transfer-encoding: CHUNKED\r\n", Some(Body::Chunked)),
            ("Transfer-Encoding:\r\n", None),
            ("Transfer-Encoding: xchunked\r\n", None),
            ("Transfer-Encoding: identity\r\n", None),
            ("Transfer-Encoding: gzip, chunked\r\n", None),
            ("Transfer-Encoding: chunked, gzip\r\n", None),
            (
                "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n",
                None,
            ),
            ("Transfer-Encoding: chunked\r\nContent-Length: 5\r\n", None),
            ("Content-Length: 0\r\nTransfer-Encoding: chunked\r\n", None),
        ] {
            let headers = format!("Host: a\r\n{headers}");
            assert_eq!(body("1.1", &headers), expected, "{headers:?}");
        }
        assert_eq!(body("1.0", "Content-Length: 5\r\n"), Some(Body::Length(5)));
        assert_eq!(body("1.0", "Transfer-Encoding: chunked\r\n"), None);
    }

    #[test]
    fn host() {
        for (headers, http11, http10) in [
            ("", false, true),
            ("Host:\r\n", true, true), // allowed for a target without a host
            ("hOST: a.b-c:80\r\n", true, true),
            ("Host: [::1]:80\r\n", true, true),
            ("Host: a\r\nHost: a\r\n", false, false),
            ("Host: a b\r\n", false, false),
            ("Host: a/b\r\n", false, false),
            ("Host: a@b\r\n", false, false),
            ("Host: \u{111}\r\n", false, false),
        ] {
            assert_eq!(body("1.1", headers).is_some(), http11, "1.1 {headers:?}");
            assert_eq!(body("1.0", headers).is_some(), http10, "1.0 {headers:?}");
        }
    }
}
