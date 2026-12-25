//! Hashing for keys that are already well distributed or densely numbered.

use std::hash::{BuildHasherDefault, Hash, Hasher};

pub type FastMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<FastHasher>>;

pub type FastSet<K> = std::collections::HashSet<K, BuildHasherDefault<FastHasher>>;

/// Folds each written word with a multiply, which is enough for ids and
/// `TypeId`s and far cheaper than a hasher that resists crafted input.
#[derive(Default)]
pub struct FastHasher(u64);

impl FastHasher {
    /// 2^64 / golden ratio, odd: spreads consecutive ids over the high bits,
    /// which hash tables use for their control bytes.
    const SPREAD: u64 = 0x9E37_79B9_7F4A_7C15;
}

impl Hasher for FastHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.write_u64(u64::from_le_bytes(word));
        }
    }

    fn write_u32(&mut self, value: u32) {
        self.write_u64(u64::from(value));
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(Self::SPREAD);
        self.0 ^= self.0 >> 32;
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

/// A map whose last answer is at hand, for keys that tend to come in rows of the
/// same.
pub struct RecentMap<K, V> {
    map: FastMap<K, V>,
    recent: Option<(K, V)>,
}

impl<K, V> Default for RecentMap<K, V> {
    fn default() -> Self {
        Self {
            map: FastMap::default(),
            recent: None,
        }
    }
}

impl<K: Copy + Eq + Hash, V: Copy> RecentMap<K, V> {
    #[inline]
    pub fn get(&mut self, key: K) -> Option<V> {
        match self.recent {
            Some((recent, value)) if recent == key => Some(value),
            _ => {
                let value = *self.map.get(&key)?;
                self.recent = Some((key, value));
                Some(value)
            }
        }
    }

    /// Adds a key that is not there yet.
    pub fn insert(&mut self, key: K, value: V) {
        let previous = self.map.insert(key, value);
        debug_assert!(previous.is_none(), "answers do not change");
    }
}
