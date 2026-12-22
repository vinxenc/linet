use std::ops::{BitOr, BitOrAssign};

/// What a socket is ready for, as reported by the backend.
///
/// A set of flags packed into one byte. Combine flags with `|`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Readiness(u8);

impl Readiness {
    /// No flag set.
    pub const EMPTY: Self = Self(0);
    /// Bytes can be read without blocking.
    pub const READABLE: Self = Self(1);
    /// Bytes can be written without blocking.
    pub const WRITABLE: Self = Self(1 << 1);
    /// The peer closed its sending side (EOF): no more bytes will arrive.
    pub const READ_CLOSED: Self = Self(1 << 2);

    /// True if every flag in `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// True if no flag is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Clears every flag in `other`.
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }
}

impl BitOr for Readiness {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Readiness {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Unit tests: the bit layout behind the flags (needs the private `u8`).
#[cfg(test)]
mod tests {
    use super::Readiness;

    #[test]
    fn each_flag_owns_one_distinct_bit() {
        assert_eq!(Readiness::EMPTY.0, 0b000);
        assert_eq!(Readiness::READABLE.0, 0b001);
        assert_eq!(Readiness::WRITABLE.0, 0b010);
        assert_eq!(Readiness::READ_CLOSED.0, 0b100);
    }

    #[test]
    fn or_sets_bits_and_remove_clears_them() {
        let mut r = Readiness::READABLE | Readiness::READ_CLOSED;
        assert_eq!(r.0, 0b101);
        r |= Readiness::WRITABLE;
        assert_eq!(r.0, 0b111);
        r.remove(Readiness::READABLE);
        assert_eq!(r.0, 0b110);
        assert!(!r.is_empty());
        assert!(r.contains(Readiness::WRITABLE));
    }

    #[test]
    fn empty_is_contained_in_everything() {
        assert!(Readiness::EMPTY.contains(Readiness::EMPTY));
        assert!(Readiness::READABLE.contains(Readiness::EMPTY));
    }
}
