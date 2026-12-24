use std::ops::Range;

use memchr::memchr;

use crate::request_line::{find_end, is_token_byte};
use crate::{ParseError, RequestLine, Version, parse_request_line};

/// One header line. The ranges are offsets into the buffer that was parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    /// As sent: compare it without regard to case.
    pub name: Range<usize>,
    /// Without the spaces and tabs around it. May be empty, and may hold non-ASCII bytes.
    pub value: Range<usize>,
}

impl Header {
    /// Fills the array handed to [`parse_head`].
    pub const EMPTY: Self = Self {
        name: 0..0,
        value: 0..0,
    };
}

/// A parsed request head: the request line and the headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head<'h> {
    pub line: RequestLine,
    /// In the order they were sent; a name may appear more than once.
    pub headers: &'h [Header],
    /// Bytes used, including the empty line: the body or the next request starts here.
    pub len: usize,
}

/// Parses the request line and all headers at the start of `buf`.
///
/// `headers` is the room for the result, usually an array on the stack; a request with more
/// headers than that is refused. `Ok(None)` means valid so far but incomplete, as for
/// [`parse_request_line`]: more bytes never change an error into something else. A bad header
/// value is refused once its line has ended.
///
/// Checks only the syntax: what the headers say (`Host`, `Content-Length`, ...) is not looked
/// at. As strict as the request line: no space before the colon, no folded lines, no bare LF.
pub fn parse_head<'h>(
    buf: &[u8],
    headers: &'h mut [Header],
) -> Result<Option<Head<'h>>, ParseError> {
    let Some(line) = parse_request_line(buf)? else {
        return Ok(None);
    };
    let mut pos = line.len;
    let mut count = 0;
    while !buf[pos..].starts_with(b"\r\n") {
        let Some((header, next)) = parse_header(buf, pos)? else {
            return Ok(None);
        };
        *headers.get_mut(count).ok_or(ParseError::TooManyHeaders)? = header;
        count += 1;
        pos = next;
    }
    Ok(Some(Head {
        line,
        headers: &headers[..count],
        len: pos + 2,
    }))
}

/// Parses the header line at `start`. Also returns where the next line starts.
fn parse_header(buf: &[u8], start: usize) -> Result<Option<(Header, usize)>, ParseError> {
    if buf[start..] == *b"\r" {
        return Ok(None); // half of the empty line that ends the head
    }
    let Some(name_end) = find_end(buf, start, is_token_byte) else {
        return Ok(None);
    };
    if name_end == start || buf[name_end] != b':' {
        return Err(ParseError::HeaderName);
    }

    let value_start = name_end + 1;
    // Finding the end first, then checking all bytes at once, is several times faster than
    // looking for the first bad byte (docs/adr/0001-memchr.md).
    let Some(line_len) = memchr(b'\n', &buf[value_start..]) else {
        return Ok(None);
    };
    let next = value_start + line_len + 1;
    let Some(line) = buf[value_start..next].strip_suffix(b"\r\n") else {
        return Err(ParseError::HeaderValue);
    };
    // No early exit, so that the compiler can check many bytes per instruction.
    if !line.iter().fold(true, |ok, &b| ok & is_value_byte(b)) {
        return Err(ParseError::HeaderValue);
    }

    let is_text = |&b: &u8| b != b' ' && b != b'\t';
    let value = match (
        line.iter().position(is_text),
        line.iter().rposition(is_text),
    ) {
        (Some(first), Some(last)) => value_start + first..value_start + last + 1,
        _ => value_start..value_start,
    };
    let name = start..name_end;
    Ok(Some((Header { name, value }, next)))
}

/// Visible ASCII, space, tab and `obs-text` (0x80 and up): RFC 9110 section 5.5.
fn is_value_byte(b: u8) -> bool {
    (b >= b' ' && b != 0x7f) || b == b'\t'
}

/// What the headers mean. `buf` is always the buffer that was parsed.
impl Head<'_> {
    /// The values of every header called `name`, in any case.
    pub fn values<'a>(&'a self, buf: &'a [u8], name: &str) -> impl Iterator<Item = &'a [u8]> {
        self.headers
            .iter()
            .filter(move |h| buf[h.name.clone()].eq_ignore_ascii_case(name.as_bytes()))
            .map(|h| &buf[h.value.clone()])
    }

    /// True if the client wants to send more requests on this connection.
    ///
    /// The default is yes for HTTP/1.1 and no for HTTP/1.0; `close` wins over `keep-alive`.
    pub fn keep_alive(&self, buf: &[u8]) -> bool {
        let mut keep = self.line.version == Version::Http11;
        for value in self.values(buf, "connection") {
            for option in value.split(|&b| b == b',') {
                let option = option.trim_ascii();
                if option.eq_ignore_ascii_case(b"close") {
                    return false;
                }
                keep |= option.eq_ignore_ascii_case(b"keep-alive");
            }
        }
        keep
    }

    /// True if bytes of a body may follow the head, or if that is not clear.
    ///
    /// Reading a body as the next request would let a client smuggle one past a proxy, so
    /// only a missing `Content-Length`, or one that is plainly zero, counts as no body.
    pub fn has_body(&self, buf: &[u8]) -> bool {
        self.values(buf, "transfer-encoding").next().is_some()
            || self
                .values(buf, "content-length")
                .any(|v| v.is_empty() || v.iter().any(|&b| b != b'0'))
    }
}

/// Unit tests: which header lines are accepted, and what the headers mean.
#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `check` on a parsed request made of `line` and `headers`.
    fn with_head<T>(line: &str, headers: &str, check: impl Fn(&[u8], &Head) -> T) -> T {
        let buf = format!("{line}\r\n{headers}\r\n");
        let mut room = [Header::EMPTY; 8];
        let head = parse_head(buf.as_bytes(), &mut room).unwrap().unwrap();
        assert_eq!(head.len, buf.len());
        check(buf.as_bytes(), &head)
    }

    /// The headers as text; bytes that are not UTF-8 are replaced.
    fn pairs(headers: &str) -> Vec<(String, String)> {
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        with_head("GET / HTTP/1.1", headers, |buf, head| {
            let pair = |h: &Header| (text(&buf[h.name.clone()]), text(&buf[h.value.clone()]));
            head.headers.iter().map(pair).collect()
        })
    }

    fn error(header: &[u8]) -> ParseError {
        let buf = [b"GET / HTTP/1.1\r\n", header].concat();
        parse_head(&buf, &mut [Header::EMPTY; 8]).expect_err("the header must be refused")
    }

    #[test]
    fn splits_headers_and_trims_values() {
        assert_eq!(pairs(""), []);
        let got = pairs("Host: a\r\nX-Empty:\r\nx-blank: \t \r\nX:\t a b\tc \t\r\nU: \u{111}\r\n");
        let want = [
            ("Host", "a"),
            ("X-Empty", ""),
            ("x-blank", ""),
            ("X", "a b\tc"),
            ("U", "\u{111}"),
        ];
        assert_eq!(got, want.map(|(n, v)| (n.to_owned(), v.to_owned())));
    }

    #[test]
    fn every_strict_prefix_is_incomplete() {
        let full = b"\r\nGET /a HTTP/1.1\r\nHost: a\r\nEmpty:\r\nX: b c \r\n\r\n";
        for n in 0..full.len() {
            let mut room = [Header::EMPTY; 3];
            assert_eq!(parse_head(&full[..n], &mut room), Ok(None), "{n} bytes");
        }
        let mut room = [Header::EMPTY; 3];
        let head = parse_head(full, &mut room).unwrap().unwrap();
        assert_eq!((head.headers.len(), head.len), (3, full.len()));
    }

    #[test]
    fn bad_names() {
        for header in [
            &b": a\r\n"[..],
            b"Host : a\r\n",
            b" Host: a\r\n",
            b"Host\r\n",
            b"Ho(st: a\r\n",
            b"H\xc3\xb4st: a\r\n",
            b"\n",             // a bare LF does not end the head
            b"\rX",            // nor does a bare CR
            b"A: b\r\n c\r\n", // obs-fold
            b"A: b\r\n\tc\r\n",
        ] {
            assert_eq!(error(header), ParseError::HeaderName, "{header:?}");
        }
    }

    #[test]
    fn bad_values() {
        for header in [
            &b"A: b\nC: d\r\n"[..],
            b"A: b\rC: d\r\n",
            b"A: b\0\r\n",
            b"A: \x1b\r\n",
            b"A: \x7f\r\n",
        ] {
            assert_eq!(error(header), ParseError::HeaderValue, "{header:?}");
        }
    }

    #[test]
    fn more_headers_than_room() {
        let buf = b"GET / HTTP/1.1\r\nA: 1\r\nB: 2\r\n\r\n";
        let mut room = [Header::EMPTY; 2];
        assert!(parse_head(buf, &mut room).is_ok());
        let result = parse_head(buf, &mut room[..1]);
        assert_eq!(result, Err(ParseError::TooManyHeaders));
    }

    #[test]
    fn a_bad_request_line_is_refused() {
        let result = parse_head(b"GET / HTTP/2.0\r\n\r\n", &mut []);
        assert_eq!(result, Err(ParseError::UnsupportedVersion));
    }

    #[test]
    fn keep_alive() {
        let keep = |line, headers| with_head(line, headers, |buf, head| head.keep_alive(buf));
        for (headers, http11, http10) in [
            ("", true, false),
            ("Connection: close\r\n", false, false),
            ("Connection: keep-alive\r\n", true, true),
            ("cONNECTION: Keep-Alive\r\n", true, true),
            ("Connection: upgrade , CLOSE\r\n", false, false),
            ("Connection: close, keep-alive\r\n", false, false),
            (
                "Connection: keep-alive\r\nConnection: close\r\n",
                false,
                false,
            ),
            ("Connection: closed\r\n", true, false), // not the same word
            ("Connection:\r\n", true, false),
        ] {
            assert_eq!(keep("GET / HTTP/1.1", headers), http11, "1.1 {headers:?}");
            assert_eq!(keep("GET / HTTP/1.0", headers), http10, "1.0 {headers:?}");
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
            ("Content-Length: +0\r\n", true),
            ("Transfer-Encoding: chunked\r\n", true),
            ("Transfer-Encoding:\r\n", true),
        ] {
            let got = with_head("POST / HTTP/1.1", headers, |buf, head| head.has_body(buf));
            assert_eq!(got, expected, "{headers:?}");
        }
    }
}
