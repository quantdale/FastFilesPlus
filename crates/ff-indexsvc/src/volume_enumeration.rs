//! Service-controlled fixed NTFS volume enumeration and connection-scoped `VolumeId` resolution.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use ff_protocol::commands::{VolumeId, VolumeInfo};
use parking_lot::Mutex;
use windows_sys::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};

const DRIVE_FIXED: u32 = 3;

struct VolumeMapState {
    drive_to_id: BTreeMap<char, u32>,
    next_id: u32,
}

static VOLUME_MAP: OnceLock<Mutex<VolumeMapState>> = OnceLock::new();

fn volume_map() -> &'static Mutex<VolumeMapState> {
    VOLUME_MAP.get_or_init(|| {
        Mutex::new(VolumeMapState {
            drive_to_id: BTreeMap::new(),
            next_id: 1,
        })
    })
}

fn id_for_drive_letter(drive_letter: char) -> u32 {
    let mut guard = volume_map().lock();
    if let Some(&id) = guard.drive_to_id.get(&drive_letter) {
        return id;
    }
    let id = guard.next_id;
    guard.next_id = guard.next_id.saturating_add(1);
    guard.drive_to_id.insert(drive_letter, id);
    id
}

/// Returns `true` iff `drive_letter` is currently a fixed NTFS volume (excluding ReFS/removable).
pub fn is_fixed_ntfs_volume(drive_letter: char) -> bool {
    if !drive_letter.is_ascii_alphabetic() {
        return false;
    }
    let upper = drive_letter.to_ascii_uppercase();
    let root = [upper as u16, u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a NUL-terminated UTF-16 drive root string.
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return false;
    }
    let mut fs_name = [0u16; 261];
    // SAFETY: `root` is NUL-terminated and `fs_name` has length `fs_name.len()`.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return false;
    }
    let len = fs_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name.len());
    let name = String::from_utf16_lossy(&fs_name[..len]);
    name.eq_ignore_ascii_case("NTFS")
}

/// Enumerates all currently mounted fixed NTFS volumes, assigning stable
/// process-lifetime `VolumeId`s.
pub fn enumerate_fixed_ntfs_volumes() -> Vec<VolumeInfo> {
    let mut volumes = Vec::new();
    // SAFETY: `GetLogicalDrives` takes no arguments and returns a 26-bit drive bitmask.
    let drive_mask = unsafe { GetLogicalDrives() };
    for idx in 0u8..26 {
        if (drive_mask & (1u32 << idx)) == 0 {
            continue;
        }
        let letter = (b'A' + idx) as char;
        if !is_fixed_ntfs_volume(letter) {
            continue;
        }
        volumes.push(VolumeInfo {
            id: VolumeId(id_for_drive_letter(letter)),
            drive_letter: u16::from(letter as u8),
        });
    }
    volumes
}

/// Resolves a previously issued `VolumeId` back to its drive letter, re-verifying
/// that it still points to a fixed NTFS volume.
pub fn resolve_volume_id_to_drive_letter(id: VolumeId) -> Option<char> {
    let resolved = {
        let guard = volume_map().lock();
        guard
            .drive_to_id
            .iter()
            .find_map(|(&letter, &mapped)| if mapped == id.0 { Some(letter) } else { None })
    }?;
    if !is_fixed_ntfs_volume(resolved) {
        return None;
    }
    Some(resolved)
}
