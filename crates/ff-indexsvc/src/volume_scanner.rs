//! Raw-volume MFT scanner: 4 MiB sequential `$MFT` extent reader with
//! `FSCTL_ENUM_USN_DATA` fallback and version-gated `ScanRecordBatch`/`ScanFailed` delivery.

use std::mem::{offset_of, size_of};
use std::os::windows::io::BorrowedHandle;
use std::sync::atomic::{AtomicBool, Ordering};

use ff_ntfs_parser::mft::{
    FixupResult, MftSource, apply_fixup_and_validate, parse_mft_attributes, parse_mft_data_runs,
    parse_mft_file,
};
use ff_ntfs_parser::usn::decode_usn_record;
use ff_protocol::commands::{
    MessageType, ScanCompletePayload, ScanFailedPayload, ScanRecordBatchHeader,
    ScanRecordBatchV2Header, VolumeId,
};
use ff_protocol::diagnostics::{
    DiagnosticCategory, DiagnosticCode, DiagnosticEvent, DiagnosticFormat, append_diagnostic,
};
use ff_protocol::frame::{FRAME_HEADER_SIZE, K_MAX_FRAME_SIZE};
use ff_protocol::records::{
    K_MAX_BATCH_RECORD_COUNT, MftRecordFixedV1, MftRecordFixedV2, MftRecordV1, MftRecordV2,
    serialize_mft_batch, serialize_mft_batch_v2,
};
use ff_protocol::version::{ProtocolVersion, supports_allocated_size, supports_scan_failed};
use parking_lot::Mutex;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_CORRUPT, ERROR_HANDLE_EOF, ERROR_SUCCESS, GENERIC_READ, GetLastError, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, SetFilePointerEx,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA, MFT_ENUM_DATA_V0,
    NTFS_FILE_RECORD_INPUT_BUFFER, NTFS_FILE_RECORD_OUTPUT_BUFFER, NTFS_VOLUME_DATA_BUFFER,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, Sleep, THREAD_MODE_BACKGROUND_BEGIN,
    THREAD_MODE_BACKGROUND_END,
};

use crate::file_records::VolumeFileRecords;
use crate::privilege_verification::{
    capture_token_privilege_state, classify_raw_volume_open, ensure_backup_privilege_enabled,
    log_raw_volume_open_diagnostic,
};
use crate::win32_util::{Win32Handle, to_wide_null};
use crate::write_deadline::write_frame_with_deadline;

const K_BATCH_SIZE: usize = 1024;
const K_ENUM_BUFFER_SIZE: usize = 64 * 1024;
const K_SEQUENTIAL_READ_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const K_MAX_MFT_RECORD_SIZE: u32 = 64 * 1024;
const K_MFT_SEGMENT_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
const K_NTFS_ROOT_SEGMENT_NUMBER: u64 = 5;
const K_NTFS_FIRST_USER_SEGMENT_NUMBER: u64 = 16;
const K_NTFS_DEFAULT_ROOT_FRN: u64 = (5u64 << 48) | K_NTFS_ROOT_SEGMENT_NUMBER;
const K_MFT_SEQUENCE_NUMBER_OFFSET: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanRunResult {
    Completed,
    FailedTerminalDelivered,
    Cancelled,
    TransportFailed,
    FailureAbortedConnection,
}

#[must_use]
pub const fn scan_run_result_requires_connection_abort(outcome: ScanRunResult) -> bool {
    matches!(
        outcome,
        ScanRunResult::TransportFailed | ScanRunResult::FailureAbortedConnection
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanTerminalOutcome {
    SuccessTerminalDelivered,
    FailureTerminalDelivered,
    FailureNotRepresentable,
    TransportFailed,
}

fn build_fallback_root_record() -> MftRecordV2 {
    let file_name = vec![u16::from(b'.')];
    MftRecordV2 {
        fixed: MftRecordFixedV2 {
            file_reference_number: K_NTFS_DEFAULT_ROOT_FRN,
            parent_file_reference_number: K_NTFS_DEFAULT_ROOT_FRN,
            creation_time: 0,
            last_modified_time: 0,
            last_access_time: 0,
            size_bytes: 0,
            allocated_size_bytes: 0,
            file_attributes: FILE_ATTRIBUTE_DIRECTORY,
            file_name_length_chars: file_name.len() as u16,
        },
        file_name,
    }
}

fn max_scan_batch_records_bytes(negotiated_version: ProtocolVersion) -> usize {
    let batch_header_size = if supports_allocated_size(negotiated_version) {
        ScanRecordBatchV2Header::WIRE_SIZE
    } else {
        ScanRecordBatchHeader::WIRE_SIZE
    };
    (K_MAX_FRAME_SIZE as usize) - FRAME_HEADER_SIZE - batch_header_size - size_of::<u64>() - 1
}

fn record_wire_size_bytes(record: &MftRecordV2, negotiated_version: ProtocolVersion) -> usize {
    let fixed_size = if supports_allocated_size(negotiated_version) {
        MftRecordFixedV2::WIRE_SIZE
    } else {
        MftRecordFixedV1::WIRE_SIZE
    };
    fixed_size + record.file_name.len() * 2
}

fn downgrade_mft_record_v2(record: &MftRecordV2) -> MftRecordV1 {
    MftRecordV1 {
        fixed: MftRecordFixedV1 {
            file_reference_number: record.fixed.file_reference_number,
            parent_file_reference_number: record.fixed.parent_file_reference_number,
            creation_time: record.fixed.creation_time,
            last_modified_time: record.fixed.last_modified_time,
            last_access_time: record.fixed.last_access_time,
            size_bytes: record.fixed.size_bytes,
            file_attributes: record.fixed.file_attributes,
            file_name_length_chars: record.fixed.file_name_length_chars,
        },
        file_name: record.file_name.clone(),
    }
}

fn decode_cursor(cursor: &[u8]) -> u64 {
    if cursor.len() != 8 {
        return 0;
    }
    let arr: [u8; 8] = cursor.try_into().unwrap_or([0; 8]);
    u64::from_le_bytes(arr)
}

fn send_scan_batch_v1(
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    records: &[MftRecordV1],
    next_file_reference: u64,
    transport_failed: Option<&AtomicBool>,
) -> bool {
    let cursor = next_file_reference.to_le_bytes();
    let (serialized_records, serialized_count) = serialize_mft_batch(records);
    if serialized_count == 0 && !records.is_empty() {
        return true;
    }
    let header = ScanRecordBatchHeader {
        volume_id,
        record_count: serialized_count,
        resume_cursor_len: cursor.len() as u16,
    };
    let total_payload = ScanRecordBatchHeader::WIRE_SIZE + cursor.len() + serialized_records.len();
    if FRAME_HEADER_SIZE + total_payload > K_MAX_FRAME_SIZE as usize {
        return false;
    }

    let mut payload = Vec::with_capacity(total_payload);
    payload.extend_from_slice(&header.to_le_bytes());
    payload.extend_from_slice(&cursor);
    payload.extend_from_slice(&serialized_records);

    let _guard = write_mutex.lock();
    write_frame_with_deadline(
        pipe,
        MessageType::ScanRecordBatch.to_u16(),
        &payload,
        transport_failed,
    )
}

fn send_scan_batch_v2(
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    records: &[MftRecordV2],
    next_file_reference: u64,
    transport_failed: Option<&AtomicBool>,
) -> bool {
    let cursor = next_file_reference.to_le_bytes();
    let (serialized_records, serialized_count) = serialize_mft_batch_v2(records);
    if serialized_count == 0 && !records.is_empty() {
        return true;
    }
    let header = ScanRecordBatchV2Header {
        volume_id,
        record_count: serialized_count,
        resume_cursor_len: cursor.len() as u16,
        record_format_version: 2,
    };
    let total_payload =
        ScanRecordBatchV2Header::WIRE_SIZE + cursor.len() + serialized_records.len();
    if FRAME_HEADER_SIZE + total_payload > K_MAX_FRAME_SIZE as usize {
        return false;
    }

    let mut payload = Vec::with_capacity(total_payload);
    payload.extend_from_slice(&header.to_le_bytes());
    payload.extend_from_slice(&cursor);
    payload.extend_from_slice(&serialized_records);

    let _guard = write_mutex.lock();
    write_frame_with_deadline(
        pipe,
        MessageType::ScanRecordBatchV2.to_u16(),
        &payload,
        transport_failed,
    )
}

/// Sends the single authoritative scan terminal (`ScanComplete`, `ScanFailed`, or
/// `FailureNotRepresentable` for peers `< {2,2}` that cannot parse `ScanFailed`).
pub fn send_scan_terminal(
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    negotiated_version: ProtocolVersion,
    success: bool,
    transport_failed: Option<&AtomicBool>,
) -> ScanTerminalOutcome {
    if !success {
        if !supports_scan_failed(negotiated_version) {
            return ScanTerminalOutcome::FailureNotRepresentable;
        }
        let payload = ScanFailedPayload { volume_id }.to_le_bytes();
        let _guard = write_mutex.lock();
        if !write_frame_with_deadline(
            pipe,
            MessageType::ScanFailed.to_u16(),
            &payload,
            transport_failed,
        ) {
            return ScanTerminalOutcome::TransportFailed;
        }
        return ScanTerminalOutcome::FailureTerminalDelivered;
    }

    let payload = ScanCompletePayload { volume_id }.to_le_bytes();
    let _guard = write_mutex.lock();
    if !write_frame_with_deadline(
        pipe,
        MessageType::ScanComplete.to_u16(),
        &payload,
        transport_failed,
    ) {
        return ScanTerminalOutcome::TransportFailed;
    }
    ScanTerminalOutcome::SuccessTerminalDelivered
}

fn deliver_failed_scan_terminal(
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    negotiated_version: ProtocolVersion,
    should_stop: &AtomicBool,
    transport_failed: Option<&AtomicBool>,
) -> ScanRunResult {
    if should_stop.load(Ordering::Acquire) {
        return ScanRunResult::Cancelled;
    }
    match send_scan_terminal(
        pipe,
        write_mutex,
        volume_id,
        negotiated_version,
        false,
        transport_failed,
    ) {
        ScanTerminalOutcome::TransportFailed => ScanRunResult::TransportFailed,
        ScanTerminalOutcome::FailureNotRepresentable => ScanRunResult::FailureAbortedConnection,
        ScanTerminalOutcome::FailureTerminalDelivered => ScanRunResult::FailedTerminalDelivered,
        ScanTerminalOutcome::SuccessTerminalDelivered => ScanRunResult::Completed,
    }
}

struct ScanOutput<'a> {
    pipe: BorrowedHandle<'a>,
    write_mutex: &'a Mutex<()>,
    volume_id: VolumeId,
    negotiated_version: ProtocolVersion,
    should_stop: &'a AtomicBool,
    transport_failed: Option<&'a AtomicBool>,
    write_failed: bool,
    write_error: u32,
    last_safe_file_reference: u64,
}

/// Splits `records` into protocol-bounded frames paired with safe resume cursors:
/// every intermediate subframe keeps `prev_safe_ref` so an interrupted split delivery
/// never advances past an undelivered suffix, and only the final subframe advances to
/// `next_file_reference`.
fn plan_split_batch_frames<'a>(
    records: &'a [MftRecordV2],
    negotiated_version: ProtocolVersion,
    prev_safe_ref: u64,
    next_file_reference: u64,
) -> Vec<(&'a [MftRecordV2], u64)> {
    if records.is_empty() {
        return vec![(records, next_file_reference)];
    }

    let max_records_bytes = max_scan_batch_records_bytes(negotiated_version);
    let mut frames: Vec<(&'a [MftRecordV2], u64)> = Vec::new();
    let mut start = 0usize;
    let mut chunk_bytes = 0usize;

    for (i, rec) in records.iter().enumerate() {
        let rec_bytes = record_wire_size_bytes(rec, negotiated_version);
        let chunk_len = i - start;
        if chunk_len > 0
            && (chunk_len >= K_MAX_BATCH_RECORD_COUNT as usize
                || rec_bytes > max_records_bytes.saturating_sub(chunk_bytes))
        {
            frames.push((&records[start..i], prev_safe_ref));
            start = i;
            chunk_bytes = 0;
        }
        chunk_bytes += rec_bytes;
    }
    frames.push((&records[start..], next_file_reference));
    frames
}

impl<'a> ScanOutput<'a> {
    fn new(
        pipe: BorrowedHandle<'a>,
        write_mutex: &'a Mutex<()>,
        volume_id: VolumeId,
        negotiated_version: ProtocolVersion,
        should_stop: &'a AtomicBool,
        transport_failed: Option<&'a AtomicBool>,
        initial_safe_file_reference: u64,
    ) -> Self {
        Self {
            pipe,
            write_mutex,
            volume_id,
            negotiated_version,
            should_stop,
            transport_failed,
            write_failed: false,
            write_error: ERROR_SUCCESS,
            last_safe_file_reference: initial_safe_file_reference,
        }
    }

    fn send_batch(&mut self, records: &[MftRecordV2], next_file_reference: u64) -> bool {
        let frames = plan_split_batch_frames(
            records,
            self.negotiated_version,
            self.last_safe_file_reference,
            next_file_reference,
        );
        for (chunk, frame_cursor) in frames {
            if !self.send_single_frame(chunk, frame_cursor) {
                return false;
            }
        }
        self.last_safe_file_reference = next_file_reference;
        true
    }

    fn send_single_frame(&mut self, records: &[MftRecordV2], next_file_reference: u64) -> bool {
        let sent = if supports_allocated_size(self.negotiated_version) {
            send_scan_batch_v2(
                self.pipe,
                self.write_mutex,
                self.volume_id,
                records,
                next_file_reference,
                self.transport_failed,
            )
        } else {
            let legacy: Vec<MftRecordV1> = records.iter().map(downgrade_mft_record_v2).collect();
            send_scan_batch_v1(
                self.pipe,
                self.write_mutex,
                self.volume_id,
                &legacy,
                next_file_reference,
                self.transport_failed,
            )
        };
        if !sent {
            self.write_failed = true;
            // SAFETY: Thread-local `GetLastError` read.
            self.write_error = unsafe { GetLastError() };
        }
        sent
    }

    fn finish(self, enumeration_failed: bool) -> ScanRunResult {
        if self.write_failed {
            if !self.should_stop.load(Ordering::Acquire) {
                self.record_failure_diagnostic("scan-batch-write-failed", self.write_error);
            }
            return ScanRunResult::TransportFailed;
        }
        if self.should_stop.load(Ordering::Acquire) {
            return ScanRunResult::Cancelled;
        }

        match send_scan_terminal(
            self.pipe,
            self.write_mutex,
            self.volume_id,
            self.negotiated_version,
            !enumeration_failed,
            self.transport_failed,
        ) {
            ScanTerminalOutcome::TransportFailed => {
                // SAFETY: Thread-local `GetLastError` read.
                let err = unsafe { GetLastError() };
                self.record_failure_diagnostic("scan-terminal-write-failed", err);
                ScanRunResult::TransportFailed
            }
            ScanTerminalOutcome::FailureNotRepresentable => {
                self.record_failure_diagnostic(
                    "scan-failure-not-representable-to-peer",
                    ERROR_SUCCESS,
                );
                ScanRunResult::FailureAbortedConnection
            }
            ScanTerminalOutcome::FailureTerminalDelivered => ScanRunResult::FailedTerminalDelivered,
            ScanTerminalOutcome::SuccessTerminalDelivered => ScanRunResult::Completed,
        }
    }

    fn record_failure_diagnostic(&self, state: &str, error_code: u32) {
        let event = DiagnosticEvent::new(
            DiagnosticCategory::IndexingError,
            DiagnosticCode::ScanFailed,
            "",
            self.volume_id.0.to_string(),
            state,
            error_code,
            0,
        );
        let _ = append_diagnostic(&event, DiagnosticFormat::Text);
    }
}

struct BackgroundMode {
    enabled: bool,
}

impl BackgroundMode {
    fn enter(enable: bool) -> Self {
        let enabled = if enable {
            // SAFETY: Thread-local priority transition for low-priority reconciliation scans.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) != 0 }
        } else {
            false
        };
        Self { enabled }
    }
}

impl Drop for BackgroundMode {
    fn drop(&mut self) {
        if self.enabled {
            // SAFETY: Paired with `THREAD_MODE_BACKGROUND_BEGIN` on the same thread.
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END);
            }
        }
    }
}

fn fetch_volume_root_record(
    volume_handle: HANDLE,
    record_size: u32,
    bytes_per_sector: u32,
    output_buffer: &mut [u8],
    record_scratch: &mut [u8],
) -> MftRecordV2 {
    let input = NTFS_FILE_RECORD_INPUT_BUFFER {
        FileReferenceNumber: K_NTFS_ROOT_SEGMENT_NUMBER as i64,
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
    if ok && (bytes_returned as usize) >= header_bytes {
        // SAFETY: `output_buffer` starts with `NTFS_FILE_RECORD_OUTPUT_BUFFER`.
        let out_hdr =
            unsafe { &*(output_buffer.as_ptr() as *const NTFS_FILE_RECORD_OUTPUT_BUFFER) };
        let returned_len = out_hdr.FileRecordLength;
        let returned_frn = out_hdr.FileReferenceNumber as u64;
        if (returned_frn & K_MFT_SEGMENT_NUMBER_MASK) == K_NTFS_ROOT_SEGMENT_NUMBER
            && returned_len > 0
            && returned_len <= record_size
            && (returned_len as usize) <= (bytes_returned as usize - header_bytes)
        {
            let slice = &mut record_scratch[..returned_len as usize];
            slice.copy_from_slice(
                &output_buffer[header_bytes..header_bytes + returned_len as usize],
            );
            if apply_fixup_and_validate(slice, bytes_per_sector) == FixupResult::Ok {
                let actual_seq = if slice.len() >= K_MFT_SEQUENCE_NUMBER_OFFSET + 2 {
                    u16::from_le_bytes([
                        slice[K_MFT_SEQUENCE_NUMBER_OFFSET],
                        slice[K_MFT_SEQUENCE_NUMBER_OFFSET + 1],
                    ])
                } else {
                    0
                };
                if let Some(parsed) = parse_mft_attributes(slice) {
                    let root_frn = if actual_seq != 0 {
                        (u64::from(actual_seq) << 48) | K_NTFS_ROOT_SEGMENT_NUMBER
                    } else if (parsed.parent_file_reference_number & K_MFT_SEGMENT_NUMBER_MASK)
                        == K_NTFS_ROOT_SEGMENT_NUMBER
                    {
                        parsed.parent_file_reference_number
                    } else {
                        K_NTFS_DEFAULT_ROOT_FRN
                    };
                    let file_name = if parsed.file_name.is_empty() {
                        vec![u16::from(b'.')]
                    } else {
                        parsed.file_name
                    };
                    return MftRecordV2 {
                        fixed: MftRecordFixedV2 {
                            file_reference_number: root_frn,
                            parent_file_reference_number: root_frn,
                            creation_time: parsed.creation_time,
                            last_modified_time: parsed.last_modified_time,
                            last_access_time: parsed.last_access_time,
                            size_bytes: 0,
                            allocated_size_bytes: 0,
                            file_attributes: parsed.file_attributes | FILE_ATTRIBUTE_DIRECTORY,
                            file_name_length_chars: file_name.len() as u16,
                        },
                        file_name,
                    };
                }
            }
        }
    }

    build_fallback_root_record()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawRecord {
    Usable,
    /// Not in use, or gone by now.
    Absent,
    /// Damaged on the disk. Windows cannot open such a file either.
    Unreadable,
}

/// Prepares record `segment`, read directly from the disk, for parsing.
///
/// Windows may have been writing the record at that moment, which leaves it half old and half new.
/// It is then read again through the file system, which returns it whole.
fn prepare_raw_record(
    record: &mut [u8],
    bytes_per_sector: u32,
    segment: u64,
    source: &mut impl MftSource,
) -> RawRecord {
    match apply_fixup_and_validate(record, bytes_per_sector) {
        FixupResult::Ok => RawRecord::Usable,
        FixupResult::NotAFileRecord | FixupResult::NotInUse => RawRecord::Absent,
        FixupResult::Malformed => match source.record(segment) {
            Some(whole) if whole.len() == record.len() => {
                record.copy_from_slice(&whole);
                RawRecord::Usable
            }
            _ => RawRecord::Unreadable,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn try_run_sequential_mft_scan(
    volume_handle: &mut Option<Win32Handle>,
    volume_data: &NTFS_VOLUME_DATA_BUFFER,
    record_size: u32,
    bytes_per_sector: u32,
    low_priority: bool,
    negotiated_version: ProtocolVersion,
    should_stop: &AtomicBool,
    output_buffer: &mut [u8],
    record_scratch: &mut [u8],
    scan_output: &mut ScanOutput<'_>,
) -> Option<ScanRunResult> {
    let raw_handle = volume_handle.as_ref()?.as_raw();
    let bytes_per_cluster = u64::from(volume_data.BytesPerCluster);
    let total_clusters_signed = volume_data.TotalClusters;
    let mft_valid_data_len_signed = volume_data.MftValidDataLength;
    if bytes_per_cluster == 0 || total_clusters_signed <= 0 || mft_valid_data_len_signed < 0 {
        return None;
    }
    let rec_size_u64 = u64::from(record_size);
    let sector_u64 = u64::from(bytes_per_sector);
    if (!bytes_per_cluster.is_multiple_of(rec_size_u64)
        && !rec_size_u64.is_multiple_of(bytes_per_cluster))
        || !bytes_per_cluster.is_multiple_of(sector_u64)
    {
        return None;
    }

    let align_unit = (bytes_per_cluster as usize).max(record_size as usize);
    if align_unit == 0 || align_unit > K_SEQUENTIAL_READ_BUFFER_BYTES {
        return None;
    }
    let read_buffer_bytes = (K_SEQUENTIAL_READ_BUFFER_BYTES / align_unit) * align_unit;
    if read_buffer_bytes == 0 {
        return None;
    }

    let input = NTFS_FILE_RECORD_INPUT_BUFFER {
        FileReferenceNumber: 0,
    };
    let mut record_bytes_returned = 0u32;
    // SAFETY: `raw_handle` is valid; `input` and `output_buffer` match `FSCTL_GET_NTFS_FILE_RECORD`.
    let got_mft0 = unsafe {
        DeviceIoControl(
            raw_handle,
            FSCTL_GET_NTFS_FILE_RECORD,
            (&raw const input) as *const core::ffi::c_void,
            size_of::<NTFS_FILE_RECORD_INPUT_BUFFER>() as u32,
            output_buffer.as_mut_ptr() as *mut core::ffi::c_void,
            output_buffer.len() as u32,
            &mut record_bytes_returned,
            std::ptr::null_mut(),
        )
    } != 0;

    let header_bytes = offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer);
    if !got_mft0 || (record_bytes_returned as usize) < header_bytes {
        return None;
    }
    // SAFETY: `output_buffer` starts with `NTFS_FILE_RECORD_OUTPUT_BUFFER`.
    let out_hdr = unsafe { &*(output_buffer.as_ptr() as *const NTFS_FILE_RECORD_OUTPUT_BUFFER) };
    let returned_len = out_hdr.FileRecordLength;
    let returned_frn = out_hdr.FileReferenceNumber as u64;
    if (returned_frn & K_MFT_SEGMENT_NUMBER_MASK) != 0
        || returned_len != record_size
        || (returned_len as usize) > (record_bytes_returned as usize - header_bytes)
    {
        return None;
    }

    let mft0_slice = &mut record_scratch[..returned_len as usize];
    mft0_slice.copy_from_slice(&output_buffer[header_bytes..header_bytes + returned_len as usize]);
    if apply_fixup_and_validate(mft0_slice, bytes_per_sector) != FixupResult::Ok {
        return None;
    }

    let total_clusters = total_clusters_signed as u64;
    let runs = parse_mft_data_runs(mft0_slice, total_clusters)?;
    if runs.extents.is_empty() {
        return None;
    }

    let max_bytes_to_scan = if mft_valid_data_len_signed > 0 {
        runs.valid_data_size.min(mft_valid_data_len_signed as u64)
    } else {
        runs.valid_data_size
    };
    let aligned_max_bytes = (max_bytes_to_scan / rec_size_u64) * rec_size_u64;
    if aligned_max_bytes < K_NTFS_FIRST_USER_SEGMENT_NUMBER * rec_size_u64 {
        return None;
    }

    let mut total_extent_bytes = 0u64;
    for extent in &runs.extents {
        if extent.cluster_count == 0 {
            return None;
        }
        let offset_bytes = extent.lcn.checked_mul(bytes_per_cluster)?;
        let len_bytes = extent.cluster_count.checked_mul(bytes_per_cluster)?;
        if offset_bytes > i64::MAX as u64
            || len_bytes > (i64::MAX as u64).saturating_sub(offset_bytes)
            || !len_bytes.is_multiple_of(rec_size_u64)
        {
            return None;
        }
        total_extent_bytes = total_extent_bytes.checked_add(len_bytes)?;
    }
    if total_extent_bytes < aligned_max_bytes {
        return None;
    }

    if should_stop.load(Ordering::Acquire) {
        *volume_handle = None;
        return Some(ScanRunResult::Cancelled);
    }

    let mut read_buffer = vec![0u8; read_buffer_bytes];
    let mut other_records = VolumeFileRecords::new(raw_handle, volume_data);
    let mut batch: Vec<MftRecordV2> = Vec::with_capacity(K_BATCH_SIZE);
    let max_batch_records_bytes = max_scan_batch_records_bytes(negotiated_version);
    let mut batch_serialized_bytes = 0usize;

    let mut any_batch_sent = false;
    let mut write_failed = false;
    let mut read_failed = false;
    let mut unreadable_records = 0u64;
    let mut record_index = 0u64;
    let mut bytes_consumed = 0u64;

    for extent in &runs.extents {
        if bytes_consumed >= aligned_max_bytes
            || should_stop.load(Ordering::Acquire)
            || write_failed
            || read_failed
        {
            break;
        }
        let extent_offset_bytes = extent.lcn * bytes_per_cluster;
        let extent_length_bytes = extent.cluster_count * bytes_per_cluster;

        let mut extent_bytes_consumed = 0u64;
        while extent_bytes_consumed < extent_length_bytes
            && bytes_consumed < aligned_max_bytes
            && !should_stop.load(Ordering::Acquire)
            && !write_failed
            && !read_failed
        {
            let extent_remaining = extent_length_bytes - extent_bytes_consumed;
            let scan_remaining = aligned_max_bytes - bytes_consumed;
            let bytes_wanted = extent_remaining
                .min(scan_remaining)
                .min(read_buffer_bytes as u64);
            let sector_rem = bytes_wanted % sector_u64;
            let mut read_request_bytes = if sector_rem == 0 {
                bytes_wanted
            } else {
                bytes_wanted + (sector_u64 - sector_rem)
            };
            read_request_bytes = read_request_bytes
                .min(extent_remaining)
                .min(read_buffer_bytes as u64);

            let mut bytes_read = 0u32;
            // `other_records` may have moved the file pointer.
            // SAFETY: `raw_handle` is open, the offset lies within the extent, which fits in `i64`,
            // and `read_buffer` is sector-aligned and sized `read_request_bytes`.
            let read_ok = unsafe {
                SetFilePointerEx(
                    raw_handle,
                    (extent_offset_bytes + extent_bytes_consumed) as i64,
                    std::ptr::null_mut(),
                    0, // FILE_BEGIN
                ) != 0
                    && ReadFile(
                        raw_handle,
                        read_buffer.as_mut_ptr(),
                        read_request_bytes as u32,
                        &mut bytes_read,
                        std::ptr::null_mut(),
                    ) != 0
            };

            if !read_ok
                || bytes_read == 0
                || !u64::from(bytes_read).is_multiple_of(sector_u64)
                || !u64::from(bytes_read).is_multiple_of(rec_size_u64)
            {
                if should_stop.load(Ordering::Acquire) {
                    break;
                }
                if !any_batch_sent {
                    return None;
                }
                read_failed = true;
                break;
            }

            let bytes_to_process = u64::from(bytes_read).min(scan_remaining) as usize;
            let mut slice_offset = 0usize;
            while slice_offset < bytes_to_process {
                if should_stop.load(Ordering::Acquire) || write_failed {
                    break;
                }
                let current_rec_idx = record_index;
                record_index += 1;
                let slice = &mut read_buffer[slice_offset..slice_offset + record_size as usize];
                slice_offset += record_size as usize;

                if current_rec_idx < K_NTFS_FIRST_USER_SEGMENT_NUMBER
                    && current_rec_idx != K_NTFS_ROOT_SEGMENT_NUMBER
                {
                    continue;
                }

                let record = if current_rec_idx == K_NTFS_ROOT_SEGMENT_NUMBER {
                    let mut root_opt = None;
                    if prepare_raw_record(
                        slice,
                        bytes_per_sector,
                        current_rec_idx,
                        &mut other_records,
                    ) == RawRecord::Usable
                    {
                        let seq_num = u16::from_le_bytes([
                            slice[K_MFT_SEQUENCE_NUMBER_OFFSET],
                            slice[K_MFT_SEQUENCE_NUMBER_OFFSET + 1],
                        ]);
                        if let Some(parsed) = parse_mft_attributes(slice) {
                            let root_frn = if seq_num != 0 {
                                (u64::from(seq_num) << 48) | K_NTFS_ROOT_SEGMENT_NUMBER
                            } else if (parsed.parent_file_reference_number
                                & K_MFT_SEGMENT_NUMBER_MASK)
                                == K_NTFS_ROOT_SEGMENT_NUMBER
                            {
                                parsed.parent_file_reference_number
                            } else {
                                K_NTFS_DEFAULT_ROOT_FRN
                            };
                            let file_name = if parsed.file_name.is_empty() {
                                vec![u16::from(b'.')]
                            } else {
                                parsed.file_name
                            };
                            root_opt = Some(MftRecordV2 {
                                fixed: MftRecordFixedV2 {
                                    file_reference_number: root_frn,
                                    parent_file_reference_number: root_frn,
                                    creation_time: parsed.creation_time,
                                    last_modified_time: parsed.last_modified_time,
                                    last_access_time: parsed.last_access_time,
                                    size_bytes: 0,
                                    allocated_size_bytes: 0,
                                    file_attributes: parsed.file_attributes
                                        | FILE_ATTRIBUTE_DIRECTORY,
                                    file_name_length_chars: file_name.len() as u16,
                                },
                                file_name,
                            });
                        }
                    }
                    root_opt.unwrap_or_else(build_fallback_root_record)
                } else {
                    match prepare_raw_record(
                        slice,
                        bytes_per_sector,
                        current_rec_idx,
                        &mut other_records,
                    ) {
                        RawRecord::Usable => {}
                        RawRecord::Absent => continue,
                        RawRecord::Unreadable => {
                            unreadable_records += 1;
                            continue;
                        }
                    }
                    let seq_num = u16::from_le_bytes([
                        slice[K_MFT_SEQUENCE_NUMBER_OFFSET],
                        slice[K_MFT_SEQUENCE_NUMBER_OFFSET + 1],
                    ]);
                    let full_frn =
                        (u64::from(seq_num) << 48) | (current_rec_idx & K_MFT_SEGMENT_NUMBER_MASK);
                    let Some(parsed) =
                        parse_mft_file(slice, full_frn, total_clusters, &mut other_records)
                    else {
                        continue;
                    };
                    MftRecordV2 {
                        fixed: MftRecordFixedV2 {
                            file_reference_number: full_frn,
                            parent_file_reference_number: parsed.parent_file_reference_number,
                            creation_time: parsed.creation_time,
                            last_modified_time: parsed.last_modified_time,
                            last_access_time: parsed.last_access_time,
                            size_bytes: parsed.size_bytes,
                            allocated_size_bytes: parsed.allocated_size_bytes,
                            file_attributes: parsed.file_attributes,
                            file_name_length_chars: parsed.file_name.len() as u16,
                        },
                        file_name: parsed.file_name,
                    }
                };

                let wire_bytes = record_wire_size_bytes(&record, negotiated_version);
                if !batch.is_empty()
                    && (batch.len() >= K_BATCH_SIZE
                        || wire_bytes
                            > max_batch_records_bytes.saturating_sub(batch_serialized_bytes))
                {
                    any_batch_sent = true;
                    if !scan_output.send_batch(&batch, current_rec_idx) {
                        write_failed = true;
                        break;
                    }
                    batch.clear();
                    batch_serialized_bytes = 0;
                }
                batch_serialized_bytes += wire_bytes;
                batch.push(record);
                if batch.len() >= K_BATCH_SIZE {
                    any_batch_sent = true;
                    if !scan_output.send_batch(&batch, record_index) {
                        write_failed = true;
                        break;
                    }
                    batch.clear();
                    batch_serialized_bytes = 0;
                }
            }

            extent_bytes_consumed += u64::from(bytes_read);
            bytes_consumed += bytes_to_process as u64;

            if low_priority && !should_stop.load(Ordering::Acquire) && !write_failed && !read_failed
            {
                // SAFETY: Cooperative yield for low-priority scans.
                unsafe {
                    Sleep(1);
                }
            }
        }
    }

    if !batch.is_empty() && !write_failed && !read_failed && !should_stop.load(Ordering::Acquire) {
        let _ = scan_output.send_batch(&batch, record_index);
    }

    *volume_handle = None;
    if unreadable_records > 0 {
        // Failing the scan would repeat it for ever, because the damage stays.
        scan_output.record_failure_diagnostic(
            &format!("skipped-damaged-file-records={unreadable_records}"),
            ERROR_FILE_CORRUPT,
        );
    }
    Some(if scan_output.write_failed {
        if !should_stop.load(Ordering::Acquire) {
            scan_output
                .record_failure_diagnostic("scan-batch-write-failed", scan_output.write_error);
        }
        ScanRunResult::TransportFailed
    } else if should_stop.load(Ordering::Acquire) {
        ScanRunResult::Cancelled
    } else {
        match send_scan_terminal(
            scan_output.pipe,
            scan_output.write_mutex,
            scan_output.volume_id,
            scan_output.negotiated_version,
            !read_failed,
            scan_output.transport_failed,
        ) {
            ScanTerminalOutcome::TransportFailed => {
                // SAFETY: Thread-local `GetLastError` read.
                let err = unsafe { GetLastError() };
                scan_output.record_failure_diagnostic("scan-terminal-write-failed", err);
                ScanRunResult::TransportFailed
            }
            ScanTerminalOutcome::FailureNotRepresentable => {
                scan_output.record_failure_diagnostic(
                    "scan-failure-not-representable-to-peer",
                    ERROR_SUCCESS,
                );
                ScanRunResult::FailureAbortedConnection
            }
            ScanTerminalOutcome::FailureTerminalDelivered => ScanRunResult::FailedTerminalDelivered,
            ScanTerminalOutcome::SuccessTerminalDelivered => ScanRunResult::Completed,
        }
    })
}

/// Runs a full or resumed raw-volume MFT scan, preferring 4 MiB sequential `$MFT`
/// reading on fresh scans and falling back to `FSCTL_ENUM_USN_DATA`.
#[allow(clippy::too_many_arguments)]
pub fn run_volume_scan(
    pipe: BorrowedHandle<'_>,
    write_mutex: &Mutex<()>,
    volume_id: VolumeId,
    drive_letter: char,
    resume_cursor: &[u8],
    low_priority: bool,
    negotiated_version: ProtocolVersion,
    should_stop: &AtomicBool,
    transport_failed: Option<&AtomicBool>,
) -> ScanRunResult {
    if should_stop.load(Ordering::Acquire) {
        return ScanRunResult::Cancelled;
    }

    let _bg_mode = BackgroundMode::enter(low_priority);
    let volume_path = format!(r"\\.\{}:", drive_letter.to_ascii_uppercase());

    if !ensure_backup_privilege_enabled() {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        let token_state = capture_token_privilege_state();
        log_raw_volume_open_diagnostic(
            &volume_path,
            &token_state,
            classify_raw_volume_open(&token_state, false, err),
            err,
        );
        return deliver_failed_scan_terminal(
            pipe,
            write_mutex,
            volume_id,
            negotiated_version,
            should_stop,
            transport_failed,
        );
    }

    let token_state = capture_token_privilege_state();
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
    let mut volume_handle = Win32Handle::from_raw(raw_vol);
    let volume_opened = volume_handle.is_some();
    let volume_open_error = if volume_opened {
        ERROR_SUCCESS
    } else {
        // SAFETY: Thread-local `GetLastError` read.
        unsafe { GetLastError() }
    };
    log_raw_volume_open_diagnostic(
        &volume_path,
        &token_state,
        classify_raw_volume_open(&token_state, volume_opened, volume_open_error),
        volume_open_error,
    );
    let Some(ref handle) = volume_handle else {
        return deliver_failed_scan_terminal(
            pipe,
            write_mutex,
            volume_id,
            negotiated_version,
            should_stop,
            transport_failed,
        );
    };

    let mut volume_data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut bytes_returned = 0u32;
    // SAFETY: `handle` is open; `volume_data` matches `FSCTL_GET_NTFS_VOLUME_DATA`.
    let got_geom = unsafe {
        DeviceIoControl(
            handle.as_raw(),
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
        drop(volume_handle);
        return deliver_failed_scan_terminal(
            pipe,
            write_mutex,
            volume_id,
            negotiated_version,
            should_stop,
            transport_failed,
        );
    }

    let record_size = volume_data.BytesPerFileRecordSegment;
    let bytes_per_sector = volume_data.BytesPerSector;
    if record_size == 0 || record_size > K_MAX_MFT_RECORD_SIZE || bytes_per_sector == 0 {
        drop(volume_handle);
        return deliver_failed_scan_terminal(
            pipe,
            write_mutex,
            volume_id,
            negotiated_version,
            should_stop,
            transport_failed,
        );
    }

    let out_buf_size =
        offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer) + record_size as usize;
    let mut output_buffer = vec![0u8; out_buf_size];
    let mut record_scratch = vec![0u8; record_size as usize];

    let mut next_file_reference = decode_cursor(resume_cursor);
    let mut scan_output = ScanOutput::new(
        pipe,
        write_mutex,
        volume_id,
        negotiated_version,
        should_stop,
        transport_failed,
        next_file_reference,
    );
    if next_file_reference == 0
        && !should_stop.load(Ordering::Acquire)
        && let Some(seq_result) = try_run_sequential_mft_scan(
            &mut volume_handle,
            &volume_data,
            record_size,
            bytes_per_sector,
            low_priority,
            negotiated_version,
            should_stop,
            &mut output_buffer,
            &mut record_scratch,
            &mut scan_output,
        )
    {
        return seq_result;
    }

    let Some(ref handle) = volume_handle else {
        return deliver_failed_scan_terminal(
            pipe,
            write_mutex,
            volume_id,
            negotiated_version,
            should_stop,
            transport_failed,
        );
    };

    let mut other_records = VolumeFileRecords::new(handle.as_raw(), &volume_data);
    let total_clusters = volume_data.TotalClusters.max(0) as u64;
    let mut enum_buffer = vec![0u8; K_ENUM_BUFFER_SIZE];
    let mut batch: Vec<MftRecordV2> = Vec::with_capacity(K_BATCH_SIZE);
    let max_batch_records_bytes = max_scan_batch_records_bytes(negotiated_version);
    let mut batch_serialized_bytes = 0usize;

    let mut root_emitted = false;
    if next_file_reference == 0 && !should_stop.load(Ordering::Acquire) {
        let root_record = fetch_volume_root_record(
            handle.as_raw(),
            record_size,
            bytes_per_sector,
            &mut output_buffer,
            &mut record_scratch,
        );
        batch_serialized_bytes += record_wire_size_bytes(&root_record, negotiated_version);
        batch.push(root_record);
        root_emitted = true;
    }

    let mut records_since_yield = 0usize;
    let mut write_failed = false;
    let mut enumeration_failed = false;

    while !should_stop.load(Ordering::Acquire) && !write_failed {
        let buffer_start_frn = next_file_reference;
        let enum_data = MFT_ENUM_DATA_V0 {
            StartFileReferenceNumber: next_file_reference,
            LowUsn: 0,
            HighUsn: i64::MAX,
        };
        let mut enum_bytes_returned = 0u32;
        // SAFETY: `handle` is open; `enum_data` and `enum_buffer` match `FSCTL_ENUM_USN_DATA`.
        let enum_ok = unsafe {
            DeviceIoControl(
                handle.as_raw(),
                FSCTL_ENUM_USN_DATA,
                (&raw const enum_data) as *const core::ffi::c_void,
                size_of::<MFT_ENUM_DATA_V0>() as u32,
                enum_buffer.as_mut_ptr() as *mut core::ffi::c_void,
                enum_buffer.len() as u32,
                &mut enum_bytes_returned,
                std::ptr::null_mut(),
            )
        } != 0;

        if !enum_ok {
            // SAFETY: Thread-local `GetLastError` read.
            enumeration_failed = unsafe { GetLastError() } != ERROR_HANDLE_EOF;
            break;
        }
        if (enum_bytes_returned as usize) < 8 {
            enumeration_failed = true;
            break;
        }

        let buffer_next_frn = u64::from_le_bytes(enum_buffer[0..8].try_into().unwrap_or([0; 8]));
        let mut buffer_had_records = false;
        let mut offset = 8usize;

        while offset + 8 <= enum_bytes_returned as usize
            && !should_stop.load(Ordering::Acquire)
            && !write_failed
        {
            let rec_len =
                u32::from_le_bytes(enum_buffer[offset..offset + 4].try_into().unwrap_or([0; 4]))
                    as usize;
            if rec_len == 0 || offset + rec_len > enum_bytes_returned as usize {
                break;
            }
            let decoded_usn = decode_usn_record(&enum_buffer[offset..offset + rec_len]);
            buffer_had_records = true;
            offset += rec_len;

            let Some(usn_rec) = decoded_usn else {
                continue;
            };
            if low_priority {
                records_since_yield += 1;
                if records_since_yield >= 128 {
                    // SAFETY: Cooperative yield for low-priority scans.
                    unsafe {
                        Sleep(1);
                    }
                    records_since_yield = 0;
                }
            }

            let frn = usn_rec.file_reference_number;
            if root_emitted && (frn & K_MFT_SEGMENT_NUMBER_MASK) == K_NTFS_ROOT_SEGMENT_NUMBER {
                continue;
            }

            let input = NTFS_FILE_RECORD_INPUT_BUFFER {
                FileReferenceNumber: frn as i64,
            };
            let mut rec_bytes_returned = 0u32;
            // SAFETY: `handle` is open; `input` and `output_buffer` match `FSCTL_GET_NTFS_FILE_RECORD`.
            let got_rec = unsafe {
                DeviceIoControl(
                    handle.as_raw(),
                    FSCTL_GET_NTFS_FILE_RECORD,
                    (&raw const input) as *const core::ffi::c_void,
                    size_of::<NTFS_FILE_RECORD_INPUT_BUFFER>() as u32,
                    output_buffer.as_mut_ptr() as *mut core::ffi::c_void,
                    output_buffer.len() as u32,
                    &mut rec_bytes_returned,
                    std::ptr::null_mut(),
                )
            } != 0;

            let hdr_bytes = offset_of!(NTFS_FILE_RECORD_OUTPUT_BUFFER, FileRecordBuffer);
            if !got_rec || (rec_bytes_returned as usize) < hdr_bytes {
                continue;
            }
            // SAFETY: `output_buffer` starts with `NTFS_FILE_RECORD_OUTPUT_BUFFER`.
            let out_hdr =
                unsafe { &*(output_buffer.as_ptr() as *const NTFS_FILE_RECORD_OUTPUT_BUFFER) };
            if ((out_hdr.FileReferenceNumber as u64) & K_MFT_SEGMENT_NUMBER_MASK)
                != (frn & K_MFT_SEGMENT_NUMBER_MASK)
            {
                continue;
            }
            let returned_len = out_hdr.FileRecordLength;
            if returned_len == 0
                || returned_len > record_size
                || (returned_len as usize) > (rec_bytes_returned as usize - hdr_bytes)
            {
                continue;
            }

            let scratch = &mut record_scratch[..returned_len as usize];
            scratch.copy_from_slice(&output_buffer[hdr_bytes..hdr_bytes + returned_len as usize]);
            if apply_fixup_and_validate(scratch, bytes_per_sector) != FixupResult::Ok {
                continue;
            }

            let expected_seq = (frn >> 48) as u16;
            if expected_seq != 0 && scratch.len() >= K_MFT_SEQUENCE_NUMBER_OFFSET + 2 {
                let actual_seq = u16::from_le_bytes([
                    scratch[K_MFT_SEQUENCE_NUMBER_OFFSET],
                    scratch[K_MFT_SEQUENCE_NUMBER_OFFSET + 1],
                ]);
                if actual_seq != expected_seq {
                    continue;
                }
            }

            let Some(parsed) = parse_mft_file(scratch, frn, total_clusters, &mut other_records)
            else {
                continue;
            };

            let record = MftRecordV2 {
                fixed: MftRecordFixedV2 {
                    file_reference_number: frn,
                    parent_file_reference_number: parsed.parent_file_reference_number,
                    creation_time: parsed.creation_time,
                    last_modified_time: parsed.last_modified_time,
                    last_access_time: parsed.last_access_time,
                    size_bytes: parsed.size_bytes,
                    allocated_size_bytes: parsed.allocated_size_bytes,
                    file_attributes: parsed.file_attributes,
                    file_name_length_chars: parsed.file_name.len() as u16,
                },
                file_name: parsed.file_name,
            };

            let wire_bytes = record_wire_size_bytes(&record, negotiated_version);
            if !batch.is_empty()
                && (batch.len() >= K_BATCH_SIZE
                    || wire_bytes > max_batch_records_bytes.saturating_sub(batch_serialized_bytes))
            {
                write_failed = !scan_output.send_batch(&batch, buffer_start_frn);
                batch.clear();
                batch_serialized_bytes = 0;
                if write_failed {
                    break;
                }
            }
            batch_serialized_bytes += wire_bytes;
            batch.push(record);
            if batch.len() >= K_BATCH_SIZE {
                write_failed = !scan_output.send_batch(&batch, buffer_start_frn);
                batch.clear();
                batch_serialized_bytes = 0;
            }
        }

        let buffer_abandoned = should_stop.load(Ordering::Acquire) || write_failed;
        if !buffer_abandoned && !buffer_had_records && buffer_next_frn <= next_file_reference {
            break;
        }
        if !buffer_abandoned {
            next_file_reference = buffer_next_frn;
        }

        if !buffer_abandoned
            && buffer_had_records
            && (batch.is_empty() || batch.len() >= K_BATCH_SIZE)
        {
            write_failed = !scan_output.send_batch(&batch, next_file_reference);
            batch.clear();
            batch_serialized_bytes = 0;
        }
    }

    if !batch.is_empty()
        && !write_failed
        && !should_stop.load(Ordering::Acquire)
        && !enumeration_failed
    {
        let _ = scan_output.send_batch(&batch, next_file_reference);
    }

    drop(volume_handle);
    scan_output.finish(enumeration_failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_record(frn: u64, name_len: usize) -> MftRecordV2 {
        let name: Vec<u16> = std::iter::repeat_n(b'a' as u16, name_len).collect();
        MftRecordV2 {
            fixed: MftRecordFixedV2 {
                file_reference_number: frn,
                parent_file_reference_number: 5,
                creation_time: 1,
                last_modified_time: 2,
                last_access_time: 3,
                size_bytes: 64,
                allocated_size_bytes: 4096,
                file_attributes: 0x20,
                file_name_length_chars: name.len() as u16,
            },
            file_name: name,
        }
    }

    #[test]
    fn split_batch_keeps_prev_safe_cursor_on_intermediate_frames_for_v1_and_v2() {
        for version in [
            ProtocolVersion { major: 2, minor: 0 },
            ProtocolVersion { major: 2, minor: 3 },
        ] {
            // 1. Force byte-budget split with long filenames (> 1 MiB total across records).
            let long_records: Vec<MftRecordV2> = (10..2600u64)
                .map(|frn| synthetic_record(frn, 240))
                .collect();
            let frames = plan_split_batch_frames(&long_records, version, 500, 900);
            assert!(
                frames.len() >= 2,
                "expected multi-frame split for version={version:?}, got {}",
                frames.len()
            );
            let max_bytes = max_scan_batch_records_bytes(version);
            let mut total_records = 0usize;
            for (idx, (chunk, cursor)) in frames.iter().enumerate() {
                let chunk_bytes: usize = chunk
                    .iter()
                    .map(|r| record_wire_size_bytes(r, version))
                    .sum();
                assert!(chunk.len() <= K_MAX_BATCH_RECORD_COUNT as usize);
                assert!(chunk_bytes <= max_bytes);
                total_records += chunk.len();
                if idx + 1 < frames.len() {
                    // Intermediate frame MUST retain `prev_safe_ref` (500) so mid-split disconnect
                    // resumes before the undelivered suffix.
                    assert_eq!(*cursor, 500, "intermediate frame {idx} advanced cursor!");
                } else {
                    assert_eq!(*cursor, 900, "final frame must advance to next_ref");
                }
            }
            assert_eq!(total_records, long_records.len());

            // 2. Single non-split batch advances directly to `next_ref`.
            let small = vec![synthetic_record(10, 8), synthetic_record(11, 8)];
            let single = plan_split_batch_frames(&small, version, 500, 900);
            assert_eq!(single.len(), 1);
            assert_eq!(single[0].1, 900);
        }
    }

    struct WholeRecord(Option<Vec<u8>>);

    impl MftSource for WholeRecord {
        fn record(&mut self, segment: u64) -> Option<Vec<u8>> {
            assert_eq!(segment, 77);
            self.0.take()
        }

        fn clusters(
            &mut self,
            _extents: &[ff_ntfs_parser::mft::MftExtent],
            _length: usize,
        ) -> Option<Vec<u8>> {
            None
        }
    }

    #[test]
    fn p5_record_caught_while_being_written_is_read_again() {
        let mut whole = vec![0u8; 1024];
        whole[..4].copy_from_slice(b"FILE");
        whole[4] = 48;
        whole[6] = 3;
        whole[22] = 1;
        whole[48..50].copy_from_slice(&[9, 9]);
        whole[200] = 1;
        // The first half has been written, the second is still the old one.
        let mut torn = whole.clone();
        torn[510..512].copy_from_slice(&[9, 9]);
        torn[1022..1024].copy_from_slice(&[8, 8]);

        let mut record = torn.clone();
        let mut source = WholeRecord(Some(whole.clone()));
        assert_eq!(
            prepare_raw_record(&mut record, 512, 77, &mut source),
            RawRecord::Usable
        );
        assert_eq!(record, whole);
        assert_eq!(
            prepare_raw_record(&mut torn, 512, 77, &mut source),
            RawRecord::Unreadable
        );
        whole[22] = 0;
        let mut unused = WholeRecord(None);
        assert_eq!(
            prepare_raw_record(&mut whole, 512, 77, &mut unused),
            RawRecord::Absent
        );
    }
}
