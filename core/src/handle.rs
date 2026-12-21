/// Identifies one slot in a generational slab.
///
/// `key` says which slot; `generation` says which occupant of that slot.
/// A handle whose `generation` no longer matches the slot is stale and must be rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle {
    /// Index of the slot in the slab.
    pub key: u32,
    /// Generation of the occupant, bumped on every insert.
    pub generation: u32,
}

impl Handle {
    /// Packs the handle into a single usize, for use as a mio Token.
    /// Layout: high 32 bits = generation, low 32 bits = key. Assumes a 64-bit target.
    pub fn to_token(self) -> usize {
        ((self.generation as u64) << 32 | self.key as u64) as usize
    }

    /// Unpacks a token produced by `to_token`.
    pub fn from_token(token: usize) -> Self {
        let token = token as u64;
        Handle {
            key: token as u32,
            generation: (token >> 32) as u32,
        }
    }
}

/// Unit tests: exact bit layout and edge values of the token encoding.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_goes_to_low_bits_generation_to_high_bits() {
        let h = Handle {
            key: 5,
            generation: 2,
        };
        assert_eq!(h.to_token(), 0x0000_0002_0000_0005);
    }

    #[test]
    fn zero_handle_is_token_zero() {
        let h = Handle {
            key: 0,
            generation: 0,
        };
        assert_eq!(h.to_token(), 0);
    }

    #[test]
    fn max_values_lose_no_bits() {
        let h = Handle {
            key: u32::MAX,
            generation: u32::MAX,
        };
        assert_eq!(h.to_token(), usize::MAX);
        assert_eq!(Handle::from_token(usize::MAX), h);
    }

    #[test]
    fn key_and_generation_do_not_overlap() {
        let only_key = Handle {
            key: u32::MAX,
            generation: 0,
        };
        let only_generation = Handle {
            key: 0,
            generation: u32::MAX,
        };
        assert_eq!(only_key.to_token() & only_generation.to_token(), 0);
    }
}
