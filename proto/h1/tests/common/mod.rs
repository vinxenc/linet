//! The properties every input must satisfy. Shared by the proptest and the fuzz target.
#![allow(dead_code, reason = "each fuzz target uses only one of them")]

use std::mem::MaybeUninit;

use linet_h1::{Body, Chunked, parse_head};

/// Panics if `parse_head` breaks a promise on `data`.
pub fn check_head(data: &[u8]) {
    let mut room = [const { MaybeUninit::uninit() }; 32];
    let whole = parse_head(data, &mut room);
    if let Ok(Some(head)) = &whole {
        let text = &data[..head.len];
        let bare_lf = (0..text.len()).any(|i| text[i] == b'\n' && (i == 0 || text[i - 1] != b'\r'));
        assert!(!bare_lf && head.target.is_ascii());
        let count = |name| {
            let headers = head.headers.iter();
            headers
                .filter(|h| h.name.eq_ignore_ascii_case(name))
                .count()
        };
        let (length, chunked) = (count("content-length"), count("transfer-encoding"));
        assert!(
            length + chunked <= 1,
            "two ways to find the end of the body"
        );
        assert_eq!(head.body == Body::Chunked, chunked == 1);
        assert!(count("host") == 1 || head.http10 && count("host") == 0);
    }
    // Fed piece by piece, the outcome is the one of the whole input, and it never changes.
    for n in 0..data.len() {
        let mut room = [const { MaybeUninit::uninit() }; 32];
        match parse_head(&data[..n], &mut room) {
            Ok(None) => {
                if let Ok(Some(head)) = &whole {
                    assert!(n < head.len, "complete after {n} bytes, but not reported");
                }
            }
            decided => assert_eq!(decided, whole, "after {n} bytes"),
        }
    }
}

/// Panics if a chunked body decodes differently when it arrives in two pieces, or if a limit
/// is not kept.
pub fn check_chunked(data: &[u8]) {
    const MAX: usize = 8;
    let mut content = Vec::new();
    let whole = Chunked::default().decode(data, &mut content, MAX);
    assert!(content.len() <= MAX);
    for n in 0..data.len() {
        let (mut decoder, mut body) = (Chunked::default(), Vec::new());
        let result = match decoder.decode(&data[..n], &mut body, MAX) {
            Ok((used, false)) => {
                let result = decoder.decode(&data[used..], &mut body, MAX);
                result.map(|(more, done)| (used + more, done))
            }
            decided => decided,
        };
        assert_eq!(result, whole, "after {n} bytes");
        assert_eq!(body, content, "after {n} bytes");
    }
}
