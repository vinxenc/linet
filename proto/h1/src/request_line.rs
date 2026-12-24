use std::ops::Range;

/// HTTP version of a request, as far as HTTP/1 semantics care.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    Http10,
    /// Also any later `HTTP/1.x`: RFC 9110 section 2.5 says to treat it as the highest
    /// minor version we support.
    Http11,
}

/// Why a request head was refused. The connection cannot be reused after any of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// The method is empty, or has a byte that is not allowed in a token.
    Method,
    /// The target is empty, or has a space, a control character or a non-ASCII byte.
    Target,
    /// Not `HTTP/<digit>.<digit>` followed by CRLF.
    Version,
    /// Well formed, but not HTTP/1.x (answered with 505, not 400).
    UnsupportedVersion,
    /// A header name is empty, has a byte that is not allowed in a token, or is not followed
    /// by a colon at once. Also a folded line (it starts with a space).
    HeaderName,
    /// A header value has a control character, or does not end with CRLF.
    HeaderValue,
    /// More headers than the caller has room for (answered with 431, not 400).
    TooManyHeaders,
}

/// A parsed request line. The ranges are offsets into the buffer that was parsed, so this
/// borrows nothing and stays valid when the bytes are copied elsewhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestLine {
    /// Case-sensitive. Unknown methods are valid here; refusing them is up to the router.
    pub method: Range<usize>,
    /// Raw target, not percent-decoded; its form (`/path`, `*`, ...) is not checked.
    pub target: Range<usize>,
    pub version: Version,
    /// Bytes used, including the final CRLF: the headers start here.
    pub len: usize,
}

/// `d` stands for any digit.
const VERSION_PATTERN: &[u8; 10] = b"HTTP/d.d\r\n";

/// Parses the request line at the start of `buf`, e.g. `GET /posts HTTP/1.1\r\n`.
///
/// `Ok(None)` means the line is valid so far but incomplete: call again with the same bytes
/// and more after them. A bad byte is refused at once, without waiting for the line to end.
///
/// Stricter than RFC 9112 requires, because a proxy in front may read a lenient case
/// differently (request smuggling): exactly one space between parts, and no bare LF.
/// There is no length limit here; the caller must cap how much it buffers.
// ponytail: starts over on every call, so a client sending byte by byte costs O(n^2) in the
// line length; keep the scan position in the connection if profiling shows it.
pub fn parse_request_line(buf: &[u8]) -> Result<Option<RequestLine>, ParseError> {
    if buf == b"\r" {
        return Ok(None);
    }
    // Some old clients send an extra CRLF after a body: RFC 9112 section 2.2 says to skip it.
    let method_start = if buf.starts_with(b"\r\n") { 2 } else { 0 };

    let Some(method_end) = find_end(buf, method_start, is_token_byte) else {
        return Ok(None);
    };
    if method_end == method_start || buf[method_end] != b' ' {
        return Err(ParseError::Method);
    }

    let target_start = method_end + 1;
    let Some(target_end) = find_end(buf, target_start, |b| b.is_ascii_graphic()) else {
        return Ok(None);
    };
    if target_end == target_start || buf[target_end] != b' ' {
        return Err(ParseError::Target);
    }

    let version_start = target_end + 1;
    let rest = &buf[version_start..];
    let matches = |(&b, &p): (&u8, &u8)| match p {
        b'd' => b.is_ascii_digit(),
        _ => b == p,
    };
    if !rest.iter().zip(VERSION_PATTERN).all(matches) {
        return Err(ParseError::Version);
    }
    if rest.len() < VERSION_PATTERN.len() {
        return Ok(None);
    }
    let version = match (rest[5], rest[7]) {
        (b'1', b'0') => Version::Http10,
        (b'1', _) => Version::Http11,
        _ => return Err(ParseError::UnsupportedVersion),
    };

    Ok(Some(RequestLine {
        method: method_start..method_end,
        target: target_start..target_end,
        version,
        len: version_start + VERSION_PATTERN.len(),
    }))
}

/// Index of the first byte from `start` on that is not `allowed`; `None` if `buf` ends first.
pub(crate) fn find_end(buf: &[u8], start: usize, allowed: impl Fn(u8) -> bool) -> Option<usize> {
    let len = buf[start..].iter().position(|&b| !allowed(b))?;
    Some(start + len)
}

/// `tchar` of RFC 9110 section 5.6.2.
pub(crate) fn is_token_byte(b: u8) -> bool {
    TOKEN_BYTES[usize::from(b)]
}

/// A table, because this runs for every byte of every header name.
const TOKEN_BYTES: [bool; 256] = {
    let mut table = [false; 256];
    let mut b = 0u8;
    while b < 128 {
        table[b as usize] = b.is_ascii_alphanumeric();
        b += 1;
    }
    let mut marks: &[u8] = b"!#$%&'*+-.^_`|~";
    while let [mark, rest @ ..] = marks {
        table[*mark as usize] = true;
        marks = rest;
    }
    table
};

/// Unit tests: which bytes are accepted, and which error each bad line gives.
#[cfg(test)]
mod tests {
    use super::*;

    fn error(line: &[u8]) -> ParseError {
        parse_request_line(line).expect_err("the line must be refused")
    }

    fn version(line: &[u8]) -> Version {
        parse_request_line(line).unwrap().unwrap().version
    }

    #[test]
    fn splits_the_line_into_offsets() {
        let line = parse_request_line(b"GET /a?b=1 HTTP/1.1\r\n");
        let expected = RequestLine {
            method: 0..3,
            target: 4..10,
            version: Version::Http11,
            len: 21,
        };
        assert_eq!(line, Ok(Some(expected)));
    }

    #[test]
    fn every_strict_prefix_is_incomplete() {
        for full in [&b"GET / HTTP/1.1\r\n"[..], b"\r\nGET / HTTP/1.1\r\n"] {
            for n in 0..full.len() {
                assert_eq!(parse_request_line(&full[..n]), Ok(None), "{n} bytes");
            }
            let line = parse_request_line(full).unwrap().unwrap();
            assert_eq!(line.len, full.len());
        }
    }

    #[test]
    fn unknown_methods_are_valid() {
        let line = parse_request_line(b"M-SEARCH * HTTP/1.1\r\n");
        assert_eq!(line.unwrap().unwrap().method, 0..8);
    }

    #[test]
    fn token_bytes() {
        for b in 0..=u8::MAX {
            let allowed = b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
            assert_eq!(is_token_byte(b), allowed, "{b:#x}");
        }
    }

    #[test]
    fn bad_method() {
        for line in [
            &b" / HTTP/1.1\r\n"[..],
            b"GE(T / HTTP/1.1\r\n",
            b"GET\t/ HTTP/1.1\r\n",
            b"\r\n\r\nGET / HTTP/1.1\r\n", // only one empty line is skipped
            b"\nGET / HTTP/1.1\r\n",
            b"\x16\x03\x01", // a TLS client on a plaintext port: refused at the first byte
        ] {
            assert_eq!(error(line), ParseError::Method, "{line:?}");
        }
    }

    #[test]
    fn bad_target() {
        for line in [
            &b"GET  / HTTP/1.1\r\n"[..],
            b"GET /\r\n", // HTTP/0.9
            b"GET /\t HTTP/1.1\r\n",
            b"GET /\0 HTTP/1.1\r\n",
            b"GET /\x7f HTTP/1.1\r\n",
            b"GET /\xc4\x91 HTTP/1.1\r\n", // UTF-8 must be percent-encoded
        ] {
            assert_eq!(error(line), ParseError::Target, "{line:?}");
        }
    }

    #[test]
    fn bad_version() {
        for line in [
            &b"GET /  HTTP/1.1\r\n"[..],
            b"GET / http/1.1\r\n",
            b"GET / HTTP/1.d\r\n", // the pattern's placeholder is not a digit
            b"GET / HTTP/1.10\r\n",
            b"GET / HTTP/1.1 \r\n",
            b"GET / HTTP/1.1\n",
            b"GET / HTTP/1.1\rX",
        ] {
            assert_eq!(error(line), ParseError::Version, "{line:?}");
        }
    }

    #[test]
    fn versions() {
        assert_eq!(version(b"GET / HTTP/1.0\r\n"), Version::Http10);
        assert_eq!(version(b"GET / HTTP/1.1\r\n"), Version::Http11);
        assert_eq!(version(b"GET / HTTP/1.2\r\n"), Version::Http11);
        // How an HTTP/2 client with prior knowledge starts.
        let http2 = error(b"PRI * HTTP/2.0\r\n");
        assert_eq!(http2, ParseError::UnsupportedVersion);
    }
}
