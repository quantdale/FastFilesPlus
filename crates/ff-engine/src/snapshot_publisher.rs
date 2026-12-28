//! Generation-named shared-memory snapshot publication (`SnapshotFormat` v3)
//! and `StorageSnapshot` (`StorageSnapshotFormat` v1) mapping management.

use std::collections::{BTreeMap, VecDeque};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering, fence};
use std::time::Instant;

use ff_protocol::snapshot_format::{
    K_SNAPSHOT_FORMAT_VERSION, K_SNAPSHOT_MAXIMUM_PAYLOAD_BYTES, PooledSnapshotDirectory,
    SnapshotDirectory, SnapshotSharedHeader, serialize_pooled_slice_to, serialize_snapshot_to,
    serialized_pooled_slice_size, serialized_snapshot_size,
};
use ff_protocol::storage_snapshot::{
    K_STORAGE_SNAPSHOT_MAX_BYTES, StorageSnapshotPayload, compute_storage_snapshot_byte_size,
    serialize_storage_snapshot_into,
};
use ff_setup::identifiers::snapshot_section_name_for_session;
use parking_lot::Mutex;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
};

use crate::win32_util::{MappedViewGuard, RawHandleGuard, create_guid_braced_string, to_wide_nul};

/// Initial canonical empty snapshot generation committed by [`SnapshotPublisher::start`].
pub const K_FIRST_GENERATION: u64 = 1;

/// Maximum retained prior generation mappings across rapid refreshes.
pub const K_MAX_RETAINED_PREVIOUS_MAPPINGS: usize = 4;

/// Byte cap for retained previous generation mappings (always keeps at least 1 prior
/// mapping during transitions while bounding retained virtual/commit bytes under churn).
pub const K_MAX_RETAINED_PREVIOUS_MAPPING_BYTES: usize = 64 * 1024 * 1024;

/// Maximum retained `StorageSnapshot` kernel mappings.
pub const K_MAX_RETAINED_STORAGE_SNAPSHOT_MAPPINGS: usize = 2;

#[derive(Debug, Clone, Copy, Default)]
pub struct PublishTimings {
    pub serialization_ms: f64,
    pub copy_and_commit_ms: f64,
    pub serialized_bytes: usize,
}

struct MappingSlot {
    _view: MappedViewGuard,
    _mapping: RawHandleGuard,
    total_bytes: usize,
}

struct PublisherState {
    current: Option<MappingSlot>,
    previous_mappings: VecDeque<MappingSlot>,
    section_prefix: String,
    max_payload_bytes: usize,
    max_retained_previous_bytes: usize,
}

/// Publishes immutable, generation-sized shared-memory snapshots for UI readers.
pub struct SnapshotPublisher {
    state: Mutex<PublisherState>,
    generation: AtomicU64,
}

impl Default for SnapshotPublisher {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SnapshotPublisher {
    fn drop(&mut self) {
        self.stop();
    }
}

impl SnapshotPublisher {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(PublisherState {
                current: None,
                previous_mappings: VecDeque::new(),
                section_prefix: String::new(),
                max_payload_bytes: K_SNAPSHOT_MAXIMUM_PAYLOAD_BYTES,
                max_retained_previous_bytes: K_MAX_RETAINED_PREVIOUS_MAPPING_BYTES,
            }),
            generation: AtomicU64::new(0),
        }
    }

    pub fn start(&self, session_id: u32, section_prefix_override: Option<&str>) -> bool {
        self.stop();

        let prefix_base = match section_prefix_override {
            Some(s) if !s.is_empty() => s.to_owned(),
            _ => snapshot_section_name_for_session(session_id),
        };
        let Some(instance_guid) = create_guid_braced_string() else {
            return false;
        };
        let section_prefix = format!("{prefix_base}.{instance_guid}");

        let empty: BTreeMap<Vec<u16>, SnapshotDirectory> = BTreeMap::new();
        let initial_payload_size = serialized_snapshot_size(&empty);
        let Some(slot) = create_generation_mapping(
            &section_prefix,
            K_FIRST_GENERATION,
            initial_payload_size,
            |dst| serialize_snapshot_to(&empty, dst),
            None,
        ) else {
            return false;
        };

        let mut state = self.state.lock();
        state.section_prefix = section_prefix;
        state.current = Some(slot);
        self.generation.store(K_FIRST_GENERATION, Ordering::Release);
        true
    }

    pub fn stop(&self) {
        let mut state = self.state.lock();
        state.current = None;
        state.previous_mappings.clear();
        state.section_prefix.clear();
        self.generation.store(0, Ordering::Release);
    }

    #[must_use]
    pub fn section_name(&self) -> String {
        self.state.lock().section_prefix.clone()
    }

    #[must_use]
    pub fn current_section_name(&self) -> String {
        let state = self.state.lock();
        if state.section_prefix.is_empty() {
            return String::new();
        }
        let generation = self.generation.load(Ordering::Acquire);
        format!("{}.{generation}", state.section_prefix)
    }

    #[must_use]
    pub fn retained_mapping_count(&self) -> usize {
        let state = self.state.lock();
        usize::from(state.current.is_some()) + state.previous_mappings.len()
    }

    #[must_use]
    pub fn retained_mapping_bytes(&self) -> usize {
        let state = self.state.lock();
        let cur = state.current.as_ref().map_or(0, |s| s.total_bytes);
        let prev: usize = state.previous_mappings.iter().map(|s| s.total_bytes).sum();
        cur.saturating_add(prev)
    }

    #[doc(hidden)]
    pub fn set_limits_for_testing(
        &self,
        max_payload_bytes: usize,
        max_retained_previous_bytes: usize,
    ) {
        let mut state = self.state.lock();
        state.max_payload_bytes = max_payload_bytes.min(K_SNAPSHOT_MAXIMUM_PAYLOAD_BYTES);
        state.max_retained_previous_bytes = max_retained_previous_bytes;
    }

    #[must_use]
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn current_generation_and_section_prefix(&self) -> (u64, String) {
        let state = self.state.lock();
        let generation = self.generation.load(Ordering::Acquire);
        if state.section_prefix.is_empty() || generation == 0 {
            return (generation, String::new());
        }
        (generation, state.section_prefix.clone())
    }

    #[must_use]
    pub fn current_generation_and_section_name(&self) -> (u64, String) {
        let state = self.state.lock();
        let generation = self.generation.load(Ordering::Acquire);
        if state.section_prefix.is_empty() || generation == 0 {
            return (generation, String::new());
        }
        (generation, format!("{}.{generation}", state.section_prefix))
    }

    pub fn publish(
        &self,
        directories: &BTreeMap<Vec<u16>, SnapshotDirectory>,
        timings: Option<&mut PublishTimings>,
    ) -> u64 {
        let payload_size = serialized_snapshot_size(directories);
        self.publish_payload(
            payload_size,
            |dst| serialize_snapshot_to(directories, dst),
            timings,
        )
    }

    pub fn publish_pooled_slice(
        &self,
        directories: &[(&[u16], &PooledSnapshotDirectory)],
        timings: Option<&mut PublishTimings>,
    ) -> u64 {
        let payload_size = serialized_pooled_slice_size(directories);
        self.publish_payload(
            payload_size,
            |dst| serialize_pooled_slice_to(directories, dst),
            timings,
        )
    }

    fn publish_payload(
        &self,
        payload_size: usize,
        writer: impl FnOnce(&mut [u8]) -> bool,
        mut timings: Option<&mut PublishTimings>,
    ) -> u64 {
        let mut state = self.state.lock();
        if let Some(t) = timings.as_deref_mut() {
            t.serialization_ms = 0.0;
            t.copy_and_commit_ms = 0.0;
            t.serialized_bytes = payload_size;
        }
        if state.current.is_none() || payload_size == 0 || payload_size > state.max_payload_bytes {
            return 0;
        }

        let op_start = timings.as_ref().map(|_| Instant::now());
        let new_generation = self.generation.load(Ordering::Acquire) + 1;
        let mut serialization_ms = 0.0f64;
        let Some(next_slot) = create_generation_mapping(
            &state.section_prefix,
            new_generation,
            payload_size,
            writer,
            timings.as_ref().map(|_| &mut serialization_ms),
        ) else {
            return 0;
        };

        if let Some(prev) = state.current.replace(next_slot) {
            state.previous_mappings.push_back(prev);
        }
        self.generation.store(new_generation, Ordering::Release);

        while state.previous_mappings.len() > K_MAX_RETAINED_PREVIOUS_MAPPINGS {
            state.previous_mappings.pop_front();
        }
        while state.previous_mappings.len() > 1 {
            let prev_bytes: usize = state.previous_mappings.iter().map(|s| s.total_bytes).sum();
            if prev_bytes <= state.max_retained_previous_bytes {
                break;
            }
            state.previous_mappings.pop_front();
        }

        if let (Some(t), Some(start)) = (timings, op_start) {
            t.serialization_ms = serialization_ms;
            let total_ms = start.elapsed().as_secs_f64() * 1000.0;
            t.copy_and_commit_ms = (total_ms - serialization_ms).max(0.0);
        }
        new_generation
    }
}

fn create_generation_mapping(
    section_prefix: &str,
    generation: u64,
    payload_size: usize,
    writer: impl FnOnce(&mut [u8]) -> bool,
    serialization_ms: Option<&mut f64>,
) -> Option<MappingSlot> {
    if let Some(ms) = serialization_ms.as_ref() {
        let _ = ms;
    }
    if payload_size > K_SNAPSHOT_MAXIMUM_PAYLOAD_BYTES || section_prefix.is_empty() {
        return None;
    }
    let total_size_u64 =
        (SnapshotSharedHeader::WIRE_SIZE as u64).checked_add(payload_size as u64)?;
    let total_size = usize::try_from(total_size_u64).ok()?;

    let name = format!("{section_prefix}.{generation}");
    let wide_name = to_wide_nul(&name);

    // SAFETY: `wide_name` is a valid NUL-terminated UTF-16 section name.
    let raw_mapping = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            ptr::null(),
            PAGE_READWRITE,
            (total_size_u64 >> 32) as u32,
            (total_size_u64 & 0xFFFF_FFFF) as u32,
            wide_name.as_ptr(),
        )
    };
    let mapping = RawHandleGuard::from_raw(raw_mapping)?;
    // SAFETY: `GetLastError` reads the thread-local error code from `CreateFileMappingW`.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return None;
    }

    // SAFETY: `mapping` is a newly created section handle of `total_size` bytes.
    let raw_view =
        unsafe { MapViewOfFile(mapping.as_raw(), FILE_MAP_ALL_ACCESS, 0, 0, total_size) };
    // SAFETY: `raw_view.Value` was just returned by `MapViewOfFile` for `total_size` bytes.
    let mut view = unsafe { MappedViewGuard::from_raw(raw_view.Value, total_size)? };

    {
        let slice = view.as_mut_slice();
        let initial_header = SnapshotSharedHeader {
            format_version: K_SNAPSHOT_FORMAT_VERSION,
            reserved: 0,
            generation: 0,
            payload_size_bytes: payload_size as u64,
        };
        slice[..SnapshotSharedHeader::WIRE_SIZE].copy_from_slice(&initial_header.to_le_bytes());

        let ser_start = Instant::now();
        let wrote = writer(&mut slice[SnapshotSharedHeader::WIRE_SIZE..]);
        if !wrote {
            return None;
        }
        if let Some(ms) = serialization_ms {
            *ms = ser_start.elapsed().as_secs_f64() * 1000.0;
        }
    }

    // Commit generation = non-zero with Release fence + atomic swap (equivalent to
    // MemoryBarrier() + InterlockedExchange64(&header->generation, generation)).
    fence(Ordering::Release);
    // SAFETY: `view.ptr` is page-aligned (`>= 4096`), so `view.ptr + GENERATION_OFFSET (8)`
    // is 8-byte aligned and uniquely owned by this writer until published.
    let gen_atomic = unsafe {
        AtomicU64::from_ptr(view.ptr.add(SnapshotSharedHeader::GENERATION_OFFSET).cast())
    };
    let _ = gen_atomic.swap(generation, Ordering::AcqRel);

    Some(MappingSlot {
        _view: view,
        _mapping: mapping,
        total_bytes: total_size,
    })
}

/// Bounded kernel mapping owner for `StorageSnapshot` v1 sections.
pub(crate) struct StorageSnapshotPublisher {
    mappings: Mutex<VecDeque<RawHandleGuard>>,
}

impl StorageSnapshotPublisher {
    pub(crate) fn new() -> Self {
        Self {
            mappings: Mutex::new(VecDeque::new()),
        }
    }

    pub(crate) fn publish(
        &self,
        section_name: &str,
        payload: &StorageSnapshotPayload,
    ) -> Option<u64> {
        let payload_bytes = compute_storage_snapshot_byte_size(
            payload.root_path.len(),
            payload.nodes.len(),
            payload.name_pool.len(),
        )?;
        if payload_bytes == 0 || payload_bytes > K_STORAGE_SNAPSHOT_MAX_BYTES {
            return None;
        }
        let total_size = usize::try_from(payload_bytes).ok()?;
        let wide_name = to_wide_nul(section_name);

        // SAFETY: `wide_name` is a valid NUL-terminated UTF-16 section name.
        let raw_mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                (payload_bytes >> 32) as u32,
                (payload_bytes & 0xFFFF_FFFF) as u32,
                wide_name.as_ptr(),
            )
        };
        let mapping = RawHandleGuard::from_raw(raw_mapping)?;
        // SAFETY: `GetLastError` reads thread-local last error from `CreateFileMappingW`.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return None;
        }

        // SAFETY: `mapping` is a valid newly created section of `total_size` bytes.
        let raw_view =
            unsafe { MapViewOfFile(mapping.as_raw(), FILE_MAP_ALL_ACCESS, 0, 0, total_size) };
        {
            // SAFETY: `raw_view.Value` is valid for `total_size` bytes until `view` drops.
            let mut view = unsafe { MappedViewGuard::from_raw(raw_view.Value, total_size)? };
            if !serialize_storage_snapshot_into(payload, view.as_mut_slice()) {
                return None;
            }
        }

        let mut guard = self.mappings.lock();
        guard.push_back(mapping);
        while guard.len() > K_MAX_RETAINED_STORAGE_SNAPSHOT_MAPPINGS {
            guard.pop_front();
        }
        Some(payload_bytes)
    }

    pub(crate) fn clear(&self) {
        self.mappings.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use ff_protocol::snapshot_format::{DirectoryEnumerationStatus, SnapshotDirectoryEntry};

    use super::*;

    #[test]
    fn publish_commits_increasing_generations_and_retains_four_mappings() {
        let publisher = SnapshotPublisher::new();
        let test_prefix = format!(r"Local\FastFiles.TestSnapshot.{}", std::process::id());
        assert!(publisher.start(99, Some(&test_prefix)));
        assert_eq!(publisher.current_generation(), K_FIRST_GENERATION);
        assert!(publisher.current_section_name().ends_with(".1"));

        for step in 0..6u32 {
            let mut map = BTreeMap::new();
            let dir_path: Vec<u16> = r"C:\Test".encode_utf16().collect();
            map.insert(
                dir_path,
                SnapshotDirectory {
                    status: DirectoryEnumerationStatus::Success,
                    entries: vec![SnapshotDirectoryEntry {
                        name: format!("file_{step}.txt").encode_utf16().collect(),
                        is_directory: false,
                        size_bytes: u64::from(step) * 10,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            );
            let mut timings = PublishTimings::default();
            let gen_id = publisher.publish(&map, Some(&mut timings));
            assert_eq!(gen_id, K_FIRST_GENERATION + u64::from(step) + 1);
            assert!(timings.serialized_bytes > 0);
        }

        assert_eq!(
            publisher.state.lock().previous_mappings.len(),
            K_MAX_RETAINED_PREVIOUS_MAPPINGS
        );
        publisher.stop();
        assert_eq!(publisher.current_generation(), 0);
    }

    #[test]
    fn storage_snapshot_publisher_maps_and_bounds_two_sections() {
        let ssp = StorageSnapshotPublisher::new();
        let payload = StorageSnapshotPayload {
            root_path: r"C:\Test".encode_utf16().collect(),
            is_partial: false,
            nodes: Vec::new(),
            name_pool: Vec::new(),
        };
        for idx in 0..4u64 {
            let name = format!(
                r"Local\FastFiles.TestStorageSnapshot.{}.{idx}",
                std::process::id()
            );
            let bytes = ssp.publish(&name, &payload);
            assert!(bytes.is_some());
        }
        assert_eq!(
            ssp.mappings.lock().len(),
            K_MAX_RETAINED_STORAGE_SNAPSHOT_MAPPINGS
        );
        ssp.clear();
        assert_eq!(ssp.mappings.lock().len(), 0);
    }
}
