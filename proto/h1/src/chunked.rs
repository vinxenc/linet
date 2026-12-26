use httparse::{EMPTY_HEADER, Status, parse_chunk_size, parse_headers};

use crate::head::has_bare_lf;

/// Limit for a line with a chunk size, and for all trailers, which are checked and dropped.
const MAX_LINES: usize = 4 * 1024;
/// Limit for the extensions of all chunks together, which count towards no other limit.
const MAX_EXTENSIONS: usize = 16 * 1024;
const MAX_TRAILER_COUNT: usize = 32;

/// Decodes one chunked body (RFC 9112 section 7.1) that arrives in pieces.
#[derive(Debug, Default)]
pub struct Chunked {
    next: Next,
    /// Bytes of chunk extensions so far.
    extensions: usize,
}

/// What the input starts with.
#[derive(Debug, Default)]
enum Next {
    /// The line with the size of a chunk.
    #[default]
    Size,
    /// This much of a chunk, and the CRLF after it.
    Data(usize),
    /// Header lines after the last chunk, up to an empty one.
    Trailers,
}

/// Why a chunked body is refused. Where it ends is then unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkedError {
    /// Not valid, or more extensions or trailers than anybody needs.
    Invalid,
    /// The body is longer than allowed.
    TooLarge,
}

impl Chunked {
    /// Decodes the start of `input` and appends the content to `body`, up to `max` bytes in it.
    ///
    /// Returns how many bytes were used, and whether the body is complete: the next request
    /// starts after them. If it is not, call again with the unused bytes (at most a few KiB)
    /// and more after them.
    ///
    /// The sizes and trailers are parsed by `httparse`, but as in [`parse_head`] lines must end
    /// with CRLF, and a size must have a digit: `httparse` reads an empty line as size 0. Spaces
    /// after the size are allowed, and other bytes in an extension are not checked.
    ///
    /// [`parse_head`]: crate::parse_head
    pub fn decode(
        &mut self,
        input: &[u8],
        body: &mut Vec<u8>,
        max: usize,
    ) -> Result<(usize, bool), ChunkedError> {
        let mut pos = 0;
        loop {
            let rest = &input[pos..];
            match self.next {
                Next::Size => {
                    // Never look past a limit: the outcome must not depend on how bytes arrive.
                    let line = &rest[..rest.len().min(MAX_LINES)];
                    if line.first().is_some_and(|b| !b.is_ascii_hexdigit()) {
                        return Err(ChunkedError::Invalid);
                    }
                    let (len, size) = match parse_chunk_size(line) {
                        Ok(Status::Complete(done)) => done,
                        Ok(Status::Partial) if line.len() < MAX_LINES => return Ok((pos, false)),
                        _ => return Err(ChunkedError::Invalid),
                    };
                    let line = &line[..len];
                    let digits = line.iter().take_while(|b| b.is_ascii_hexdigit()).count();
                    self.extensions += len - digits - 2; // without the CRLF
                    if has_bare_lf(line) || self.extensions > MAX_EXTENSIONS {
                        return Err(ChunkedError::Invalid);
                    }
                    pos += len;
                    self.next = match usize::try_from(size) {
                        Ok(0) => Next::Trailers,
                        Ok(size) if size <= max.saturating_sub(body.len()) => Next::Data(size),
                        _ => return Err(ChunkedError::TooLarge),
                    };
                }
                Next::Data(0) => {
                    if !b"\r\n".starts_with(&rest[..rest.len().min(2)]) {
                        return Err(ChunkedError::Invalid);
                    }
                    if rest.len() < 2 {
                        return Ok((pos, false));
                    }
                    pos += 2;
                    self.next = Next::Size;
                }
                Next::Data(size) => {
                    let data = &rest[..rest.len().min(size)];
                    if data.is_empty() {
                        return Ok((pos, false));
                    }
                    body.extend_from_slice(data);
                    pos += data.len();
                    self.next = Next::Data(size - data.len());
                }
                Next::Trailers => {
                    let lines = &rest[..rest.len().min(MAX_LINES)];
                    return match parse_headers(lines, &mut [EMPTY_HEADER; MAX_TRAILER_COUNT]) {
                        Ok(Status::Complete((len, _))) if !has_bare_lf(&lines[..len]) => {
                            Ok((pos + len, true))
                        }
                        Ok(Status::Partial) if lines.len() < MAX_LINES => Ok((pos, false)),
                        _ => Err(ChunkedError::Invalid),
                    };
                }
            }
        }
    }
}

/// Unit tests: valid bodies, and what is refused although `httparse` may accept it.
#[cfg(test)]
mod tests {
    use super::*;

    const MAX: usize = 20;

    /// Decodes a whole body: its content, and how many bytes of `input` it took.
    fn decode(input: &[u8]) -> Result<Option<(String, usize)>, ChunkedError> {
        let mut body = Vec::new();
        let (used, done) = Chunked::default().decode(input, &mut body, MAX)?;
        Ok(done.then(|| (String::from_utf8(body).unwrap(), used)))
    }

    #[test]
    fn valid_bodies() {
        for (input, content) in [
            ("0\r\n\r\n", ""),
            ("3\r\nabc\r\n0\r\n\r\n", "abc"),
            ("3\r\nabc\r\n002\r\n\r\n\r\n0\r\n\r\n", "abc\r\n"),
            (
                "a\r\n0123456789\r\nA\r\n0123456789\r\n0\r\n\r\n",
                "01234567890123456789",
            ),
            ("1;a=b;c=\"d\"\r\nx\r\n0 ;e\r\n\r\n", "x"),
            ("1 \t\r\nx\r\n0;\0\r\n\r\n", "x"),
            ("1\r\nx\r\n0\r\nA: b\r\nC:\r\n\r\n", "x"),
        ] {
            let expected = Ok(Some((content.to_owned(), input.len())));
            // What follows is not touched.
            assert_eq!(
                decode(format!("{input}GET /").as_bytes()),
                expected,
                "{input:?}"
            );
            for n in 0..input.len() {
                assert_eq!(
                    decode(&input.as_bytes()[..n]),
                    Ok(None),
                    "{n} bytes of {input:?}"
                );
            }
        }
    }

    #[test]
    fn invalid_bodies() {
        for input in [
            &b"\r\n"[..],
            b" 1\r\nx",
            b"+1\r\nx",
            b"-1\r\nx",
            b"0x1\r\nx",
            b"g\r\n",
            b";a\r\n",
            b"1 1\r\nx",
            b"1\nx",
            b"1\rx",
            b"1;a\nx\r\n", // some proxies end the line at the LF
            b"1;a\rx\r\n",
            b"00000000000000001\r\n", // more digits than a u64 has
            b"10000000000000000\r\n",
            b"1\r\nxy",
            b"1\r\nx\n",
            b"1\r\nx\ry",
            b"1\r\nx0\r\n\r\n",
            b"0\r\n\n",
            b"0\r\nA: b\n\r\n",
            b"0\r\nA : b\r\n\r\n",
            b"0\r\nA: b\r\n c\r\n\r\n",
            b"0\r\nGET / HTTP/1.1\r\n\r\n",
        ] {
            let text = input.escape_ascii();
            assert_eq!(decode(input), Err(ChunkedError::Invalid), "{text}");
        }
    }

    #[test]
    fn the_limit_counts_all_chunks() {
        for input in [
            "15\r\n",
            "14\r\n01234567890123456789\r\n1\r\n",
            "ffffffffffffffff\r\n",
            "1\r\nx\r\nffffffffffffffff\r\n",
        ] {
            let result = decode(input.as_bytes());
            assert_eq!(result, Err(ChunkedError::TooLarge), "{input:?}");
        }
    }

    #[test]
    fn what_is_dropped_is_limited_too() {
        let line = |n| format!("0;{}\r\n\r\n", "x".repeat(n));
        let trailer = |n| format!("0\r\nA:{}\r\n\r\n", "x".repeat(n));
        let trailers = |n| format!("0\r\n{}\r\n", "A: b\r\n".repeat(n));
        let extension = format!("1;{}\r\nx\r\n", "x".repeat(1019)); // 1020 bytes with the `;`
        let extensions = |n: usize| {
            let mut body = Vec::new();
            let input = extension.repeat(n) + "0\r\n\r\n";
            Chunked::default()
                .decode(input.as_bytes(), &mut body, MAX)
                .map(|(_, done)| done)
        };
        for (valid, invalid) in [
            (
                decode(line(MAX_LINES - 4).as_bytes()),
                decode(line(MAX_LINES - 3).as_bytes()),
            ),
            (
                decode(trailer(MAX_LINES - 6).as_bytes()),
                decode(trailer(MAX_LINES - 5).as_bytes()),
            ),
            (
                decode(trailers(MAX_TRAILER_COUNT).as_bytes()),
                decode(trailers(MAX_TRAILER_COUNT + 1).as_bytes()),
            ),
        ] {
            assert!(matches!(valid, Ok(Some(_))), "{valid:?}");
            assert_eq!(invalid, Err(ChunkedError::Invalid));
        }
        assert_eq!(extensions(16), Ok(true));
        assert_eq!(extensions(17), Err(ChunkedError::Invalid));
        // An endless line or trailer section is refused without its end.
        for start in ["1;", "0\r\nA: "] {
            let input = start.to_owned() + &"x".repeat(MAX_LINES);
            assert_eq!(decode(input.as_bytes()), Err(ChunkedError::Invalid));
        }
    }
}
