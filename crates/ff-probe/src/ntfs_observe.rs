//! Bounded, strictly read-only NTFS/MFT/USN observer probe (`ntfs-observe`).

use std::mem::{offset_of, size_of};
use std::os::windows::io::AsRawHandle;

use ff_indexsvc::privilege_verification::ensure_backup_privilege_enabled;
use ff_ipc::handle::OwnedHandle;
use ff_ntfs_parser::mft::{
    FixupResult, ParsedMftRecord, apply_fixup_and_validate, parse_mft_attributes,
};
use ff_ntfs_parser::usn::decode_usn_record;
use serde::Serialize;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_JOURNAL_ENTRY_DELETED, ERROR_SUCCESS,
    GENERIC_READ, GetLastError, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetVolumeInformationW, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA,
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0,
    NTFS_FILE_RECORD_INPUT_BUFFER, NTFS_FILE_RECORD_OUTPUT_BUFFER, NTFS_VOLUME_DATA_BUFFER,
    READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
};

const K_MFT_SEGMENT_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
const K_ROOT_DIRECTORY_SEGMENT: u64 = 5;
const K_ENUM_BUFFER_SIZE: usize = 64 * 1024;
const K_JOURNAL_BUFFER_SIZE: usize = 64 * 1024;
const K_MAX_PARENT_DEPTH: usize = 64;
const K_MAX_SEMANTICS_RECORDS: usize = 16;
const K_MAX_JOURNAL_BUFFERS: usize = 128;

pub(crate) const PROBE_OBSERVED: i32 = 0;
pub(crate) const PROBE_FAILED: i32 = 1;
pub(crate) const PROBE_BLOCKED: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObserveStatus {
    Observed,
    Blocked,
    Failed,
}

#[must_use]
pub(crate) const fn observe_status_name(status: ObserveStatus) -> &'static str {
    match status {
        ObserveStatus::Observed => "OBSERVED",
        ObserveStatus::Blocked => "BLOCKED",
        ObserveStatus::Failed => "FAILED",
    }
}

#[must_use]
pub(crate) const fn classify_observe_status(
    volume_opened: bool,
    _volume_open_error: u32,
    is_ntfs: bool,
    enum_ok: bool,
    parsed_records: usize,
    journal_queried: bool,
) -> ObserveStatus {
    if !volume_opened || !is_ntfs {
        ObserveStatus::Blocked
    } else if !enum_ok || parsed_records == 0 || !journal_queried {
        ObserveStatus::Failed
    } else {
        ObserveStatus::Observed
    }
}

#[must_use]
pub(crate) fn parse_hex_u64(text: &str) -> Option<u64> {
    if text.is_empty() || text.len() > 20 {
        return None;
    }
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        if hex.is_empty() {
            return None;
        }
        u64::from_str_radix(hex, 16).ok()
    } else {
        text.parse::<u64>().ok()
    }
}

#[must_use]
pub(crate) fn format_hex_u64(value: u64) -> String {
    format!("0x{value:X}")
}

#[must_use]
pub(crate) fn join_parent_path(drive_letter: char, names: &[String]) -> String {
    let mut path = format!("{}:\\", drive_letter.to_ascii_uppercase());
    for (i, name) in names.iter().enumerate() {
        if i != 0 {
            path.push('\\');
        }
        path.push_str(name);
    }
    path
}

/// Walks one `FSCTL_ENUM_USN_DATA` output buffer, invoking `callback` with
/// each structurally valid record's `file_reference_number`.
pub(crate) fn walk_enum_buffer<F>(buffer: &[u8], mut callback: F) -> usize
where
    F: FnMut(u64),
{
    if buffer.len() < 8 {
        return 0;
    }
    let mut visited = 0usize;
    let mut offset = 8usize;
    while offset + 60 <= buffer.len() {
        let rec_len =
            u32::from_le_bytes(buffer[offset..offset + 4].try_into().unwrap_or([0; 4])) as usize;
        if rec_len == 0 || rec_len > buffer.len() - offset {
            break;
        }
        if let Some(decoded) = decode_usn_record(&buffer[offset..offset + rec_len]) {
            callback(decoded.file_reference_number);
            visited += 1;
        } else {
            break;
        }
        offset += rec_len;
    }
    visited
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ObservedRecordJson {
    name: String,
    size: u64,
    parent_path: String,
    file_id: String,
    found: bool,
}

#[derive(Debug, Clone, Default)]
struct ObservedRecord {
    name: String,
    size_bytes: u64,
    parent_path: String,
    found: bool,
}

impl ObservedRecord {
    fn to_json(&self) -> ObservedRecordJson {
        ObservedRecordJson {
            name: self.name.clone(),
            size: self.size_bytes,
            parent_path: self.parent_path.clone(),
            file_id: String::new(),
            found: self.found,
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn is_ntfs_volume(drive_letter: char) -> (bool, String) {
    let root = [
        drive_letter.to_ascii_uppercase() as u16,
        u16::from(b':'),
        u16::from(b'\\'),
        0,
    ];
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
        return (false, String::new());
    }
    let len = fs_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name.len());
    let name = String::from_utf16_lossy(&fs_name[..len]);
    (name.eq_ignore_ascii_case("NTFS"), name)
}

fn open_raw_volume(drive_letter: char) -> Result<OwnedHandle, u32> {
    let _ = ensure_backup_privilege_enabled();
    let volume_path = format!(r"\\.\{}:", drive_letter.to_ascii_uppercase());
    let wide = to_wide_null(&volume_path);
    // SAFETY: Strictly read-only raw volume open (`GENERIC_READ`).
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    // SAFETY: Sole ownership of the newly opened handle is transferred to `OwnedHandle`.
    unsafe { OwnedHandle::from_raw(raw) }.ok_or_else(|| {
        // SAFETY: Thread-local `GetLastError` read.
        unsafe { GetLastError() }
    })
}

struct VolumeGeometry {
    bytes_per_sector: u32,
    bytes_per_record: u32,
    template_size: usize,
}

fn query_geometry(volume_handle: HANDLE) -> Option<VolumeGeometry> {
    let mut volume_data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut bytes_returned = 0u32;
    // SAFETY: `volume_handle` is open and `volume_data` matches `FSCTL_GET_NTFS_VOLUME_DATA`.
    let ok = unsafe {
        DeviceIoControl(
            volume_handle,
            FSCTL_GET_NTFS_VOLUME_DATA,
            std::ptr::null(),
            0,
            (&raw mut volume_data) as *mut core::ffi::c_void,
            size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    } != 0;
    if !ok {
        return None;
    }
    let record_size = volume_data.BytesPerFileRecordSegment;
    let sector_size = volume_data.BytesPerSector;
    if record_size == 0 || sector_size == 0 {
        return None;
    }
    Some(VolumeGeometry {
        bytes_per_sector: sector_size,
        bytes_per_record: record_size,
        template_size: offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer)
            + record_size as usize,
    })
}

fn fetch_parsed_record(
    volume_handle: HANDLE,
    template_size: usize,
    record_size: u32,
    bytes_per_sector: u32,
    frn: u64,
) -> Option<ParsedMftRecord> {
    let mut output_buffer = vec![0u8; template_size];
    let input = NTFS_FILE_RECORD_INPUT_BUFFER {
        FileReferenceNumber: frn as i64,
    };
    let mut bytes_returned = 0u32;
    // SAFETY: `volume_handle` is open; `input` and `output_buffer` match `FSCTL_GET_NTFS_FILE_RECORD`.
    let ok = unsafe {
        DeviceIoControl(
            volume_handle,
            FSCTL_GET_NTFS_FILE_RECORD,
            (&raw const input) as *const core::ffi::c_void,
            size_of::<NTFS_FILE_RECORD_INPUT_BUFFER>() as u32,
            output_buffer.as_mut_ptr() as *mut core::ffi::c_void,
            output_buffer.len() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    } != 0;
    let header_bytes = offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer);
    if !ok || (bytes_returned as usize) < header_bytes {
        return None;
    }
    // SAFETY: `output_buffer` starts with `NTFS_FILE_RECORD_OUTPUT_BUFFER`.
    let out_hdr = unsafe { &*(output_buffer.as_ptr() as *const NTFS_FILE_RECORD_OUTPUT_BUFFER) };
    if ((out_hdr.FileReferenceNumber as u64) & K_MFT_SEGMENT_NUMBER_MASK)
        != (frn & K_MFT_SEGMENT_NUMBER_MASK)
    {
        return None;
    }
    let returned_len = out_hdr.FileRecordLength;
    if returned_len == 0
        || returned_len > record_size
        || (returned_len as usize) > (bytes_returned as usize - header_bytes)
    {
        return None;
    }

    let mut scratch = output_buffer[header_bytes..header_bytes + returned_len as usize].to_vec();
    if apply_fixup_and_validate(&mut scratch, bytes_per_sector) != FixupResult::Ok {
        return None;
    }
    let expected_seq = (frn >> 48) as u16;
    if expected_seq != 0 && scratch.len() >= 18 {
        let actual_seq = u16::from_le_bytes([scratch[16], scratch[17]]);
        if actual_seq != expected_seq {
            return None;
        }
    }
    let mut parsed = parse_mft_attributes(&scratch)?;
    parsed.file_reference_number = frn;
    Some(parsed)
}

fn build_full_path(
    volume_handle: HANDLE,
    template_size: usize,
    record_size: u32,
    bytes_per_sector: u32,
    drive_letter: char,
    frn: u64,
    leaf_name: &str,
) -> String {
    let mut names = vec![leaf_name.to_owned()];
    let mut cursor = frn;
    for _ in 0..K_MAX_PARENT_DEPTH {
        let Some(rec) = fetch_parsed_record(
            volume_handle,
            template_size,
            record_size,
            bytes_per_sector,
            cursor,
        ) else {
            return String::new();
        };
        let parent = rec.parent_file_reference_number;
        if (cursor & K_MFT_SEGMENT_NUMBER_MASK) == K_ROOT_DIRECTORY_SEGMENT {
            break;
        }
        if parent == 0 || parent == cursor {
            return String::new();
        }
        let Some(parent_rec) = fetch_parsed_record(
            volume_handle,
            template_size,
            record_size,
            bytes_per_sector,
            parent,
        ) else {
            return String::new();
        };
        let parent_name = String::from_utf16_lossy(&parent_rec.file_name);
        cursor = parent;
        if (cursor & K_MFT_SEGMENT_NUMBER_MASK) == K_ROOT_DIRECTORY_SEGMENT {
            break;
        }
        if parent_name.is_empty() || parent_name == "." {
            return String::new();
        }
        names.push(parent_name);
    }

    if (cursor & K_MFT_SEGMENT_NUMBER_MASK) != K_ROOT_DIRECTORY_SEGMENT {
        return String::new();
    }
    names.reverse();
    join_parent_path(drive_letter, &names)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SemanticsJson {
    tool: &'static str,
    probe: &'static str,
    mode: &'static str,
    status: &'static str,
    access_mode: &'static str,
    requested_access: [&'static str; 1],
    mutation_operations: u32,
    drive_letter: String,
    filesystem: String,
    volume_opened: bool,
    volume_open_error: u32,
    volume_data_ok: bool,
    bytes_per_sector: u32,
    bytes_per_record: u32,
    volume_serial: String,
    mft_valid_data_length: u64,
    enum_ok: bool,
    enum_error: u32,
    enum_records: usize,
    first_file_reference: String,
    parsed_records: usize,
    parsed_name: String,
    parsed_size: u64,
    parsed_file_reference: String,
    parsed_parent_path: String,
    journal_queried: bool,
    journal_query_error: u32,
    journal_id: String,
    next_usn: String,
    journal_read: bool,
    journal_read_error: u32,
    journal_read_bytes: u32,
    journal_decoded_records: usize,
    file_id_omitted: &'static str,
    reason: String,
}

fn run_semantics(drive_letter: char) -> i32 {
    let (is_ntfs, fs_name) = is_ntfs_volume(drive_letter);
    let mut ev = SemanticsJson {
        tool: "fftest",
        probe: "ntfs-observe",
        mode: "semantics",
        status: observe_status_name(ObserveStatus::Blocked),
        access_mode: "read-only",
        requested_access: ["GENERIC_READ"],
        mutation_operations: 0,
        drive_letter: drive_letter.to_string(),
        filesystem: fs_name.clone(),
        volume_opened: false,
        volume_open_error: 0,
        volume_data_ok: false,
        bytes_per_sector: 0,
        bytes_per_record: 0,
        volume_serial: format_hex_u64(0),
        mft_valid_data_length: 0,
        enum_ok: false,
        enum_error: 0,
        enum_records: 0,
        first_file_reference: format_hex_u64(0),
        parsed_records: 0,
        parsed_name: String::new(),
        parsed_size: 0,
        parsed_file_reference: format_hex_u64(0),
        parsed_parent_path: String::new(),
        journal_queried: false,
        journal_query_error: 0,
        journal_id: format_hex_u64(0),
        next_usn: format_hex_u64(0),
        journal_read: false,
        journal_read_error: 0,
        journal_read_bytes: 0,
        journal_decoded_records: 0,
        file_id_omitted: "normal-filesystem FileId coupling avoided; Name/Size/ParentPath enforced; targeted fetch proves FRN identity",
        reason: String::new(),
    };

    if !is_ntfs {
        ev.reason = if is_ntfs_volume(drive_letter).0 {
            "unexpected filesystem re-query failure".to_owned()
        } else {
            "volume is not NTFS or not queryable".to_owned()
        };
        println!("{}", serde_json::to_string(&ev).unwrap_or_default());
        return PROBE_BLOCKED;
    }

    let handle = match open_raw_volume(drive_letter) {
        Ok(h) => h,
        Err(err) => {
            ev.volume_open_error = err;
            ev.reason = if err == ERROR_ACCESS_DENIED {
                "raw volume open denied (elevation required for production observer)".to_owned()
            } else {
                "raw volume open failed".to_owned()
            };
            println!("{}", serde_json::to_string(&ev).unwrap_or_default());
            return PROBE_BLOCKED;
        }
    };
    ev.volume_opened = true;

    let mut volume_data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut bytes_returned = 0u32;
    // SAFETY: `handle` is open and `volume_data` matches `FSCTL_GET_NTFS_VOLUME_DATA`.
    ev.volume_data_ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            FSCTL_GET_NTFS_VOLUME_DATA,
            std::ptr::null(),
            0,
            (&raw mut volume_data) as *mut core::ffi::c_void,
            size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    } != 0;

    if ev.volume_data_ok {
        ev.bytes_per_sector = volume_data.BytesPerSector;
        ev.bytes_per_record = volume_data.BytesPerFileRecordSegment;
        ev.volume_serial = format_hex_u64(volume_data.VolumeSerialNumber as u64);
        ev.mft_valid_data_length = volume_data.MftValidDataLength.max(0) as u64;
        if ev.bytes_per_sector == 0 || ev.bytes_per_record == 0 {
            ev.volume_data_ok = false;
        }
    }

    if ev.volume_data_ok {
        let mut enum_buffer = vec![0u8; K_ENUM_BUFFER_SIZE];
        let enum_data = MFT_ENUM_DATA_V0 {
            StartFileReferenceNumber: 0,
            LowUsn: 0,
            HighUsn: i64::MAX,
        };
        let mut enum_bytes = 0u32;
        // SAFETY: `handle` is open and `enum_data`/`enum_buffer` match `FSCTL_ENUM_USN_DATA`.
        ev.enum_ok = unsafe {
            DeviceIoControl(
                handle.as_raw_handle(),
                FSCTL_ENUM_USN_DATA,
                (&raw const enum_data) as *const core::ffi::c_void,
                size_of::<MFT_ENUM_DATA_V0>() as u32,
                enum_buffer.as_mut_ptr() as *mut core::ffi::c_void,
                enum_buffer.len() as u32,
                &mut enum_bytes,
                std::ptr::null_mut(),
            )
        } != 0;
        if !ev.enum_ok {
            // SAFETY: Thread-local `GetLastError` read.
            ev.enum_error = unsafe { GetLastError() };
        } else {
            let mut file_refs = Vec::new();
            ev.enum_records = walk_enum_buffer(&enum_buffer[..enum_bytes as usize], |frn| {
                file_refs.push(frn);
            });
            if let Some(&first) = file_refs.first() {
                ev.first_file_reference = format_hex_u64(first);
            }
            let template_size = offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer)
                + ev.bytes_per_record as usize;
            for &frn in &file_refs {
                if ev.parsed_records >= K_MAX_SEMANTICS_RECORDS {
                    break;
                }
                if let Some(parsed) = fetch_parsed_record(
                    handle.as_raw_handle(),
                    template_size,
                    ev.bytes_per_record,
                    ev.bytes_per_sector,
                    frn,
                ) {
                    ev.parsed_records += 1;
                    if ev.parsed_records == 1 {
                        let name = String::from_utf16_lossy(&parsed.file_name);
                        ev.parsed_parent_path = build_full_path(
                            handle.as_raw_handle(),
                            template_size,
                            ev.bytes_per_record,
                            ev.bytes_per_sector,
                            drive_letter,
                            frn,
                            &name,
                        );
                        ev.parsed_name = name;
                        ev.parsed_size = parsed.size_bytes;
                        ev.parsed_file_reference = format_hex_u64(frn);
                    }
                }
            }

            let mut journal_data = USN_JOURNAL_DATA_V0::default();
            let mut journal_bytes = 0u32;
            // SAFETY: `handle` is open and `journal_data` matches `FSCTL_QUERY_USN_JOURNAL`.
            ev.journal_queried = unsafe {
                DeviceIoControl(
                    handle.as_raw_handle(),
                    FSCTL_QUERY_USN_JOURNAL,
                    std::ptr::null(),
                    0,
                    (&raw mut journal_data) as *mut core::ffi::c_void,
                    size_of::<USN_JOURNAL_DATA_V0>() as u32,
                    &mut journal_bytes,
                    std::ptr::null_mut(),
                )
            } != 0;
            if !ev.journal_queried {
                // SAFETY: Thread-local `GetLastError` read.
                ev.journal_query_error = unsafe { GetLastError() };
            } else {
                ev.journal_id = format_hex_u64(journal_data.UsnJournalID);
                ev.next_usn = format_hex_u64(journal_data.NextUsn as u64);
                let read_req = READ_USN_JOURNAL_DATA_V0 {
                    StartUsn: journal_data.NextUsn,
                    ReasonMask: 0xFFFF_FFFF,
                    ReturnOnlyOnClose: 0,
                    Timeout: 0,
                    BytesToWaitFor: 0,
                    UsnJournalID: journal_data.UsnJournalID,
                };
                let mut read_buf = vec![0u8; K_JOURNAL_BUFFER_SIZE];
                let mut read_bytes = 0u32;
                // SAFETY: `handle` is open and `read_req`/`read_buf` match `FSCTL_READ_USN_JOURNAL`.
                ev.journal_read = unsafe {
                    DeviceIoControl(
                        handle.as_raw_handle(),
                        FSCTL_READ_USN_JOURNAL,
                        (&raw const read_req) as *const core::ffi::c_void,
                        size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                        read_buf.as_mut_ptr() as *mut core::ffi::c_void,
                        read_buf.len() as u32,
                        &mut read_bytes,
                        std::ptr::null_mut(),
                    )
                } != 0;
                if !ev.journal_read {
                    // SAFETY: Thread-local `GetLastError` read.
                    ev.journal_read_error = unsafe { GetLastError() };
                } else {
                    ev.journal_read_bytes = read_bytes;
                    let mut off = 8usize;
                    while off + 60 <= read_bytes as usize {
                        let Some(decoded) = decode_usn_record(&read_buf[off..read_bytes as usize])
                        else {
                            break;
                        };
                        ev.journal_decoded_records += 1;
                        let rec_len = decoded.record_length as usize;
                        if rec_len == 0 || rec_len > (read_bytes as usize) - off {
                            break;
                        }
                        off += rec_len;
                    }
                }
            }
        }
    }

    let status = classify_observe_status(
        true,
        ERROR_SUCCESS,
        true,
        ev.enum_ok,
        ev.parsed_records,
        ev.journal_queried,
    );
    ev.status = observe_status_name(status);
    if !ev.volume_data_ok {
        ev.reason = "NTFS volume metadata query failed on an opened volume".to_owned();
    } else if !ev.enum_ok {
        ev.reason = "MFT enumeration (FSCTL_ENUM_USN_DATA) failed on an opened volume".to_owned();
    } else if ev.parsed_records == 0 {
        ev.reason = "MFT enumeration returned no parseable record".to_owned();
    } else if !ev.journal_queried {
        ev.reason = "USN journal query failed on an opened volume".to_owned();
    }

    println!("{}", serde_json::to_string(&ev).unwrap_or_default());
    match status {
        ObserveStatus::Observed => PROBE_OBSERVED,
        ObserveStatus::Blocked => PROBE_BLOCKED,
        ObserveStatus::Failed => PROBE_FAILED,
    }
}

fn observe_one_frn(
    volume_handle: HANDLE,
    geometry: &VolumeGeometry,
    drive_letter: char,
    wanted_frn: u64,
) -> ObservedRecord {
    let mut record = ObservedRecord::default();
    let Some(parsed) = fetch_parsed_record(
        volume_handle,
        geometry.template_size,
        geometry.bytes_per_record,
        geometry.bytes_per_sector,
        wanted_frn,
    ) else {
        return record;
    };
    record.name = String::from_utf16_lossy(&parsed.file_name);
    record.size_bytes = parsed.size_bytes;
    record.parent_path = build_full_path(
        volume_handle,
        geometry.template_size,
        geometry.bytes_per_record,
        geometry.bytes_per_sector,
        drive_letter,
        wanted_frn,
        &record.name,
    );
    record.found = !record.name.is_empty() && !record.parent_path.is_empty();
    record
}

fn run_find(drive_letter: char, args: &[String]) -> i32 {
    let mut wanted = Vec::with_capacity(args.len());
    for arg in args {
        let Some(parsed) = parse_hex_u64(arg) else {
            eprintln!("ntfs-observe: malformed file reference '{arg}'");
            return PROBE_FAILED;
        };
        wanted.push(parsed);
    }

    if !is_ntfs_volume(drive_letter).0 {
        let out = serde_json::json!({
            "tool": "fftest",
            "probe": "ntfs-observe",
            "mode": "find",
            "status": "BLOCKED",
            "accessMode": "read-only",
            "requestedAccess": ["GENERIC_READ"],
            "mutationOperations": 0,
            "driveLetter": drive_letter.to_string(),
            "reason": "volume is not NTFS or not queryable",
            "observed": [],
        });
        println!("{out}");
        return PROBE_BLOCKED;
    }

    let handle = match open_raw_volume(drive_letter) {
        Ok(h) => h,
        Err(err) => {
            let out = serde_json::json!({
                "tool": "fftest",
                "probe": "ntfs-observe",
                "mode": "find",
                "status": "BLOCKED",
                "accessMode": "read-only",
                "requestedAccess": ["GENERIC_READ"],
                "mutationOperations": 0,
                "driveLetter": drive_letter.to_string(),
                "volumeOpenError": err,
                "reason": "raw volume open failed",
                "observed": [],
            });
            println!("{out}");
            return PROBE_BLOCKED;
        }
    };

    let Some(geometry) = query_geometry(handle.as_raw_handle()) else {
        let out = serde_json::json!({
            "tool": "fftest",
            "probe": "ntfs-observe",
            "mode": "find",
            "status": "FAILED",
            "accessMode": "read-only",
            "requestedAccess": ["GENERIC_READ"],
            "mutationOperations": 0,
            "driveLetter": drive_letter.to_string(),
            "reason": "volume metadata query failed",
            "observed": [],
        });
        println!("{out}");
        return PROBE_FAILED;
    };

    let observed: Vec<ObservedRecordJson> = wanted
        .iter()
        .map(|&frn| observe_one_frn(handle.as_raw_handle(), &geometry, drive_letter, frn).to_json())
        .collect();
    let out = serde_json::json!({
        "tool": "fftest",
        "probe": "ntfs-observe",
        "mode": "find",
        "status": "OBSERVED",
        "accessMode": "read-only",
        "requestedAccess": ["GENERIC_READ"],
        "mutationOperations": 0,
        "driveLetter": drive_letter.to_string(),
        "reason": "",
        "observed": observed,
    });
    println!("{out}");
    PROBE_OBSERVED
}

fn run_usn(drive_letter: char, start_usn: u64, args: &[String]) -> i32 {
    let mut wanted = Vec::with_capacity(args.len());
    for arg in args {
        let Some(parsed) = parse_hex_u64(arg) else {
            eprintln!("ntfs-observe: malformed file reference '{arg}'");
            return PROBE_FAILED;
        };
        wanted.push(parsed);
    }

    if !is_ntfs_volume(drive_letter).0 {
        let out = serde_json::json!({
            "tool": "fftest",
            "probe": "ntfs-observe",
            "mode": "usn",
            "status": "BLOCKED",
            "accessMode": "read-only",
            "requestedAccess": ["GENERIC_READ"],
            "mutationOperations": 0,
            "driveLetter": drive_letter.to_string(),
            "reason": "volume is not NTFS or not queryable",
            "observed": [],
        });
        println!("{out}");
        return PROBE_BLOCKED;
    }

    let handle = match open_raw_volume(drive_letter) {
        Ok(h) => h,
        Err(err) => {
            let out = serde_json::json!({
                "tool": "fftest",
                "probe": "ntfs-observe",
                "mode": "usn",
                "status": "BLOCKED",
                "accessMode": "read-only",
                "requestedAccess": ["GENERIC_READ"],
                "mutationOperations": 0,
                "driveLetter": drive_letter.to_string(),
                "volumeOpenError": err,
                "reason": "raw volume open failed",
                "observed": [],
            });
            println!("{out}");
            return PROBE_BLOCKED;
        }
    };

    let geometry = query_geometry(handle.as_raw_handle());
    let mut journal_data = USN_JOURNAL_DATA_V0::default();
    let mut journal_bytes = 0u32;
    let journal_queried = geometry.is_some()
        && unsafe {
            // SAFETY: `handle` is open and `journal_data` matches `FSCTL_QUERY_USN_JOURNAL`.
            DeviceIoControl(
                handle.as_raw_handle(),
                FSCTL_QUERY_USN_JOURNAL,
                std::ptr::null(),
                0,
                (&raw mut journal_data) as *mut core::ffi::c_void,
                size_of::<USN_JOURNAL_DATA_V0>() as u32,
                &mut journal_bytes,
                std::ptr::null_mut(),
            )
        } != 0;

    let Some(geometry) = geometry.filter(|_| journal_queried) else {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        let out = serde_json::json!({
            "tool": "fftest",
            "probe": "ntfs-observe",
            "mode": "usn",
            "status": "FAILED",
            "accessMode": "read-only",
            "requestedAccess": ["GENERIC_READ"],
            "mutationOperations": 0,
            "driveLetter": drive_letter.to_string(),
            "journalQueryError": err,
            "reason": "journal query failed",
            "observed": [],
        });
        println!("{out}");
        return PROBE_FAILED;
    };

    let journal_id = journal_data.UsnJournalID;
    let end_usn = journal_data.NextUsn as u64;
    let mut hits: Vec<(u64, String)> = Vec::new();
    let mut cursor = start_usn;
    let mut read_failure = String::new();
    let mut read_buffer = vec![0u8; K_JOURNAL_BUFFER_SIZE];

    let mut reached_end = false;
    for _ in 0..K_MAX_JOURNAL_BUFFERS {
        let read_req = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: cursor as i64,
            ReasonMask: 0xFFFF_FFFF,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: journal_id,
        };
        let mut read_bytes = 0u32;
        // SAFETY: `handle` is open and `read_req`/`read_buffer` match `FSCTL_READ_USN_JOURNAL`.
        let ok = unsafe {
            DeviceIoControl(
                handle.as_raw_handle(),
                FSCTL_READ_USN_JOURNAL,
                (&raw const read_req) as *const core::ffi::c_void,
                size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                read_buffer.as_mut_ptr() as *mut core::ffi::c_void,
                read_buffer.len() as u32,
                &mut read_bytes,
                std::ptr::null_mut(),
            )
        } != 0;
        if !ok {
            // SAFETY: Thread-local `GetLastError` read.
            let err = unsafe { GetLastError() };
            read_failure = if err == ERROR_JOURNAL_ENTRY_DELETED || err == ERROR_INVALID_PARAMETER {
                "resume range aged out of the journal".to_owned()
            } else {
                "journal read failed".to_owned()
            };
            break;
        }
        if (read_bytes as usize) <= 8 {
            reached_end = true;
            break;
        }

        let next_usn = u64::from_le_bytes(read_buffer[0..8].try_into().unwrap_or([0; 8]));
        let mut offset = 8usize;
        while offset + 60 <= read_bytes as usize {
            let rec_len =
                u32::from_le_bytes(read_buffer[offset..offset + 4].try_into().unwrap_or([0; 4]))
                    as usize;
            if rec_len < 60 || rec_len > (read_bytes as usize) - offset {
                break;
            }
            if let Some(decoded) = decode_usn_record(&read_buffer[offset..read_bytes as usize]) {
                for &want in &wanted {
                    if (decoded.file_reference_number & K_MFT_SEGMENT_NUMBER_MASK)
                        == (want & K_MFT_SEGMENT_NUMBER_MASK)
                    {
                        hits.push((
                            decoded.file_reference_number,
                            String::from_utf16_lossy(&decoded.file_name),
                        ));
                        break;
                    }
                }
            }
            offset += rec_len;
        }
        cursor = next_usn;
        if cursor >= end_usn {
            reached_end = true;
            break;
        }
    }

    if !reached_end && read_failure.is_empty() {
        read_failure = "journal range is too long to read completely".to_owned();
    }

    let mut observed = Vec::with_capacity(wanted.len());
    for want in wanted {
        let mut record = ObservedRecord::default();
        for (hit_frn, hit_name) in &hits {
            if (hit_frn & K_MFT_SEGMENT_NUMBER_MASK) == (want & K_MFT_SEGMENT_NUMBER_MASK) {
                let mft =
                    observe_one_frn(handle.as_raw_handle(), &geometry, drive_letter, *hit_frn);
                if mft.found {
                    record = mft;
                } else {
                    record.name = hit_name.clone();
                    record.size_bytes = 0;
                    record.found = !record.name.is_empty();
                }
                break;
            }
        }
        observed.push(record.to_json());
    }

    let status_str = if read_failure.is_empty() {
        "OBSERVED"
    } else {
        "FAILED"
    };
    let out = serde_json::json!({
        "tool": "fftest",
        "probe": "ntfs-observe",
        "mode": "usn",
        "status": status_str,
        "accessMode": "read-only",
        "requestedAccess": ["GENERIC_READ"],
        "mutationOperations": 0,
        "driveLetter": drive_letter.to_string(),
        "journalId": format_hex_u64(journal_id),
        "startUsn": format_hex_u64(start_usn),
        "endUsn": format_hex_u64(end_usn),
        "reason": read_failure,
        "observed": observed,
    });
    println!("{out}");
    if read_failure.is_empty() {
        PROBE_OBSERVED
    } else {
        PROBE_FAILED
    }
}

/// Runs `fftest ntfs-observe <L> <semantics|find|usn> [...]`.
pub(crate) fn run_ntfs_observe_probe(args: &[String]) -> i32 {
    if args.len() < 2 {
        eprintln!("usage: fftest ntfs-observe <L> <semantics|find|usn> [...]");
        return PROBE_FAILED;
    }
    let letter_arg = &args[0];
    let mut chars = letter_arg.chars();
    let Some(first_ch) = chars.next() else {
        eprintln!("ntfs-observe: drive letter must be a single A-Z character");
        return PROBE_FAILED;
    };
    if chars.next().is_some() || !first_ch.is_ascii_alphabetic() {
        eprintln!("ntfs-observe: drive letter must be a single A-Z character");
        return PROBE_FAILED;
    }
    let drive_letter = first_ch.to_ascii_uppercase();
    let mode = &args[1];

    if mode.eq_ignore_ascii_case("semantics") && args.len() == 2 {
        return run_semantics(drive_letter);
    }
    if mode.eq_ignore_ascii_case("find") && args.len() >= 3 {
        return run_find(drive_letter, &args[2..]);
    }
    if mode.eq_ignore_ascii_case("usn") && args.len() >= 4 {
        let Some(start_usn) = parse_hex_u64(&args[2]) else {
            eprintln!("ntfs-observe: malformed start USN '{}'", args[2]);
            return PROBE_FAILED;
        };
        return run_usn(drive_letter, start_usn, &args[3..]);
    }

    eprintln!("usage: fftest ntfs-observe <L> <semantics|find|usn> [...]");
    PROBE_FAILED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_observe_helpers_behave_deterministically() {
        assert_eq!(observe_status_name(ObserveStatus::Observed), "OBSERVED");
        assert_eq!(observe_status_name(ObserveStatus::Blocked), "BLOCKED");
        assert_eq!(observe_status_name(ObserveStatus::Failed), "FAILED");

        assert_eq!(
            classify_observe_status(false, 5, true, false, 0, false),
            ObserveStatus::Blocked
        );
        assert_eq!(
            classify_observe_status(true, 0, false, false, 0, false),
            ObserveStatus::Blocked
        );
        assert_eq!(
            classify_observe_status(true, 0, true, false, 0, false),
            ObserveStatus::Failed
        );
        assert_eq!(
            classify_observe_status(true, 0, true, true, 1, true),
            ObserveStatus::Observed
        );

        assert_eq!(parse_hex_u64("0x1A"), Some(0x1A));
        assert_eq!(parse_hex_u64("42"), Some(42));
        assert_eq!(parse_hex_u64("0x"), None);
        assert_eq!(parse_hex_u64("xyz"), None);
        assert_eq!(format_hex_u64(0x1234), "0x1234");
        assert_eq!(
            join_parent_path('c', &["Users".to_owned(), "Alice".to_owned()]),
            r"C:\Users\Alice"
        );
    }

    #[test]
    fn walk_enum_buffer_handles_truncated_and_empty_safely() {
        assert_eq!(walk_enum_buffer(&[], |_| {}), 0);
        assert_eq!(walk_enum_buffer(&[0u8; 7], |_| {}), 0);
        assert_eq!(walk_enum_buffer(&[0u8; 8], |_| {}), 0);
    }
}
