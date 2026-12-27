//! Open-addressing power-of-2 linear-probing hash map with bounded probe distance.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use crate::identity::EntryKey;

pub trait KeyHasher<K> {
    fn hash_key(&self, key: &K) -> u64;
}

#[derive(Copy, Clone, Debug, Default)]
pub struct DefaultFlatHasher;

impl KeyHasher<EntryKey> for DefaultFlatHasher {
    #[inline]
    fn hash_key(&self, key: &EntryKey) -> u64 {
        key.hash_u64()
    }
}

impl KeyHasher<u64> for DefaultFlatHasher {
    #[inline]
    fn hash_key(&self, key: &u64) -> u64 {
        splitmix64(*key)
    }
}

impl KeyHasher<u32> for DefaultFlatHasher {
    #[inline]
    fn hash_key(&self, key: &u32) -> u64 {
        splitmix64(u64::from(*key))
    }
}

impl KeyHasher<i64> for DefaultFlatHasher {
    #[inline]
    fn hash_key(&self, key: &i64) -> u64 {
        splitmix64(*key as u64)
    }
}

impl KeyHasher<usize> for DefaultFlatHasher {
    #[inline]
    fn hash_key(&self, key: &usize) -> u64 {
        splitmix64(*key as u64)
    }
}

#[derive(Copy, Clone, Debug, Default)]
pub struct StdKeyHasher;

impl<K: Hash> KeyHasher<K> for StdKeyHasher {
    #[inline]
    fn hash_key(&self, key: &K) -> u64 {
        let mut h = DefaultHasher::new();
        key.hash(&mut h);
        h.finish()
    }
}

#[inline]
const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[derive(Copy, Clone)]
struct ProbeResult {
    index: usize,
    exhausted: bool,
}

/// Open-addressing power-of-2 linear-probing map (`K_MAX_PROBE_DISTANCE = 64`),
/// using 3 parallel arrays (`keys`, `values`, `states`: `0=empty, 1=occupied, 2=tombstone`)
/// and rehashing/growing at 75% live+tombstone occupancy.
#[derive(Clone, Debug)]
pub struct FlatHashMap<K, V, H = DefaultFlatHasher> {
    keys: Vec<K>,
    values: Vec<V>,
    states: Vec<u8>,
    count: usize,
    tombstone_count: usize,
    hasher: H,
}

impl<K, V, H: Default> Default for FlatHashMap<K, V, H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V, H> FlatHashMap<K, V, H> {
    pub const K_MAX_PROBE_DISTANCE: usize = 64;
}

impl<K, V, H: Default> FlatHashMap<K, V, H> {
    #[inline]
    pub fn new() -> Self {
        Self {
            keys: Vec::new(),
            values: Vec::new(),
            states: Vec::new(),
            count: 0,
            tombstone_count: 0,
            hasher: H::default(),
        }
    }
}

impl<K, V, H> FlatHashMap<K, V, H>
where
    K: Eq + Default + Clone,
    V: Default + Clone,
    H: KeyHasher<K>,
{
    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub fn bucket_count(&self) -> usize {
        self.keys.len()
    }

    #[inline]
    pub fn key_capacity_bytes(&self) -> usize {
        self.keys.capacity() * std::mem::size_of::<K>()
    }

    #[inline]
    pub fn value_capacity_bytes(&self) -> usize {
        self.values.capacity() * std::mem::size_of::<V>()
    }

    #[inline]
    pub fn state_capacity_bytes(&self) -> usize {
        self.states.capacity()
    }

    #[inline]
    pub fn memory_usage_bytes(&self) -> usize {
        self.key_capacity_bytes() + self.value_capacity_bytes() + self.state_capacity_bytes()
    }

    pub fn reserve(&mut self, n: usize) {
        if n > self.keys.len() {
            let doubled = n.saturating_mul(2);
            self.grow(pow2_ceil(doubled));
        }
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.values.clear();
        self.states.clear();
        self.count = 0;
        self.tombstone_count = 0;
    }

    #[inline]
    pub fn get(&self, key: &K) -> Option<&V> {
        let probe = self.find_slot(key);
        if probe.exhausted || probe.index == self.keys.len() || self.states[probe.index] != 1 {
            None
        } else {
            Some(&self.values[probe.index])
        }
    }

    #[inline]
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let probe = self.find_slot(key);
        if probe.exhausted || probe.index == self.keys.len() || self.states[probe.index] != 1 {
            None
        } else {
            Some(&mut self.values[probe.index])
        }
    }

    #[inline]
    pub fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    #[inline]
    pub(crate) fn entry_at_bucket(&self, bucket: usize) -> Option<(&K, &V)> {
        if bucket < self.states.len() && self.states[bucket] == 1 {
            Some((&self.keys[bucket], &self.values[bucket]))
        } else {
            None
        }
    }

    pub fn insert(&mut self, key: K, value: V) {
        let probe = self.find_insert_slot(&key);
        let idx = probe.index;
        if idx < self.keys.len() && self.states[idx] == 1 {
            self.values[idx] = value;
            return;
        }
        if idx == self.keys.len() {
            self.keys.push(key);
            self.values.push(value);
            self.states.push(1);
        } else {
            if self.states[idx] == 2 && self.tombstone_count > 0 {
                self.tombstone_count -= 1;
            }
            self.keys[idx] = key;
            self.values[idx] = value;
            self.states[idx] = 1;
        }
        self.count += 1;
    }

    pub fn get_or_insert_default(&mut self, key: K) -> &mut V {
        let probe = self.find_insert_slot(&key);
        let idx = probe.index;
        if idx < self.keys.len() && self.states[idx] == 1 {
            return &mut self.values[idx];
        }
        if idx == self.keys.len() {
            self.keys.push(key);
            self.values.push(V::default());
            self.states.push(1);
        } else {
            if self.states[idx] == 2 && self.tombstone_count > 0 {
                self.tombstone_count -= 1;
            }
            self.keys[idx] = key;
            self.values[idx] = V::default();
            self.states[idx] = 1;
        }
        self.count += 1;
        &mut self.values[idx]
    }

    pub fn remove(&mut self, key: &K) -> bool {
        let probe = self.find_slot(key);
        if probe.exhausted || probe.index == self.keys.len() || self.states[probe.index] != 1 {
            return false;
        }
        self.states[probe.index] = 2; // tombstone
        self.count -= 1;
        self.tombstone_count += 1;
        true
    }

    #[inline]
    pub fn for_each<F: FnMut(&K, &V)>(&self, mut f: F) {
        for index in 0..self.states.len() {
            if self.states[index] == 1 {
                f(&self.keys[index], &self.values[index]);
            }
        }
    }

    #[inline]
    pub fn for_each_value<F: FnMut(&V)>(&self, mut f: F) {
        for index in 0..self.states.len() {
            if self.states[index] == 1 {
                f(&self.values[index]);
            }
        }
    }

    #[inline]
    pub fn remap_values<F: FnMut(V) -> V>(&mut self, mut f: F) {
        for index in 0..self.states.len() {
            if self.states[index] == 1 {
                let prev = std::mem::take(&mut self.values[index]);
                self.values[index] = f(prev);
            }
        }
    }

    pub fn iter(&self) -> FlatHashMapIter<'_, K, V> {
        let mut idx = 0;
        while idx < self.states.len() && self.states[idx] != 1 {
            idx += 1;
        }
        FlatHashMapIter {
            keys: &self.keys,
            values: &self.values,
            states: &self.states,
            index: idx,
        }
    }

    fn grow(&mut self, mut new_buckets: usize) {
        new_buckets = new_buckets.max(1);
        loop {
            let mut next_keys = vec![K::default(); new_buckets];
            let mut next_values = vec![V::default(); new_buckets];
            let mut next_states = vec![0u8; new_buckets];
            let mut next_count = 0usize;
            let mask = new_buckets - 1;
            let mut placed = true;

            for i in 0..self.keys.len() {
                if self.states[i] != 1 {
                    continue;
                }
                let mut idx = (self.hasher.hash_key(&self.keys[i]) as usize) & mask;
                let mut found = false;
                for _ in 0..Self::K_MAX_PROBE_DISTANCE {
                    if next_states[idx] == 0 {
                        next_keys[idx] = self.keys[i].clone();
                        next_values[idx] = self.values[i].clone();
                        next_states[idx] = 1;
                        next_count += 1;
                        found = true;
                        break;
                    }
                    idx = (idx + 1) & mask;
                }
                if !found {
                    placed = false;
                    break;
                }
            }

            if placed {
                self.keys = next_keys;
                self.values = next_values;
                self.states = next_states;
                self.count = next_count;
                self.tombstone_count = 0;
                return;
            }

            new_buckets = new_buckets
                .checked_mul(2)
                .expect("FlatHashMap cannot find a bounded probe layout");
        }
    }

    fn ensure_insert_capacity(&mut self) {
        if self.keys.is_empty() {
            self.grow(8);
        } else if self.count + self.tombstone_count >= (self.keys.len() * 3) / 4 {
            let target = if self.count < self.keys.len() / 2 {
                self.keys.len()
            } else {
                self.keys.len() * 2
            };
            self.grow(target);
        }
    }

    fn find_insert_slot(&mut self, key: &K) -> ProbeResult {
        let mut rehashes = 0usize;
        loop {
            self.ensure_insert_capacity();
            let probe = self.find_slot_for_insert(key);
            if !probe.exhausted {
                return probe;
            }
            assert!(rehashes < 8, "FlatHashMap probe distance exceeded 64 steps");
            rehashes += 1;
            let next_buckets = self
                .keys
                .len()
                .checked_mul(2)
                .expect("FlatHashMap probe table is too large");
            self.grow(next_buckets);
        }
    }

    fn find_slot_for_insert(&self, key: &K) -> ProbeResult {
        if self.keys.is_empty() {
            return ProbeResult {
                index: 0,
                exhausted: false,
            };
        }
        let mask = self.keys.len() - 1;
        let mut idx = (self.hasher.hash_key(key) as usize) & mask;
        let mut first_tombstone = self.keys.len();
        for _ in 0..Self::K_MAX_PROBE_DISTANCE {
            match self.states[idx] {
                0 => {
                    return ProbeResult {
                        index: if first_tombstone != self.keys.len() {
                            first_tombstone
                        } else {
                            idx
                        },
                        exhausted: false,
                    };
                }
                1 if self.keys[idx] == *key => {
                    return ProbeResult {
                        index: idx,
                        exhausted: false,
                    };
                }
                2 if first_tombstone == self.keys.len() => {
                    first_tombstone = idx;
                }
                _ => {}
            }
            idx = (idx + 1) & mask;
        }
        ProbeResult {
            index: self.keys.len(),
            exhausted: true,
        }
    }

    fn find_slot(&self, key: &K) -> ProbeResult {
        if self.keys.is_empty() {
            return ProbeResult {
                index: 0,
                exhausted: false,
            };
        }
        let mask = self.keys.len() - 1;
        let mut idx = (self.hasher.hash_key(key) as usize) & mask;
        for _ in 0..Self::K_MAX_PROBE_DISTANCE {
            match self.states[idx] {
                0 => {
                    return ProbeResult {
                        index: idx,
                        exhausted: false,
                    };
                }
                1 if self.keys[idx] == *key => {
                    return ProbeResult {
                        index: idx,
                        exhausted: false,
                    };
                }
                _ => {}
            }
            idx = (idx + 1) & mask;
        }
        ProbeResult {
            index: self.keys.len(),
            exhausted: true,
        }
    }
}

pub struct FlatHashMapIter<'a, K, V> {
    keys: &'a [K],
    values: &'a [V],
    states: &'a [u8],
    index: usize,
}

impl<'a, K, V> Iterator for FlatHashMapIter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        while self.index < self.states.len() {
            let idx = self.index;
            self.index += 1;
            if self.states[idx] == 1 {
                return Some((&self.keys[idx], &self.values[idx]));
            }
        }
        None
    }
}

#[inline]
pub(crate) fn pow2_ceil(mut n: usize) -> usize {
    if n <= 1 {
        return 1;
    }
    n -= 1;
    n |= n >> 1;
    n |= n >> 2;
    n |= n >> 4;
    n |= n >> 8;
    n |= n >> 16;
    #[cfg(target_pointer_width = "64")]
    {
        n |= n >> 32;
    }
    n.saturating_add(1)
}
