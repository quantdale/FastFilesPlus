//! Drive-letter <-> durable [`VolumeKey`] resolution.

use ff_indexstore::identity::VolumeKey;
use windows_sys::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, GetVolumeNameForVolumeMountPointW,
};

const DRIVE_UNKNOWN: u32 = 0;
const DRIVE_NO_ROOT_DIR: u32 = 1;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_CDROM: u32 = 5;

use crate::win32_util::uppercase_ascii_u16;

fn parse_guid_to_windows_bytes(text: &str) -> Option<[u8; 16]> {
    // Format: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee" (36 chars)
    let bytes = text.as_bytes();
    if bytes.len() != 36
        || bytes[8] != b'-'
        || bytes[13] != b'-'
        || bytes[18] != b'-'
        || bytes[23] != b'-'
    {
        return None;
    }
    let data1 = u32::from_str_radix(&text[0..8], 16).ok()?;
    let data2 = u16::from_str_radix(&text[9..13], 16).ok()?;
    let data3 = u16::from_str_radix(&text[14..18], 16).ok()?;
    let d4_hi = u16::from_str_radix(&text[19..23], 16).ok()?;
    let d4_lo = u64::from_str_radix(&text[24..36], 16).ok()?;

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&data1.to_le_bytes());
    out[4..6].copy_from_slice(&data2.to_le_bytes());
    out[6..8].copy_from_slice(&data3.to_le_bytes());
    out[8..10].copy_from_slice(&d4_hi.to_be_bytes());
    out[10..16].copy_from_slice(&d4_lo.to_be_bytes()[2..8]);
    Some(out)
}

/// Resolves a drive letter to its volume GUID, which is known even while the volume cannot be read.
pub(crate) fn resolve_volume_guid_for_drive_letter(drive_letter: u16) -> Option<[u8; 16]> {
    let upper = uppercase_ascii_u16(drive_letter);
    if upper < b'A' as u16 || upper > b'Z' as u16 {
        return None;
    }
    let root_path: [u16; 4] = [upper, b':' as u16, b'\\' as u16, 0];

    let mut mount_point_buf = [0u16; 256];
    // SAFETY: `root_path` is NUL-terminated and `mount_point_buf` has capacity 256 UTF-16 units.
    let got_mount = unsafe {
        GetVolumeNameForVolumeMountPointW(
            root_path.as_ptr(),
            mount_point_buf.as_mut_ptr(),
            mount_point_buf.len() as u32,
        )
    };
    if got_mount == 0 {
        return None;
    }

    let len = mount_point_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(mount_point_buf.len());
    let mount_str = String::from_utf16(&mount_point_buf[..len]).ok()?;
    let open_brace = mount_str.find('{')?;
    let close_brace = mount_str.find('}')?;
    if close_brace <= open_brace + 1 {
        return None;
    }
    let guid_text = &mount_str[open_brace + 1..close_brace];
    parse_guid_to_windows_bytes(guid_text)
}

/// Resolves a drive letter (`'C'` or `b'C' as u16`) to its durable `(volume_guid, serial_number)`.
#[must_use]
pub fn resolve_volume_key_for_drive_letter(drive_letter: u16) -> Option<VolumeKey> {
    let volume_guid = resolve_volume_guid_for_drive_letter(drive_letter)?;
    let upper = uppercase_ascii_u16(drive_letter);
    let root_path: [u16; 4] = [upper, b':' as u16, b'\\' as u16, 0];

    let mut serial_number: u32 = 0;
    // SAFETY: `root_path` is NUL-terminated and optional pointers are null.
    let got_info = unsafe {
        GetVolumeInformationW(
            root_path.as_ptr(),
            std::ptr::null_mut(),
            0,
            &raw mut serial_number,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if got_info == 0 {
        return None;
    }

    Some(VolumeKey::new(volume_guid, serial_number))
}

/// Reverse lookup: finds which currently-mounted local drive letter (returned as
/// uppercase ASCII `u16`, e.g. `b'C' as u16`) corresponds to `key`.
#[must_use]
pub fn resolve_drive_letter_for_volume_key(key: &VolumeKey) -> Option<u16> {
    // SAFETY: `GetLogicalDrives` takes no arguments and returns a bitmask of mounted drives.
    let drive_mask = unsafe { GetLogicalDrives() };
    for idx in 0..26u32 {
        if (drive_mask & (1u32 << idx)) == 0 {
            continue;
        }
        let letter = (b'A' as u16) + idx as u16;
        let root_path: [u16; 4] = [letter, b':' as u16, b'\\' as u16, 0];
        // SAFETY: `root_path` is a valid NUL-terminated drive root string.
        let drive_type = unsafe { GetDriveTypeW(root_path.as_ptr()) };
        if drive_type == DRIVE_REMOTE
            || drive_type == DRIVE_CDROM
            || drive_type == DRIVE_NO_ROOT_DIR
            || drive_type == DRIVE_UNKNOWN
        {
            continue;
        }
        if let Some(candidate) = resolve_volume_key_for_drive_letter(letter)
            && candidate == *key
        {
            return Some(letter);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_guid_matches_windows_uuid_layout() {
        let bytes = parse_guid_to_windows_bytes("4c1b02c1-1234-5678-9abc-def012345678").unwrap();
        assert_eq!(&bytes[0..4], &0x4c1b_02c1u32.to_le_bytes());
        assert_eq!(&bytes[4..6], &0x1234u16.to_le_bytes());
        assert_eq!(&bytes[6..8], &0x5678u16.to_le_bytes());
        assert_eq!(
            &bytes[8..16],
            &[0x9a, 0xbc, 0xde, 0xf0, 0x12, 0x34, 0x56, 0x78]
        );
        assert!(parse_guid_to_windows_bytes("bad").is_none());
    }
}
