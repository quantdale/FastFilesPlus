//! Open-addressing map from `EntryKey` to contiguous `u32` child slices in a single flat arena.

use crate::identity::EntryKey;

#[derive(Copy, Clone)]
struct ProbeResult {
    index: usize,
    exhausted: bool,
}

/// Maps `EntryKey -> &[u32]` child indices stored in a single contiguous `values`
/// arena with parallel probe arrays (`keys`, `states`, `offsets`, `counts`, `capacities`).
///
/// A list that outgrows its place moves to the end of the arena with half its size to spare, so
/// filling a folder copies each child a bounded number of times on average.
#[derive(Clone, Debug, Default)]
pub struct FlatChildrenMap {
    keys: Vec<EntryKey>,
    values: Vec<u32>,
    states: Vec<u8>,
    offsets: Vec<u32>,
    counts: Vec<u32>,
    /// Arena places that belong to each list, including the unused ones after its children.
    capacities: Vec<u32>,
    count: usize,
    tombstone_count: usize,
    live_child_links: usize,
    #[cfg(test)]
    moved_links: usize,
}

impl FlatChildrenMap {
    pub const K_MAX_PROBE_DISTANCE: usize = 64;

    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn bucket_count(&self) -> usize {
        self.keys.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    #[inline]
    pub fn element_count(&self) -> usize {
        self.count
    }

    #[inline]
    pub fn child_link_count(&self) -> usize {
        self.values.len()
    }

    #[inline]
    pub fn live_child_link_count(&self) -> usize {
        self.live_child_links
    }

    #[inline]
    pub fn key_capacity_bytes(&self) -> usize {
        self.keys.capacity() * std::mem::size_of::<EntryKey>()
    }

    #[inline]
    pub fn child_capacity_bytes(&self) -> usize {
        self.values.capacity() * std::mem::size_of::<u32>()
    }

    #[inline]
    pub fn state_capacity_bytes(&self) -> usize {
        self.states.capacity()
    }

    #[inline]
    pub fn offset_capacity_bytes(&self) -> usize {
        self.offsets.capacity() * std::mem::size_of::<u32>()
    }

    #[inline]
    pub fn count_capacity_bytes(&self) -> usize {
        (self.counts.capacity() + self.capacities.capacity()) * std::mem::size_of::<u32>()
    }

    #[inline]
    pub fn memory_usage_bytes(&self) -> usize {
        self.key_capacity_bytes()
            + self.child_capacity_bytes()
            + self.state_capacity_bytes()
            + self.offset_capacity_bytes()
            + self.count_capacity_bytes()
    }

    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.values.shrink_to_fit();
    }

    #[inline]
    pub fn get(&self, key: &EntryKey) -> &[u32] {
        let probe = self.find_slot(key);
        if probe.exhausted || probe.index == self.keys.len() || self.states[probe.index] != 1 {
            return &[];
        }
        let off = self.offsets[probe.index] as usize;
        let cnt = self.counts[probe.index] as usize;
        &self.values[off..off + cnt]
    }

    #[inline]
    pub fn contains_key(&self, key: &EntryKey) -> bool {
        !self.get(key).is_empty()
    }

    #[inline]
    pub fn remap_values<F: FnMut(u32) -> u32>(&mut self, mut f: F) {
        for index in 0..self.states.len() {
            if self.states[index] != 1 {
                continue;
            }
            let offset = self.offsets[index] as usize;
            let count = self.counts[index] as usize;
            for child in 0..count {
                self.values[offset + child] = f(self.values[offset + child]);
            }
        }
    }

    pub fn insert(&mut self, key: EntryKey, child_index: u32) {
        let idx: usize;
        let mut rehashes = 0usize;
        loop {
            if self.keys.is_empty() {
                self.grow(8);
            } else if self.count + self.tombstone_count + 1 > (self.keys.len() * 7) / 10 {
                let target = if self.count < self.keys.len() / 2 {
                    self.keys.len()
                } else {
                    self.keys.len() * 2
                };
                self.grow(target);
            }
            let probe = self.find_slot_for_insert(&key);
            if !probe.exhausted {
                idx = probe.index;
                break;
            }
            assert!(
                rehashes < 8,
                "FlatChildrenMap probe distance exceeded 64 steps"
            );
            rehashes += 1;
            let next_buckets = self
                .keys
                .len()
                .checked_mul(2)
                .expect("FlatChildrenMap probe table is too large");
            self.grow(next_buckets);
        }

        if idx < self.keys.len() && self.states[idx] == 1 {
            let off = self.offsets[idx] as usize;
            let cnt = self.counts[idx] as usize;
            if cnt < self.capacities[idx] as usize {
                self.values[off + cnt] = child_index;
            } else if off + cnt == self.values.len() {
                self.values.push(child_index);
                self.capacities[idx] += 1;
            } else {
                let new_off = self.values.len();
                let new_off_u32 = u32::try_from(new_off)
                    .expect("FlatChildrenMap values arena offset overflowed u32");
                let new_capacity = cnt + cnt / 2 + 1;
                self.values.resize(new_off + new_capacity, 0);
                self.values.copy_within(off..off + cnt, new_off);
                self.values[new_off + cnt] = child_index;
                self.offsets[idx] = new_off_u32;
                self.capacities[idx] = u32::try_from(new_capacity)
                    .expect("FlatChildrenMap child capacity overflowed u32");
                #[cfg(test)]
                {
                    self.moved_links += cnt;
                }
            }
            self.counts[idx] = self.counts[idx]
                .checked_add(1)
                .expect("FlatChildrenMap child count overflowed u32");
            self.live_child_links += 1;
            // Compacting takes the spare places away, so it has to stay rare.
            if self.values.len() > self.live_child_links * 3 + 1024 {
                self.compact_values();
            }
            return;
        }

        let new_off_u32 = u32::try_from(self.values.len())
            .expect("FlatChildrenMap values arena offset overflowed u32");
        self.values.push(child_index);
        if self.states[idx] == 2 && self.tombstone_count > 0 {
            self.tombstone_count -= 1;
        }
        self.keys[idx] = key;
        self.states[idx] = 1;
        self.offsets[idx] = new_off_u32;
        self.counts[idx] = 1;
        self.capacities[idx] = 1;
        self.count += 1;
        self.live_child_links += 1;
    }

    pub fn remove(&mut self, key: &EntryKey, child_index: u32) {
        let probe = self.find_slot(key);
        if probe.exhausted || probe.index == self.keys.len() || self.states[probe.index] != 1 {
            return;
        }
        let idx = probe.index;
        let off = self.offsets[idx] as usize;
        let cnt = self.counts[idx] as usize;
        for i in 0..cnt {
            if self.values[off + i] == child_index {
                self.values[off + i] = self.values[off + cnt - 1];
                self.counts[idx] -= 1;
                if self.live_child_links > 0 {
                    self.live_child_links -= 1;
                }
                if self.counts[idx] == 0 {
                    self.states[idx] = 2; // tombstone
                    self.count -= 1;
                    self.tombstone_count += 1;
                }
                return;
            }
        }
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.values.clear();
        self.states.clear();
        self.offsets.clear();
        self.counts.clear();
        self.capacities.clear();
        self.count = 0;
        self.tombstone_count = 0;
        self.live_child_links = 0;
    }

    pub fn compact_values(&mut self) {
        let mut next_values = Vec::with_capacity(self.live_child_links);
        let mut next_offsets = self.offsets.clone();
        for (i, next_off) in next_offsets.iter_mut().enumerate() {
            if self.states[i] != 1 {
                continue;
            }
            let cnt = self.counts[i] as usize;
            let off = self.offsets[i] as usize;
            *next_off = u32::try_from(next_values.len())
                .expect("FlatChildrenMap compacted offset overflowed u32");
            if cnt > 0 {
                next_values.extend_from_slice(&self.values[off..off + cnt]);
            }
        }
        self.values = next_values;
        self.offsets = next_offsets;
        self.capacities.clone_from(&self.counts);
        #[cfg(test)]
        {
            self.moved_links += self.live_child_links;
        }
    }

    fn grow(&mut self, mut new_buckets: usize) {
        new_buckets = new_buckets.max(1);
        loop {
            let mut next_keys = vec![EntryKey::default(); new_buckets];
            let mut next_values = Vec::with_capacity(self.live_child_links);
            let mut next_states = vec![0u8; new_buckets];
            let mut next_offsets = vec![0u32; new_buckets];
            let mut next_counts = vec![0u32; new_buckets];
            let mut next_count = 0usize;
            let mask = new_buckets - 1;
            let mut placed = true;

            for i in 0..self.keys.len() {
                if self.states[i] != 1 {
                    continue;
                }
                let cnt = self.counts[i];
                let cnt_usize = cnt as usize;
                let off = self.offsets[i] as usize;
                let mut idx = (self.keys[i].hash_u64() as usize) & mask;
                let mut found = false;
                for _ in 0..Self::K_MAX_PROBE_DISTANCE {
                    if next_states[idx] == 0 {
                        next_keys[idx] = self.keys[i];
                        next_states[idx] = 1;
                        next_offsets[idx] = u32::try_from(next_values.len())
                            .expect("FlatChildrenMap grown offset overflowed u32");
                        next_counts[idx] = cnt;
                        if cnt_usize > 0 {
                            next_values.extend_from_slice(&self.values[off..off + cnt_usize]);
                        }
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
                self.offsets = next_offsets;
                self.capacities.clone_from(&next_counts);
                self.counts = next_counts;
                #[cfg(test)]
                {
                    self.moved_links += self.live_child_links;
                }
                self.count = next_count;
                self.tombstone_count = 0;
                return;
            }

            new_buckets = new_buckets
                .checked_mul(2)
                .expect("FlatChildrenMap cannot find a bounded probe layout");
        }
    }

    fn find_slot_for_insert(&self, key: &EntryKey) -> ProbeResult {
        if self.keys.is_empty() {
            return ProbeResult {
                index: 0,
                exhausted: false,
            };
        }
        let mask = self.keys.len() - 1;
        let mut idx = (key.hash_u64() as usize) & mask;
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

    fn find_slot(&self, key: &EntryKey) -> ProbeResult {
        if self.keys.is_empty() {
            return ProbeResult {
                index: 0,
                exhausted: false,
            };
        }
        let mask = self.keys.len() - 1;
        let mut idx = (key.hash_u64() as usize) & mask;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{FileId, VolumeRowId};

    /// Children arrive in no particular order, so the lists of many folders grow side by side.
    #[test]
    fn large_folders_grow_without_copying_their_children_each_time() {
        const FOLDERS: u32 = 8;
        const CHILDREN: u32 = 5_000;
        let key = |folder: u32| EntryKey::new(VolumeRowId(1), FileId::from_ntfs(folder.into()));
        let mut map = FlatChildrenMap::new();
        for child in 0..CHILDREN {
            for folder in 0..FOLDERS {
                map.insert(key(folder), child);
            }
        }
        let links = (FOLDERS * CHILDREN) as usize;
        assert!(
            map.moved_links < links * 8,
            "{} moves for {links} children",
            map.moved_links
        );
        for folder in 0..FOLDERS {
            assert!(map.get(&key(folder)).iter().copied().eq(0..CHILDREN));
        }

        // A list keeps its own places when it shrinks and grows again next to its neighbours.
        map.compact_values();
        assert_eq!(map.child_link_count(), links);
        for round in 0..100 {
            map.remove(&key(3), round);
            map.insert(key(3), CHILDREN + round);
        }
        let mut children = map.get(&key(3)).to_vec();
        children.sort_unstable();
        assert!(children.into_iter().eq(100..CHILDREN + 100));
        for folder in [2, 4] {
            assert!(map.get(&key(folder)).iter().copied().eq(0..CHILDREN));
        }
    }
}
