//! Integration tests: Readiness used through the public API only, like a backend would.

use linet_io::Readiness;

#[test]
fn default_is_empty() {
    assert!(Readiness::default().is_empty());
    assert_eq!(Readiness::default(), Readiness::EMPTY);
}

#[test]
fn or_combines_flags() {
    let r = Readiness::READABLE | Readiness::WRITABLE;
    assert!(r.contains(Readiness::READABLE));
    assert!(r.contains(Readiness::WRITABLE));
    assert!(!r.contains(Readiness::READ_CLOSED));
}

#[test]
fn or_assign_accumulates_events() {
    let mut r = Readiness::EMPTY;
    r |= Readiness::READABLE;
    r |= Readiness::READ_CLOSED;
    assert!(r.contains(Readiness::READABLE | Readiness::READ_CLOSED));
}

#[test]
fn contains_needs_every_flag() {
    let r = Readiness::READABLE;
    assert!(!r.contains(Readiness::READABLE | Readiness::WRITABLE));
}

#[test]
fn remove_clears_only_given_flags() {
    let mut r = Readiness::READABLE | Readiness::WRITABLE;
    r.remove(Readiness::WRITABLE);
    assert_eq!(r, Readiness::READABLE);
    assert!(!r.is_empty());
}
