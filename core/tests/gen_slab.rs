//! Integration tests: GenSlab used through the public API only, like a crate user would.

use linet_core::GenSlab;

#[test]
fn inserted_value_can_be_read_and_changed() {
    let mut s = GenSlab::default();
    let h = s.insert(10);
    *s.get_mut(h).unwrap() += 1;
    assert_eq!(s.get_mut(h), Some(&mut 11));
}

#[test]
fn stale_handle_cannot_read_new_occupant() {
    let mut s = GenSlab::new();
    let old = s.insert("A");
    s.remove(old);
    let new = s.insert("B");

    assert_eq!(old.key, new.key); // same slot reused
    assert_eq!(s.get_mut(old), None); // old ticket rejected
    assert_eq!(s.get_mut(new), Some(&mut "B"));
}

#[test]
fn stale_handle_cannot_remove_new_occupant() {
    let mut s = GenSlab::new();
    let old = s.insert("A");
    s.remove(old);
    let new = s.insert("B");

    assert_eq!(s.remove(old), None);
    assert_eq!(s.get_mut(new), Some(&mut "B")); // B is still there
}

#[test]
fn remove_returns_value_once() {
    let mut s = GenSlab::new();
    let h = s.insert("A");
    assert_eq!(s.remove(h), Some("A"));
    assert_eq!(s.remove(h), None); // no panic on double remove
}

#[test]
fn many_handles_stay_independent() {
    let mut s = GenSlab::new();
    let handles: Vec<_> = (0..100).map(|i| s.insert(i)).collect();
    for (i, h) in handles.iter().enumerate() {
        assert_eq!(s.get_mut(*h).copied(), Some(i));
    }
}
