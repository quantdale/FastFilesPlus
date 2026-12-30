//! Two-pass FRN-deduped NTFS USN journal reader with MFT re-enrichment.

use std::collections::HashMap;
use std::mem::{offset_of, size_of};
use std::os::windows::io::BorrowedHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use ff_ntfs_parser::mft::{FixupResult, ParsedMftRecord, apply_fixup_and_validate, parse_mft_file};
use ff_ntfs_parser::usn::{decode_usn_file_name_into, for_each_usn_record_view};
use ff_protocol::commands::{
    JournalId, JournalRecordBatchHeader, JournalRecordBatchV2Header, JournalRecordBatchV3Header,
    MessageType, UsnJournalOpenedPayload, VolumeId,
};
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_protocol::frame::{FRAME_HEADER_SIZE, K_MAX_FRAME_SIZE};
use ff_protocol::records::{
    K_MAX_BATCH_RECORD_COUNT, K_USN_FIELD_ALLOCATED_SIZE_BYTES, K_USN_FIELD_ATTRIBUTES,
    K_USN_FIELD_CREATION_TIME, K_USN_FIELD_LAST_ACCESS_TIME, K_USN_FIELD_LAST_MODIFIED_TIME,
    K_USN_FIELD_MASK_ALL, K_USN_FIELD_MASK_REQUIRED_FOR_V1, K_USN_FIELD_MASK_V3, K_USN_FIELD_NAME,
    K_USN_FIELD_PARENT_ID, K_USN_FIELD_SIZE_BYTES, UsnDeltaFixedV1, UsnDeltaFixedV2,
    UsnDeltaFixedV3, UsnDeltaV1, UsnDeltaV2, UsnDeltaV3, downgrade_usn_delta_v3,
    downgrade_usn_delta_v3_to_v1, is_file_name_length_valid, serialize_usn_delta_batch,
    serialize_usn_delta_v2_batch, serialize_usn_delta_v3_batch,
};
use ff_protocol::version::{ProtocolVersion, supports_allocated_size};
use parking_lot::Mutex;
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE, ERROR_SUCCESS,
    GENERIC_READ, GetLastError, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    CREATE_USN_JOURNAL_DATA, FSCTL_CREATE_USN_JOURNAL, FSCTL_GET_NTFS_FILE_RECORD,
    FSCTL_GET_NTFS_VOLUME_DATA, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL,
    NTFS_FILE_RECORD_INPUT_BUFFER, NTFS_FILE_RECORD_OUTPUT_BUFFER, NTFS_VOLUME_DATA_BUFFER,
    READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
};

use crate::file_records::VolumeFileRecords;
use crate::privilege_verification::{
    capture_token_privilege_state, ensure_backup_privilege_enabled, format_group_context,
};
use crate::win32_util::{Win32Handle, to_wide_null};
use crate::write_deadline::write_frame_with_deadline;

const K_BATCH_SIZE: usize = 512;
const K_READ_BUFFER_SIZE: usize = 64 * 1024;
const K_MAX_MFT_RECORD_SIZE: u32 = 64 * 1024;
const K_MFT_SEQUENCE_NUMBER_OFFSET: usize = 16;
const K_MFT_SEGMENT_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
const K_USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
const K_IDLE_POLL_SLICES: usize = 10;
const K_IDLE_POLL_SLICE_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalStreamOutcome {
    /// Intentional stop requested via `should_stop`.
    Cancelled,
    /// Resume USN was pruned or rejected by NTFS (`ERROR_JOURNAL_ENTRY_DELETED` / `ERROR_INVALID_PARAMETER`).
    ResumePositionInvalid,
    /// Privilege, volume open, journal query, or geometry query failed.
    SetupFailed,
    /// Unexpected `FSCTL_READ_USN_JOURNAL` error or short read.
    ReadFailed,
    /// Corrupt or unparseable USN read buffer.
    ParseFailed,
    /// Writing a frame over the control pipe failed.
    TransportFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalInfo {
    pub journal_id: u64,
    pub next_usn: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeGeometry {
    pub record_size: u32,
    pub bytes_per_sector: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalReadResult {
    Ok(usize),
    ResumeInvalid,
    Error(u32),
}

/// Abstract USN journal I/O backend enabling deterministic fault injection and split-buffer
/// resume tests without touching live NTFS journals.
pub trait JournalStreamSource {
    fn ensure_privilege(&mut self) -> bool;
    fn open_volume(&mut self, drive_letter: char) -> bool;
    fn query_or_create_journal(&mut self) -> Option<JournalInfo>;
    fn query_volume_geometry(&mut self) -> Option<VolumeGeometry>;
    fn read_journal(
        &mut self,
        journal_id: u64,
        start_usn: i64,
        buf: &mut [u8],
    ) -> JournalReadResult;
    fn reenrich_mft(&mut self, frn: u64, geom: VolumeGeometry) -> Option<ParsedMftRecord>;
    fn idle_wait(&mut self, should_stop: &AtomicBool);
    fn record_opened_diagnostic(&mut self, _drive_letter: char) {}
}

struct Win32JournalSource {
    volume_handle: Option<Win32Handle>,
    volume_path: String,
    mft_output_buffer: Vec<u8>,
    mft_scratch: Vec<u8>,
    volume_data: NTFS_VOLUME_DATA_BUFFER,
}

impl Win32JournalSource {
    fn new() -> Self {
        Self {
            volume_handle: None,
            volume_path: String::new(),
            mft_output_buffer: Vec::new(),
            mft_scratch: Vec::new(),
            volume_data: NTFS_VOLUME_DATA_BUFFER::default(),
        }
    }
}

impl JournalStreamSource for Win32JournalSource {
    fn ensure_privilege(&mut self) -> bool {
        ensure_backup_privilege_enabled()
    }

    fn open_volume(&mut self, drive_letter: char) -> bool {
        let volume_path = format!(r"\\.\{}:", drive_letter.to_ascii_uppercase());
        let wide_vol = to_wide_null(&volume_path);
        // SAFETY: Opening raw volume handle with `FILE_FLAG_BACKUP_SEMANTICS`.
        let raw_vol = unsafe {
            CreateFileW(
                wide_vol.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        let Some(handle) = Win32Handle::from_raw(raw_vol) else {
            return false;
        };
        self.volume_path = volume_path;
        self.volume_handle = Some(handle);
        true
    }

    fn query_or_create_journal(&mut self) -> Option<JournalInfo> {
        let handle = self.volume_handle.as_ref()?.as_raw();
        let data = query_or_create_usn_journal(handle)?;
        Some(JournalInfo {
            journal_id: data.UsnJournalID,
            next_usn: data.NextUsn as u64,
        })
    }

    fn query_volume_geometry(&mut self) -> Option<VolumeGeometry> {
        let handle = self.volume_handle.as_ref()?.as_raw();
        let mut volume_data = NTFS_VOLUME_DATA_BUFFER::default();
        let mut bytes_returned = 0u32;
        // SAFETY: `handle` is open; `volume_data` matches `FSCTL_GET_NTFS_VOLUME_DATA`.
        let got_geom = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_GET_NTFS_VOLUME_DATA,
                std::ptr::null(),
                0,
                (&raw mut volume_data) as *mut core::ffi::c_void,
                size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        } != 0;
        if !got_geom {
            return None;
        }
        let geom = VolumeGeometry {
            record_size: volume_data.BytesPerFileRecordSegment,
            bytes_per_sector: volume_data.BytesPerSector,
        };
        if geom.record_size == 0
            || geom.record_size > K_MAX_MFT_RECORD_SIZE
            || geom.bytes_per_sector == 0
        {
            return None;
        }
        let out_buf_size = offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer)
            + geom.record_size as usize;
        self.volume_data = volume_data;
        self.mft_output_buffer.resize(out_buf_size, 0);
        self.mft_scratch.resize(geom.record_size as usize, 0);
        Some(geom)
    }

    fn read_journal(
        &mut self,
        journal_id: u64,
        start_usn: i64,
        buf: &mut [u8],
    ) -> JournalReadResult {
        let Some(handle) = self.volume_handle.as_ref().map(Win32Handle::as_raw) else {
            return JournalReadResult::Error(ERROR_INVALID_PARAMETER);
        };
        let read_req = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: start_usn,
            ReasonMask: 0xFFFF_FFFF,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: journal_id,
        };
        let mut read_bytes_returned = 0u32;
        // SAFETY: `handle` is open; `read_req` and `buf` match `FSCTL_READ_USN_JOURNAL`.
        let ok = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_READ_USN_JOURNAL,
                (&raw const read_req) as *const core::ffi::c_void,
                size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                buf.len() as u32,
                &mut read_bytes_returned,
                std::ptr::null_mut(),
            )
        } != 0;
        if !ok {
            // SAFETY: Thread-local `GetLastError` read.
            let err = unsafe { GetLastError() };
            if err == ERROR_JOURNAL_ENTRY_DELETED || err == ERROR_INVALID_PARAMETER {
                JournalReadResult::ResumeInvalid
            } else {
                JournalReadResult::Error(err)
            }
        } else {
            JournalReadResult::Ok(read_bytes_returned as usize)
        }
    }

    fn reenrich_mft(&mut self, frn: u64, geom: VolumeGeometry) -> Option<ParsedMftRecord> {
        let handle = self.volume_handle.as_ref()?.as_raw();
        try_reenrich_from_mft(
            handle,
            frn,
            &self.volume_data,
            geom.record_size,
            geom.bytes_per_sector,
            &mut self.mft_output_buffer,
            &mut self.mft_scratch,
        )
    }

    fn idle_wait(&mut self, should_stop: &AtomicBool) {
        for _ in 0..K_IDLE_POLL_SLICES {
            if should_stop.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(K_IDLE_POLL_SLICE_INTERVAL);
        }
    }

    fn record_opened_diagnostic(&mut self, _drive_letter: char) {
        let token_state = capture_token_privilege_state();
        let mut event = DiagnosticEvent {
            category: DiagnosticCategory::VolumeStateTransition,
            code: DiagnosticCode::RawVolumeOpen,
            path: self.volume_path.clone(),
            state: "usn-journal-opened".to_owned(),
            outcome: "succeeded".to_owned(),
            account_name: token_state.account_name,
            account_sid: token_state.account_sid,
            privilege_held: token_state.backup_privilege_held,
            privilege_enabled: token_state.backup_privilege_enabled,
            error_code: ERROR_SUCCESS,
            ..Default::default()
        };
        event.group_context = format_group_context(&token_state.groups);
        let _ = append_diagnostic(&event, DiagnosticFormat::Text);
    }
}

struct PendingUsnEntry {
    usn: u64,
    file_reference_number: u64,
    parent_file_reference_number: u64,
    reason: u32,
    timestamp: u64,
    file_attributes: u32,
    file_name_start: usize,
    file_name_end: usize,
    superseded: bool,
}

fn collect_deduped_usn_entries(
    valid_bytes: &[u8],
    pending_entries: &mut Vec<PendingUsnEntry>,
    frn_to_pending: &mut HashMap<u64, usize>,
) -> Option<u64> {
    pending_entries.clear();
    frn_to_pending.clear();
    let mut record_offset = 8usize;
    for_each_usn_record_view(valid_bytes, |view| {
        let file_name_start = record_offset + usize::from(view.file_name_offset);
        let file_name_end = file_name_start + usize::from(view.file_name_length);
        record_offset += view.record_length as usize;

        let frn = view.file_reference_number;
        let mut reason = view.reason;
        if let Some(&prev_idx) = frn_to_pending.get(&frn) {
            let prev = &mut pending_entries[prev_idx];
            reason |= prev.reason;
            prev.superseded = true;
        }
        frn_to_pending.insert(frn, pending_entries.len());
        pending_entries.push(PendingUsnEntry {
            usn: view.usn,
            file_reference_number: frn,
            parent_file_reference_number: view.parent_file_reference_number,
            reason,
            timestamp: view.timestamp,
            file_attributes: view.file_attributes,
            file_name_start,
            file_name_end,
            superseded: false,
        });
    })
}

fn max_journal_batch_records_bytes(negotiated_version: ProtocolVersion) -> usize {
    let header_size = if negotiated_version.major == 1 {
        JournalRecordBatchHeader::WIRE_SIZE
    } else if !supports_allocated_size(negotiated_version) {
        JournalRecordBatchV2Header::WIRE_SIZE
    } else {
        JournalRecordBatchV3Header::WIRE_SIZE
    };
    (K_MAX_FRAME_SIZE as usize) - FRAME_HEADER_SIZE - header_size - 1
}

fn usn_delta_wire_size_bytes(delta: &UsnDeltaV3, negotiated_version: ProtocolVersion) -> usize {
    let fixed_size = if negotiated_version.major == 1 {
        UsnDeltaFixedV1::WIRE_SIZE
    } else if !supports_allocated_size(negotiated_version) {
        UsnDeltaFixedV2::WIRE_SIZE
    } else {
        UsnDeltaFixedV3::WIRE_SIZE
    };
    fixed_size + delta.file_name.len() * 2
}

fn is_representable_in_legacy_v1(record: &UsnDeltaV3) -> bool {
    if (record.fixed.field_mask & !K_USN_FIELD_MASK_ALL) != 0 {
        return false;
    }
    let required = if (record.fixed.reason & K_USN_REASON_FILE_DELETE) != 0 {
        K_USN_FIELD_PARENT_ID | K_USN_FIELD_NAME
    } else {
        K_USN_FIELD_MASK_REQUIRED_FOR_V1
    };
    (record.fixed.field_mask & required) == required
}

fn send_journal_opened(
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    journal_id: u64,
    current_usn: u64,
    transport_failed: Option<&AtomicBool>,
) -> bool {
    let payload = UsnJournalOpenedPayload {
        volume_id,
        journal_id: JournalId(journal_id),
        current_usn,
    }
    .to_le_bytes();
    let _guard = write_mutex.lock();
    write_frame_with_deadline(
        pipe,
        MessageType::UsnJournalOpened.to_u16(),
        &payload,
        transport_failed,
    )
}

fn send_journal_batch(
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    records: &[UsnDeltaV3],
    latest_usn: u64,
    negotiated_version: ProtocolVersion,
    transport_failed: Option<&AtomicBool>,
) -> bool {
    if negotiated_version.major == 1 {
        let legacy: Vec<UsnDeltaV1> = records
            .iter()
            .filter(|r| is_representable_in_legacy_v1(r))
            .map(downgrade_usn_delta_v3_to_v1)
            .collect();
        let (serialized, serialized_count) = serialize_usn_delta_batch(&legacy);
        let header = JournalRecordBatchHeader {
            volume_id,
            record_count: serialized_count,
            latest_usn,
        };
        let total_payload = JournalRecordBatchHeader::WIRE_SIZE + serialized.len();
        if FRAME_HEADER_SIZE + total_payload > K_MAX_FRAME_SIZE as usize {
            return false;
        }
        let mut payload = Vec::with_capacity(total_payload);
        payload.extend_from_slice(&header.to_le_bytes());
        payload.extend_from_slice(&serialized);
        let _guard = write_mutex.lock();
        return write_frame_with_deadline(
            pipe,
            MessageType::JournalRecordBatch.to_u16(),
            &payload,
            transport_failed,
        );
    }

    if !supports_allocated_size(negotiated_version) {
        let v2_records: Vec<UsnDeltaV2> = records
            .iter()
            .filter(|r| (r.fixed.field_mask & !K_USN_FIELD_MASK_V3) == 0)
            .map(downgrade_usn_delta_v3)
            .collect();
        let (serialized, serialized_count) = serialize_usn_delta_v2_batch(&v2_records);
        let header = JournalRecordBatchV2Header {
            volume_id,
            record_count: serialized_count,
            latest_usn,
            record_format_version: 2,
        };
        let total_payload = JournalRecordBatchV2Header::WIRE_SIZE + serialized.len();
        if FRAME_HEADER_SIZE + total_payload > K_MAX_FRAME_SIZE as usize {
            return false;
        }
        let mut payload = Vec::with_capacity(total_payload);
        payload.extend_from_slice(&header.to_le_bytes());
        payload.extend_from_slice(&serialized);
        let _guard = write_mutex.lock();
        return write_frame_with_deadline(
            pipe,
            MessageType::JournalRecordBatchV2.to_u16(),
            &payload,
            transport_failed,
        );
    }

    let (serialized, serialized_count) = serialize_usn_delta_v3_batch(records);
    let header = JournalRecordBatchV3Header {
        volume_id,
        record_count: serialized_count,
        latest_usn,
        record_format_version: 3,
    };
    let total_payload = JournalRecordBatchV3Header::WIRE_SIZE + serialized.len();
    if FRAME_HEADER_SIZE + total_payload > K_MAX_FRAME_SIZE as usize {
        return false;
    }
    let mut payload = Vec::with_capacity(total_payload);
    payload.extend_from_slice(&header.to_le_bytes());
    payload.extend_from_slice(&serialized);
    let _guard = write_mutex.lock();
    write_frame_with_deadline(
        pipe,
        MessageType::JournalRecordBatchV3.to_u16(),
        &payload,
        transport_failed,
    )
}

fn try_reenrich_from_mft(
    volume_handle: HANDLE,
    frn: u64,
    volume_data: &NTFS_VOLUME_DATA_BUFFER,
    record_size: u32,
    bytes_per_sector: u32,
    output_buffer: &mut [u8],
    scratch: &mut [u8],
) -> Option<ParsedMftRecord> {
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
    let rec_slice = &mut scratch[..returned_len as usize];
    rec_slice.copy_from_slice(&output_buffer[header_bytes..header_bytes + returned_len as usize]);
    if apply_fixup_and_validate(rec_slice, bytes_per_sector) != FixupResult::Ok {
        return None;
    }
    let expected_seq = (frn >> 48) as u16;
    if expected_seq != 0 && rec_slice.len() >= K_MFT_SEQUENCE_NUMBER_OFFSET + 2 {
        let actual_seq = u16::from_le_bytes([
            rec_slice[K_MFT_SEQUENCE_NUMBER_OFFSET],
            rec_slice[K_MFT_SEQUENCE_NUMBER_OFFSET + 1],
        ]);
        if actual_seq != expected_seq {
            return None;
        }
    }
    let total_clusters = volume_data.TotalClusters.max(0) as u64;
    let mut other_records = VolumeFileRecords::new(volume_handle, volume_data);
    parse_mft_file(rec_slice, frn, total_clusters, &mut other_records)
}

fn query_or_create_usn_journal(volume_handle: HANDLE) -> Option<USN_JOURNAL_DATA_V0> {
    let mut journal_data = USN_JOURNAL_DATA_V0::default();
    let mut bytes_returned = 0u32;
    // SAFETY: `volume_handle` is open and `journal_data` matches `FSCTL_QUERY_USN_JOURNAL`.
    let mut ok = unsafe {
        DeviceIoControl(
            volume_handle,
            FSCTL_QUERY_USN_JOURNAL,
            std::ptr::null(),
            0,
            (&raw mut journal_data) as *mut core::ffi::c_void,
            size_of::<USN_JOURNAL_DATA_V0>() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    } != 0;

    // SAFETY: Thread-local `GetLastError` read after `FSCTL_QUERY_USN_JOURNAL`.
    if !ok && unsafe { GetLastError() } == ERROR_JOURNAL_NOT_ACTIVE {
        let create_data = CREATE_USN_JOURNAL_DATA {
            MaximumSize: 32 * 1024 * 1024,
            AllocationDelta: 4 * 1024 * 1024,
        };
        // SAFETY: `volume_handle` is open and `create_data` matches `FSCTL_CREATE_USN_JOURNAL`.
        let created = unsafe {
            DeviceIoControl(
                volume_handle,
                FSCTL_CREATE_USN_JOURNAL,
                (&raw const create_data) as *const core::ffi::c_void,
                size_of::<CREATE_USN_JOURNAL_DATA>() as u32,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        } != 0;
        if created {
            // SAFETY: Re-querying freshly created USN journal.
            ok = unsafe {
                DeviceIoControl(
                    volume_handle,
                    FSCTL_QUERY_USN_JOURNAL,
                    std::ptr::null(),
                    0,
                    (&raw mut journal_data) as *mut core::ffi::c_void,
                    size_of::<USN_JOURNAL_DATA_V0>() as u32,
                    &mut bytes_returned,
                    std::ptr::null_mut(),
                )
            } != 0;
        }
    }

    if ok { Some(journal_data) } else { None }
}

/// Streams real USN journal deltas for `drive_letter` starting at `resume_usn`.
#[allow(clippy::too_many_arguments)]
pub fn run_usn_journal_stream(
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    drive_letter: char,
    resume_usn: u64,
    negotiated_version: ProtocolVersion,
    should_stop: &AtomicBool,
    transport_failed: Option<&AtomicBool>,
) -> JournalStreamOutcome {
    let mut source = Win32JournalSource::new();
    run_usn_journal_stream_with_source(
        &mut source,
        pipe,
        write_mutex,
        volume_id,
        drive_letter,
        resume_usn,
        negotiated_version,
        should_stop,
        transport_failed,
    )
}

/// Streams USN journal deltas from `source` starting at `resume_usn`.
///
/// Split-buffer resume convention:
/// - Intermediate chunks within a single `FSCTL_READ_USN_JOURNAL` buffer report
///   `latest_usn = last_record_usn_in_chunk` (inclusive NTFS record boundary, never
///   skipping unsent records in subsequent chunks of the same buffer).
/// - The final chunk of a buffer reports `latest_usn = buffer_next_usn` (strict NTFS
///   continuation after all records in the buffer).
/// - If all records in a buffer are filtered out (or a read advances `next_usn` with
///   zero records), an empty checkpoint batch is sent with `latest_usn = buffer_next_usn`
///   so the engine advances durably past the filtered tail.
#[allow(clippy::too_many_arguments)]
pub fn run_usn_journal_stream_with_source<S: JournalStreamSource>(
    source: &mut S,
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    drive_letter: char,
    resume_usn: u64,
    negotiated_version: ProtocolVersion,
    should_stop: &AtomicBool,
    transport_failed: Option<&AtomicBool>,
) -> JournalStreamOutcome {
    run_usn_journal_stream_inner(
        source,
        pipe,
        write_mutex,
        volume_id,
        drive_letter,
        resume_usn,
        negotiated_version,
        should_stop,
        transport_failed,
        K_BATCH_SIZE,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_usn_journal_stream_inner<S: JournalStreamSource>(
    source: &mut S,
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    drive_letter: char,
    resume_usn: u64,
    negotiated_version: ProtocolVersion,
    should_stop: &AtomicBool,
    transport_failed: Option<&AtomicBool>,
    batch_record_limit: usize,
) -> JournalStreamOutcome {
    let batch_record_limit = batch_record_limit
        .max(1)
        .min(K_MAX_BATCH_RECORD_COUNT as usize);

    if should_stop.load(Ordering::Acquire) {
        return JournalStreamOutcome::Cancelled;
    }
    if !source.ensure_privilege() {
        return JournalStreamOutcome::SetupFailed;
    }
    if !source.open_volume(drive_letter) {
        return JournalStreamOutcome::SetupFailed;
    }
    let Some(journal_info) = source.query_or_create_journal() else {
        return JournalStreamOutcome::SetupFailed;
    };
    let Some(geom) = source.query_volume_geometry() else {
        return JournalStreamOutcome::SetupFailed;
    };
    if geom.record_size == 0
        || geom.record_size > K_MAX_MFT_RECORD_SIZE
        || geom.bytes_per_sector == 0
    {
        return JournalStreamOutcome::SetupFailed;
    }

    if should_stop.load(Ordering::Acquire) {
        return JournalStreamOutcome::Cancelled;
    }

    if !send_journal_opened(
        pipe,
        write_mutex,
        volume_id,
        journal_info.journal_id,
        journal_info.next_usn,
        transport_failed,
    ) {
        return if should_stop.load(Ordering::Acquire) {
            JournalStreamOutcome::Cancelled
        } else {
            JournalStreamOutcome::TransportFailed
        };
    }

    source.record_opened_diagnostic(drive_letter);

    let mut start_usn = resume_usn as i64;
    let mut read_buffer = vec![0u8; K_READ_BUFFER_SIZE];
    let mut batch: Vec<UsnDeltaV3> = Vec::with_capacity(batch_record_limit);
    let mut pending_entries: Vec<PendingUsnEntry> = Vec::new();
    let mut frn_to_pending: HashMap<u64, usize> = HashMap::new();
    let mut name_scratch: Vec<u16> = Vec::with_capacity(255);
    let max_batch_records_bytes = max_journal_batch_records_bytes(negotiated_version);
    let mut latest_usn_in_batch = resume_usn;

    while !should_stop.load(Ordering::Acquire) {
        let read_bytes_returned =
            match source.read_journal(journal_info.journal_id, start_usn, &mut read_buffer) {
                JournalReadResult::Ok(n) => n,
                JournalReadResult::ResumeInvalid => {
                    return if should_stop.load(Ordering::Acquire) {
                        JournalStreamOutcome::Cancelled
                    } else {
                        JournalStreamOutcome::ResumePositionInvalid
                    };
                }
                JournalReadResult::Error(_) => {
                    return if should_stop.load(Ordering::Acquire) {
                        JournalStreamOutcome::Cancelled
                    } else {
                        JournalStreamOutcome::ReadFailed
                    };
                }
            };
        if read_bytes_returned < 8 || read_bytes_returned > read_buffer.len() {
            return if should_stop.load(Ordering::Acquire) {
                JournalStreamOutcome::Cancelled
            } else {
                JournalStreamOutcome::ReadFailed
            };
        }

        // Pass 1: zero-alloc USN view decoding and FRN deduplication.
        let valid_bytes = &read_buffer[..read_bytes_returned];
        let Some(next_usn_u64) =
            collect_deduped_usn_entries(valid_bytes, &mut pending_entries, &mut frn_to_pending)
        else {
            return if should_stop.load(Ordering::Acquire) {
                JournalStreamOutcome::Cancelled
            } else {
                JournalStreamOutcome::ParseFailed
            };
        };
        let next_usn = next_usn_u64 as i64;

        // Pass 2: re-enrich each active FRN at most once via MFT and stream batched deltas.
        let mut batch_serialized_bytes = 0usize;
        for entry in &pending_entries {
            if should_stop.load(Ordering::Acquire) {
                return JournalStreamOutcome::Cancelled;
            }
            if entry.superseded {
                continue;
            }

            let enriched = if (entry.reason & K_USN_REASON_FILE_DELETE) == 0 {
                source.reenrich_mft(entry.file_reference_number, geom)
            } else {
                None
            };

            let delta = if let Some(mft) = enriched {
                let name_len_chars = mft.file_name.len() as u16;
                if !is_file_name_length_valid(name_len_chars) {
                    continue;
                }
                UsnDeltaV3 {
                    fixed: UsnDeltaFixedV3 {
                        usn: entry.usn,
                        file_reference_number: entry.file_reference_number,
                        parent_file_reference_number: mft.parent_file_reference_number,
                        reason: entry.reason,
                        timestamp: entry.timestamp,
                        creation_time: mft.creation_time,
                        last_modified_time: mft.last_modified_time,
                        last_access_time: mft.last_access_time,
                        size_bytes: mft.size_bytes,
                        allocated_size_bytes: mft.allocated_size_bytes,
                        file_attributes: mft.file_attributes,
                        field_mask: K_USN_FIELD_PARENT_ID
                            | K_USN_FIELD_NAME
                            | K_USN_FIELD_SIZE_BYTES
                            | K_USN_FIELD_CREATION_TIME
                            | K_USN_FIELD_LAST_MODIFIED_TIME
                            | K_USN_FIELD_LAST_ACCESS_TIME
                            | K_USN_FIELD_ATTRIBUTES
                            | K_USN_FIELD_ALLOCATED_SIZE_BYTES,
                        file_name_length_chars: name_len_chars,
                    },
                    file_name: mft.file_name,
                }
            } else {
                let Some(name_bytes) = valid_bytes.get(entry.file_name_start..entry.file_name_end)
                else {
                    continue;
                };
                decode_usn_file_name_into(name_bytes, &mut name_scratch);
                let name_len_chars = name_scratch.len() as u16;
                if !is_file_name_length_valid(name_len_chars) {
                    continue;
                }
                UsnDeltaV3 {
                    fixed: UsnDeltaFixedV3 {
                        usn: entry.usn,
                        file_reference_number: entry.file_reference_number,
                        parent_file_reference_number: entry.parent_file_reference_number,
                        reason: entry.reason,
                        timestamp: entry.timestamp,
                        creation_time: 0,
                        last_modified_time: entry.timestamp,
                        last_access_time: 0,
                        size_bytes: 0,
                        allocated_size_bytes: 0,
                        file_attributes: entry.file_attributes,
                        field_mask: K_USN_FIELD_PARENT_ID
                            | K_USN_FIELD_NAME
                            | K_USN_FIELD_LAST_MODIFIED_TIME
                            | K_USN_FIELD_ATTRIBUTES,
                        file_name_length_chars: name_len_chars,
                    },
                    file_name: name_scratch.clone(),
                }
            };

            let wire_bytes = usn_delta_wire_size_bytes(&delta, negotiated_version);
            // Flush ONLY before pushing a subsequent delta so every in-loop flush is strictly
            // an intermediate chunk carrying `latest_usn_in_batch` (never advancing past unsent
            // records in this buffer).
            if !batch.is_empty()
                && (batch.len() >= batch_record_limit
                    || wire_bytes > max_batch_records_bytes.saturating_sub(batch_serialized_bytes))
            {
                if !send_journal_batch(
                    pipe,
                    write_mutex,
                    volume_id,
                    &batch,
                    latest_usn_in_batch,
                    negotiated_version,
                    transport_failed,
                ) {
                    return if should_stop.load(Ordering::Acquire) {
                        JournalStreamOutcome::Cancelled
                    } else {
                        JournalStreamOutcome::TransportFailed
                    };
                }
                batch.clear();
                batch_serialized_bytes = 0;
            }
            batch_serialized_bytes += wire_bytes;
            latest_usn_in_batch = entry.usn;
            batch.push(delta);
        }

        if should_stop.load(Ordering::Acquire) {
            return JournalStreamOutcome::Cancelled;
        }

        let prev_start_usn = start_usn as u64;
        start_usn = next_usn;

        // Final chunk of this buffer: all preceding intermediate chunks succeeded, so advance
        // the engine to the exact NTFS buffer continuation `next_usn_u64`.
        if !batch.is_empty() {
            if !send_journal_batch(
                pipe,
                write_mutex,
                volume_id,
                &batch,
                next_usn_u64,
                negotiated_version,
                transport_failed,
            ) {
                return if should_stop.load(Ordering::Acquire) {
                    JournalStreamOutcome::Cancelled
                } else {
                    JournalStreamOutcome::TransportFailed
                };
            }
            batch.clear();
        } else if next_usn_u64 > prev_start_usn {
            // Filtered tail or empty catch-up read that advanced `next_usn`: emit an empty
            // checkpoint frame so the engine advances durably without stalling or re-reading.
            if !send_journal_batch(
                pipe,
                write_mutex,
                volume_id,
                &[],
                next_usn_u64,
                negotiated_version,
                transport_failed,
            ) {
                return if should_stop.load(Ordering::Acquire) {
                    JournalStreamOutcome::Cancelled
                } else {
                    JournalStreamOutcome::TransportFailed
                };
            }
        } else {
            source.idle_wait(should_stop);
        }
    }

    JournalStreamOutcome::Cancelled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_v2_record(frn: u64, parent_frn: u64, usn: u64, reason: u32, name: &str) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let name_bytes = units.len() * 2;
        let rec_len = (60 + name_bytes + 7) & !7;
        let mut buf = vec![0u8; rec_len];
        buf[0..4].copy_from_slice(&(rec_len as u32).to_le_bytes());
        buf[4..6].copy_from_slice(&2u16.to_le_bytes());
        buf[8..16].copy_from_slice(&frn.to_le_bytes());
        buf[16..24].copy_from_slice(&parent_frn.to_le_bytes());
        buf[24..32].copy_from_slice(&usn.to_le_bytes());
        buf[32..40].copy_from_slice(&134_000_000_000_000_000u64.to_le_bytes());
        buf[40..44].copy_from_slice(&reason.to_le_bytes());
        buf[52..56].copy_from_slice(&0x20u32.to_le_bytes());
        buf[56..58].copy_from_slice(&(name_bytes as u16).to_le_bytes());
        buf[58..60].copy_from_slice(&60u16.to_le_bytes());
        for (i, u) in units.iter().enumerate() {
            buf[60 + i * 2..62 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
        buf
    }

    #[test]
    fn collect_deduped_usn_entries_merges_reasons_and_slices_filenames_zero_alloc() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&9999u64.to_le_bytes());
        buf.extend_from_slice(&build_v2_record(42, 5, 100, 0x0000_0001, "old_name.tmp"));
        buf.extend_from_slice(&build_v2_record(99, 5, 150, 0x0000_0100, "other.txt"));
        buf.extend_from_slice(&build_v2_record(42, 5, 200, 0x0000_0004, "new.log"));

        let mut pending = Vec::new();
        let mut frn_map = HashMap::new();
        let next_usn =
            collect_deduped_usn_entries(&buf, &mut pending, &mut frn_map).expect("valid buffer");
        assert_eq!(next_usn, 9999);
        assert_eq!(pending.len(), 3);
        assert!(pending[0].superseded);
        assert!(!pending[1].superseded);
        assert!(!pending[2].superseded);
        assert_eq!(pending[2].reason, 0x0000_0001 | 0x0000_0004);
        assert_eq!(pending[2].usn, 200);

        let mut scratch = Vec::with_capacity(255);
        decode_usn_file_name_into(
            &buf[pending[1].file_name_start..pending[1].file_name_end],
            &mut scratch,
        );
        assert_eq!(scratch, "other.txt".encode_utf16().collect::<Vec<u16>>());
        decode_usn_file_name_into(
            &buf[pending[2].file_name_start..pending[2].file_name_end],
            &mut scratch,
        );
        assert_eq!(scratch, "new.log".encode_utf16().collect::<Vec<u16>>());
    }

    type MockReadFn = Box<dyn FnMut(i64, &mut [u8]) -> JournalReadResult>;

    struct MockJournalSource {
        privilege_ok: bool,
        open_ok: bool,
        journal: Option<JournalInfo>,
        geometry: Option<VolumeGeometry>,
        reads: std::collections::VecDeque<MockReadFn>,
        recorded_starts: Vec<i64>,
        stop_after_idle: Option<std::sync::Arc<AtomicBool>>,
    }

    impl MockJournalSource {
        fn healthy(journal_id: u64, next_usn: u64) -> Self {
            Self {
                privilege_ok: true,
                open_ok: true,
                journal: Some(JournalInfo {
                    journal_id,
                    next_usn,
                }),
                geometry: Some(VolumeGeometry {
                    record_size: 1024,
                    bytes_per_sector: 512,
                }),
                reads: std::collections::VecDeque::new(),
                recorded_starts: Vec::new(),
                stop_after_idle: None,
            }
        }

        fn push_buf(&mut self, bytes: Vec<u8>) {
            self.reads.push_back(Box::new(move |_start, dst| {
                let n = bytes.len();
                dst[..n].copy_from_slice(&bytes);
                JournalReadResult::Ok(n)
            }));
        }

        fn push_result(&mut self, res: JournalReadResult) {
            self.reads.push_back(Box::new(move |_start, _dst| res));
        }
    }

    impl JournalStreamSource for MockJournalSource {
        fn ensure_privilege(&mut self) -> bool {
            self.privilege_ok
        }

        fn open_volume(&mut self, _drive_letter: char) -> bool {
            self.open_ok
        }

        fn query_or_create_journal(&mut self) -> Option<JournalInfo> {
            self.journal
        }

        fn query_volume_geometry(&mut self) -> Option<VolumeGeometry> {
            self.geometry
        }

        fn read_journal(
            &mut self,
            _journal_id: u64,
            start_usn: i64,
            buf: &mut [u8],
        ) -> JournalReadResult {
            self.recorded_starts.push(start_usn);
            if let Some(mut f) = self.reads.pop_front() {
                f(start_usn, buf)
            } else {
                // Idle read: return start_usn with zero records.
                buf[..8].copy_from_slice(&(start_usn as u64).to_le_bytes());
                JournalReadResult::Ok(8)
            }
        }

        fn reenrich_mft(&mut self, _frn: u64, _geom: VolumeGeometry) -> Option<ParsedMftRecord> {
            None
        }

        fn idle_wait(&mut self, should_stop: &AtomicBool) {
            if let Some(flag) = &self.stop_after_idle {
                flag.store(true, Ordering::Release);
            } else {
                should_stop.store(true, Ordering::Release);
            }
        }
    }

    fn make_test_pipe_pair() -> (ff_ipc::handle::OwnedHandle, ff_ipc::handle::OwnedHandle) {
        use std::sync::atomic::AtomicU64;
        use windows_sys::Win32::Foundation::GENERIC_WRITE;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX};
        use windows_sys::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
        };
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(r"\\.\pipe\FastFiles.UsnTest.{}.{}", std::process::id(), id);
        let wide = to_wide_null(&name);
        // SAFETY: Test-local uniquely named pipe pair.
        let server_raw = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                1024 * 1024,
                1024 * 1024,
                0,
                std::ptr::null(),
            )
        };
        // SAFETY: `server_raw` was just returned by `CreateNamedPipeW` and is uniquely owned here.
        let server =
            unsafe { ff_ipc::handle::OwnedHandle::from_raw(server_raw) }.expect("server pipe");
        // SAFETY: Connects client end to the freshly created server pipe above.
        let client_raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        // SAFETY: `client_raw` was just returned by `CreateFileW` and is uniquely owned here.
        let client =
            unsafe { ff_ipc::handle::OwnedHandle::from_raw(client_raw) }.expect("client pipe");
        (server, client)
    }

    fn read_all_frames_from_pipe(reader: &ff_ipc::handle::OwnedHandle) -> Vec<(u16, Vec<u8>)> {
        use ff_ipc::pipe_framing::{FrameReadStatus, read_frame_overlapped_detailed};
        let mut out = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let (status, frame) = read_frame_overlapped_detailed(reader, None, Some(deadline));
            if status != FrameReadStatus::Ok {
                break;
            }
            let Some(f) = frame else {
                break;
            };
            out.push((f.header.message_type, f.payload));
        }
        out
    }

    #[test]
    fn j1_journal_reader_distinguishes_setup_read_parse_resume_invalid_and_cancel() {
        use std::os::windows::io::AsHandle;
        let write_mutex = Mutex::new(());
        let ver = ProtocolVersion::new(3, 0);

        // 1. Setup failures: privilege, open, journal query, geometry query (before UsnJournalOpened).
        for case in 0..4 {
            let (writer, reader) = make_test_pipe_pair();
            let mut src = MockJournalSource::healthy(77, 1000);
            match case {
                0 => src.privilege_ok = false,
                1 => src.open_ok = false,
                2 => src.journal = None,
                3 => src.geometry = None,
                _ => unreachable!(),
            }
            let stop = AtomicBool::new(false);
            let tf = AtomicBool::new(false);
            let outcome = run_usn_journal_stream_inner(
                &mut src,
                writer.as_handle(),
                &write_mutex,
                VolumeId(1),
                'C',
                0,
                ver,
                &stop,
                Some(&tf),
                2,
            );
            drop(writer);
            assert_eq!(outcome, JournalStreamOutcome::SetupFailed, "case {case}");
            assert!(
                read_all_frames_from_pipe(&reader).is_empty(),
                "setup failure case {case} must not emit UsnJournalOpened"
            );
        }

        // 2. ResumePositionInvalid, ReadFailed (error + short read), ParseFailed (after UsnJournalOpened).
        let post_open_cases: Vec<(JournalReadResult, Option<Vec<u8>>, JournalStreamOutcome)> = vec![
            (
                JournalReadResult::ResumeInvalid,
                None,
                JournalStreamOutcome::ResumePositionInvalid,
            ),
            (
                JournalReadResult::Error(5),
                None,
                JournalStreamOutcome::ReadFailed,
            ),
            (
                JournalReadResult::Ok(4),
                None,
                JournalStreamOutcome::ReadFailed,
            ),
            (
                JournalReadResult::Ok(0),
                Some(vec![1, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0, 0]),
                JournalStreamOutcome::ParseFailed,
            ),
        ];
        for (res, raw_buf, expected) in post_open_cases {
            let (writer, reader) = make_test_pipe_pair();
            let mut src = MockJournalSource::healthy(77, 1000);
            if let Some(b) = raw_buf {
                src.push_buf(b);
            } else {
                src.push_result(res);
            }
            let stop = AtomicBool::new(false);
            let tf = AtomicBool::new(false);
            let outcome = run_usn_journal_stream_inner(
                &mut src,
                writer.as_handle(),
                &write_mutex,
                VolumeId(1),
                'C',
                100,
                ver,
                &stop,
                Some(&tf),
                2,
            );
            drop(writer);
            assert_eq!(outcome, expected);
            let frames = read_all_frames_from_pipe(&reader);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].0, MessageType::UsnJournalOpened.to_u16());
        }

        // 3. Intentional cancellation returns Cancelled even if a read returns Error after stop.
        let (writer, _reader) = make_test_pipe_pair();
        let mut src = MockJournalSource::healthy(77, 1000);
        let stop_ref = std::sync::Arc::new(AtomicBool::new(false));
        let stop_clone = std::sync::Arc::clone(&stop_ref);
        src.reads.push_back(Box::new(move |_start, _dst| {
            stop_clone.store(true, Ordering::Release);
            JournalReadResult::Error(995) // ERROR_OPERATION_ABORTED
        }));
        let outcome = run_usn_journal_stream_inner(
            &mut src,
            writer.as_handle(),
            &write_mutex,
            VolumeId(1),
            'C',
            100,
            ver,
            &stop_ref,
            None,
            2,
        );
        assert_eq!(outcome, JournalStreamOutcome::Cancelled);
    }

    #[test]
    fn j3_split_buffer_resume_convention_intermediate_final_and_filtered_tail_v1_v2_v3() {
        use ff_protocol::records::{
            parse_usn_delta_batch, parse_usn_delta_v2_batch, parse_usn_delta_v3_batch,
        };
        use std::os::windows::io::AsHandle;

        let write_mutex = Mutex::new(());
        // Buffer 1: 5 records across USNs 100..500, buffer continuation = 900.
        // With batch_record_limit = 2:
        //   Chunk 1 (intermediate): [100, 200] -> latest_usn = 200 (inclusive boundary!)
        //   Chunk 2 (intermediate): [300, 400] -> latest_usn = 400 (inclusive boundary!)
        //   Chunk 3 (final):        [500]      -> latest_usn = 900 (exact buffer continuation!)
        let mut split_buf = Vec::new();
        split_buf.extend_from_slice(&900u64.to_le_bytes());
        split_buf.extend_from_slice(&build_v2_record(10, 5, 100, 0x100, "a.txt"));
        split_buf.extend_from_slice(&build_v2_record(11, 5, 200, 0x100, "b.txt"));
        split_buf.extend_from_slice(&build_v2_record(12, 5, 300, 0x100, "c.txt"));
        split_buf.extend_from_slice(&build_v2_record(13, 5, 400, 0x100, "d.txt"));
        split_buf.extend_from_slice(&build_v2_record(14, 5, 500, 0x100, "e.txt"));

        // Buffer 2: filtered-empty tail (single record with empty filename filtered out, next_usn = 1200).
        let mut filtered_buf = Vec::new();
        filtered_buf.extend_from_slice(&1200u64.to_le_bytes());
        filtered_buf.extend_from_slice(&build_v2_record(15, 5, 1000, 0x100, ""));

        for version in [
            ProtocolVersion::new(1, 0),
            ProtocolVersion::new(2, 2),
            ProtocolVersion::new(3, 0),
        ] {
            let (writer, reader) = make_test_pipe_pair();
            let mut src = MockJournalSource::healthy(555, 1200);
            src.push_buf(split_buf.clone());
            src.push_buf(filtered_buf.clone());
            let stop = AtomicBool::new(false);
            let outcome = run_usn_journal_stream_inner(
                &mut src,
                writer.as_handle(),
                &write_mutex,
                VolumeId(7),
                'C',
                0,
                version,
                &stop,
                None,
                2,
            );
            drop(writer);
            assert_eq!(outcome, JournalStreamOutcome::Cancelled);

            // Reader must have queried start_usn = 0, then 900, then 1200 (idle -> stop).
            assert_eq!(src.recorded_starts, vec![0, 900, 1200]);

            let frames = read_all_frames_from_pipe(&reader);
            // 1 Opened + 3 chunks from split_buf + 1 empty checkpoint from filtered_buf = 5 frames.
            assert_eq!(frames.len(), 5, "version {version:?}");
            assert_eq!(frames[0].0, MessageType::UsnJournalOpened.to_u16());

            let mut observed_latest_usns = Vec::new();
            let mut observed_counts = Vec::new();
            for (msg_type, payload) in &frames[1..] {
                if version.major == 1 {
                    assert_eq!(*msg_type, MessageType::JournalRecordBatch.to_u16());
                    let hdr = JournalRecordBatchHeader::decode(
                        &payload[..JournalRecordBatchHeader::WIRE_SIZE],
                    )
                    .unwrap();
                    let recs = parse_usn_delta_batch(
                        &payload[JournalRecordBatchHeader::WIRE_SIZE..],
                        hdr.record_count,
                    )
                    .unwrap();
                    assert_eq!(recs.len() as u32, hdr.record_count);
                    observed_latest_usns.push(hdr.latest_usn);
                    observed_counts.push(hdr.record_count);
                } else if !supports_allocated_size(version) {
                    assert_eq!(*msg_type, MessageType::JournalRecordBatchV2.to_u16());
                    let hdr = JournalRecordBatchV2Header::decode(
                        &payload[..JournalRecordBatchV2Header::WIRE_SIZE],
                    )
                    .unwrap();
                    let recs = parse_usn_delta_v2_batch(
                        &payload[JournalRecordBatchV2Header::WIRE_SIZE..],
                        hdr.record_count,
                    )
                    .unwrap();
                    assert_eq!(recs.len() as u32, hdr.record_count);
                    observed_latest_usns.push(hdr.latest_usn);
                    observed_counts.push(hdr.record_count);
                } else {
                    assert_eq!(*msg_type, MessageType::JournalRecordBatchV3.to_u16());
                    let hdr = JournalRecordBatchV3Header::decode(
                        &payload[..JournalRecordBatchV3Header::WIRE_SIZE],
                    )
                    .unwrap();
                    let recs = parse_usn_delta_v3_batch(
                        &payload[JournalRecordBatchV3Header::WIRE_SIZE..],
                        hdr.record_count,
                    )
                    .unwrap();
                    assert_eq!(recs.len() as u32, hdr.record_count);
                    observed_latest_usns.push(hdr.latest_usn);
                    observed_counts.push(hdr.record_count);
                }
            }

            assert_eq!(
                observed_latest_usns,
                vec![200, 400, 900, 1200],
                "version {version:?}"
            );
            if version.major == 1 {
                // Fallback non-MFT records lack full V1 required fields, so V1 serializes 0
                // representable records per frame while still advancing checkpoints safely.
                assert_eq!(observed_counts, vec![0, 0, 0, 0]);
            } else {
                assert_eq!(observed_counts, vec![2, 2, 1, 0], "version {version:?}");
            }
        }
    }
}
