//! Two-pass FRN-deduped NTFS USN journal reader with MFT re-enrichment.

use std::collections::HashMap;
use std::mem::{offset_of, size_of};
use std::os::windows::io::BorrowedHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use ff_ntfs_parser::mft::{
    FixupResult, ParsedMftRecord, apply_fixup_and_validate, parse_mft_attributes,
};
use ff_ntfs_parser::usn::{DecodedUsnRecord, decode_usn_record};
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
    Ended,
    ResumePositionInvalid,
}

struct PendingUsnEntry {
    decoded: DecodedUsnRecord,
    superseded: bool,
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
    parse_mft_attributes(rec_slice)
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
    if !ensure_backup_privilege_enabled() {
        return JournalStreamOutcome::Ended;
    }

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
    let Some(volume_handle) = Win32Handle::from_raw(raw_vol) else {
        return JournalStreamOutcome::Ended;
    };

    let Some(journal_data) = query_or_create_usn_journal(volume_handle.as_raw()) else {
        return JournalStreamOutcome::Ended;
    };

    if !send_journal_opened(
        pipe,
        write_mutex,
        volume_id,
        journal_data.UsnJournalID,
        journal_data.NextUsn as u64,
        transport_failed,
    ) {
        return JournalStreamOutcome::Ended;
    }

    {
        let token_state = capture_token_privilege_state();
        let mut event = DiagnosticEvent {
            category: DiagnosticCategory::VolumeStateTransition,
            code: DiagnosticCode::RawVolumeOpen,
            path: volume_path,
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

    let mut volume_data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut bytes_returned = 0u32;
    // SAFETY: `volume_handle` is open; `volume_data` matches `FSCTL_GET_NTFS_VOLUME_DATA`.
    let got_geom = unsafe {
        DeviceIoControl(
            volume_handle.as_raw(),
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
        return JournalStreamOutcome::Ended;
    }

    let record_size = volume_data.BytesPerFileRecordSegment;
    let bytes_per_sector = volume_data.BytesPerSector;
    if record_size == 0 || record_size > K_MAX_MFT_RECORD_SIZE || bytes_per_sector == 0 {
        return JournalStreamOutcome::Ended;
    }

    let out_buf_size =
        offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer) + record_size as usize;
    let mut mft_output_buffer = vec![0u8; out_buf_size];
    let mut mft_scratch = vec![0u8; record_size as usize];

    let mut start_usn = resume_usn as i64;
    let mut read_buffer = vec![0u8; K_READ_BUFFER_SIZE];
    let mut batch: Vec<UsnDeltaV3> = Vec::with_capacity(K_BATCH_SIZE);
    let mut pending_entries: Vec<PendingUsnEntry> = Vec::new();
    let mut frn_to_pending: HashMap<u64, usize> = HashMap::new();
    let max_batch_records_bytes = max_journal_batch_records_bytes(negotiated_version);
    let mut latest_usn_in_batch = resume_usn;
    let mut outcome = JournalStreamOutcome::Ended;

    while !should_stop.load(Ordering::Acquire) {
        let read_req = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: start_usn,
            ReasonMask: 0xFFFF_FFFF,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: journal_data.UsnJournalID,
        };
        let mut read_bytes_returned = 0u32;
        // SAFETY: `volume_handle` is open; `read_req` and `read_buffer` match `FSCTL_READ_USN_JOURNAL`.
        let ok = unsafe {
            DeviceIoControl(
                volume_handle.as_raw(),
                FSCTL_READ_USN_JOURNAL,
                (&raw const read_req) as *const core::ffi::c_void,
                size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                read_buffer.as_mut_ptr() as *mut core::ffi::c_void,
                read_buffer.len() as u32,
                &mut read_bytes_returned,
                std::ptr::null_mut(),
            )
        } != 0;

        if !ok {
            // SAFETY: Thread-local `GetLastError` read.
            let err = unsafe { GetLastError() };
            if err == ERROR_JOURNAL_ENTRY_DELETED || err == ERROR_INVALID_PARAMETER {
                outcome = JournalStreamOutcome::ResumePositionInvalid;
            }
            break;
        }
        if (read_bytes_returned as usize) < 8 {
            break;
        }

        let next_usn = i64::from_le_bytes(read_buffer[0..8].try_into().unwrap_or([0; 8]));

        // Pass 1: parse all valid USN records and deduplicate repeated FRNs.
        pending_entries.clear();
        frn_to_pending.clear();
        let mut offset = 8usize;
        while offset + 8 <= read_bytes_returned as usize && !should_stop.load(Ordering::Acquire) {
            let rec_len =
                u32::from_le_bytes(read_buffer[offset..offset + 4].try_into().unwrap_or([0; 4]))
                    as usize;
            if rec_len == 0 || rec_len > (read_bytes_returned as usize) - offset {
                break;
            }
            if let Some(mut decoded) = decode_usn_record(&read_buffer[offset..offset + rec_len]) {
                let frn = decoded.file_reference_number;
                if let Some(&prev_idx) = frn_to_pending.get(&frn) {
                    let prev = &mut pending_entries[prev_idx];
                    decoded.reason |= prev.decoded.reason;
                    prev.superseded = true;
                    frn_to_pending.insert(frn, pending_entries.len());
                } else {
                    frn_to_pending.insert(frn, pending_entries.len());
                }
                pending_entries.push(PendingUsnEntry {
                    decoded,
                    superseded: false,
                });
            }
            offset += rec_len;
        }

        // Pass 2: re-enrich each active FRN at most once via MFT and stream batched deltas.
        let mut write_failed = false;
        let mut batch_serialized_bytes = 0usize;
        for entry in &pending_entries {
            if should_stop.load(Ordering::Acquire) || write_failed {
                break;
            }
            if entry.superseded {
                continue;
            }
            let decoded = &entry.decoded;
            let mut delta = UsnDeltaV3 {
                fixed: UsnDeltaFixedV3 {
                    usn: decoded.usn,
                    file_reference_number: decoded.file_reference_number,
                    parent_file_reference_number: decoded.parent_file_reference_number,
                    reason: decoded.reason,
                    timestamp: decoded.timestamp,
                    ..Default::default()
                },
                file_name: Vec::new(),
            };

            let enriched = if (decoded.reason & K_USN_REASON_FILE_DELETE) == 0 {
                try_reenrich_from_mft(
                    volume_handle.as_raw(),
                    decoded.file_reference_number,
                    record_size,
                    bytes_per_sector,
                    &mut mft_output_buffer,
                    &mut mft_scratch,
                )
            } else {
                None
            };

            if let Some(mft) = enriched {
                delta.fixed.parent_file_reference_number = mft.parent_file_reference_number;
                delta.fixed.creation_time = mft.creation_time;
                delta.fixed.last_modified_time = mft.last_modified_time;
                delta.fixed.last_access_time = mft.last_access_time;
                delta.fixed.size_bytes = mft.size_bytes;
                delta.fixed.allocated_size_bytes = mft.allocated_size_bytes;
                delta.fixed.file_attributes = mft.file_attributes;
                delta.file_name = mft.file_name;
                delta.fixed.field_mask = K_USN_FIELD_PARENT_ID
                    | K_USN_FIELD_NAME
                    | K_USN_FIELD_SIZE_BYTES
                    | K_USN_FIELD_CREATION_TIME
                    | K_USN_FIELD_LAST_MODIFIED_TIME
                    | K_USN_FIELD_LAST_ACCESS_TIME
                    | K_USN_FIELD_ATTRIBUTES
                    | K_USN_FIELD_ALLOCATED_SIZE_BYTES;
            } else {
                delta.fixed.size_bytes = 0;
                delta.fixed.file_attributes = decoded.file_attributes;
                delta.fixed.last_modified_time = decoded.timestamp;
                delta.fixed.field_mask = K_USN_FIELD_PARENT_ID
                    | K_USN_FIELD_NAME
                    | K_USN_FIELD_LAST_MODIFIED_TIME
                    | K_USN_FIELD_ATTRIBUTES;
                delta.file_name = decoded.file_name.clone();
            }
            delta.fixed.file_name_length_chars = delta.file_name.len() as u16;

            if is_file_name_length_valid(delta.fixed.file_name_length_chars) {
                let wire_bytes = usn_delta_wire_size_bytes(&delta, negotiated_version);
                if !batch.is_empty()
                    && (batch.len() >= K_BATCH_SIZE
                        || batch.len() >= K_MAX_BATCH_RECORD_COUNT as usize
                        || wire_bytes
                            > max_batch_records_bytes.saturating_sub(batch_serialized_bytes))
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
                        write_failed = true;
                        break;
                    }
                    batch.clear();
                    batch_serialized_bytes = 0;
                }
                batch_serialized_bytes += wire_bytes;
                latest_usn_in_batch = decoded.usn;
                batch.push(delta);
                if batch.len() >= K_BATCH_SIZE {
                    if !send_journal_batch(
                        pipe,
                        write_mutex,
                        volume_id,
                        &batch,
                        latest_usn_in_batch,
                        negotiated_version,
                        transport_failed,
                    ) {
                        write_failed = true;
                        break;
                    }
                    batch.clear();
                    batch_serialized_bytes = 0;
                }
            }
        }
        if write_failed {
            break;
        }

        start_usn = next_usn;

        if !batch.is_empty() {
            if !send_journal_batch(
                pipe,
                write_mutex,
                volume_id,
                &batch,
                latest_usn_in_batch,
                negotiated_version,
                transport_failed,
            ) {
                break;
            }
            batch.clear();
        } else if pending_entries.is_empty() {
            for _ in 0..K_IDLE_POLL_SLICES {
                if should_stop.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(K_IDLE_POLL_SLICE_INTERVAL);
            }
        }
    }

    outcome
}
