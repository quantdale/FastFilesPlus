//! Safe mounted-drive metadata enumeration (`DriveInfo.h`).

use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows_core::PCWSTR;

use crate::guards::{K_SEM_FAILCRITICALERRORS, K_SEM_NOOPENFILEERRORBOX, ThreadErrorModeGuard};
use crate::util::{from_wide_null, to_wide_null};

pub const DRIVE_UNKNOWN_TYPE: u32 = 0;
pub const DRIVE_NO_ROOT_DIR_TYPE: u32 = 1;
pub const DRIVE_REMOVABLE_TYPE: u32 = 2;
pub const DRIVE_FIXED_TYPE: u32 = 3;
pub const DRIVE_REMOTE_TYPE: u32 = 4;
pub const DRIVE_CDROM_TYPE: u32 = 5;
pub const DRIVE_RAMDISK_TYPE: u32 = 6;

/// Metadata for a mounted logical drive (`A:\`..`Z:\`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DriveMetadata {
    pub root_path: String,
    pub volume_label: String,
    pub file_system: String,
    pub drive_type: u32,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_bytes: u64,
    pub space_known: bool,
}

impl DriveMetadata {
    #[must_use]
    pub fn used_ratio(&self) -> f64 {
        if !self.space_known || self.total_bytes == 0 {
            return 0.0;
        }
        (self.used_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
    }

    #[must_use]
    pub fn display_name(&self) -> String {
        let letter = if self.root_path.len() >= 2 && self.root_path.as_bytes()[1] == b':' {
            &self.root_path[..2]
        } else {
            self.root_path.as_str()
        };
        if !self.volume_label.is_empty() {
            return format!("{} ({letter})", self.volume_label);
        }
        match self.drive_type {
            DRIVE_REMOVABLE_TYPE => format!("Removable Disk ({letter})"),
            DRIVE_REMOTE_TYPE => format!("Network Drive ({letter})"),
            DRIVE_CDROM_TYPE => format!("Optical Drive ({letter})"),
            _ => format!("Local Disk ({letter})"),
        }
    }

    #[must_use]
    pub fn is_ntfs(&self) -> bool {
        self.file_system.eq_ignore_ascii_case("NTFS")
    }

    #[must_use]
    pub const fn is_removable(&self) -> bool {
        self.drive_type == DRIVE_REMOVABLE_TYPE
    }

    #[must_use]
    pub const fn is_network(&self) -> bool {
        self.drive_type == DRIVE_REMOTE_TYPE
    }
}

/// Queries logical drive types, volume labels, and free/total capacity without
/// raising OS critical-error dialogs on unmounted media and without blocking on
/// unreachable `DRIVE_REMOTE` shares.
#[must_use]
pub fn query_all_drive_metadata() -> Vec<DriveMetadata> {
    let mut drives = Vec::new();
    // SAFETY: `GetLogicalDrives` returns a bitmask of currently mounted drive letters.
    let mask = unsafe { GetLogicalDrives() };
    let _error_mode_guard =
        ThreadErrorModeGuard::new(K_SEM_FAILCRITICALERRORS | K_SEM_NOOPENFILEERRORBOX);

    for bit in 0u32..26u32 {
        if (mask & (1u32 << bit)) == 0 {
            continue;
        }
        let letter = (b'A' + bit as u8) as char;
        let root = format!("{letter}:\\");
        let root_wide = to_wide_null(&root);

        // SAFETY: `root_wide` is NUL-terminated UTF-16 (`"X:\\\0"`).
        let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_wide.as_ptr())) };
        if drive_type == DRIVE_UNKNOWN_TYPE || drive_type == DRIVE_NO_ROOT_DIR_TYPE {
            continue;
        }

        let mut info = DriveMetadata {
            root_path: root,
            drive_type,
            ..Default::default()
        };

        // Avoid blocking the UI/caller on potentially offline network shares.
        if drive_type != DRIVE_REMOTE_TYPE {
            let mut label_buf = [0u16; 261];
            let mut fs_buf = [0u16; 64];
            // SAFETY: Output slices are valid mutable UTF-16 buffers with explicit lengths.
            let got_vol = unsafe {
                GetVolumeInformationW(
                    PCWSTR(root_wide.as_ptr()),
                    Some(&mut label_buf),
                    None,
                    None,
                    None,
                    Some(&mut fs_buf),
                )
                .is_ok()
            };
            if got_vol {
                info.volume_label = from_wide_null(&label_buf);
                info.file_system = from_wide_null(&fs_buf);
            }

            let mut avail = 0u64;
            let mut total = 0u64;
            let mut free = 0u64;
            // SAFETY: `avail`, `total`, and `free` are valid out pointers for `GetDiskFreeSpaceExW`.
            let got_space = unsafe {
                GetDiskFreeSpaceExW(
                    PCWSTR(root_wide.as_ptr()),
                    Some(&raw mut avail),
                    Some(&raw mut total),
                    Some(&raw mut free),
                )
                .is_ok()
            };
            if got_space && total > 0 {
                info.total_bytes = total;
                info.free_bytes = free;
                info.used_bytes = total.saturating_sub(free);
                info.space_known = true;
            }
        }

        drives.push(info);
    }

    drives
}

/// Finds the [`DriveMetadata`] matching the drive letter of `path`.
#[must_use]
pub fn find_drive_metadata_for_path<'a>(
    drives: &'a [DriveMetadata],
    path: &str,
) -> Option<&'a DriveMetadata> {
    let bytes = path.as_bytes();
    if bytes.len() < 2 || bytes[1] != b':' {
        return None;
    }
    let target = bytes[0].to_ascii_uppercase();
    drives.iter().find(|d| {
        let db = d.root_path.as_bytes();
        db.len() >= 2 && db[0].to_ascii_uppercase() == target
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_mounted_drives_and_matches_by_path() {
        let drives = query_all_drive_metadata();
        assert!(!drives.is_empty(), "expected at least one mounted drive");
        let first = &drives[0];
        let matched = find_drive_metadata_for_path(&drives, &format!("{}test", first.root_path));
        assert_eq!(matched.map(|d| &d.root_path), Some(&first.root_path));
        assert!(!first.display_name().is_empty());
        assert!(first.used_ratio() >= 0.0 && first.used_ratio() <= 1.0);
    }
}
