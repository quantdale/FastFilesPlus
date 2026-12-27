//! Pure bounded icon-cache recency bookkeeping (`IconLru.h`).

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Default)]
struct FastHasher(u64);

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            let word = u64::from_ne_bytes(chunk);
            h = (h.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        for &b in rem {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        self.0 = h;
    }
}

type FastHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

#[derive(Debug, Clone, Default)]
pub struct IconLru {
    stamps: FastHashMap<String, u64>,
    clock: u64,
}

impl IconLru {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn touch(&mut self, key: &str) {
        self.clock = self.clock.saturating_add(1);
        if let Some(slot) = self.stamps.get_mut(key) {
            *slot = self.clock;
            return;
        }
        self.stamps.insert(key.to_owned(), self.clock);
    }

    pub fn clear(&mut self) {
        self.stamps.clear();
        self.clock = 0;
    }

    #[must_use]
    pub fn trim_to(&mut self, maximum: usize) -> Vec<String> {
        let mut evicted = Vec::new();
        while self.stamps.len() > maximum {
            let Some(oldest_key) = self
                .stamps
                .iter()
                .min_by(|(ka, sa), (kb, sb)| sa.cmp(sb).then_with(|| ka.cmp(kb)))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.stamps.remove(&oldest_key);
            evicted.push(oldest_key);
        }
        evicted
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.stamps.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stamps.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_updates_recency_and_evicts_oldest() {
        let mut lru = IconLru::new();
        lru.touch("a");
        lru.touch("b");
        lru.touch("c");
        lru.touch("a"); // refresh "a" so "b" is oldest
        let evicted = lru.trim_to(2);
        assert_eq!(evicted, vec!["b".to_owned()]);
        assert_eq!(lru.len(), 2);
    }
}
