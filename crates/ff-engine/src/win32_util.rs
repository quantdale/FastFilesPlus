//! Internal Win32 utility helpers and RAII guards for `ff-engine`.

use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, UnmapViewOfFile};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WinGuid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoCreateGuid(pguid: *mut WinGuid) -> i32;
}

pub(crate) fn to_wide_nul(text: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    wide
}

pub(crate) fn u16_to_wide_nul(units: &[u16]) -> Vec<u16> {
    let mut wide = Vec::with_capacity(units.len() + 1);
    wide.extend_from_slice(units);
    wide.push(0);
    wide
}

pub(crate) fn wide_to_string(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

pub(crate) fn create_guid_braced_string() -> Option<String> {
    let mut guid = WinGuid::default();
    // SAFETY: `guid` is a valid stack-allocated `WinGuid` matching COM `GUID`.
    let hr = unsafe { CoCreateGuid(&raw mut guid) };
    if hr < 0 {
        return None;
    }
    Some(format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        guid.data1,
        guid.data2,
        guid.data3,
        guid.data4[0],
        guid.data4[1],
        guid.data4[2],
        guid.data4[3],
        guid.data4[4],
        guid.data4[5],
        guid.data4[6],
        guid.data4[7],
    ))
}

pub(crate) fn extended_api_path_u16(path: &[u16]) -> Vec<u16> {
    let mut normalized: Vec<u16> = path
        .iter()
        .map(|&ch| if ch == b'/' as u16 { b'\\' as u16 } else { ch })
        .collect();
    let starts_with = |prefix: &[u8]| -> bool {
        normalized.len() >= prefix.len()
            && normalized
                .iter()
                .zip(prefix.iter())
                .all(|(&a, &b)| a == u16::from(b))
    };
    if starts_with(br"\\?\") || starts_with(br"\\.\") {
        return normalized;
    }
    if starts_with(br"\\") {
        let mut out = Vec::with_capacity(6 + normalized.len());
        out.extend(br"\\?\UNC\".iter().map(|&b| u16::from(b)));
        out.extend_from_slice(&normalized[2..]);
        return out;
    }
    if normalized.len() >= 2 && normalized[1] == b':' as u16 {
        if normalized.len() == 2 {
            normalized.push(b'\\' as u16);
        }
        let mut out = Vec::with_capacity(4 + normalized.len());
        out.extend(br"\\?\".iter().map(|&b| u16::from(b)));
        out.extend_from_slice(&normalized);
        return out;
    }
    normalized
}

pub(crate) fn normalize_volume_prefix_u16(value: &str) -> Vec<u16> {
    let mut units: Vec<u16> = value.encode_utf16().collect();
    if units.len() < 2 || units[1] != b':' as u16 {
        return Vec::new();
    }
    let ch = units[0];
    let upper = if ch >= b'a' as u16 && ch <= b'z' as u16 {
        ch - (b'a' as u16 - b'A' as u16)
    } else {
        ch
    };
    units.truncate(2);
    units[0] = upper;
    units
}

pub(crate) fn normalize_path_u16(path: &[u16]) -> Vec<u16> {
    let mut out: Vec<u16> = path
        .iter()
        .map(|&ch| if ch == b'/' as u16 { b'\\' as u16 } else { ch })
        .collect();
    if out.starts_with(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]) {
        out.drain(0..4);
    }
    while out.len() > 3 && out.last() == Some(&(b'\\' as u16)) {
        out.pop();
    }
    if out.len() == 2 && out[1] == b':' as u16 {
        out.push(b'\\' as u16);
    }
    if out.len() >= 2 && out[1] == b':' as u16 {
        out[0] = uppercase_ascii_u16(out[0]);
    }
    out
}

pub(crate) fn uppercase_ascii_u16(ch: u16) -> u16 {
    if ch >= b'a' as u16 && ch <= b'z' as u16 {
        ch - (b'a' as u16 - b'A' as u16)
    } else {
        ch
    }
}

pub(crate) struct RawHandleGuard(pub(crate) HANDLE);

// SAFETY: Win32 kernel handles are process-global tokens safe to send across threads.
unsafe impl Send for RawHandleGuard {}
// SAFETY: Sharing `&RawHandleGuard` exposes only the numeric handle for thread-safe Win32 operations.
unsafe impl Sync for RawHandleGuard {}

impl RawHandleGuard {
    pub(crate) fn from_raw(raw: HANDLE) -> Option<Self> {
        if raw.is_null() || raw == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(raw))
        }
    }

    pub(crate) const fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for RawHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is a valid Win32 handle owned exclusively by this guard.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub(crate) struct MappedViewGuard {
    pub(crate) ptr: *mut u8,
    pub(crate) len: usize,
}

// SAFETY: The mapped memory view stays valid until `UnmapViewOfFile` in `Drop`.
unsafe impl Send for MappedViewGuard {}
// SAFETY: Access to the mapped view after publication is synchronized or read-only.
unsafe impl Sync for MappedViewGuard {}

impl MappedViewGuard {
    pub(crate) unsafe fn from_raw(ptr: *mut core::ffi::c_void, len: usize) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self {
                ptr: ptr.cast::<u8>(),
                len,
            })
        }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.ptr` was mapped for at least `self.len` bytes with `FILE_MAP_ALL_ACCESS`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for MappedViewGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            let addr = windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.ptr.cast(),
            };
            // SAFETY: `self.ptr` was returned by `MapViewOfFile` and is unmapped exactly once here.
            unsafe {
                let _ = UnmapViewOfFile(addr);
            }
            self.ptr = ptr::null_mut();
        }
    }
}

#[allow(dead_code)]
pub(crate) const fn memory_basic_info_size() -> usize {
    size_of::<MEMORY_BASIC_INFORMATION>()
}
