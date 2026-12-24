//! Property tests of the head parser: every split of the input, and against `httparse`.

mod common;

use common::check_head;
use proptest::collection::vec;
use proptest::prelude::*;

/// A valid request head.
fn valid() -> impl Strategy<Value = Vec<u8>> {
    let line = "(\r\n)?[A-Z!#$%&'*+.^_`|~-]{1,8} [!-~]{1,20} HTTP/1\\.[0-3]\r\n";
    let header = "[a-zA-Z0-9!#$%&'*+.^_`|~-]{1,12}:[ \t]{0,2}([!-~\u{e9}][ -~\t]{0,20})?\r\n";
    (line, vec(header, 0..6)).prop_map(|(line, headers)| (line + &headers.concat() + "\r\n").into())
}

/// Pieces that matter to the grammar, in any order: finds confusions that random bytes miss.
fn soup() -> impl Strategy<Value = Vec<u8>> {
    const PIECES: &[&str] = &[
        "GET",
        " ",
        "/",
        "HTTP/1.1",
        "HTTP/1.0",
        "HTTP/2.0",
        "\r\n",
        "\r",
        "\n",
        ":",
        "\t",
        "A",
        "Host: a\r\n",
        "\0",
        "\u{7f}",
        "\u{111}",
        "GET / HTTP/1.1\r\n",
        "\r\n\r\n",
    ];
    vec(prop::sample::select(PIECES), 0..12).prop_map(|parts| parts.concat().into())
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::with_cases(4096) })]

    #[test]
    fn valid_heads(data in valid()) {
        let mut room = [linet_h1::Header::EMPTY; 8];
        let head = linet_h1::parse_head(&data, &mut room).unwrap().unwrap();
        prop_assert_eq!(head.len, data.len());
        check_head(&data);
    }

    #[test]
    fn valid_heads_with_damage(
        mut data in valid(),
        damage in vec((any::<prop::sample::Index>(), any::<Option<u8>>()), 1..4),
    ) {
        for (at, byte) in damage {
            let at = at.index(data.len());
            match byte {
                Some(byte) => data[at] = byte,
                None => drop(data.remove(at)),
            }
        }
        check_head(&data);
    }

    #[test]
    fn grammar_soup(data in soup()) {
        check_head(&data);
        check_head(&[b"GET / HTTP/1.1\r\n", &data[..]].concat());
    }
}
