//! Deduplicated interned UTF-16 name arena (`NamePool`).

pub type NameId = u32;

const K_EMPTY_SLOT: NameId = u32::MAX;

#[derive(Copy, Clone, Debug, Default)]
struct Slot {
    offset: u32,
    length: u32,
}

/// Contiguous UTF-16 name arena with open-addressed deduplication (`<= 0.70` load).
#[derive(Clone, Debug, Default)]
pub struct NamePool {
    arena: Vec<u16>,
    table: Vec<Slot>,
    hash_slots: Vec<NameId>,
}

impl NamePool {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserve(&mut self, expected_unique_names: usize, expected_total_chars: usize) {
        if expected_unique_names > self.table.len() {
            self.table.reserve(expected_unique_names - self.table.len());
        }
        if expected_total_chars > self.arena.len() {
            self.arena.reserve(expected_total_chars - self.arena.len());
        }
        let target_buckets = required_buckets_for(expected_unique_names);
        if target_buckets > self.hash_slots.len() {
            self.rehash(target_buckets);
        }
    }

    pub fn intern(&mut self, name: &[u16]) -> NameId {
        if self.hash_slots.is_empty() || (self.table.len() + 1) * 10 >= self.hash_slots.len() * 7 {
            let next_size = if self.hash_slots.is_empty() {
                16
            } else {
                self.hash_slots.len() * 2
            };
            self.rehash(next_size);
        }

        let mask = self.hash_slots.len() - 1;
        let mut pos = (hash_name(name) as usize) & mask;
        loop {
            let candidate_id = self.hash_slots[pos];
            if candidate_id == K_EMPTY_SLOT {
                break;
            }
            let slot = self.table[candidate_id as usize];
            let start = slot.offset as usize;
            let end = start + slot.length as usize;
            if slot.length as usize == name.len() && &self.arena[start..end] == name {
                return candidate_id;
            }
            pos = (pos + 1) & mask;
        }

        let new_id = u32::try_from(self.table.len()).expect("NamePool NameId overflow");
        let offset = u32::try_from(self.arena.len()).expect("NamePool arena offset overflow");
        let length = u32::try_from(name.len()).expect("NamePool name length overflow");
        self.arena.extend_from_slice(name);
        self.table.push(Slot { offset, length });
        self.hash_slots[pos] = new_id;
        new_id
    }

    pub fn shrink_to_fit(&mut self) {
        self.arena.shrink_to_fit();
        self.table.shrink_to_fit();
        let min_buckets = required_buckets_for(self.table.len());
        if min_buckets != self.hash_slots.len() {
            self.rehash(min_buckets);
        } else {
            self.hash_slots.shrink_to_fit();
        }
    }

    #[inline]
    pub fn get(&self, id: NameId) -> &[u16] {
        let Some(slot) = self.table.get(id as usize) else {
            return &[];
        };
        let start = slot.offset as usize;
        let end = start + slot.length as usize;
        &self.arena[start..end]
    }

    #[inline]
    pub fn unique_name_count(&self) -> usize {
        self.table.len()
    }

    #[inline]
    pub fn arena_size_chars(&self) -> usize {
        self.arena.len()
    }

    #[inline]
    pub fn arena_capacity_chars(&self) -> usize {
        self.arena.capacity()
    }

    #[inline]
    pub fn arena_capacity_bytes(&self) -> usize {
        self.arena.capacity() * std::mem::size_of::<u16>()
    }

    #[inline]
    pub fn table_slot_count(&self) -> usize {
        self.table.len()
    }

    #[inline]
    pub fn table_slot_capacity_bytes(&self) -> usize {
        self.table.capacity() * std::mem::size_of::<Slot>()
    }

    #[inline]
    pub fn hash_bucket_count(&self) -> usize {
        self.hash_slots.len()
    }

    #[inline]
    pub fn hash_bucket_element_count(&self) -> usize {
        self.table.len()
    }

    #[inline]
    pub fn hash_bucket_payload_bytes(&self) -> usize {
        0
    }

    #[inline]
    pub fn growth_slack_bytes(&self) -> usize {
        (self.arena.capacity() - self.arena.len()) * std::mem::size_of::<u16>()
            + (self.table.capacity() - self.table.len()) * std::mem::size_of::<Slot>()
    }

    #[inline]
    pub fn hash_bucket_array_bytes(&self) -> usize {
        self.hash_slots.capacity() * std::mem::size_of::<NameId>()
    }

    #[inline]
    pub fn hash_node_approx_bytes(&self) -> usize {
        0
    }

    #[inline]
    pub fn memory_usage_bytes(&self) -> usize {
        self.arena_capacity_bytes()
            + self.table_slot_capacity_bytes()
            + self.hash_bucket_array_bytes()
            + self.hash_node_approx_bytes()
    }

    fn rehash(&mut self, new_bucket_count: usize) {
        if new_bucket_count == 0 {
            self.hash_slots.clear();
            self.hash_slots.shrink_to_fit();
            return;
        }
        let bucket_count = next_power_of_two(new_bucket_count);
        let mut next_slots = vec![K_EMPTY_SLOT; bucket_count];
        let mask = bucket_count - 1;
        for id in 0..self.table.len() {
            let slot = self.table[id];
            let start = slot.offset as usize;
            let end = start + slot.length as usize;
            let existing = &self.arena[start..end];
            let mut pos = (hash_name(existing) as usize) & mask;
            while next_slots[pos] != K_EMPTY_SLOT {
                pos = (pos + 1) & mask;
            }
            next_slots[pos] = id as NameId;
        }
        self.hash_slots = next_slots;
    }
}

#[inline]
fn hash_name(name: &[u16]) -> u64 {
    let mut hash = 1_469_598_103_934_665_603_u64;
    for &ch in name {
        hash ^= u64::from(ch);
        hash = hash.wrapping_mul(1_099_511_628_211);
    }
    hash
}

#[inline]
fn next_power_of_two(value: usize) -> usize {
    let mut power = 16usize;
    let limit = 1usize << 62;
    while power < value && power <= limit {
        power <<= 1;
    }
    power
}

#[inline]
fn required_buckets_for(element_count: usize) -> usize {
    if element_count == 0 {
        return 0;
    }
    let min_buckets = (element_count * 10) / 7 + 1;
    next_power_of_two(min_buckets)
}
