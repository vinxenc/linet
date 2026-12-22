//! Integration tests: Handle used through the public API only, like a crate user would.

use linet_core::Handle;

#[test]
fn token_roundtrip() {
    let h = Handle {
        key: 42,
        generation: 7,
    };
    assert_eq!(Handle::from_token(h.to_token()), h);
}

#[test]
fn same_slot_different_generation_gives_different_tokens() {
    let old = Handle {
        key: 5,
        generation: 1,
    };
    let new = Handle {
        key: 5,
        generation: 2,
    };
    assert_ne!(old.to_token(), new.to_token());
}

#[test]
fn handle_is_copy() {
    let h = Handle {
        key: 1,
        generation: 1,
    };
    let copied = h;
    assert_eq!(h, copied); // `h` is still usable after assignment
}
