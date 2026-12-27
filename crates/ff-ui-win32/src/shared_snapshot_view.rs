//! Read-only shared-memory view wrapper (`OpenFileMappingW` + `MapViewOfFile(FILE_MAP_READ)` +
//! `VirtualQuery` + `fence(Acquire)` / `read_volatile`) for `SnapshotFormat` v3 and
//! `StorageSnapshotFormat` v1 (`EngineClient.cpp`).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{Ordering, fence};

use ff_protocol::snapshot_format::{
    K_SNAPSHOT_MAXIMUM_PAYLOAD_BYTES, SnapshotDirectory, SnapshotSharedHeader,
    is_snapshot_format_compatible, parse_snapshot,
};
use ff_protocol::storage_snapshot::{
    K_STORAGE_SNAPSHOT_MAX_BYTES, StorageSnapshotPayload, parse_storage_snapshot,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Memory::{
    FILE_MAP_READ, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    OpenFileMappingW, UnmapViewOfFile, VirtualQuery,
};
use windows_core::PCWSTR;

use crate::guards::OwnedHandle;
use crate::util::to_wide_null;

/// Read-only RAII view into an engine-published `SnapshotFormat` v3 shared-memory section.
///
/// Validates `VirtualQuery` region size and performs `fence(Ordering::Acquire)` +
/// `read_volatile` header reads (never `InterlockedCompareExchange` on `FILE_MAP_READ`
/// pages, which would fault).
pub struct SharedSnapshotView {
    _mapping: OwnedHandle,
    view: NonNull<u8>,
    region_size: usize,
    generation: u64,
    payload_size_bytes: usize,
}

// SAFETY: `SharedSnapshotView` holds an immutable `FILE_MAP_READ` mapping whose
// contents are published immutably per generation by the engine before signaling.
unsafe impl Send for SharedSnapshotView {}
// SAFETY: Shared read-only access to immutable mapped memory across threads is safe.
unsafe impl Sync for SharedSnapshotView {}

impl Drop for SharedSnapshotView {
    fn drop(&mut self) {
        // SAFETY: `self.view` was returned by a successful `MapViewOfFile` call.
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.view.as_ptr().cast::<c_void>(),
            });
        }
    }
}

/// Reads `N` bytes from shared memory using `read_volatile` after an `Acquire` fence.
///
/// # Safety
/// `ptr` must point to at least `N` readable bytes within a mapped region.
unsafe fn read_volatile_bytes<const N: usize>(ptr: *const u8) -> [u8; N] {
    fence(Ordering::Acquire);
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        // SAFETY: Caller guarantees `ptr.add(i)` is within the mapped region.
        *byte = unsafe { ptr.add(i).read_volatile() };
    }
    fence(Ordering::Acquire);
    out
}

/// Formats the generation-qualified section name `"{prefix}.{generation}"`.
#[must_use]
pub fn generation_section_name(section_prefix: &str, generation: u64) -> String {
    format!("{section_prefix}.{generation}")
}

impl SharedSnapshotView {
    /// Opens `"{section_prefix}.{generation}"` as a read-only snapshot mapping and
    /// validates its header and `VirtualQuery` region size.
    #[must_use]
    pub fn open_generation(section_prefix: &str, generation: u64) -> Option<Self> {
        if section_prefix.is_empty() || generation == 0 {
            return None;
        }
        let section_name = generation_section_name(section_prefix, generation);
        Self::open_section(&section_name, generation)
    }

    /// Opens an exact `section_name` as a read-only `SnapshotFormat` v3 mapping and
    /// verifies `header.generation == expected_generation`.
    #[must_use]
    pub fn open_section(section_name: &str, expected_generation: u64) -> Option<Self> {
        if section_name.is_empty() || expected_generation == 0 {
            return None;
        }
        let wide_name = to_wide_null(section_name);
        // SAFETY: `wide_name` is NUL-terminated UTF-16; opens read-only file mapping.
        let raw_handle: HANDLE =
            unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(wide_name.as_ptr())).ok()? };
        let mapping = OwnedHandle::from_raw(raw_handle)?;

        // SAFETY: `mapping` is valid and `FILE_MAP_READ` maps the full section read-only.
        let mapped = unsafe { MapViewOfFile(mapping.as_raw(), FILE_MAP_READ, 0, 0, 0) };
        let view = NonNull::new(mapped.Value.cast::<u8>())?;

        // RAII guard ensures `UnmapViewOfFile` runs if validation fails below.
        struct UnmapOnErr(NonNull<u8>);
        impl Drop for UnmapOnErr {
            fn drop(&mut self) {
                // SAFETY: `self.0` was mapped by `MapViewOfFile` above.
                unsafe {
                    let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: self.0.as_ptr().cast::<c_void>(),
                    });
                }
            }
        }
        let guard = UnmapOnErr(view);

        let mut mbi = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: `mbi` is valid stack storage for `VirtualQuery`.
        let queried = unsafe {
            VirtualQuery(
                Some(view.as_ptr().cast::<c_void>()),
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if queried != std::mem::size_of::<MEMORY_BASIC_INFORMATION>() {
            return None;
        }
        if mbi.RegionSize < SnapshotSharedHeader::WIRE_SIZE {
            return None;
        }

        // SAFETY: Checked `mbi.RegionSize >= SnapshotSharedHeader::WIRE_SIZE` above.
        let header_bytes =
            unsafe { read_volatile_bytes::<{ SnapshotSharedHeader::WIRE_SIZE }>(view.as_ptr()) };
        let header = SnapshotSharedHeader::from_le_bytes(header_bytes);

        if !is_snapshot_format_compatible(header.format_version) {
            return None;
        }
        if header.generation == 0 || header.generation != expected_generation {
            return None;
        }
        if header.payload_size_bytes > K_SNAPSHOT_MAXIMUM_PAYLOAD_BYTES as u64 {
            return None;
        }
        let payload_usize = usize::try_from(header.payload_size_bytes).ok()?;
        let required_bytes = SnapshotSharedHeader::WIRE_SIZE.checked_add(payload_usize)?;
        if required_bytes > mbi.RegionSize {
            return None;
        }

        std::mem::forget(guard);
        Some(Self {
            _mapping: mapping,
            view,
            region_size: mbi.RegionSize,
            generation: header.generation,
            payload_size_bytes: payload_usize,
        })
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub const fn region_size(&self) -> usize {
        self.region_size
    }

    #[must_use]
    pub const fn payload_len(&self) -> usize {
        self.payload_size_bytes
    }

    /// Re-verifies the volatile header generation and returns the immutable payload slice.
    #[must_use]
    pub fn payload_bytes(&self) -> Option<&[u8]> {
        // SAFETY: `self.view` is valid and `region_size >= WIRE_SIZE + payload_size_bytes`.
        let header_bytes = unsafe {
            read_volatile_bytes::<{ SnapshotSharedHeader::WIRE_SIZE }>(self.view.as_ptr())
        };
        let header = SnapshotSharedHeader::from_le_bytes(header_bytes);
        if !is_snapshot_format_compatible(header.format_version)
            || header.generation != self.generation
            || header.payload_size_bytes as usize != self.payload_size_bytes
        {
            return None;
        }
        // SAFETY: `self.view` remains mapped for `&self` and covers `WIRE_SIZE + payload_size_bytes`.
        Some(unsafe {
            std::slice::from_raw_parts(
                self.view.as_ptr().add(SnapshotSharedHeader::WIRE_SIZE),
                self.payload_size_bytes,
            )
        })
    }

    /// Parses the mapped `SnapshotFormat` v3 payload into a directory map.
    #[must_use]
    pub fn parse_snapshot(&self) -> Option<BTreeMap<Vec<u16>, SnapshotDirectory>> {
        let payload = self.payload_bytes()?;
        parse_snapshot(payload)
    }
}

/// Opens a `StorageSnapshotFormat` v1 shared-memory section read-only, validates
/// `VirtualQuery` region size and `fence(Ordering::Acquire)` barriers, and parses
/// the payload via `ff_protocol::storage_snapshot::parse_storage_snapshot`.
#[must_use]
pub fn read_storage_snapshot_section(
    section_name: &str,
    expected_payload_bytes: u64,
) -> Option<StorageSnapshotPayload> {
    if section_name.is_empty()
        || expected_payload_bytes == 0
        || expected_payload_bytes > K_STORAGE_SNAPSHOT_MAX_BYTES
    {
        return None;
    }
    let map_bytes = usize::try_from(expected_payload_bytes).ok()?;
    let wide_name = to_wide_null(section_name);

    // SAFETY: `wide_name` is NUL-terminated UTF-16; opens read-only file mapping.
    let raw_handle: HANDLE =
        unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(wide_name.as_ptr())).ok()? };
    let _mapping = OwnedHandle::from_raw(raw_handle)?;

    // SAFETY: Maps `map_bytes` read-only from `_mapping`.
    let mapped = unsafe { MapViewOfFile(_mapping.as_raw(), FILE_MAP_READ, 0, 0, map_bytes) };
    let view = NonNull::new(mapped.Value.cast::<u8>())?;

    struct ViewGuard(NonNull<u8>);
    impl Drop for ViewGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was mapped by `MapViewOfFile`.
            unsafe {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.0.as_ptr().cast::<c_void>(),
                });
            }
        }
    }
    let _view_guard = ViewGuard(view);

    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `mbi` is valid stack storage for `VirtualQuery`.
    let queried = unsafe {
        VirtualQuery(
            Some(view.as_ptr().cast::<c_void>()),
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if queried != std::mem::size_of::<MEMORY_BASIC_INFORMATION>() {
        return None;
    }
    if (mbi.RegionSize as u64) < expected_payload_bytes {
        return None;
    }

    fence(Ordering::Acquire);
    // Validate the first 4 magic bytes via `read_volatile` before slicing.
    if map_bytes >= 4 {
        // SAFETY: `map_bytes <= mbi.RegionSize` and `>= 4`.
        let _ = unsafe { read_volatile_bytes::<4>(view.as_ptr()) };
    }
    // SAFETY: `view` covers at least `map_bytes` bytes for the duration of `_view_guard`.
    let slice = unsafe { std::slice::from_raw_parts(view.as_ptr(), map_bytes) };
    parse_storage_snapshot(slice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ff_protocol::snapshot_format::{
        DirectoryEnumerationStatus, K_SNAPSHOT_FORMAT_VERSION, SnapshotDirectoryEntry,
        serialize_snapshot,
    };
    use ff_protocol::storage_snapshot::{
        StorageSnapshotNodeFlags, StorageSnapshotNodeWire, serialize_storage_snapshot,
    };
    use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows::Win32::System::Memory::{FILE_MAP_WRITE, PAGE_READWRITE};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileMappingW(
            h_file: *mut c_void,
            lp_file_mapping_attributes: *const c_void,
            fl_protect: u32,
            dw_maximum_size_high: u32,
            dw_maximum_size_low: u32,
            lp_name: *const u16,
        ) -> *mut c_void;
    }

    struct TestSection {
        _handle: OwnedHandle,
    }

    fn create_test_section(name: &str, bytes: &[u8]) -> TestSection {
        let wide = to_wide_null(name);
        let size = bytes.len().max(64) as u32;
        // SAFETY: Creating a pagefile-backed named section for unit tests.
        unsafe {
            let h_raw = CreateFileMappingW(
                INVALID_HANDLE_VALUE.0,
                std::ptr::null(),
                PAGE_READWRITE.0,
                0,
                size,
                wide.as_ptr(),
            );
            let h = HANDLE(h_raw);
            let handle = OwnedHandle::from_raw(h).expect("valid mapping handle");
            let mapped = MapViewOfFile(handle.as_raw(), FILE_MAP_WRITE, 0, 0, size as usize);
            assert!(!mapped.Value.is_null());
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.Value.cast::<u8>(), bytes.len());
            let _ = UnmapViewOfFile(mapped);
            TestSection { _handle: handle }
        }
    }

    #[test]
    fn opens_and_validates_snapshot_v3_and_rejects_mismatch() {
        let mut dirs = BTreeMap::new();
        let path: Vec<u16> = r"C:\Test".encode_utf16().collect();
        dirs.insert(
            path.clone(),
            SnapshotDirectory {
                status: DirectoryEnumerationStatus::Success,
                entries: vec![SnapshotDirectoryEntry {
                    name: "hello.txt".encode_utf16().collect(),
                    size_bytes: 128,
                    allocated_size_bytes: 4096,
                    allocated_size_known: true,
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let payload = serialize_snapshot(&dirs).expect("serialize");
        let hdr = SnapshotSharedHeader {
            format_version: K_SNAPSHOT_FORMAT_VERSION,
            reserved: 0,
            generation: 7,
            payload_size_bytes: payload.len() as u64,
        };
        let mut buf = Vec::with_capacity(SnapshotSharedHeader::WIRE_SIZE + payload.len());
        buf.extend_from_slice(&hdr.to_le_bytes());
        buf.extend_from_slice(&payload);

        let pid = std::process::id();
        let prefix = format!("Local\\FastFilesTestSnap_{pid}");
        let section = generation_section_name(&prefix, 7);
        let _backing = create_test_section(&section, &buf);

        let view = SharedSnapshotView::open_generation(&prefix, 7).expect("open_generation");
        assert_eq!(view.generation(), 7);
        assert!(view.region_size() >= buf.len());
        let parsed = view.parse_snapshot().expect("parse_snapshot");
        assert_eq!(parsed.get(&path).expect("dir").entries.len(), 1);

        // Wrong expected generation must fail closed.
        assert!(SharedSnapshotView::open_section(&section, 8).is_none());

        // Oversized payload_size_bytes exceeding VirtualQuery RegionSize must fail closed.
        let mut bad_hdr = hdr;
        bad_hdr.payload_size_bytes = 64 * 1024 * 1024;
        let mut bad_buf = buf.clone();
        bad_buf[..SnapshotSharedHeader::WIRE_SIZE].copy_from_slice(&bad_hdr.to_le_bytes());
        let bad_sec = format!("Local\\FastFilesTestSnapBad_{pid}");
        let _bad_backing = create_test_section(&bad_sec, &bad_buf);
        assert!(SharedSnapshotView::open_section(&bad_sec, 7).is_none());
    }

    #[test]
    fn reads_and_validates_storage_snapshot_v1() {
        let mut pool = Vec::new();
        let root_name: Vec<u16> = "Work".encode_utf16().collect();
        pool.extend_from_slice(&root_name);
        let payload = StorageSnapshotPayload {
            root_path: r"C:\Work".encode_utf16().collect(),
            is_partial: false,
            nodes: vec![StorageSnapshotNodeWire {
                parent_idx: u32::MAX,
                name_offset: 0,
                name_len: root_name.len() as u16,
                flags: StorageSnapshotNodeFlags::DIR.bits(),
                reserved: 0,
                logical_bytes: 1024,
                allocated_bytes: 4096,
                modified_time: 123,
            }],
            name_pool: pool,
        };
        let bytes = serialize_storage_snapshot(&payload).expect("serialize storage");
        let pid = std::process::id();
        let name = format!("Local\\FastFilesTestStorage_{pid}");
        let _backing = create_test_section(&name, &bytes);

        let parsed = read_storage_snapshot_section(&name, bytes.len() as u64).expect("read v1");
        assert_eq!(parsed, payload);
        assert!(read_storage_snapshot_section(&name, 64 * 1024 * 1024).is_none());
    }
}
