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
    let mut name_scratch: Vec<u16> = Vec::with_capacity(255);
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

        // Pass 1: zero-alloc USN view decoding and FRN deduplication.
        let valid_bytes = &read_buffer[..read_bytes_returned as usize];
        let Some(next_usn_u64) =
            collect_deduped_usn_entries(valid_bytes, &mut pending_entries, &mut frn_to_pending)
        else {
            break;
        };
        let next_usn = next_usn_u64 as i64;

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

            let enriched = if (entry.reason & K_USN_REASON_FILE_DELETE) == 0 {
                try_reenrich_from_mft(
                    volume_handle.as_raw(),
                    entry.file_reference_number,
                    record_size,
                    bytes_per_sector,
                    &mut mft_output_buffer,
                    &mut mft_scratch,
                )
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
            if !batch.is_empty()
                && (batch.len() >= K_BATCH_SIZE
                    || batch.len() >= K_MAX_BATCH_RECORD_COUNT as usize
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
                    write_failed = true;
                    break;
                }
                batch.clear();
                batch_serialized_bytes = 0;
            }
            batch_serialized_bytes += wire_bytes;
            latest_usn_in_batch = entry.usn;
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
}
