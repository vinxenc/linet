//! The properties every input must satisfy. Shared by the proptest suite and the fuzz target.

use linet_h1::{Head, Header, ParseError, Version, parse_head};

const MAX_HEADERS: usize = 32;

/// Panics if `parse_head` breaks a promise on `data`.
pub fn check_head(data: &[u8]) {
    let mut room = [Header::EMPTY; MAX_HEADERS];
    let whole = parse_head(data, &mut room);
    same_for_every_split(data, &whole);
    agrees_with_httparse(data, &whole);
}

/// Fed piece by piece, the outcome is the one of the whole input, and it never changes.
fn same_for_every_split(data: &[u8], whole: &Result<Option<Head>, ParseError>) {
    for n in 0..data.len() {
        let mut room = [Header::EMPTY; MAX_HEADERS];
        match parse_head(&data[..n], &mut room) {
            Ok(None) => {
                if let Ok(Some(head)) = whole {
                    assert!(n < head.len, "complete after {n} bytes, but not reported");
                }
            }
            decided => assert_eq!(&decided, whole, "after {n} bytes"),
        }
    }
}

/// Whatever we accept, `httparse` reads in the same way. What only `httparse` accepts must be
/// one of the cases we refuse on purpose.
fn agrees_with_httparse(data: &[u8], ours: &Result<Option<Head>, ParseError>) {
    let mut room = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut theirs = httparse::Request::new(&mut room);
    let status = theirs.parse(data);

    let Ok(Some(head)) = ours else {
        if let Ok(httparse::Status::Complete(n)) = status {
            let text = &data[..n];
            let target = theirs.path.unwrap();
            assert!(
                has_bare_lf(text) || text.starts_with(b"\r\n\r\n") || !target.is_ascii(),
                "only httparse accepts {:?}, we say {ours:?}",
                text.escape_ascii().to_string()
            );
        }
        return;
    };

    let version = &data[head.line.target.end + 1..][..8];
    if version > &b"HTTP/1.1"[..] {
        assert_eq!(status, Err(httparse::Error::Version)); // it knows only 1.0 and 1.1
        return;
    }
    assert_eq!(status, Ok(httparse::Status::Complete(head.len)));
    let method = &data[head.line.method.clone()];
    assert_eq!(method, theirs.method.unwrap().as_bytes());
    let target = &data[head.line.target.clone()];
    assert_eq!(target, theirs.path.unwrap().as_bytes());
    let minor = u8::from(head.line.version == Version::Http11);
    assert_eq!(Some(minor), theirs.version);
    let ours = head.headers.iter().map(|h| {
        let (name, value) = (&data[h.name.clone()], &data[h.value.clone()]);
        (name, value)
    });
    let theirs = theirs.headers.iter().map(|h| (h.name.as_bytes(), h.value));
    assert!(ours.eq(theirs), "headers differ");
}

fn has_bare_lf(text: &[u8]) -> bool {
    text.starts_with(b"\n") || text.windows(2).any(|w| w[1] == b'\n' && w[0] != b'\r')
}
