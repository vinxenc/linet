use std::fmt::NumBuffer;

use linet_core::{HeaderName, HeaderValue, StatusCode};

/// Tells the client to send the body. The answer to the request still follows.
pub const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";

/// Everything of a response before its body.
#[derive(Clone, Debug)]
pub struct ResponseHead<'a> {
    pub status: StatusCode,
    /// The current time in the format of RFC 9110 section 5.6.7.
    pub date: &'a [u8],
    /// `None` leaves it out, for when `headers` has one. Must not hold a CR or LF: it would let
    /// the text start a header or response of its own.
    pub content_type: Option<&'a str>,
    /// Length of the body. In an answer to `HEAD`, of the body that `GET` would get. `None` if
    /// the status does not allow a body.
    pub content_length: Option<usize>,
    /// Value of the `Connection` header; `None` leaves it out.
    pub connection: Option<&'a str>,
    /// More headers, in this order. Must not hold one that is also set by a field, or
    /// `Transfer-Encoding`: two answers about where the body ends are a way to smuggle one in.
    pub headers: &'a [(HeaderName, HeaderValue)],
}

impl ResponseHead<'_> {
    /// Appends the head, including the empty line that ends it. The body goes right after.
    ///
    /// Always says HTTP/1.1, also to an HTTP/1.0 client: it is the version of the server
    /// (RFC 9110 section 6.2).
    pub fn write_to(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"HTTP/1.1 ");
        out.extend_from_slice(self.status.as_str().as_bytes());
        out.push(b' ');
        out.extend_from_slice(
            self.status
                .canonical_reason()
                .unwrap_or_default()
                .as_bytes(),
        );
        out.extend_from_slice(b"\r\nDate: ");
        out.extend_from_slice(self.date);
        if let Some(content_type) = self.content_type {
            debug_assert!(!content_type.contains(['\r', '\n']));
            out.extend_from_slice(b"\r\nContent-Type: ");
            out.extend_from_slice(content_type.as_bytes());
        }
        if let Some(length) = self.content_length {
            out.extend_from_slice(b"\r\nContent-Length: ");
            // Not `write!`: it took 20 ns, and in some builds 37 more, depending on the code around
            // it.
            out.extend_from_slice(length.format_into(&mut NumBuffer::new()).as_bytes());
        }
        if let Some(connection) = self.connection {
            out.extend_from_slice(b"\r\nConnection: ");
            out.extend_from_slice(connection.as_bytes());
        }
        for (name, value) in self.headers {
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(name.as_str().as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
        }
        out.extend_from_slice(b"\r\n\r\n");
    }
}

#[cfg(test)]
mod tests {
    use linet_core::header::{LOCATION, SET_COOKIE};

    use super::*;

    #[test]
    fn exact_bytes() {
        let mut head = ResponseHead {
            status: StatusCode::OK,
            date: b"Sun, 06 Nov 1994 08:49:37 GMT",
            content_type: Some("text/plain"),
            content_length: Some(1234),
            connection: None,
            headers: &[],
        };
        let mut out = b"before".to_vec(); // appends, so that pipelined answers can share it
        head.write_to(&mut out);
        let expected = "beforeHTTP/1.1 200 OK\r\n\
            Date: Sun, 06 Nov 1994 08:49:37 GMT\r\n\
            Content-Type: text/plain\r\n\
            Content-Length: 1234\r\n\r\n";
        assert_eq!(str::from_utf8(&out).unwrap(), expected);

        head.status = StatusCode::BAD_REQUEST;
        head.content_length = Some(0);
        head.connection = Some("close");
        out.clear();
        head.write_to(&mut out);
        let out = str::from_utf8(&out).unwrap();
        assert!(out.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{out}");
        assert!(
            out.ends_with("Content-Length: 0\r\nConnection: close\r\n\r\n"),
            "{out}"
        );
    }

    #[test]
    fn more_headers() {
        let headers = [(SET_COOKIE, "a=1"), (LOCATION, "/b"), (SET_COOKIE, "c=2")];
        let head = ResponseHead {
            status: StatusCode::FOUND,
            date: b"now",
            content_type: None,
            content_length: Some(0),
            connection: Some("close"),
            headers: &headers.map(|(name, value)| (name, HeaderValue::from_static(value))),
        };
        let mut out = Vec::new();
        head.write_to(&mut out);
        let expected = "HTTP/1.1 302 Found\r\nDate: now\r\nContent-Length: 0\r\n\
            Connection: close\r\nset-cookie: a=1\r\nlocation: /b\r\nset-cookie: c=2\r\n\r\n";
        assert_eq!(str::from_utf8(&out).unwrap(), expected);
    }
}
