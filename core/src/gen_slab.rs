use crate::Handle;

/// A slab whose handles carry a generation, so stale handles are rejected.
///
/// Known limit: the generation counter is shared by all slots and wraps after 2^32 inserts.
/// A stale handle can match again only if it outlives a full wrap and lands on a reused slot
/// with the same generation. So a handle must not carry a result: what the backend of tokio does
/// with one, waking a connection, is harmless for the wrong one too.
pub struct GenSlab<T> {
    /// Each slot stores (generation of its occupant, value).
    slots: slab::Slab<(u32, T)>,
    /// Generation given to the next inserted value.
    next_generation: u32,
}

impl<T> GenSlab<T> {
    pub fn new() -> Self {
        Self {
            slots: slab::Slab::new(),
            next_generation: 0,
        }
    }

    /// Stores `value` and returns the handle (ticket) to reach it.
    ///
    /// # Panics
    /// If the slab already holds `u32::MAX + 1` values, so the next key does not fit in a handle.
    /// The slab is left unchanged.
    pub fn insert(&mut self, value: T) -> Handle {
        // Check the key before storing anything, so a failure leaves the slab untouched.
        let key = u32::try_from(self.slots.vacant_key()).expect("GenSlab full: key exceeds u32");
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        self.slots.insert((generation, value));
        Handle { key, generation }
    }

    /// Returns the value only if the handle is still current.
    pub fn get_mut(&mut self, handle: Handle) -> Option<&mut T> {
        self.slots
            .get_mut(handle.key as usize)
            .filter(|(generation, _)| *generation == handle.generation)
            .map(|(_, value)| value)
    }

    /// Removes and returns the value; a stale handle removes nothing.
    pub fn remove(&mut self, handle: Handle) -> Option<T> {
        self.get_mut(handle)?;
        Some(self.slots.remove(handle.key as usize).1)
    }

    /// All values with their handles, in no particular order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (Handle, &mut T)> {
        self.slots.iter_mut().map(|(key, (generation, value))| {
            let (key, generation) = (key as u32, *generation); // `insert` checked the key
            (Handle { key, generation }, value)
        })
    }

    /// True if no value is stored.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
}

impl<T> Default for GenSlab<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// Unit tests: internal counter behaviour (needs access to private fields).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_increases_on_every_insert() {
        let mut s = GenSlab::new();
        assert_eq!(s.insert("a").generation, 0);
        assert_eq!(s.insert("b").generation, 1);
        assert_eq!(s.next_generation, 2);
    }

    #[test]
    fn generation_wraps_to_zero_instead_of_panicking() {
        let mut s = GenSlab::new();
        s.next_generation = u32::MAX;
        assert_eq!(s.insert("a").generation, u32::MAX);
        assert_eq!(s.insert("b").generation, 0);
    }

    #[test]
    fn removed_slot_is_reused() {
        let mut s = GenSlab::new();
        let a = s.insert("a");
        s.remove(a);
        let b = s.insert("b");
        assert_eq!(a.key, b.key);
        assert_eq!(s.slots.len(), 1);
        assert!(s.iter_mut().eq([(b, &mut "b")]));
        assert!(!s.is_empty());
        s.remove(b);
        assert!(s.is_empty());
    }
}
