use std::io::Write;

use linet_http::StatusCode;

/// Tells the client to send the body. The answer to the request still follows.
pub const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";

/// Everything of a response before its body.
#[derive(Clone, Debug)]
pub struct ResponseHead<'a> {
    pub status: StatusCode,
    /// The current time in the format of RFC 9110 section 5.6.7.
    pub date: &'a [u8],
    /// Must not hold a CR or LF: it would let the text start a header or response of its own.
    pub content_type: &'a str,
    /// Length of the body. In an answer to `HEAD`, of the body that `GET` would get. `None` if
    /// the status does not allow a body.
    pub content_length: Option<usize>,
    /// Value of the `Connection` header; `None` leaves it out.
    pub connection: Option<&'a str>,
}

impl ResponseHead<'_> {
    /// Appends the head, including the empty line that ends it. The body goes right after.
    ///
    /// Always says HTTP/1.1, also to an HTTP/1.0 client: it is the version of the server
    /// (RFC 9110 section 6.2).
    pub fn write_to(&self, out: &mut Vec<u8>) {
        debug_assert!(!self.content_type.contains(['\r', '\n']));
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
        out.extend_from_slice(b"\r\nContent-Type: ");
        out.extend_from_slice(self.content_type.as_bytes());
        if let Some(length) = self.content_length {
            write!(out, "\r\nContent-Length: {length}").expect("writing to a Vec cannot fail");
        }
        if let Some(connection) = self.connection {
            out.extend_from_slice(b"\r\nConnection: ");
            out.extend_from_slice(connection.as_bytes());
        }
        out.extend_from_slice(b"\r\n\r\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_bytes() {
        let mut head = ResponseHead {
            status: StatusCode::OK,
            date: b"Sun, 06 Nov 1994 08:49:37 GMT",
            content_type: "text/plain",
            content_length: Some(1234),
            connection: None,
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
}
